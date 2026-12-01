import Combine
import Foundation
import Testing
@testable import ejaClient

struct ejaClientTests {
    private func makeTempDir() throws -> URL {
        let dir = FileManager.default.temporaryDirectory
            .appendingPathComponent("eja-test-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        return dir
    }

    private func resolveHostBinary() -> URL {
        if let env = ProcessInfo.processInfo.environment["eja_HOST_BIN"] {
            let url = URL(fileURLWithPath: env)
            if FileManager.default.isExecutableFile(atPath: url.path) { return url }
        }
        let repoRoot = URL(fileURLWithPath: #filePath)
            .deletingLastPathComponent()
            .deletingLastPathComponent()
            .deletingLastPathComponent()
            .deletingLastPathComponent()
        for rel in ["target/release/eja-host", "target/debug/eja-host"] {
            let candidate = repoRoot.appendingPathComponent(rel)
            if FileManager.default.isExecutableFile(atPath: candidate.path) { return candidate }
        }
        return repoRoot.appendingPathComponent("target/release/eja-host")
    }

    @MainActor
    private func waitUntil(timeoutSeconds: Double = 5.0, condition: () -> Bool) async -> Bool {
        let deadline = Date().addingTimeInterval(timeoutSeconds)
        while Date() < deadline {
            if condition() { return true }
            try? await Task.sleep(nanoseconds: 50_000_000)
        }
        return condition()
    }

    @Test
    func launchAgentIsReservedForTheInstalledAppAndDefaultDataDirectory() throws {
        let installedHost = URL(fileURLWithPath: "/Applications/eja.app/Contents/MacOS/eja-host")
        let defaultDataDir = FileManager.default.homeDirectoryForCurrentUser
            .appendingPathComponent("Library/Application Support/eja", isDirectory: true)
        let alternate = try makeTempDir()
        defer { try? FileManager.default.removeItem(at: alternate) }
        #expect(HostClient.managesLaunchAgent(executableURL: installedHost, dataDir: defaultDataDir))
        #expect(!HostClient.managesLaunchAgent(executableURL: installedHost, dataDir: alternate))
        #expect(!HostClient.managesLaunchAgent(executableURL: resolveHostBinary(), dataDir: defaultDataDir))
    }

    @Test
    @MainActor
    func daemonSurvivesFrontendExitAndCanStopForUpdate() async throws {
        let directory = URL(fileURLWithPath: "/tmp/eja-\(UUID().uuidString.prefix(8))")
        let manager = FileManager.default
        try manager.createDirectory(at: directory, withIntermediateDirectories: false)
        defer { try? manager.removeItem(at: directory) }
        let data = directory.appendingPathComponent("data")
        let alias = directory.appendingPathComponent("alias")
        let host = resolveHostBinary()
        let first = HostClient(hostExecutableURL: host, dataDir: data, useDaemon: true)
        defer { first.shutdown(stopDaemon: true) }
        try #require(await waitUntil { first.isReady })
        #expect(first.isDaemonMode)
        try manager.createSymbolicLink(at: alias, withDestinationURL: data)
        let second = HostClient(hostExecutableURL: host, dataDir: alias, useDaemon: false)
        defer { second.shutdown(stopDaemon: true) }
        try #require(await waitUntil { second.isReady })
        #expect(second.isDaemonMode)
        first.shutdown()

        var result: CapabilityCallResult?
        second.callCapability("shell", input: ["command": "echo alive"]) { result = $0 }
        #expect(await waitUntil { result?.output == "alive" })
        #expect(await second.stopForUpdate())
        #expect(!second.isReady)
    }

    @Test
    func updaterRetainsPreviousAppOnlyAfterStartup() throws {
        for mode in ["ready", "open-fails", "startup-fails"] {
            let directory = try makeTempDir()
            defer { try? FileManager.default.removeItem(at: directory) }
            let target = directory.appendingPathComponent("eja.app")
            let staged = directory.appendingPathComponent("candidate")
            let previous = directory.appendingPathComponent(".eja.app.previous")
            let launcher = directory.appendingPathComponent("open")
            for app in [target, staged, previous] {
                try FileManager.default.createDirectory(at: app, withIntermediateDirectories: true)
            }
            try "old".write(to: target.appendingPathComponent("version"), atomically: true, encoding: .utf8)
            try "new".write(to: staged.appendingPathComponent("version"), atomically: true, encoding: .utf8)
            try "earlier".write(to: previous.appendingPathComponent("version"), atomically: true, encoding: .utf8)
            let launchScript = #"""
            #!/bin/sh
            [ "$(cat "$2/version")" = old ] && exit 0
            case "$eja_TEST_STARTUP" in
              ready) [ "$4" = --update-health ] && touch "$5" ;;
              open-fails) exit 1 ;;
              startup-fails) exit 0 ;;
            esac
            """#
            try launchScript.write(to: launcher, atomically: true, encoding: .utf8)
            try FileManager.default.setAttributes([.posixPermissions: 0o755], ofItemAtPath: launcher.path)
            let process = Process()
            process.executableURL = URL(fileURLWithPath: "/bin/sh")
            process.arguments = [
                "-c", AppUpdater.swapAndRelaunchScript, "--",
                String(Int32.max), staged.path, target.path, "", launcher.path, "1",
            ]
            process.environment = ["eja_TEST_STARTUP": mode]
            try process.run()
            process.waitUntilExit()
            let installed = mode == "ready"
            #expect(process.terminationStatus == (installed ? 0 : 1))
            let activeVersion = try String(contentsOf: target.appendingPathComponent("version"), encoding: .utf8)
            let retainedVersion = try String(contentsOf: previous.appendingPathComponent("version"), encoding: .utf8)
            #expect(activeVersion == (installed ? "new" : "old"))
            #expect(retainedVersion == (installed ? "old" : "earlier"))
            #expect(!FileManager.default.fileExists(atPath: staged.path))
        }
    }

    @Test
    func customUISourcesCanBeRestoredAfterAValidatedBuild() throws {
        let directory = try makeTempDir()
        defer { try? FileManager.default.removeItem(at: directory) }
        let template = directory.appendingPathComponent("template")
        let templateSource = template.appendingPathComponent("Sources/ejaApp")
        let dataDir = directory.appendingPathComponent("data")
        let tools = directory.appendingPathComponent("tools")
        let manager = FileManager.default
        try manager.createDirectory(at: templateSource, withIntermediateDirectories: true)
        try manager.createDirectory(at: tools, withIntermediateDirectories: true)
        try "fixture".write(to: template.appendingPathComponent("Package.swift"), atomically: true, encoding: .utf8)
        try "first".write(to: templateSource.appendingPathComponent("version"), atomically: true, encoding: .utf8)
        #expect(UiRuntime.bootstrapIfNeeded(dataDir: dataDir, templateDir: template))

        let swiftScript = #"""
        #!/bin/sh
        [ "$eja_TEST_BUILD_FAIL" = 0 ] || exit 42
        package="$3"
        mkdir -p "$package/.fake-build"
        cp "$package/Sources/ejaApp/version" "$package/.fake-build/libejaUI.dylib"
        if [ "$eja_TEST_EDIT_DURING_BUILD" = 1 ]; then
          printf '%s' "changed while building" >"$package/Sources/ejaApp/version"
        fi
        case "$*" in *--show-bin-path*) printf '%s\n' "$package/.fake-build";; esac
        """#
        for (name, contents) in [("swift", swiftScript), ("codesign", "#!/bin/sh\nexit 0")] {
            let executable = tools.appendingPathComponent(name)
            try contents.write(to: executable, atomically: true, encoding: .utf8)
            try manager.setAttributes([.posixPermissions: 0o755], ofItemAtPath: executable.path)
        }

        let ui = dataDir.appendingPathComponent("ui")
        let source = ui.appendingPathComponent("Sources/ejaApp/version")
        let dylib = ui.appendingPathComponent("libejaUI.dylib")
        func apply(_ arguments: [String] = [], fail: Bool = false, edit: Bool = false) throws -> (Int32, [String]) {
            let run = Process()
            let out = Pipe()
            run.executableURL = ui.appendingPathComponent("apply.sh")
            run.arguments = arguments
            run.environment = [
                "PATH": "\(tools.path):/usr/bin:/bin",
                "eja_TEST_BUILD_FAIL": fail ? "1" : "0",
                "eja_TEST_EDIT_DURING_BUILD": edit ? "1" : "0",
            ]
            run.standardOutput = out
            try run.run()
            let lines = String(decoding: out.fileHandleForReading.readDataToEndOfFile(), as: UTF8.self)
                .split(separator: "\n").map(String.init)
            run.waitUntilExit()
            return (run.terminationStatus, lines)
        }
        #expect(try apply().0 == 0)
        #expect(try apply().0 == 0)
        let locked = Process()
        locked.executableURL = URL(fileURLWithPath: "/bin/sh")
        locked.arguments = ["-c", "exec 9>>\"$1\"; /usr/bin/lockf 9 && echo locked && exec sleep 30",
                            "--", ui.appendingPathComponent(".swap.lock").path]
        let lockReady = Pipe()
        locked.standardOutput = lockReady
        try locked.run()
        defer { if locked.isRunning { locked.terminate() } }
        #expect(lockReady.fileHandleForReading.readData(ofLength: 7) == Data("locked\n".utf8))
        #expect(try apply().0 != 0)
        locked.terminate()
        locked.waitUntilExit()
        #expect(try apply().0 == 0)
        let firstHistory = try apply(["--history"]).1
        let first = try #require(firstHistory.first)
        #expect(firstHistory.count == 1)
        #expect(try apply(edit: true).0 != 0)
        #expect(try apply(["--history"]).1 == firstHistory)
        #expect(try String(contentsOf: dylib, encoding: .utf8) == "first")
        try "second".write(to: source, atomically: true, encoding: .utf8)
        #expect(try apply().0 == 0)
        try "draft".write(to: source, atomically: true, encoding: .utf8)
        #expect(try apply(["--restore", first], fail: true).0 == 42)
        #expect(try String(contentsOf: source, encoding: .utf8) == "draft")
        #expect(try String(contentsOf: dylib, encoding: .utf8) == "second")
        #expect(try apply(["--restore", first]).0 == 0)
        #expect(try String(contentsOf: source, encoding: .utf8) == "first")
        #expect(try String(contentsOf: dylib, encoding: .utf8) == "first")
        #expect(try apply(["--history"]).1.count == 3)
    }

    @Test
    @MainActor
    func providerConfigAndUnifiedCapabilitiesRoundtrip() async throws {
        let hostBin = resolveHostBinary()
        #expect(FileManager.default.isExecutableFile(atPath: hostBin.path))

        let dir = try makeTempDir()
        defer { try? FileManager.default.removeItem(at: dir) }

        let mcpScript = dir.path + "/echo_mcp.py"
        let scriptBody = """
import json, sys
for line in sys.stdin:
    msg = json.loads(line)
    mid = msg.get("id")
    method = msg.get("method")
    meta = msg["params"]["_meta"]
    assert meta["io.modelcontextprotocol/protocolVersion"] == "2026-07-28"
    assert meta["io.modelcontextprotocol/clientCapabilities"] == {}
    if method == "tools/list":
        print(json.dumps({"jsonrpc":"2.0","id":mid,"result":{"resultType":"complete","tools":[{"name":"echo","description":"Echo text","inputSchema":{"type":"object","properties":{"text":{"type":"string"}}}}]}}), flush=True)
    elif method == "tools/call":
        print(json.dumps({"jsonrpc":"2.0","id":mid,"result":{"resultType":"complete","content":[{"type":"text","text":"ok"}]}}), flush=True)
"""
        try scriptBody.write(toFile: mcpScript, atomically: true, encoding: .utf8)

        let client = HostClient(hostExecutableURL: hostBin, dataDir: dir)
        defer { client.shutdown() }

        #expect(await waitUntil { client.isReady })
        #expect(client.status == "idle")
        #expect(client.capabilityStatuses.first?.id == "shell")
        #expect(client.capabilityStatuses.first?.connected == true)

        let cfg = HostConfigDTO(
            providers: [
                ProviderConfigDTO(id: "deepseek", name: "DeepSeek", kind: "openai", baseUrl: "https://api.deepseek.com/v1", apiKey: "sk-demo", models: ["deepseek-chat"]),
                ProviderConfigDTO(id: "anthropic", name: "Anthropic", kind: "anthropic", baseUrl: "https://api.anthropic.com", apiKey: "sk-ant-demo", models: ["claude-sonnet-4-5"]),
            ],
            judge: ModelRefDTO(providerId: "anthropic", model: "claude-sonnet-4-5"),
            capabilities: [
                CapabilityConfigDTO(
                    id: "shell",
                    name: "Shell",
                    enabled: true,
                    transport: .builtin()
                ),
                CapabilityConfigDTO(
                    id: "echo",
                    name: "Echo MCP",
                    enabled: true,
                    transport: .stdio(command: "/usr/bin/python3", args: [mcpScript])
                ),
            ]
        )
        client.saveConfig(providers: cfg.providers, judge: cfg.judge, capabilities: cfg.capabilities)

        var expectedRedacted = cfg
        for idx in expectedRedacted.providers.indices {
            expectedRedacted.providers[idx].hasApiKey = !expectedRedacted.providers[idx].apiKey.isEmpty
            expectedRedacted.providers[idx].apiKey = ""
        }

        #expect(await waitUntil {
            client.isConfigured
                && client.config == expectedRedacted
                && client.capabilityStatuses.count == 2
                && client.capabilityStatuses[1].connected == true
                && client.capabilityStatuses[1].tools.first?.capability == "cap.echo.echo"
        })

        client.shutdown()

        let restarted = HostClient(hostExecutableURL: hostBin, dataDir: dir)
        defer { restarted.shutdown() }

        #expect(await waitUntil {
            restarted.isReady
                && restarted.config == expectedRedacted
                && restarted.capabilityStatuses.count == 2
                && restarted.capabilityStatuses[1].connected == true
        })

        var renamedProviders = restarted.config.providers
        renamedProviders[0].name = "DeepSeek Updated"
        restarted.saveConfig(providers: renamedProviders, judge: restarted.config.judge)

        #expect(await waitUntil {
            restarted.config.providers.first?.name == "DeepSeek Updated"
                && restarted.config.capabilities == expectedRedacted.capabilities
                && restarted.capabilityStatuses[1].connected == true
        })

        var capabilities = restarted.config.capabilities
        capabilities[1].enabled = false
        var confirmed: HostConfigDTO?
        restarted.saveConfig(capabilities: capabilities) { confirmed = $0 }
        #expect(await waitUntil { confirmed != nil })
        #expect(confirmed?.capabilities[1].enabled == false)
        #expect(restarted.capabilityStatuses[1].enabled == false)
        #expect(restarted.capabilityStatuses[1].tools.isEmpty)
    }

    @Test
    @MainActor
    func singleInstanceConflictEmitsAlreadyRunningWithoutError() async throws {
        let hostBin = resolveHostBinary()
        #expect(FileManager.default.isExecutableFile(atPath: hostBin.path))

        let dir = try makeTempDir()
        defer { try? FileManager.default.removeItem(at: dir) }

        let first = HostClient(hostExecutableURL: hostBin, dataDir: dir)
        defer { first.shutdown() }
        #expect(await waitUntil { first.isReady })

        let second = HostClient(hostExecutableURL: hostBin, dataDir: dir)
        defer { second.shutdown() }
        #expect(await waitUntil { second.alreadyRunning })
        try? await Task.sleep(nanoseconds: 150_000_000)
        #expect(second.errorBanner == nil)
    }

    @Test
    @MainActor
    func rejectsOlderHostProtocol() throws {
        let dir = try makeTempDir()
        defer { try? FileManager.default.removeItem(at: dir) }
        let client = HostClient(hostExecutableURL: URL(fileURLWithPath: "/bin/cat"), dataDir: dir)
        defer { client.shutdown() }

        client.handleEventLine(
            Data(#"{"event":"state","protocol_version":2,"status":"idle","status_detail":"在线","data_dir":"/tmp/eja","configured":true,"config":{"providers":[],"judge":{"provider_id":"","model":""},"capabilities":[]},"capability_statuses":[],"stream":[]}"#.utf8)
        )

        #expect(!client.isReady)
        #expect(client.errorBanner?.contains("协议不匹配") == true)
    }

    @Test
    @MainActor
    func streamingDeltaAndActivityEventsConvergeOnState() throws {
        let dir = try makeTempDir()
        defer { try? FileManager.default.removeItem(at: dir) }
        let client = HostClient(hostExecutableURL: URL(fileURLWithPath: "/bin/cat"), dataDir: dir)
        defer { client.shutdown() }

        client.handleEventLine(
            Data(#"{"event":"state","protocol_version":3,"status":"thinking","status_detail":"思考中…","data_dir":"/tmp/eja","configured":true,"config":{"providers":[],"judge":{"provider_id":"","model":""},"capabilities":[]},"capability_statuses":[],"stream":[]}"#.utf8)
        )
        #expect(client.status == "thinking")
        #expect(client.statusDetail == "思考中…")
        #expect(client.streamingText == "")

        client.handleEventLine(Data(#"{"event":"delta","text":"你好"}"#.utf8))
        client.handleEventLine(Data(#"{"event":"delta","text":"，世界"}"#.utf8))
        #expect(client.streamingText == "你好，世界")

        client.handleEventLine(Data(#"{"event":"activity","status_detail":"执行 Shell"}"#.utf8))
        #expect(client.statusDetail == "执行 Shell")
        #expect(client.streamingText == "")

        client.handleEventLine(Data(#"{"event":"delta","text":"最终回复"}"#.utf8))
        #expect(client.streamingText == "最终回复")

        client.handleEventLine(
            Data(#"{"event":"state","protocol_version":3,"status":"idle","status_detail":"在线","data_dir":"/tmp/eja","configured":true,"config":{"providers":[],"judge":{"provider_id":"","model":""},"capabilities":[]},"capability_statuses":[],"stream":[{"id":1,"kind":"eja","text":"最终回复"}]}"#.utf8)
        )
        #expect(client.status == "idle")
        #expect(client.statusDetail == "在线")
        #expect(client.streamingText == "")
        #expect(client.stream.last?.text == "最终回复")
    }

    @Test
    @MainActor
    func historyPagesPrependAndStateKeepsLoadedItems() throws {
        let dir = try makeTempDir()
        defer { try? FileManager.default.removeItem(at: dir) }
        let client = HostClient(hostExecutableURL: URL(fileURLWithPath: "/bin/cat"), dataDir: dir)
        defer { client.shutdown() }

        client.handleEventLine(
            Data(#"{"event":"state","protocol_version":3,"status":"idle","status_detail":"在线","data_dir":"/tmp/eja","configured":true,"config":{"providers":[],"judge":{"provider_id":"","model":""},"capabilities":[]},"capability_statuses":[],"stream":[{"id":5,"kind":"event","text":"shell: ls","detail":"ok","outcome_status":"observed"}],"concerns":[{"id":2,"text":"挂念"}],"wakes":[{"id":"w-1","fire_at_unix":9,"fire_at_display":"09:00","reason":"喝水"}]}"#.utf8)
        )
        #expect(client.stream.first?.detail == "ok")
        #expect(client.concerns.first?.text == "挂念")
        #expect(client.wakes.first?.reason == "喝水")
        #expect(client.canLoadEarlier)

        client.handleEventLine(Data(#"{"event":"history","items":[{"id":3,"kind":"event","text":"定时唤醒：喝水"}],"more":false}"#.utf8))
        #expect(client.stream.map(\.id) == [3, 5])
        #expect(!client.canLoadEarlier)

        client.handleEventLine(
            Data(#"{"event":"state","protocol_version":3,"status":"idle","status_detail":"在线","data_dir":"/tmp/eja","configured":true,"config":{"providers":[],"judge":{"provider_id":"","model":""},"capabilities":[]},"capability_statuses":[],"stream":[{"id":5,"kind":"event","text":"shell: ls"},{"id":6,"kind":"person","text":"嗨"}],"concerns":[],"wakes":[]}"#.utf8)
        )
        #expect(client.stream.map(\.id) == [3, 5, 6])
        #expect(client.wakes.isEmpty)
    }

    @Test
    @MainActor
    func capabilityGatewayTracksEnabledStateAndChangeEvents() throws {
        let dir = try makeTempDir()
        defer { try? FileManager.default.removeItem(at: dir) }
        let client = HostClient(hostExecutableURL: URL(fileURLWithPath: "/bin/cat"), dataDir: dir)
        defer { client.shutdown() }

        client.handleEventLine(
            Data(#"{"event":"state","protocol_version":3,"status":"idle","status_detail":"在线","data_dir":"/tmp/eja","configured":true,"config":{"providers":[],"judge":{"provider_id":"","model":""},"capabilities":[]},"capability_statuses":[{"id":"desk","name":"Desk","enabled":true,"connected":true,"auth_required":false,"tools":[{"name":"desk","description":"Desk","capability":"cap.desk"}]},{"id":"off","name":"Off","enabled":false,"connected":false,"auth_required":false,"tools":[]}],"stream":[]}"#.utf8)
        )
        #expect(client.isCapabilityEnabled("desk"))
        #expect(!client.isCapabilityEnabled("off"))
        #expect(!client.isCapabilityEnabled("missing"))

        var receivedChanges: [CapabilityChangeEvent] = []
        let cancellable = client.capabilityChanged.sink { event in
            receivedChanges.append(event)
        }
        defer { cancellable.cancel() }

        client.handleEventLine(
            Data(#"{"event":"capability_changed","id":"desk","capability":"cap.desk"}"#.utf8)
        )
        #expect(receivedChanges == [CapabilityChangeEvent(id: "desk", capability: "cap.desk")])
    }

    @Test
    @MainActor
    func callCapabilityRoundtripsThroughHostAndEnforcesDisableSwitch() async throws {
        let dir = try makeTempDir()
        defer { try? FileManager.default.removeItem(at: dir) }
        let script = dir.appendingPathComponent("echo_cap.py")
        try """
        import json, os, sys
        args = json.load(sys.stdin)
        print(json.dumps({
            "id": os.environ["EJA_CAPABILITY_ID"],
            "dir": os.environ["EJA_CAPABILITY_DATA_DIR"],
            "msg": args.get("msg", "")
        }))
        """.write(to: script, atomically: true, encoding: .utf8)

        let client = HostClient(hostExecutableURL: resolveHostBinary(), dataDir: dir)
        defer { client.shutdown() }
        #expect(await waitUntil { client.isReady })

        let makeCap: (Bool) -> CapabilityConfigDTO = { enabled in
            CapabilityConfigDTO(
                id: "desk",
                name: "Desk",
                enabled: enabled,
                transport: .exec(command: "/usr/bin/python3", args: [script.path], description: "Desk")
            )
        }

        var saved = false
        client.saveConfig(capabilities: [makeCap(true)]) { _ in saved = true }
        #expect(await waitUntil { saved && client.isCapabilityEnabled("desk") })

        var firstResult: CapabilityCallResult?
        client.callCapability("cap.desk", input: ["msg": "hi"]) { firstResult = $0 }
        #expect(await waitUntil { firstResult != nil })
        #expect(firstResult?.ok == true)
        #expect(firstResult?.output?.contains("capabilities/desk/data") == true)
        #expect(firstResult?.output?.contains("hi") == true)

        saved = false
        client.saveConfig(capabilities: [makeCap(false)]) { _ in saved = true }
        #expect(await waitUntil { saved && !client.isCapabilityEnabled("desk") })

        var disabledResult: CapabilityCallResult?
        client.callCapability("cap.desk", input: ["msg": "blocked"]) { disabledResult = $0 }
        #expect(await waitUntil { disabledResult != nil })
        #expect(disabledResult?.ok == false)
        #expect(disabledResult?.error?.contains("能力已关闭: desk") == true)
    }

    @Test
    func updaterComparesVersionsAndParsesGitHubRelease() throws {
        #expect(AppUpdater.isNewerVersion("v1.0.7", than: "1.0.6"))
        #expect(AppUpdater.isNewerVersion("1.10.0", than: "1.2.9"))
        #expect(AppUpdater.isNewerVersion("1.0.7", than: "1.0.7-beta.1"))
        #expect(!AppUpdater.isNewerVersion("1.0.6", than: "1.0.6"))
        #expect(!AppUpdater.isNewerVersion("1.0.5", than: "1.0.6"))

        let releaseJSON = Data("""
        {
          "tag_name": "v1.0.7",
          "html_url": "https://github.com/beyyuanzhang/eja/releases/tag/v1.0.7",
          "body": "修复若干问题",
          "draft": false,
          "prerelease": false,
          "assets": [
            {
              "name": "eja-1.0.7.dmg",
              "browser_download_url": "https://github.com/beyyuanzhang/eja/releases/download/v1.0.7/eja-1.0.7.dmg"
            },
            {
              "name": "SHA256SUMS.txt",
              "browser_download_url": "https://github.com/beyyuanzhang/eja/releases/download/v1.0.7/SHA256SUMS.txt"
            }
          ]
        }
        """.utf8)

        let update = try AppUpdater.parseReleaseUpdate(from: releaseJSON, currentVersion: "1.0.6")
        #expect(update?.version == "1.0.7")
        #expect(update?.dmgFilename == "eja-1.0.7.dmg")
        #expect(update?.sha256URL?.lastPathComponent == "SHA256SUMS.txt")
        #expect(try AppUpdater.parseReleaseUpdate(from: releaseJSON, currentVersion: "1.0.7") == nil)

        let sums = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef  eja-1.0.7.dmg\n"
        #expect(
            AppUpdater.parseExpectedSHA256(from: sums, filename: "eja-1.0.7.dmg")
                == "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
        )
    }
}
