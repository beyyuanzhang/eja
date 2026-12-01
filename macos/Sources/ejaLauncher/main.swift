import AppKit
import CoreGraphics
import CryptoKit
import Darwin
import Foundation

private func binaryDigest(at url: URL) -> String? {
    (try? Data(contentsOf: url, options: .mappedIfSafe)).map {
        SHA256.hash(data: $0).map { String(format: "%02x", $0) }.joined()
    }
}

private func resolveDataDir() -> URL {
    let args = CommandLine.arguments
    if let idx = args.firstIndex(of: "--data-dir"), idx + 1 < args.count {
        return URL(fileURLWithPath: args[idx + 1], isDirectory: true)
    }
    if let env = ProcessInfo.processInfo.environment["eja_DATA_DIR"], !env.isEmpty {
        return URL(fileURLWithPath: env, isDirectory: true)
    }
    return FileManager.default.homeDirectoryForCurrentUser
        .appendingPathComponent("Library/Application Support/eja", isDirectory: true)
}

private func isSafeModeRequested() -> Bool {
    if ProcessInfo.processInfo.environment["eja_SAFE_MODE"] == "1" {
        return true
    }
    return CGEventSource.flagsState(.combinedSessionState).contains(.maskAlternate)
}

private func prepareCustomUI(script: URL, workspace: URL, safeMode: Bool) -> String? {
    let process = Process()
    process.executableURL = script
    process.arguments = [workspace.path, safeMode ? "--safe" : "--prepare"]
    let pipe = Pipe()
    process.standardOutput = pipe
    process.standardError = pipe
    do {
        try process.run()
    } catch {
        return "无法准备自定义界面：\(error.localizedDescription)"
    }
    let output = pipe.fileHandleForReading.readDataToEndOfFile()
    process.waitUntilExit()
    guard process.terminationStatus != 0 else { return nil }
    let details = String(decoding: output, as: UTF8.self)
        .trimmingCharacters(in: .whitespacesAndNewlines).suffix(1500)
    return "自定义界面构建失败（退出码 \(process.terminationStatus)）。\n\(details)"
}

private func setFallbackReason(_ reason: String) {
    setenv("eja_UI_FALLBACK_REASON", reason, 1)
}

@discardableResult
private func loadAndRun(dylibURL: URL, digest: String) -> Bool {
    guard let handle = dlopen(dylibURL.path, RTLD_NOW | RTLD_LOCAL) else { return false }
    guard let sym = dlsym(handle, "eja_ui_main") else {
        dlclose(handle)
        return false
    }
    setenv("eja_LOADED_UI_DIGEST", digest, 1)
    typealias EntryPoint = @convention(c) () -> Void
    let entry = unsafeBitCast(sym, to: EntryPoint.self)
    entry()
    return true
}

let fm = FileManager.default
let execURL = (Bundle.main.executableURL ?? URL(fileURLWithPath: CommandLine.arguments[0]))
    .resolvingSymlinksInPath()
let factoryDylib = execURL.deletingLastPathComponent().appendingPathComponent("libejaUI.dylib")
let dataDir = resolveDataDir().standardizedFileURL
setenv("eja_DATA_DIR", dataDir.path, 1)
let uiDir = dataDir.appendingPathComponent("ui", isDirectory: true)
let bootMarker = uiDir.appendingPathComponent(".booting")
let prepareScript = Bundle.main.resourceURL?.appendingPathComponent("ui-apply.sh")

// The updater waits for AppKit startup instead of treating an accepted open request as success.
if let flag = CommandLine.arguments.firstIndex(of: "--update-health"),
   flag + 1 < CommandLine.arguments.count {
    let health = URL(fileURLWithPath: CommandLine.arguments[flag + 1])
    try? "\(getpid())".write(to: health.appendingPathExtension("pid"), atomically: true, encoding: .utf8)
    _ = NotificationCenter.default.addObserver(
        forName: NSApplication.didFinishLaunchingNotification, object: nil, queue: nil
    ) { _ in
        try? Data().write(to: health, options: .atomic)
    }
}

let safeMode = isSafeModeRequested()
setenv("eja_SAFE_MODE", safeMode ? "1" : "0", 1)
if let factoryDigest = binaryDigest(at: factoryDylib) {
    if let prepareScript, fm.isExecutableFile(atPath: prepareScript.path) {
        let cache = uiDir.appendingPathComponent(".eja-ui-\(factoryDigest).dylib")
        setenv("eja_UI_CACHE", cache.path, 1)
        let failure = prepareCustomUI(script: prepareScript, workspace: uiDir, safeMode: safeMode)
        let previousBoot = try? String(contentsOf: bootMarker, encoding: .utf8)
        try? fm.removeItem(at: bootMarker)
        if !safeMode {
            if fm.fileExists(atPath: uiDir.appendingPathComponent(".custom-ui").path),
               let digest = binaryDigest(at: cache) {
                if previousBoot == "launching:\(digest)" {
                    setFallbackReason("上次启动自定义界面时异常退出，本次使用出厂界面。")
                } else {
                    try? "launching:\(digest)".write(to: bootMarker, atomically: true, encoding: .utf8)
                    let notifications = NotificationCenter.default
                    let observer = notifications.addObserver(
                        forName: NSApplication.didFinishLaunchingNotification, object: nil, queue: nil
                    ) { _ in
                        try? FileManager.default.removeItem(at: bootMarker)
                    }
                    let loaded = loadAndRun(dylibURL: cache, digest: digest)
                    notifications.removeObserver(observer)
                    try? fm.removeItem(at: bootMarker)
                    if loaded { exit(0) }
                    setFallbackReason("加载自定义界面失败，请检查源码后重新运行 ui/apply.sh。")
                }
                setenv("eja_REJECTED_UI_DIGEST", digest, 1)
            } else if let failure {
                setFallbackReason(failure)
            }
        }
    }
    if loadAndRun(dylibURL: factoryDylib, digest: factoryDigest) { exit(0) }
}
fputs("Failed to load eja UI runtime at \(factoryDylib.path)\n", stderr)
exit(1)
