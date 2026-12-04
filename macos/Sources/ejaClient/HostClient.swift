import Combine
import Darwin
import Foundation
import OSLog
import UserNotifications

public struct ProviderConfigDTO: Codable, Equatable, Identifiable, Sendable {
    public var id: String
    public var name: String
    public var kind: String // "openai" | "anthropic"
    public var baseUrl: String
    public var apiKey: String
    public var hasApiKey: Bool
    public var models: [String]

    enum CodingKeys: String, CodingKey {
        case id, name, kind, models
        case baseUrl = "base_url"
        case apiKey = "api_key"
        case hasApiKey = "has_api_key"
    }

    public init(
        id: String,
        name: String,
        kind: String = "openai",
        baseUrl: String,
        apiKey: String = "",
        hasApiKey: Bool = false,
        models: [String] = []
    ) {
        self.id = id
        self.name = name
        self.kind = kind
        self.baseUrl = baseUrl
        self.apiKey = apiKey
        self.hasApiKey = hasApiKey
        self.models = models
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        id = try c.decode(String.self, forKey: .id)
        name = try c.decode(String.self, forKey: .name)
        kind = try c.decode(String.self, forKey: .kind)
        baseUrl = try c.decode(String.self, forKey: .baseUrl)
        apiKey = try c.decode(String.self, forKey: .apiKey)
        hasApiKey = try c.decodeIfPresent(Bool.self, forKey: .hasApiKey) ?? false
        models = try c.decode([String].self, forKey: .models)
    }
}

public struct ModelRefDTO: Codable, Equatable, Sendable {
    public var providerId: String
    public var model: String

    enum CodingKeys: String, CodingKey {
        case providerId = "provider_id"
        case model
    }

    public init(providerId: String = "", model: String = "") {
        self.providerId = providerId
        self.model = model
    }
}

public indirect enum JSONValue: Codable, Equatable, Sendable {
    case string(String)
    case number(Double)
    case bool(Bool)
    case object([String: JSONValue])
    case array([JSONValue])
    case null

    public init(from decoder: Decoder) throws {
        let c = try decoder.singleValueContainer()
        if c.decodeNil() { self = .null }
        else if let b = try? c.decode(Bool.self) { self = .bool(b) }
        else if let n = try? c.decode(Double.self) { self = .number(n) }
        else if let s = try? c.decode(String.self) { self = .string(s) }
        else if let a = try? c.decode([JSONValue].self) { self = .array(a) }
        else if let o = try? c.decode([String: JSONValue].self) { self = .object(o) }
        else { self = .null }
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.singleValueContainer()
        switch self {
        case .string(let s): try c.encode(s)
        case .number(let n): try c.encode(n)
        case .bool(let b): try c.encode(b)
        case .object(let o): try c.encode(o)
        case .array(let a): try c.encode(a)
        case .null: try c.encodeNil()
        }
    }
}

public struct CapabilityTransportDTO: Codable, Equatable, Sendable {
    public var type: String // "builtin" | "exec" | "stdio" | "http"
    public var command: String?
    public var args: [String]?
    public var env: [String: String]?
    public var description: String?
    public var schema: JSONValue?
    public var url: String?
    public var headers: [String: String]?

    public static func builtin() -> Self {
        Self(type: "builtin")
    }

    public static func exec(
        command: String,
        args: [String] = [],
        env: [String: String] = [:],
        description: String = "",
        schema: JSONValue? = nil
    ) -> Self {
        Self(
            type: "exec",
            command: command,
            args: args,
            env: env,
            description: description,
            schema: schema,
            url: nil,
            headers: nil
        )
    }

    public static func stdio(command: String, args: [String] = [], env: [String: String] = [:]) -> Self {
        Self(type: "stdio", command: command, args: args, env: env, description: nil, schema: nil, url: nil, headers: nil)
    }

    public static func http(url: String, headers: [String: String] = [:]) -> Self {
        Self(type: "http", command: nil, args: nil, env: nil, description: nil, schema: nil, url: url, headers: headers)
    }
}

public struct CapabilityConfigDTO: Codable, Equatable, Identifiable, Sendable {
    public var id: String
    public var name: String
    public var enabled: Bool
    public var transport: CapabilityTransportDTO

    public init(id: String, name: String, enabled: Bool = true, transport: CapabilityTransportDTO) {
        self.id = id
        self.name = name
        self.enabled = enabled
        self.transport = transport
    }
}

public struct HostConfigDTO: Codable, Equatable, Sendable {
    public var providers: [ProviderConfigDTO]
    public var judge: ModelRefDTO
    public var capabilities: [CapabilityConfigDTO]
    public var windowMaxBytes: Int?
    public var maxSteps: Int?

    enum CodingKeys: String, CodingKey {
        case providers, judge, capabilities
        case windowMaxBytes = "window_max_bytes"
        case maxSteps = "max_steps"
    }

    public init(
        providers: [ProviderConfigDTO] = [],
        judge: ModelRefDTO = ModelRefDTO(),
        capabilities: [CapabilityConfigDTO] = [],
        windowMaxBytes: Int? = nil,
        maxSteps: Int? = nil
    ) {
        self.providers = providers
        self.judge = judge
        self.capabilities = capabilities
        self.windowMaxBytes = windowMaxBytes
        self.maxSteps = maxSteps
    }
}

public struct CapabilityToolSummaryDTO: Codable, Equatable, Identifiable, Sendable {
    public var id: String { capability }
    public var name: String
    public var description: String
    public var capability: String
}

public struct CapabilityCallResult: Equatable, Sendable {
    public let ok: Bool
    public let output: String?
    public let error: String?

    public init(ok: Bool, output: String? = nil, error: String? = nil) {
        self.ok = ok
        self.output = output
        self.error = error
    }
}

public struct CapabilityChangeEvent: Equatable, Sendable {
    public let id: String
    public let capability: String

    public init(id: String, capability: String) {
        self.id = id
        self.capability = capability
    }
}

public struct CapabilityStatusDTO: Codable, Equatable, Identifiable, Sendable {
    public var id: String
    public var name: String
    public var enabled: Bool
    public var connected: Bool
    public var authRequired: Bool
    public var oauthCode: String?
    public var error: String?
    public var tools: [CapabilityToolSummaryDTO]

    enum CodingKeys: String, CodingKey {
        case id, name, enabled, connected, error, tools
        case authRequired = "auth_required"
        case oauthCode = "oauth_code"
    }
}

public struct StreamItemDTO: Codable, Equatable, Identifiable, Sendable {
    public var id: Int64
    public var kind: String
    public var text: String
    public var detail: String?
    public var outcomeStatus: String?
    public var receiptID: Int64?

    enum CodingKeys: String, CodingKey {
        case id, kind, text, detail
        case outcomeStatus = "outcome_status"
        case receiptID = "receipt_id"
    }
}

public struct ConcernDTO: Codable, Equatable, Identifiable, Sendable {
    public var id: Int64
    public var text: String
}

public struct WakeDTO: Codable, Equatable, Identifiable, Sendable {
    public var id: String
    public var fireAtDisplay: String
    public var reason: String

    enum CodingKeys: String, CodingKey {
        case id, reason
        case fireAtDisplay = "fire_at_display"
    }
}

public struct AjaSummaryDTO: Identifiable, Decodable, Equatable, Sendable {
    public var id: UInt64
    public var title: String
    public var goal: String
    public var status: String
    public var detail: String
    public var step: UInt32
    public var maxSteps: UInt32
    public var startedAt: Int64
    public var finishedAt: Int64?
    public var summary: String?

    enum CodingKeys: String, CodingKey {
        case id, title, goal, status, detail, step, summary
        case maxSteps = "max_steps"
        case startedAt = "started_at"
        case finishedAt = "finished_at"
    }
}

public struct ProviderTestResult: Equatable, Sendable {
    public var ok: Bool
    public var message: String
}

private struct StateEventDTO: Decodable {
    let kernelVersion: String?
    let status: String
    let statusDetail: String
    let dataDir: String
    let configured: Bool
    let config: HostConfigDTO
    let capabilityStatuses: [CapabilityStatusDTO]
    let stream: [StreamItemDTO]
    let concerns: [ConcernDTO]?
    let wakes: [WakeDTO]?
    let ajas: [AjaSummaryDTO]?
    let saveId: String?

    enum CodingKeys: String, CodingKey {
        case status, config, stream, configured, concerns, wakes, ajas
        case kernelVersion = "kernel_version"
        case statusDetail = "status_detail"
        case dataDir = "data_dir"
        case capabilityStatuses = "capability_statuses"
        case saveId = "save_id"
    }
}

private struct AjaUpdateEventDTO: Decodable {
    let aja: AjaSummaryDTO
}

private struct HistoryEventDTO: Decodable {
    let items: [StreamItemDTO]
    let more: Bool
}

@MainActor
public final class HostClient: ObservableObject {
    private static let protocolVersion = 3
    private static let maxStreamItems = 1000
    private nonisolated static let notificationLog = Logger(subsystem: "ai.eja.app", category: "notifications")

    private enum IdleShutdown {
        case waiting
        case blocked
    }

    @Published public private(set) var isReady: Bool = false
    @Published public private(set) var alreadyRunning: Bool = false
    @Published public private(set) var alreadyRunningPid: Int32?
    @Published public private(set) var status: String = "idle"
    @Published public private(set) var statusDetail: String = ""
    @Published public private(set) var streamingText: String = ""
    @Published public private(set) var dataDir: String = ""
    @Published public private(set) var isConfigured: Bool = false
    @Published public private(set) var config: HostConfigDTO = HostConfigDTO()
    @Published public private(set) var capabilityStatuses: [CapabilityStatusDTO] = []
    @Published public private(set) var stream: [StreamItemDTO] = []
    @Published public private(set) var concerns: [ConcernDTO] = []
    @Published public private(set) var wakes: [WakeDTO] = []
    @Published public private(set) var ajas: [AjaSummaryDTO] = []
    @Published public private(set) var isDaemonMode = false
    @Published public private(set) var historyExhausted = false
    @Published public var providerTestResults: [String: ProviderTestResult] = [:]
    @Published public var errorBanner: String?
    public let capabilityChanged = PassthroughSubject<CapabilityChangeEvent, Never>()
    private var process: Process?
    private var stdinHandle: FileHandle?
    private var socketReadHandle: FileHandle?
    private var connectionToken: UInt64 = 0
    private var manuallyShutdown = false
    private let resolvedHostURL: URL?
    private let resolvedDataDirURL: URL?
    private let shouldUseDaemon: Bool
    private let expectedHostVersion: String?
    private var hasConnected = false
    private var idleShutdown: IdleShutdown?
    private var hostReplacement: Task<Void, Never>?
    private var triedReplacingHost = false
    private var uiFallbackReason = ProcessInfo.processInfo.environment["eja_UI_FALLBACK_REASON"]
    private let decoder = JSONDecoder()
    private var configSaves: [String: (HostConfigDTO) -> Void] = [:]
    private var modelLists: [String: ([String]?) -> Void] = [:]
    private var capabilityCalls: [String: (CapabilityCallResult) -> Void] = [:]

    public convenience init(hostExecutableURL: URL? = nil, dataDir: URL? = nil, useDaemon: Bool? = nil) {
        let bundle = Bundle.main
        self.init(
            hostExecutableURL: hostExecutableURL, dataDir: dataDir, useDaemon: useDaemon,
            expectedHostVersion: bundle.bundleURL.pathExtension == "app"
                ? bundle.object(forInfoDictionaryKey: "CFBundleShortVersionString") as? String
                : nil
        )
    }

    init(hostExecutableURL: URL?, dataDir: URL?, useDaemon: Bool?, expectedHostVersion: String?) {
        if Bundle.main.bundleURL.pathExtension == "app" {
            UNUserNotificationCenter.current().requestAuthorization(options: [.alert, .sound]) { granted, error in
                if let error {
                    Self.notificationLog.error("通知授权请求失败：\(error.localizedDescription, privacy: .public)")
                } else if !granted {
                    Self.notificationLog.notice("系统未授权 eja 发送通知")
                }
            }
        }
        let resolvedHost = hostExecutableURL ?? Self.resolveHostExecutable()
        let resolvedDataDir = dataDir ?? ProcessInfo.processInfo.environment["eja_DATA_DIR"]
            .flatMap { $0.isEmpty ? nil : URL(fileURLWithPath: $0, isDirectory: true) }
        self.resolvedHostURL = resolvedHost
        self.resolvedDataDirURL = resolvedDataDir
        self.expectedHostVersion = expectedHostVersion
        self.shouldUseDaemon = useDaemon
            ?? (Bundle.main.bundleURL.pathExtension == "app"
                || ProcessInfo.processInfo.environment["eja_DAEMON"] == "1")
        startHost()
    }

    public func shutdown(wait: Bool = true, stopDaemon: Bool = false) {
        manuallyShutdown = true
        hostReplacement?.cancel()
        let stoppingDaemon = stopDaemon && isDaemonMode && sendCommand(["cmd": "shutdown"])
        connectionToken &+= 1
        closeTransport()
        if wait && stoppingDaemon {
            let deadline = ProcessInfo.processInfo.systemUptime + 5
            while FileManager.default.fileExists(atPath: daemonSocketPath), ProcessInfo.processInfo.systemUptime < deadline {
                Thread.sleep(forTimeInterval: 0.05)
            }
        } else if wait && !isDaemonMode {
            process?.waitUntilExit()
        }
    }

    private func closeTransport() {
        if let fd = socketReadHandle?.fileDescriptor {
            Darwin.shutdown(fd, SHUT_RDWR)
        }
        try? stdinHandle?.close()
        stdinHandle = nil
        socketReadHandle = nil
    }

    public var runningAjas: [AjaSummaryDTO] {
        ajas.filter { $0.status == "running" }
    }

    public var canStopForUpdate: Bool {
        isReady && status == "idle" && runningAjas.isEmpty
    }

    public func stopForUpdate() async -> Bool {
        guard canStopForUpdate else { return false }
        guard isDaemonMode else { return true }
        return await stopIdleDaemon()
    }

    private func stopIdleDaemon() async -> Bool {
        let socketPath = daemonSocketPath
        let lockPath = (socketPath as NSString).deletingLastPathComponent + "/host.handoff.lock"
        let lock = Darwin.open(lockPath, O_CREAT | O_RDWR | O_CLOEXEC | O_NOFOLLOW | O_EXLOCK | O_NONBLOCK, 0o600)
        guard lock >= 0 else { return false }
        defer { Darwin.close(lock) }
        guard sendCommand(["cmd": "shutdown", "if_idle": true]) else { return false }
        let token = connectionToken
        idleShutdown = .waiting
        defer {
            idleShutdown = nil
            // This also restores the connection if the updater fails before relaunching.
            if connectionToken == token && stdinHandle == nil && !manuallyShutdown {
                scheduleReconnect()
            }
        }
        let deadline = ProcessInfo.processInfo.systemUptime + 5
        while connectionToken == token && idleShutdown == .waiting && !Task.isCancelled {
            if stdinHandle == nil && !FileManager.default.fileExists(atPath: socketPath) {
                return true
            }
            guard ProcessInfo.processInfo.systemUptime < deadline else { break }
            do { try await Task.sleep(for: .milliseconds(50)) } catch { return false }
        }
        return false
    }

    public func sendMessage(_ text: String) {
        let trimmed = text.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return }
        errorBanner = nil
        sendCommand(["cmd": "send", "text": trimmed])
    }

    public func cancelTurn() {
        sendCommand(["cmd": "cancel"])
    }

    public var canLoadEarlier: Bool {
        !historyExhausted && (stream.first?.id ?? 0) > 1
    }

    public func loadHistory() {
        guard let first = stream.first?.id else { return }
        sendCommand(["cmd": "history", "before": first])
    }

    public func dismissWake(id: String) {
        sendCommand(["cmd": "dismiss_wake", "id": id])
    }

    public func cancelAja(id: UInt64) {
        sendCommand(["cmd": "cancel_aja", "id": id])
    }

    public func saveConfig(
        providers: [ProviderConfigDTO]? = nil,
        judge: ModelRefDTO? = nil,
        capabilities: [CapabilityConfigDTO]? = nil,
        id: UUID = UUID(),
        completion: ((HostConfigDTO) -> Void)? = nil
    ) {
        struct Patch: Encodable {
            var providers: [ProviderConfigDTO]?
            var judge: ModelRefDTO?
            var capabilities: [CapabilityConfigDTO]?
        }
        let patch = Patch(providers: providers, judge: judge, capabilities: capabilities)
        guard let data = try? JSONEncoder().encode(patch),
              let fields = try? JSONSerialization.jsonObject(with: data) else {
            completion?(config)
            return
        }
        errorBanner = nil
        let id = id.uuidString
        if sendCommand(["cmd": "save_config", "config": fields, "id": id]) {
            configSaves[id] = completion
        } else {
            completion?(config)
        }
    }

    public func listModels(for provider: ProviderConfigDTO, completion: @escaping ([String]?) -> Void) {
        let id = UUID().uuidString
        guard let data = try? JSONEncoder().encode(provider),
              let fields = try? JSONSerialization.jsonObject(with: data),
              sendCommand(["cmd": "list_models", "id": id, "provider": fields]) else {
            completion(nil)
            return
        }
        modelLists[id] = completion
    }

    public func testProvider(_ provider: ProviderConfigDTO, model: String) {
        providerTestResults[provider.id] = ProviderTestResult(ok: true, message: "…")
        guard let data = try? JSONEncoder().encode(provider),
              let obj = try? JSONSerialization.jsonObject(with: data) else { return }
        sendCommand(["cmd": "test_provider", "id": provider.id, "provider": obj, "model": model])
    }

    public func reloadCapabilities() {
        errorBanner = nil
        sendCommand(["cmd": "reload_capabilities"])
    }

    public func oauthCapability(id: String) {
        errorBanner = nil
        sendCommand(["cmd": "oauth_capability", "id": id])
    }

    public func isCapabilityEnabled(_ id: String) -> Bool {
        capabilityStatuses.first(where: { $0.id == id })?.enabled == true
    }

    public func callCapability(
        _ capability: String,
        input: [String: Any] = [:],
        completion: @escaping (CapabilityCallResult) -> Void
    ) {
        let id = UUID().uuidString
        if sendCommand([
            "cmd": "call_capability",
            "id": id,
            "capability": capability,
            "input": input,
        ]) {
            capabilityCalls[id] = completion
        } else {
            completion(CapabilityCallResult(ok: false, error: "无法向 eja-host 发送能力调用指令"))
        }
    }

    private func startHost() {
        guard let executableURL = resolvedHostURL else {
            errorBanner = "找不到 eja-host，请先运行 ./macos/scripts/build-app.sh"
            return
        }
        let effectiveDataDir = resolvedDataDirURL ?? Self.defaultDataDir()
        let socketPath = daemonSocketPath
        if let fd = Self.connectUnixSocket(path: socketPath) {
            attachSocket(fd: fd)
            return
        }
        if shouldUseDaemon && socketPath.utf8.count < MemoryLayout.size(ofValue: sockaddr_un().sun_path) {
            isDaemonMode = true
            startDaemonAndConnect(
                executableURL: executableURL,
                dataDir: effectiveDataDir,
                socketPath: socketPath
            )
            return
        }

        isDaemonMode = false
        let proc = Process()
        proc.executableURL = executableURL
        if let dataDir = resolvedDataDirURL {
            proc.arguments = ["--data-dir", dataDir.path]
        }
        let inPipe = Pipe()
        let outPipe = Pipe()
        proc.standardInput = inPipe
        proc.standardOutput = outPipe
        proc.standardError = FileHandle.nullDevice
        do {
            try proc.run()
        } catch {
            errorBanner = "启动 eja-host 失败：\(error.localizedDescription)"
            return
        }
        process = proc
        stdinHandle = inPipe.fileHandleForWriting
        connectionToken &+= 1
        let token = connectionToken

        readEvents(from: outPipe.fileHandleForReading, process: proc, token: token)
    }

    private func attachSocket(fd: Int32) {
        isDaemonMode = true
        let readFD = dup(fd)
        guard readFD >= 0, fcntl(readFD, F_SETFD, FD_CLOEXEC) == 0 else {
            if readFD >= 0 { Darwin.close(readFD) }
            Darwin.close(fd)
            errorBanner = "无法打开守护进程连接"
            return
        }
        let writeHandle = FileHandle(fileDescriptor: fd, closeOnDealloc: true)
        let readHandle = FileHandle(fileDescriptor: readFD, closeOnDealloc: true)
        stdinHandle = writeHandle
        socketReadHandle = readHandle
        errorBanner = nil
        connectionToken &+= 1
        let token = connectionToken
        readEvents(from: readHandle, process: nil, token: token)
    }

    private func startDaemonAndConnect(
        executableURL: URL,
        dataDir: URL,
        socketPath: String
    ) {
        connectionToken &+= 1
        let token = connectionToken
        DispatchQueue.global(qos: .userInitiated).async { [weak self] in
            let managed = Self.managesLaunchAgent(executableURL: executableURL, dataDir: dataDir)
                && Self.ensureLaunchAgent(executableURL: executableURL, dataDir: dataDir)
            let deadline = Date().addingTimeInterval(3.0)
            var fd = Self.connectUnixSocket(path: socketPath)
            if fd == nil && !managed {
                Self.spawnDetachedDaemon(executableURL: executableURL, dataDir: dataDir)
            }
            while Date() < deadline {
                if fd != nil { break }
                Thread.sleep(forTimeInterval: 0.05)
                fd = Self.connectUnixSocket(path: socketPath)
            }
            let connectedFD = fd
            DispatchQueue.main.async { [weak self] in
                guard let self, self.connectionToken == token, !self.manuallyShutdown else {
                    if let fd = connectedFD { Darwin.close(fd) }
                    return
                }
                if let fd = connectedFD {
                    self.attachSocket(fd: fd)
                } else {
                    self.errorBanner = "无法连接到后台守护进程 eja-host"
                    if self.hasConnected { self.scheduleReconnect() }
                }
            }
        }
    }

    private func readEvents(from reader: FileHandle, process: Process?, token: UInt64) {
        DispatchQueue.global(qos: .userInitiated).async { [weak self] in
            var buffer = Data()
            while true {
                let chunk = reader.availableData
                if chunk.isEmpty { break }
                buffer.append(chunk)
                while let range = buffer.range(of: Data([0x0A])) {
                    let lineData = buffer.subdata(in: buffer.startIndex..<range.lowerBound)
                    buffer.removeSubrange(buffer.startIndex...range.lowerBound)
                    if lineData.isEmpty { continue }
                    DispatchQueue.main.async { [weak self] in
                        guard let self, self.connectionToken == token else { return }
                        self.handleEventLine(lineData)
                    }
                }
            }
            process?.waitUntilExit()
            let exitCode = process?.terminationStatus ?? 0
            DispatchQueue.main.async { [weak self] in
                self?.handleHostExited(process, status: exitCode, token: token)
            }
        }
    }

    private func handleHostExited(_ exited: Process?, status exitCode: Int32, token: UInt64) {
        guard connectionToken == token else { return }
        if !isDaemonMode, process !== exited { return }
        process = nil
        closeTransport()
        isReady = false
        status = "idle"
        statusDetail = ""
        streamingText = ""
        ajas = []
        let saves = configSaves
        let lists = modelLists
        let calls = capabilityCalls
        configSaves.removeAll()
        modelLists.removeAll()
        capabilityCalls.removeAll()
        for saved in saves.values { saved(config) }
        for listed in lists.values { listed(nil) }
        for called in calls.values {
            called(CapabilityCallResult(ok: false, error: "eja-host 已退出"))
        }
        if isDaemonMode && !manuallyShutdown {
            guard idleShutdown == nil else { return }
            scheduleReconnect(
                startIfMissing: hostReplacement != nil || FileManager.default.fileExists(atPath: daemonSocketPath)
            )
            return
        }
        if !alreadyRunning && !manuallyShutdown && errorBanner == nil {
            errorBanner = "eja-host 已退出（退出码 \(exitCode)）"
        }
    }

    private func scheduleReconnect(startIfMissing: Bool = true) {
        let token = connectionToken
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.6) { [weak self] in
            guard let self, !self.manuallyShutdown, self.connectionToken == token else { return }
            if startIfMissing {
                self.startHost()
            } else if let fd = Self.connectUnixSocket(path: self.daemonSocketPath) {
                self.attachSocket(fd: fd)
            } else {
                self.errorBanner = "后台守护进程已停止"
                self.scheduleReconnect(startIfMissing: false)
            }
        }
    }

    private func checkHostVersion(_ version: String?) -> Bool {
        guard let expectedHostVersion, version != expectedHostVersion else { return true }
        isReady = false
        guard isDaemonMode, !triedReplacingHost, let version,
              AppUpdater.isNewerVersion(expectedHostVersion, than: version) else {
            errorBanner = "界面版本 \(expectedHostVersion) 与宿主版本 \(version ?? "未知") 不匹配"
            shutdown(wait: false)
            return false
        }
        guard hostReplacement == nil else { return false }
        errorBanner = "等待宿主 \(version) 空闲后切换到 \(expectedHostVersion)"
        let token = connectionToken
        hostReplacement = Task { [weak self] in
            guard let self else { return }
            defer { self.hostReplacement = nil }
            while !Task.isCancelled && self.connectionToken == token && self.stdinHandle != nil {
                if await self.stopIdleDaemon() {
                    self.triedReplacingHost = true
                    return
                }
                do { try await Task.sleep(for: .seconds(1)) } catch { return }
            }
        }
        return false
    }

    private var daemonSocketPath: String {
        Self.kernelDir(for: resolvedDataDirURL ?? Self.defaultDataDir())
            .appendingPathComponent("host.sock").path
    }

    private nonisolated static func defaultDataDir() -> URL {
        FileManager.default.homeDirectoryForCurrentUser
            .appendingPathComponent("Library/Application Support/eja", isDirectory: true)
    }

    nonisolated static func managesLaunchAgent(executableURL: URL, dataDir: URL) -> Bool {
        executableURL.path.hasPrefix("/Applications/eja.app/")
            && dataDir.resolvingSymlinksInPath().standardizedFileURL
                == defaultDataDir().resolvingSymlinksInPath().standardizedFileURL
    }

    private nonisolated static func kernelDir(for dataDir: URL) -> URL {
        let standardized = dataDir.resolvingSymlinksInPath().standardizedFileURL
        let name = standardized.lastPathComponent
        let kernelName = name.lowercased() == "eja" ? "ai.eja.kernel" : "\(name).kernel"
        return standardized.deletingLastPathComponent()
            .appendingPathComponent(kernelName, isDirectory: true)
    }

    private nonisolated static func connectUnixSocket(path: String) -> Int32? {
        let fd = Darwin.socket(AF_UNIX, SOCK_STREAM, 0)
        guard fd >= 0 else { return nil }
        guard fcntl(fd, F_SETFD, FD_CLOEXEC) == 0 else {
            Darwin.close(fd)
            return nil
        }
        var addr = sockaddr_un()
        addr.sun_family = sa_family_t(AF_UNIX)
        let maxLen = MemoryLayout.size(ofValue: addr.sun_path)
        let bytes = Array(path.utf8CString)
        guard bytes.count <= maxLen else {
            Darwin.close(fd)
            return nil
        }
        withUnsafeMutableBytes(of: &addr.sun_path) { raw in
            for (idx, byte) in bytes.enumerated() {
                raw[idx] = UInt8(bitPattern: byte)
            }
        }
        let addrLen = socklen_t(MemoryLayout<sockaddr_un>.size)
        let result = withUnsafePointer(to: &addr) { ptr in
            ptr.withMemoryRebound(to: sockaddr.self, capacity: 1) { sockPtr in
                Darwin.connect(fd, sockPtr, addrLen)
            }
        }
        if result == 0 {
            var enabled: Int32 = 1
            guard setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &enabled, socklen_t(MemoryLayout.size(ofValue: enabled))) == 0 else {
                Darwin.close(fd)
                return nil
            }
            return fd
        }
        Darwin.close(fd)
        return nil
    }

    private nonisolated static func spawnDetachedDaemon(executableURL: URL, dataDir: URL) {
        let proc = Process()
        proc.executableURL = executableURL
        proc.arguments = ["--daemon", "--data-dir", dataDir.path]
        proc.environment = ProcessInfo.processInfo.environment.filter { $0.key != "eja_UI_FALLBACK_REASON" }
        proc.standardInput = FileHandle.nullDevice
        proc.standardOutput = FileHandle.nullDevice
        proc.standardError = FileHandle.nullDevice
        try? proc.run()
    }

    private nonisolated static func ensureLaunchAgent(executableURL: URL, dataDir: URL) -> Bool {
        let fm = FileManager.default
        let agentsDir = fm.homeDirectoryForCurrentUser
            .appendingPathComponent("Library/LaunchAgents", isDirectory: true)
        let plistURL = agentsDir.appendingPathComponent("ai.eja.daemon.plist")
        let plist: [String: Any] = [
            "Label": "ai.eja.daemon",
            "ProgramArguments": [executableURL.path, "--daemon", "--data-dir", dataDir.path],
            "RunAtLoad": true,
            "KeepAlive": ["SuccessfulExit": false],
            "ProcessType": "Background",
        ]
        do {
            try fm.createDirectory(at: agentsDir, withIntermediateDirectories: true)
            let data = try PropertyListSerialization.data(
                fromPropertyList: plist,
                format: .xml,
                options: 0
            )
            if (try? Data(contentsOf: plistURL)) != data {
                try data.write(to: plistURL, options: .atomic)
            }
            let domain = "gui/\(getuid())"
            return launchctl(["bootstrap", domain, plistURL.path])
                || launchctl(["kickstart", "\(domain)/ai.eja.daemon"])
        } catch {
            return false
        }
    }

    private nonisolated static func launchctl(_ arguments: [String]) -> Bool {
        let proc = Process()
        proc.executableURL = URL(fileURLWithPath: "/bin/launchctl")
        proc.arguments = arguments
        proc.standardOutput = FileHandle.nullDevice
        proc.standardError = FileHandle.nullDevice
        guard (try? proc.run()) != nil else { return false }
        proc.waitUntilExit()
        return proc.terminationStatus == 0
    }

    @discardableResult
    private func sendCommand(_ payload: [String: Any]) -> Bool {
        guard let handle = stdinHandle,
              let data = try? JSONSerialization.data(withJSONObject: payload) else { return false }
        var line = data
        line.append(0x0A)
        do {
            try handle.write(contentsOf: line)
            return true
        } catch {
            errorBanner = "无法向 eja-host 写入指令"
            return false
        }
    }

    func handleEventLine(_ data: Data) {
        guard let json = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
              let event = json["event"] as? String else { return }
        switch event {
        case "state":
            guard json["protocol_version"] as? Int == Self.protocolVersion,
                  let state = try? decoder.decode(StateEventDTO.self, from: data) else {
                errorBanner = "eja-host 状态协议不匹配，请使用同一构建的前端和宿主"
                isReady = false
                shutdown(wait: false)
                return
            }
            guard checkHostVersion(state.kernelVersion) else { return }
            if state.status == "idle" || status != state.status { streamingText = "" }
            status = state.status
            statusDetail = state.statusDetail
            dataDir = state.dataDir
            isConfigured = state.configured
            config = state.config
            capabilityStatuses = state.capabilityStatuses
            let windowStart = state.stream.first?.id ?? .max
            let merged = stream.filter { $0.id < windowStart } + state.stream
            if merged.count > Self.maxStreamItems { historyExhausted = false }
            stream = Array(merged.suffix(Self.maxStreamItems))
            concerns = state.concerns ?? []
            wakes = state.wakes ?? []
            ajas = state.ajas ?? []
            if !isReady {
                let arguments = CommandLine.arguments
                if let index = arguments.firstIndex(of: "--update-health"), index + 1 < arguments.count {
                    try? Data().write(to: URL(fileURLWithPath: arguments[index + 1]), options: .atomic)
                }
            }
            isReady = true
            hasConnected = true
            if isDaemonMode, let reason = uiFallbackReason,
               sendCommand(["cmd": "ui_fallback", "reason": reason]) {
                uiFallbackReason = nil
            }
            if let id = state.saveId {
                configSaves.removeValue(forKey: id)?(config)
            }
        case "history":
            guard let page = try? decoder.decode(HistoryEventDTO.self, from: data) else { return }
            let loadedStart = stream.first?.id ?? .max
            stream = page.items.filter { $0.id < loadedStart } + stream
            historyExhausted = !page.more
        case "activity":
            if let detail = json["status_detail"] as? String {
                statusDetail = detail
            }
            streamingText = ""
        case "aja_update":
            if let update = try? decoder.decode(AjaUpdateEventDTO.self, from: data) {
                if let idx = ajas.firstIndex(where: { $0.id == update.aja.id }) {
                    ajas[idx] = update.aja
                } else {
                    ajas.insert(update.aja, at: 0)
                }
            }
        case "aja_update_removed":
            if let id = json["aja_id"] as? UInt64 {
                ajas.removeAll { $0.id == id }
            }
        case "shutdown_blocked":
            if idleShutdown == .waiting { idleShutdown = .blocked }
        case "delta":
            if let chunk = json["text"] as? String, !chunk.isEmpty {
                streamingText.append(chunk)
            }
        case "already_running":
            alreadyRunning = true
            alreadyRunningPid = (json["ui_pid"] as? Int).map { Int32($0) }
        case "error":
            if let msg = json["message"] as? String {
                errorBanner = msg
            }
        case "provider_test":
            if let id = json["id"] as? String,
               let ok = json["ok"] as? Bool,
               let msg = json["message"] as? String {
                providerTestResults[id] = ProviderTestResult(ok: ok, message: msg)
            }
        case "provider_models":
            if let id = json["id"] as? String, let listed = modelLists.removeValue(forKey: id) {
                if let error = json["error"] as? String { errorBanner = error }
                listed(json["models"] as? [String])
            }
        case "capability_result":
            if let id = json["id"] as? String,
               let ok = json["ok"] as? Bool,
               let called = capabilityCalls.removeValue(forKey: id) {
                called(CapabilityCallResult(
                    ok: ok,
                    output: json["output"] as? String,
                    error: json["error"] as? String
                ))
            }
        case "capability_changed":
            if let id = json["id"] as? String,
               let capability = json["capability"] as? String {
                capabilityChanged.send(CapabilityChangeEvent(id: id, capability: capability))
            }
        case "notify":
            if Bundle.main.bundleURL.pathExtension == "app",
               let title = json["title"] as? String,
               let body = json["body"] as? String {
                let content = UNMutableNotificationContent()
                content.title = title
                content.body = body
                content.sound = .default
                let req = UNNotificationRequest(identifier: UUID().uuidString, content: content, trigger: nil)
                UNUserNotificationCenter.current().add(req) { error in
                    if let error {
                        Self.notificationLog.error("系统拒绝通知请求：\(error.localizedDescription, privacy: .public)")
                    }
                }
            }
        default:
            break
        }
    }

    public static func resolveHostExecutable() -> URL? {
        if let envPath = ProcessInfo.processInfo.environment["eja_HOST_BIN"] {
            let url = URL(fileURLWithPath: envPath)
            if FileManager.default.isExecutableFile(atPath: url.path) { return url }
        }
        if let execDir = Bundle.main.executableURL?.deletingLastPathComponent() {
            let sibling = execDir.appendingPathComponent("eja-host")
            if FileManager.default.isExecutableFile(atPath: sibling.path) { return sibling }
        }
        let cwd = URL(fileURLWithPath: FileManager.default.currentDirectoryPath)
        for rel in ["target/release/eja-host", "../target/release/eja-host", "target/debug/eja-host", "../target/debug/eja-host"] {
            let candidate = cwd.appendingPathComponent(rel).standardized
            if FileManager.default.isExecutableFile(atPath: candidate.path) { return candidate }
        }
        return nil
    }
}
