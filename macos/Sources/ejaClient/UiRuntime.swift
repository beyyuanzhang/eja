import CryptoKit
import Foundation

public enum UiRuntime {
    private static let applyScript = #"""
    #!/usr/bin/env bash
    set -euo pipefail
    UI_DIR="$(cd "$(dirname "$0")" && pwd)"
    SOURCE="$UI_DIR/Sources/ejaApp"
    HISTORY="$UI_DIR/.versions"
    case "${1-}" in
      --history)
        for entry in "$HISTORY"/[0-9]*; do
          if [ -d "$entry/ejaApp" ]; then printf '%s\n' "${entry##*/}"; fi
        done
        exit 0
        ;;
      --restore)
        version="${2-}"
        case "$version" in
          ""|[!0-9]*|*[!a-zA-Z0-9_-]*) echo "无效的界面版本" >&2; exit 1 ;;
        esac
        if [ "$#" -ne 2 ] || [ ! -d "$HISTORY/$version/ejaApp" ]; then
          echo "找不到指定界面版本" >&2
          exit 1
        fi
        ;;
      "") [ "$#" -eq 0 ] || exit 1 ;;
      *) echo "用法：apply.sh [--history | --restore 版本]" >&2; exit 1 ;;
    esac
    exec 9>>"$UI_DIR/.swap.lock"
    if ! /usr/bin/lockf -s -t 0 9; then
      echo "界面正在应用或恢复，请稍后重试" >&2
      exit 1
    fi
    WORK="$(mktemp -d "$UI_DIR/.apply.XXXXXX")"
    swapping=0
    cleanup() {
      if [ "$swapping" -eq 1 ]; then
        if [ -e "$SOURCE" ]; then mv "$SOURCE" "$WORK/rejected" || return 1; fi
        if [ -e "$WORK/previous" ]; then mv "$WORK/previous" "$SOURCE" || return 1; fi
      fi
      rm -rf "$WORK"
    }
    trap cleanup EXIT
    trap 'exit 1' HUP INT TERM

    remember() {
      local original="$1" entry version_id snapshot
      [ -d "$original" ] || return 0
      for entry in "$HISTORY"/[0-9]*; do
        if [ -d "$entry/ejaApp" ] && diff -qr "$entry/ejaApp" "$original" >/dev/null; then return 0; fi
      done
      mkdir -p "$HISTORY"
      snapshot="$(mktemp -d "$WORK/version.XXXXXX")"
      cp -R "$original" "$snapshot/ejaApp"
      version_id="$(date -u +%Y%m%dT%H%M%SZ)-${snapshot##*.}"
      mv "$snapshot" "$HISTORY/$version_id"
    }

    PACKAGE="$UI_DIR"
    restoring=0
    if [ "${1-}" = "--restore" ]; then
      restoring=1
      PACKAGE="$WORK/package"
      mkdir -p "$PACKAGE/Sources"
      cp "$UI_DIR/Package.swift" "$PACKAGE/"
      for scaffold in ejaClient ejaLauncher; do
        if [ -d "$UI_DIR/Sources/$scaffold" ]; then
          cp -R "$UI_DIR/Sources/$scaffold" "$PACKAGE/Sources/$scaffold"
        fi
      done
      if [ -d "$UI_DIR/Tests" ]; then cp -R "$UI_DIR/Tests" "$PACKAGE/Tests"; fi
      cp -R "$HISTORY/$version/ejaApp" "$PACKAGE/Sources/ejaApp"
    else
      cp -R "$SOURCE" "$WORK/build-input"
    fi
    swift build --package-path "$PACKAGE" --product ejaUI --disable-sandbox
    BIN="$(swift build --package-path "$PACKAGE" --product ejaUI --disable-sandbox --show-bin-path)/libejaUI.dylib"
    cp "$BIN" "$WORK/libejaUI.dylib"
    chmod 755 "$WORK/libejaUI.dylib"
    codesign --force --sign - "$WORK/libejaUI.dylib"
    # Finish the source and binary installation together on ordinary termination.
    trap '' HUP INT TERM
    if [ "$restoring" -eq 1 ]; then
      remember "$SOURCE"
      if [ -e "$SOURCE" ]; then mv "$SOURCE" "$WORK/previous"; fi
      swapping=1
      mv "$PACKAGE/Sources/ejaApp" "$SOURCE"
    else
      if ! diff -qr "$WORK/build-input" "$SOURCE" >/dev/null; then
        echo "构建期间界面源码已变化，请重新应用" >&2
        exit 1
      fi
      remember "$WORK/build-input"
    fi
    mv "$WORK/libejaUI.dylib" "$UI_DIR/libejaUI.dylib"
    swapping=0
    """#

    public static func reloadBaselineFile(in dataDir: URL) -> URL {
        dataDir.appendingPathComponent("ui/.reload-baseline")
    }

    public static func resolveTemplateDir() -> URL? {
        let fm = FileManager.default
        if let res = Bundle.main.resourceURL?.appendingPathComponent("ui-template", isDirectory: true),
           isTemplateDir(res, fm: fm) {
            return res
        }
        var cursor = URL(fileURLWithPath: fm.currentDirectoryPath, isDirectory: true).standardizedFileURL
        for _ in 0..<8 {
            for candidate in [cursor, cursor.appendingPathComponent("macos", isDirectory: true)] {
                if isTemplateDir(candidate, fm: fm) { return candidate }
            }
            let parent = cursor.deletingLastPathComponent()
            if parent.path == cursor.path { break }
            cursor = parent
        }
        return nil
    }

    @discardableResult
    public static func bootstrapIfNeeded(dataDir: URL, templateDir: URL? = nil) -> Bool {
        let uiDir = dataDir.appendingPathComponent("ui", isDirectory: true)
        let fm = FileManager.default
        if let source = templateDir ?? resolveTemplateDir() {
            guard (try? syncFactoryScaffold(from: source, to: uiDir, fm: fm)) != nil else {
                return false
            }
        } else if !fm.fileExists(atPath: uiDir.appendingPathComponent("Package.swift").path) {
            return false
        }
        writeApplyScript(in: uiDir)
        return true
    }

    private static func syncFactoryScaffold(from source: URL, to target: URL, fm: FileManager) throws {
        try fm.createDirectory(at: target, withIntermediateDirectories: true)
        let sourcesDir = target.appendingPathComponent("Sources", isDirectory: true)
        try fm.createDirectory(at: sourcesDir, withIntermediateDirectories: true)

        try replaceAtomically(
            from: source.appendingPathComponent("Package.swift"),
            to: target.appendingPathComponent("Package.swift"),
            fm: fm
        )
        try replaceAtomically(
            from: source.appendingPathComponent("Sources/ejaClient", isDirectory: true),
            to: sourcesDir.appendingPathComponent("ejaClient", isDirectory: true),
            fm: fm
        )
        let userAppDst = sourcesDir.appendingPathComponent("ejaApp", isDirectory: true)
        if !fm.fileExists(atPath: userAppDst.path) {
            let userAppSrc = source.appendingPathComponent("Sources/ejaApp", isDirectory: true)
            if fm.fileExists(atPath: userAppSrc.path) {
                try fm.copyItem(at: userAppSrc, to: userAppDst)
            }
        }
        let launcherSrc = source.appendingPathComponent("Sources/ejaLauncher", isDirectory: true)
        let launcherDst = sourcesDir.appendingPathComponent("ejaLauncher", isDirectory: true)
        if fm.fileExists(atPath: launcherSrc.path) {
            try replaceAtomically(from: launcherSrc, to: launcherDst, fm: fm)
        }
        let testsSrc = source.appendingPathComponent("Tests", isDirectory: true)
        let testsDst = target.appendingPathComponent("Tests", isDirectory: true)
        if fm.fileExists(atPath: testsSrc.path), !fm.fileExists(atPath: testsDst.path) {
            try fm.copyItem(at: testsSrc, to: testsDst)
        }
    }

    private static func replaceAtomically(from src: URL, to dst: URL, fm: FileManager) throws {
        guard fm.fileExists(atPath: src.path) else { return }
        let parent = dst.deletingLastPathComponent()
        let staging = parent.appendingPathComponent(".sync-\(UUID().uuidString)")
        do {
            try fm.copyItem(at: src, to: staging)
            if fm.fileExists(atPath: dst.path) {
                _ = try fm.replaceItemAt(dst, withItemAt: staging)
            } else {
                try fm.moveItem(at: staging, to: dst)
            }
        } catch {
            try? fm.removeItem(at: staging)
            throw error
        }
    }

    private static func writeApplyScript(in uiDir: URL) {
        let script = uiDir.appendingPathComponent("apply.sh")
        let existing = try? String(contentsOf: script, encoding: .utf8)
        if existing != applyScript {
            try? applyScript.write(to: script, atomically: true, encoding: .utf8)
        }
        try? FileManager.default.setAttributes([.posixPermissions: 0o755], ofItemAtPath: script.path)
    }

    private static func isTemplateDir(_ url: URL, fm: FileManager) -> Bool {
        fm.fileExists(atPath: url.appendingPathComponent("Package.swift").path)
            && fm.fileExists(atPath: url.appendingPathComponent("Sources/ejaApp").path)
    }

    private static func binaryDigest(at url: URL) -> String? {
        guard let data = try? Data(contentsOf: url, options: .mappedIfSafe) else { return nil }
        let digest = SHA256.hash(data: data)
        return digest.map { String(format: "%02x", $0) }.joined()
    }

    @discardableResult
    public static func reloadIfNeeded(
        in dataDir: URL,
        baselineId: Int64,
        shutdown: () -> Void
    ) -> Bool {
        guard Bundle.main.bundleURL.pathExtension == "app",
              let loaded = ProcessInfo.processInfo.environment["eja_LOADED_UI_DIGEST"],
              let staged = binaryDigest(at: dataDir.appendingPathComponent("ui/libejaUI.dylib")),
              staged != loaded else { return false }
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
