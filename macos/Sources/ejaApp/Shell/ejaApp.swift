import AppKit
import ejaClient
import SwiftUI
import UserNotifications

@MainActor
final class ShellState: ObservableObject {
    @Published var settingsOpen = false
    @Published var baselineId: Int64 = -1

    func captureBaselineIfNeeded(isReady: Bool, dataDir: String, from stream: [StreamItemDTO]) {
        guard isReady, baselineId < 0 else { return }
        if !dataDir.isEmpty {
            let file = UiRuntime.reloadBaselineFile(in: URL(fileURLWithPath: dataDir, isDirectory: true))
            if let raw = try? String(contentsOf: file, encoding: .utf8).trimmingCharacters(in: .whitespacesAndNewlines),
               let saved = Int64(raw) {
                try? FileManager.default.removeItem(at: file)
                baselineId = saved
                return
            }
        }
        baselineId = stream.last?.id ?? 0
    }
}

final class AppDelegate: NSObject, NSApplicationDelegate, UNUserNotificationCenterDelegate {
    var onTerminate: (() -> Void)?
    var reopenWindow: (() -> Void)?
    let safeMode = ProcessInfo.processInfo.environment["eja_SAFE_MODE"] == "1"
    private var uiWatch: DispatchSourceFileSystemObject?

    func applicationWillFinishLaunching(_ notification: Notification) {
        UNUserNotificationCenter.current().delegate = self
    }

    nonisolated func userNotificationCenter(
        _ center: UNUserNotificationCenter,
        willPresent notification: UNNotification
    ) async -> UNNotificationPresentationOptions {
        [.banner, .list, .sound]
    }

    func applicationDidFinishLaunching(_ notification: Notification) {
        NSApp.setActivationPolicy(.regular)
        NSApp.activate(ignoringOtherApps: true)
    }

    func applicationShouldHandleReopen(_ sender: NSApplication, hasVisibleWindows flag: Bool) -> Bool {
        guard !flag, let reopenWindow else { return true }
        reopenWindow()
        return false
    }

    func applicationShouldTerminateAfterLastWindowClosed(_ sender: NSApplication) -> Bool {
        false
    }

    func watchUI(at directory: URL, onChange: @escaping @MainActor () -> Void) {
        guard uiWatch == nil else { return }
        let fd = open(directory.path, O_EVTONLY)
        guard fd >= 0 else { return }
        let watch = DispatchSource.makeFileSystemObjectSource(
            fileDescriptor: fd, eventMask: .write, queue: .main
        )
        watch.setEventHandler {
            Task { @MainActor in onChange() }
        }
        watch.setCancelHandler { close(fd) }
        uiWatch = watch
        watch.resume()
    }

    func applicationWillTerminate(_ notification: Notification) {
        uiWatch?.cancel()
        onTerminate?()
    }
}

@_cdecl("eja_ui_main")
public func eja_ui_main() {
    ejaApp.main()
}

struct ejaApp: App {
    @NSApplicationDelegateAdaptor(AppDelegate.self) private var appDelegate
    @Environment(\.openWindow) private var openWindow
    @StateObject private var client = HostClient()
    @StateObject private var shell = ShellState()
    @StateObject private var updater = AppUpdater()

    private var windowSize: CGSize {
        let screen = NSScreen.main?.visibleFrame.size ?? .zero
        return CGSize(width: screen.width * 0.5, height: screen.height * 0.65)
    }

    private var isMenuBarActive: Bool {
        client.status != "idle" || !client.runningAjas.isEmpty
    }

    var body: some Scene {
        Window("eja", id: "main") {
            ejaSurface(client: client, shell: shell, updater: updater)
        }
        .defaultSize(windowSize)
        .windowStyle(.hiddenTitleBar)
        .onChange(of: client.dataDir, initial: true) { _, newDir in
            if appDelegate.reopenWindow == nil {
                let hostClient = client
                appDelegate.onTerminate = { [weak hostClient] in
                    Task { @MainActor in hostClient?.shutdown(wait: false) }
                }
                appDelegate.reopenWindow = { openWindow(id: "main") }
                openWindow(id: "main")
                updater.checkOnLaunchIfBundled()
            }
            shell.captureBaselineIfNeeded(isReady: client.isReady, dataDir: newDir, from: client.stream)
            bootstrapUI(dataDirPath: newDir)
        }
        .onChange(of: client.isReady) { _, ready in
            shell.captureBaselineIfNeeded(isReady: ready, dataDir: client.dataDir, from: client.stream)
        }
        .onChange(of: client.status) { _, newStatus in
            if newStatus == "idle", !client.dataDir.isEmpty {
                checkHotReload(in: URL(fileURLWithPath: client.dataDir, isDirectory: true))
            }
        }
        .onChange(of: client.alreadyRunning, initial: true) { _, _ in
            handleAlreadyRunning()
        }
        .commands {
            CommandGroup(after: .appInfo) {
                Button("检查更新…") {
                    updater.checkForUpdates(userInitiated: true)
                }
                .disabled(updater.isBusy)
            }
            CommandGroup(replacing: .appSettings) {
                Button("设置…") {
                    withAnimation(.smooth) { shell.settingsOpen.toggle() }
                }
                .keyboardShortcut(",", modifiers: .command)
                .disabled(!client.isReady)
            }
        }

        MenuBarExtra {
            Text(client.isReady ? "eja · \(client.statusDetail)" : client.errorBanner ?? "eja · 连接中…")
            if !client.runningAjas.isEmpty {
                Divider()
                Text("后台任务（\(client.runningAjas.count)）")
                ForEach(client.runningAjas) { aja in
                    Menu("\(aja.title) · \(aja.detail)") {
                        Button("中止任务") {
                            client.cancelAja(id: aja.id)
                        }
                    }
                }
            }
            if !client.wakes.isEmpty {
                Divider()
                Text("守望提醒（\(client.wakes.count)）")
            }
            Divider()
            Button("打开主窗口") {
                openWindow(id: "main")
                NSApp.activate(ignoringOtherApps: true)
            }
            Divider()
            Button("退出界面（保持后台常驻）") {
                NSApp.terminate(nil)
            }
            if client.isReady && client.isDaemonMode {
                Button("停止后台守护并退出") {
                    client.shutdown(wait: false, stopDaemon: true)
                    NSApp.terminate(nil)
                }
            }
        } label: {
            HStack(spacing: 3) {
                Image(systemName: isMenuBarActive ? "sparkle" : "circle.inset.filled")
                if !client.runningAjas.isEmpty {
                    Text("\(client.runningAjas.count)")
                }
            }
        }
        .menuBarExtraStyle(.menu)
    }

    @MainActor
    private func handleAlreadyRunning() {
        guard client.alreadyRunning else { return }
        if let pid = client.alreadyRunningPid,
           let running = NSRunningApplication(processIdentifier: pid) {
            running.activate()
        }
        client.shutdown(wait: false)
        exit(0)
    }

    @MainActor
    private func bootstrapUI(dataDirPath: String) {
        guard !dataDirPath.isEmpty else { return }
        let dataDir = URL(fileURLWithPath: dataDirPath, isDirectory: true)
        guard !appDelegate.safeMode else { return }
        guard UiRuntime.bootstrapIfNeeded(dataDir: dataDir) else { return }
        appDelegate.watchUI(at: dataDir.appendingPathComponent("ui")) {
            checkHotReload(in: dataDir)
        }
        checkHotReload(in: dataDir)
    }

    @MainActor
    private func checkHotReload(in dataDir: URL) {
        guard !appDelegate.safeMode,
              client.isReady,
              client.status == "idle" else { return }
        UiRuntime.reloadIfNeeded(in: dataDir, baselineId: shell.baselineId) {
            client.shutdown(wait: true)
        }
    }
}
