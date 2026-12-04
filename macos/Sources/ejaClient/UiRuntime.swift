import ejaDigest
import Foundation

public enum UiRuntime {
    public static func reloadBaselineFile(in dataDir: URL) -> URL {
        dataDir.appendingPathComponent("ui/.reload-baseline")
    }

    @discardableResult
    public static func bootstrapIfNeeded(dataDir: URL) -> Bool {
        // The launcher owns installation of the apply command, including when loading an older custom UI.
        FileManager.default.isExecutableFile(atPath: dataDir.appendingPathComponent("ui/apply.sh").path)
    }

    @discardableResult
    public static func reloadIfNeeded(
        in dataDir: URL,
        baselineId: Int64,
        shutdown: () -> Void
    ) -> Bool {
        guard Bundle.main.bundleURL.pathExtension == "app",
              let loaded = ProcessInfo.processInfo.environment["eja_LOADED_UI_DIGEST"],
              let cache = ProcessInfo.processInfo.environment["eja_UI_CACHE"],
              let staged = FileDigest.sha256Hex(ofFile: URL(fileURLWithPath: cache)),
              staged != loaded,
              staged != ProcessInfo.processInfo.environment["eja_REJECTED_UI_DIGEST"] else { return false }
        if baselineId >= 0 {
            try? "\(baselineId)".write(
                to: reloadBaselineFile(in: dataDir),
                atomically: true,
                encoding: .utf8
            )
        }
        let pid = ProcessInfo.processInfo.processIdentifier
        let appPath = Bundle.main.bundleURL.path
        let relaunch = Process()
        relaunch.executableURL = URL(fileURLWithPath: "/bin/sh")
        relaunch.arguments = [
            "-c",
            "while kill -0 \"$1\" 2>/dev/null; do sleep 0.05; done; exec /usr/bin/open -n \"$2\" --args --data-dir \"$3\"",
            "--",
            "\(pid)",
            appPath,
            dataDir.path,
        ]
        do { try relaunch.run() } catch { return false }
        shutdown()
        exit(0)
    }

}
