import Combine
import Darwin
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
        let competitor = HostClient(hostExecutableURL: host, dataDir: data, useDaemon: true)
        defer { competitor.shutdown(stopDaemon: true) }
        try #require(await waitUntil { competitor.isReady })

        let stop = Task { await second.stopForUpdate() }
        let repeatedStop = Task { await second.stopForUpdate() }
        let competingStop = Task { await competitor.stopForUpdate() }
        let results = [await stop.value, await repeatedStop.value, await competingStop.value]
        try #require(results.filter { $0 }.count == 1)
        let winner = results[2] ? competitor : second
        #expect(!winner.isReady)
        #expect(await waitUntil { winner.isReady })
    }

    @Test
    @MainActor
    func olderFrontendRejectsHostWithoutStoppingIt() async throws {
        let directory = URL(fileURLWithPath: "/tmp/eja-\(UUID().uuidString.prefix(8))")
        let manager = FileManager.default
        try manager.createDirectory(at: directory, withIntermediateDirectories: false)
        defer { try? manager.removeItem(at: directory) }
        let dataDir = directory.appendingPathComponent("data")
        let host = resolveHostBinary()
        let owner = HostClient(hostExecutableURL: host, dataDir: dataDir, useDaemon: true)
        defer { owner.shutdown(stopDaemon: true) }
        try #require(await waitUntil { owner.isReady })

        let old = HostClient(hostExecutableURL: host, dataDir: dataDir, useDaemon: true, expectedHostVersion: "0.0.0")
        defer { old.shutdown() }
        #expect(await waitUntil { old.errorBanner?.contains("不匹配") == true })
        #expect(!old.isReady)
        var output: String?
        owner.callCapability("shell", input: ["command": "echo alive"]) { output = $0.output }
        #expect(await waitUntil { output == "alive" })
    }

    @Test
    func updaterRetainsPreviousAppOnlyAfterStartup() throws {
        for mode in ["ready", "open-fails", "startup-fails", "locked", "stale"] {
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
            let contents = target.appendingPathComponent("Contents")
            try FileManager.default.createDirectory(at: contents, withIntermediateDirectories: false)
            try PropertyListSerialization.data(
                fromPropertyList: ["CFBundleShortVersionString": "old"], format: .xml, options: 0
            ).write(to: contents.appendingPathComponent("Info.plist"))
            let heldLock = mode == "locked"
                ? Darwin.open(previous.path + ".lock", O_RDWR | O_CREAT | O_EXLOCK | O_NONBLOCK, 0o600)
                : -1
            defer { if heldLock >= 0 { Darwin.close(heldLock) } }
            if mode == "locked" {
                try #require(heldLock >= 0)
            }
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
                String(Int32.max), staged.path, target.path, "", launcher.path, "1", mode == "stale" ? "other" : "old",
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

        let thinkingState =
            Data(#"{"event":"state","protocol_version":3,"status":"thinking","status_detail":"思考中…","data_dir":"/tmp/eja","configured":true,"config":{"providers":[],"judge":{"provider_id":"","model":""},"capabilities":[]},"capability_statuses":[],"stream":[]}"#.utf8)
        client.handleEventLine(thinkingState)
        #expect(client.status == "thinking")
        #expect(client.statusDetail == "思考中…")
        #expect(client.streamingText == "")

        client.handleEventLine(Data(#"{"event":"delta","text":"你好"}"#.utf8))
        client.handleEventLine(Data(#"{"event":"delta","text":"，世界"}"#.utf8))
        #expect(client.streamingText == "你好，世界")
        client.handleEventLine(thinkingState)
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
