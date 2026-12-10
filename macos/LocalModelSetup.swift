import AppKit
import Darwin
import Foundation
import Metal

enum LocalVisionModel: String, CaseIterable {
    case small = "qwen3-vl:2b-instruct"
    case medium = "qwen3-vl:4b-instruct"
    case large = "qwen3-vl:8b-instruct"

    var title: String {
        switch self {
        case .small: "Qwen3-VL 2B"
        case .medium: "Qwen3-VL 4B"
        case .large: "Qwen3-VL 8B"
        }
    }

    var downloadSize: String {
        switch self {
        case .small: "1.9 GB"
        case .medium: "3.3 GB"
        case .large: "6.2 GB"
        }
    }

    static func recommended(appleSilicon: Bool, memoryBytes: UInt64) -> Self {
        let gibibyte: UInt64 = 1 << 30
        if memoryBytes >= 32 * gibibyte { return appleSilicon ? .large : .medium }
        return appleSilicon && memoryBytes >= 16 * gibibyte ? .medium : .small
    }

    static func descriptionsEnabled(saved: Bool?, gpuAvailable: @autoclosure () -> Bool) -> Bool {
        saved ?? gpuAvailable()
    }

    static func validIdentifier(_ name: String) -> Bool {
        let allowed = CharacterSet(charactersIn: "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789._-/:")
        guard (1...256).contains(name.utf8.count), name.unicodeScalars.allSatisfy(allowed.contains) else { return false }
        let parts = name.split(separator: "/", omittingEmptySubsequences: false)
        return parts.allSatisfy { part in
            !part.isEmpty && part != "." && part != ".." && !part.hasPrefix(":") && !part.hasSuffix(":")
                && part.filter { $0 == ":" }.count <= 1
        }
    }

    // An empty preference selects the recommendation for the current machine.
    static func initialSelection(saved: String?, configured: String?) -> String {
        if let saved, saved.isEmpty || Self(rawValue: saved) != nil || saved == configured {
            return saved
        }
        return configured ?? ""
    }
}

private struct MachineSpecs {
    let appleSilicon = Self.isAppleSilicon
    let memoryBytes = ProcessInfo.processInfo.physicalMemory
    let processor: String
    let graphics: String?
    let supportsModelGPU: Bool

    init() {
        let gpu = MTLCreateSystemDefaultDevice()
        graphics = gpu?.name
        supportsModelGPU = appleSilicon && gpu != nil

        var bytes = [UInt8](repeating: 0, count: 256)
        var size = bytes.count
        if sysctlbyname("machdep.cpu.brand_string", &bytes, &size, nil, 0) == 0 {
            processor = String(decoding: bytes.prefix { $0 != 0 }, as: UTF8.self)
        } else {
            processor = appleSilicon ? "Apple Silicon" : "Intel"
        }
    }

    var summary: String {
        var lines = ["\(processor) · \(memoryBytes >> 30) GiB RAM"]
        if let graphics, graphics != processor { lines.append(graphics) }
        lines.append("GPU acceleration for local models — \(supportsModelGPU ? "Yes" : "No")")
        return lines.joined(separator: "\n")
    }

    private static var isAppleSilicon: Bool {
        #if arch(arm64)
        return true
        #else
        // A translated x86_64 panel still runs on Apple Silicon.
        var translated: Int32 = 0
        var size = MemoryLayout.size(ofValue: translated)
        return sysctlbyname("sysctl.proc_translated", &translated, &size, nil, 0) == 0 && translated == 1
        #endif
    }
}

private final class LoopbackOnlyDelegate: NSObject, URLSessionTaskDelegate {
    func urlSession(
        _ session: URLSession, task: URLSessionTask,
        willPerformHTTPRedirection response: HTTPURLResponse, newRequest request: URLRequest,
        completionHandler: @escaping @Sendable (URLRequest?) -> Void
    ) {
        completionHandler(nil)
    }
}

private enum ModelSetupError: LocalizedError {
    case runtimeMissing, runtimeStopped, startupTimedOut, invalidResponse, incompletePull
    case privatePortUnavailable
    case responseStatus(Int)
    case pullFailed(String)

    var errorDescription: String? {
        switch self {
        case .runtimeMissing: "Install Ollama, then try again."
        case .runtimeStopped: "The local Ollama process stopped. Check your Ollama installation and try again."
        case .startupTimedOut: "Local Ollama took too long to start. Try again."
        case .privatePortUnavailable: "Could not allocate a private port for Ollama. Try again."
        case .invalidResponse: "The local Ollama response was invalid."
        case .incompletePull: "Ollama did not confirm the model download. Try again to resume."
        case .responseStatus(let code): "Local Ollama returned HTTP \(code)."
        case .pullFailed(let reason): "Ollama could not download the model. \(reason)"
        }
    }
}

struct LocalModelAPI: Sendable {
    enum Status { case offline, missing, ready }

    struct PullEvent: Decodable {
        let status: String?
        let digest: String?
        let total: Int64?
        let completed: Int64?
        let error: String?
    }

    private struct Inventory: Decodable {
        struct Model: Decodable {
            let name: String?
            let model: String?
        }
        let models: [Model]
    }

    let port: UInt16
    private let session: URLSession

    init(port: UInt16, resourceTimeout: TimeInterval = 2 * 60 * 60) {
        self.port = port
        let configuration = URLSessionConfiguration.ephemeral
        configuration.connectionProxyDictionary = [
            "HTTPEnable": 0, "HTTPSEnable": 0, "SOCKSEnable": 0,
            "ProxyAutoConfigEnable": 0, "ProxyAutoDiscoveryEnable": 0,
        ]
        configuration.timeoutIntervalForRequest = 60
        configuration.timeoutIntervalForResource = resourceTimeout
        session = URLSession(configuration: configuration, delegate: LoopbackOnlyDelegate(), delegateQueue: nil)
    }

    func stop() {
        session.invalidateAndCancel()
    }

    func inventory(model: String) async throws -> Status {
        var request = try request("tags")
        request.timeoutInterval = 2
        do {
            let (bytes, response) = try await session.bytes(for: request)
            defer { bytes.task.cancel() }
            try Self.check(response)
            var body = Data()
            for try await byte in bytes {
                guard body.count < 1024 * 1024 else { throw ModelSetupError.invalidResponse }
                body.append(byte)
            }
            guard let inventory = try? JSONDecoder().decode(Inventory.self, from: body) else {
                throw ModelSetupError.invalidResponse
            }
            let hasTag = model.split(separator: "/").last?.contains(":") == true
            let taggedName = hasTag ? model : model + ":latest"
            return inventory.models.contains {
                $0.name == model || $0.name == taggedName || $0.model == model || $0.model == taggedName
            } ? .ready : .missing
        } catch let error as URLError where error.code == .cannotConnectToHost {
            return .offline
        }
    }

    /// A tag in the inventory only confirms that files exist. An empty chat asks Ollama
    /// to load the model without any screen data. Bound both time and response bytes.
    func preload(model: String) async throws {
        let client = LocalModelAPI(port: port, resourceTimeout: 120)
        defer { client.stop() }
        var request = try client.request("chat")
        request.httpMethod = "POST"
        request.timeoutInterval = 120
        request.setValue("application/json", forHTTPHeaderField: "Content-Type")
        request.httpBody = try JSONSerialization.data(withJSONObject: ["model": model, "messages": [], "stream": false])
        let (bytes, response) = try await client.session.bytes(for: request)
        defer { bytes.task.cancel() }
        try Self.check(response)
        var data = Data()
        for try await byte in bytes {
            guard data.count < 16 * 1024 else { throw ModelSetupError.invalidResponse }
            data.append(byte)
        }
        struct Loaded: Decodable { let model: String; let done: Bool; let error: String? }
        let loaded = try JSONDecoder().decode(Loaded.self, from: data)
        let aliases = [model, model + ":latest"]
        guard loaded.done, loaded.error == nil, aliases.contains(loaded.model) else { throw ModelSetupError.invalidResponse }
    }

    func pull(model: String, progress: @escaping @MainActor (PullEvent) -> Void) async throws {
        var request = try request("pull")
        request.httpMethod = "POST"
        request.setValue("application/json", forHTTPHeaderField: "Content-Type")
        request.httpBody = try JSONSerialization.data(withJSONObject: ["model": model, "stream": true])
        let (bytes, response) = try await session.bytes(for: request)
        defer { bytes.task.cancel() }
        try Self.check(response)
        var line = Data()
        for try await byte in bytes {
            if byte == 0x0A {
                if !line.isEmpty, try await Self.handle(line, progress: progress) { return }
                line.removeAll(keepingCapacity: true)
            } else {
                guard line.count < 16 * 1024 else { throw ModelSetupError.invalidResponse }
                line.append(byte)
            }
        }
        if !line.isEmpty, try await Self.handle(line, progress: progress) { return }
        throw ModelSetupError.incompletePull
    }

    private func request(_ endpoint: String) throws -> URLRequest {
        guard let url = URL(string: "http://127.0.0.1:\(port)/api/\(endpoint)") else {
            throw ModelSetupError.invalidResponse
        }
        return URLRequest(url: url, cachePolicy: .reloadIgnoringLocalCacheData)
    }

    private static func check(_ response: URLResponse) throws {
        guard let response = response as? HTTPURLResponse else { throw ModelSetupError.invalidResponse }
        guard (200..<300).contains(response.statusCode) else {
            throw ModelSetupError.responseStatus(response.statusCode)
        }
    }

    private static func handle(_ line: Data, progress: @MainActor (PullEvent) -> Void) async throws -> Bool {
        try Task.checkCancellation()
        guard let event = try? JSONDecoder().decode(PullEvent.self, from: line) else {
            throw ModelSetupError.invalidResponse
        }
        if let error = event.error {
            let message = error.split(whereSeparator: \.isWhitespace).joined(separator: " ")
            throw ModelSetupError.pullFailed(String(message.prefix(200)))
        }
        guard let status = event.status else { throw ModelSetupError.invalidResponse }
        if status == "success" { return true }
        await progress(event)
        return false
    }
}

// Inventory is checked while holding the same lease used by the download
// supervisor. Waiting panels can use their existing active model throughout.
struct LocalModelStore {
    let directory: URL

    @MainActor
    func ensureInstalled(
        inventory: () async throws -> LocalModelAPI.Status,
        pull: (FileHandle) async throws -> Void
    ) async throws -> LocalModelAPI.Status {
        while true {
            try Task.checkCancellation()
            if let lease = try PanelState.tryLock("model-writer.lock", in: directory) {
                defer { try? lease.close() }
                let status = try await inventory()
                if status != .missing { return status }
                try Task.checkCancellation()
                try await pull(lease)
                guard try await inventory() == .ready else { throw ModelSetupError.incompletePull }
                return .ready
            }
            try await Task.sleep(for: .milliseconds(200))
        }
    }

    func workerEnvironment(inheriting environment: [String: String], port: UInt16) throws -> [String: String] {
        let models = directory.appendingPathComponent("models", isDirectory: true)
        try PanelState.prepare(directory)
        try PanelState.prepare(models)
        var result = environment
        result["OLLAMA_MODELS"] = models.path
        result["OLLAMA_HOST"] = "127.0.0.1:\(port)"
        result["OLLAMA_NO_CLOUD"] = "1"
        result["OLLAMA_DEBUG_LOG_REQUESTS"] = "false"
        // Only the download worker may mutate the shared blob store.
        result["OLLAMA_NOPRUNE"] = "1"
        return result
    }
}

@MainActor
final class LocalModelSetup: NSObject {
    private final class OwnedOllama {
        let id: UUID
        let process: Process
        let api: LocalModelAPI
        let lifetime: FileHandle
        let proof: FileHandle
        var identity: (pid: UInt32, instance: UInt64)?
        var isReady = false

        init(id: UUID, process: Process, api: LocalModelAPI, lifetime: FileHandle, proof: FileHandle) {
            self.id = id
            self.process = process
            self.api = api
            self.lifetime = lifetime
            self.proof = proof
        }

        func stop() {
            api.stop()
            try? lifetime.close()
        }
    }

    let view = NSStackView()

    var isEnabled: Bool { useLocalDescriptions.state == .on }

    var modelName: String {
        guard let selection = modelPicker.selectedItem?.representedObject as? String, !selection.isEmpty else {
            return recommended.rawValue
        }
        return selection
    }

    var privateIdentity: (pid: UInt32, instance: UInt64)? {
        guard let ownedOllama, ownedOllama.isReady, ownedOllama.process.isRunning,
              let identity = ownedOllama.identity,
              desktop_model_instance(Int32(identity.pid)) == identity.instance else { return nil }
        return identity
    }

    var privatePort: UInt16? {
        guard let ownedOllama, ownedOllama.isReady, ownedOllama.identity != nil, ownedOllama.process.isRunning else { return nil }
        return ownedOllama.api.port
    }

    private let statusLabel = NSTextField(wrappingLabelWithString: "Local descriptions need an Ollama model.")
    private let useLocalDescriptions = NSButton(
        checkboxWithTitle: "Use local model for screen descriptions", target: nil, action: nil
    )
    private let progressBar = NSProgressIndicator()
    private let setupButton = NSButton(title: "Set Up Local Descriptions", target: nil, action: nil)
    private let installButton = NSButton(title: "Get Ollama", target: nil, action: nil)
    private let recommended: LocalVisionModel
    private let modelPicker = NSPopUpButton(frame: .zero, pullsDown: false)
    private let preferenceKey = "localVisionModel"
    private let enabledPreferenceKey = "localDescriptionsEnabled"
    private let configuredPort: UInt16
    private let store = LocalModelStore(directory: PanelState.directory)
    private var operation: Task<Void, Never>?
    private(set) var modeRevision = UUID()
    private(set) var activeModel: String?
    private var ownedOllama: OwnedOllama?
    private var stopped = false
    private var needsSetup = true
    private var downloadLayers: [String: (completed: Int64, total: Int64)] = [:]

    override init() {
        let specs = MachineSpecs()
        recommended = LocalVisionModel.recommended(appleSilicon: specs.appleSilicon, memoryBytes: specs.memoryBytes)
        let environment = ProcessInfo.processInfo.environment
        let port = UInt16(environment["LINUX_DESKTOP_MCP_OLLAMA_PORT"] ?? "11434")
        configuredPort = port.flatMap { $0 > 0 ? $0 : nil } ?? 11434
        super.init()

        let savedMode = UserDefaults.standard.object(forKey: enabledPreferenceKey) as? Bool
        let enabled = LocalVisionModel.descriptionsEnabled(
            saved: savedMode,
            gpuAvailable: specs.supportsModelGPU
        )
        useLocalDescriptions.state = enabled ? .on : .off
        useLocalDescriptions.toolTip = "Turn off to use screenshots for screen observations."
        useLocalDescriptions.target = self
        useLocalDescriptions.action = #selector(changeDescriptionMode)

        modelPicker.addItem(withTitle: "Recommended for this machine · \(recommended.downloadSize)")
        modelPicker.lastItem?.representedObject = ""
        for model in LocalVisionModel.allCases {
            modelPicker.addItem(withTitle: "\(model.title) · \(model.downloadSize)")
            modelPicker.lastItem?.representedObject = model.rawValue
        }
        let configuredModel = environment["DESKTOP_MCP_OLLAMA_MODEL"].flatMap {
            LocalVisionModel.validIdentifier($0) ? $0 : nil
        }
        if let configuredModel, LocalVisionModel(rawValue: configuredModel) == nil {
            modelPicker.addItem(withTitle: configuredModel)
            modelPicker.lastItem?.representedObject = configuredModel
        }
        let saved = UserDefaults.standard.string(forKey: preferenceKey)
        let selection = LocalVisionModel.initialSelection(saved: saved, configured: configuredModel)
        modelPicker.selectItem(at: modelPicker.indexOfItem(withRepresentedObject: selection))
        modelPicker.setAccessibilityLabel("Vision model")
        modelPicker.toolTip = "Recommended model: \(recommended.title), based on the processor and memory."
        modelPicker.target = self
        modelPicker.action = #selector(changeModel)
        modelPicker.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
        let modelRow = NSStackView(views: [NSTextField(labelWithString: "Vision model"), modelPicker])

        setupButton.target = self
        setupButton.action = #selector(activate)
        installButton.target = self
        installButton.action = #selector(openDownloadPage)
        installButton.isHidden = true
        progressBar.style = .bar
        progressBar.controlSize = .small
        progressBar.minValue = 0
        progressBar.maxValue = 1
        progressBar.isHidden = true
        progressBar.setAccessibilityLabel("Local model download progress")

        let buttons = NSStackView(views: [setupButton, installButton])
        buttons.orientation = .horizontal
        let specsLabel = NSTextField(wrappingLabelWithString: specs.summary)
        specsLabel.font = .systemFont(ofSize: NSFont.smallSystemFontSize)
        specsLabel.textColor = .secondaryLabelColor
        view.orientation = .vertical
        view.alignment = .leading
        view.spacing = 6
        view.addArrangedSubview(specsLabel)
        view.addArrangedSubview(useLocalDescriptions)
        view.addArrangedSubview(modelRow)
        view.addArrangedSubview(statusLabel)
        view.addArrangedSubview(progressBar)
        view.addArrangedSubview(buttons)
        NSLayoutConstraint.activate([
            specsLabel.trailingAnchor.constraint(equalTo: view.trailingAnchor),
            modelRow.trailingAnchor.constraint(lessThanOrEqualTo: view.trailingAnchor),
            statusLabel.trailingAnchor.constraint(equalTo: view.trailingAnchor),
            progressBar.widthAnchor.constraint(greaterThanOrEqualToConstant: 180),
        ])
        if !enabled { presentScreenshotMode() }
    }

    func refresh() {
        begin(setup: false)
    }

    @objc private func changeDescriptionMode() {
        modeRevision = UUID()
        UserDefaults.standard.set(isEnabled, forKey: enabledPreferenceKey)
        if isEnabled {
            refresh()
        } else {
            operation?.cancel()
            stopOwnedOllama()
            presentScreenshotMode()
        }
    }

    @objc private func changeModel() {
        guard operation == nil else { return }
        refresh()
    }

    func stop() {
        stopped = true
        operation?.cancel()
        stopOwnedOllama()
    }

    private func stopOwnedOllama() {
        if let ownedOllama {
            self.ownedOllama = nil
            ownedOllama.stop()
            activeModel = nil
            modeRevision = UUID()
        }
    }

    @objc private func activate() {
        if let operation {
            operation.cancel()
            setupButton.title = "Cancelling…"
            setupButton.isEnabled = false
        } else {
            begin(setup: needsSetup)
        }
    }

    @objc private func openDownloadPage() {
        if let url = URL(string: "https://ollama.com/download/mac") {
            NSWorkspace.shared.open(url)
        }
    }

    private func begin(setup: Bool) {
        guard isEnabled, !stopped, operation == nil else { return }
        installButton.isHidden = true
        downloadLayers.removeAll()
        statusLabel.stringValue = "Checking local Ollama…"
        setupButton.title = setup ? "Cancel Setup" : "Checking Model…"
        setupButton.isEnabled = setup
        modelPicker.isEnabled = false
        let model = modelName
        let revision = modeRevision

        operation = Task { [weak self] in
            guard let self else { return }
            defer {
                operation = nil
                modelPicker.isEnabled = isEnabled
                if modeRevision != revision { refresh() }
            }
            do {
                let api: LocalModelAPI
                var inventory: LocalModelAPI.Status
                if let ownedOllama, ownedOllama.process.isRunning {
                    api = ownedOllama.api
                    if ownedOllama.identity != nil {
                        inventory = try await api.inventory(model: model)
                    } else {
                        inventory = try await waitForOllama(ownedOllama, model: model)
                    }
                } else if setup {
                    statusLabel.stringValue = "Starting private Ollama…"
                    let service = try startOllama()
                    ownedOllama = service
                    api = service.api
                    inventory = try await waitForOllama(service, model: model)
                } else {
                    if !stopped, modeRevision == revision { present(.offline, model: model) }
                    return
                }
                try Task.checkCancellation()
                if let ownedOllama, ownedOllama.api.port == api.port, inventory != .offline {
                    guard ownedOllama.process.isRunning else { throw ModelSetupError.runtimeStopped }
                    ownedOllama.isReady = true
                }
                if setup, inventory == .missing {
                    statusLabel.stringValue = "Waiting to install the local model…"
                    indicateProgress(nil)
                    inventory = try await store.ensureInstalled(
                        inventory: { try await api.inventory(model: model) },
                        pull: { lease in
                            let writer = try self.startOllama(writerLease: lease)
                            defer { writer.stop() }
                            let status = try await self.waitForOllama(writer, model: model)
                            guard status == .missing else { return }
                            try Task.checkCancellation()
                            self.statusLabel.stringValue = "Downloading the local vision model…"
                            try await writer.api.pull(model: model) { [weak self] event in self?.showProgress(event) }
                        }
                    )
                }
                if inventory == .ready && activeModel != model {
                    guard let identity = privateIdentity, privatePort == api.port else { throw ModelSetupError.runtimeStopped }
                    statusLabel.stringValue = "Checking that \(model) loads…"
                    try await api.preload(model: model)
                    guard let current = privateIdentity, current.pid == identity.pid, current.instance == identity.instance,
                          privatePort == api.port else { throw ModelSetupError.runtimeStopped }
                }
                try Task.checkCancellation()
                if !stopped, modeRevision == revision {
                    present(inventory, model: model)
                    if inventory == .ready {
                        if activeModel != model { activeModel = model; modeRevision = UUID() }
                        if let selection = modelPicker.selectedItem?.representedObject as? String {
                            UserDefaults.standard.set(selection, forKey: preferenceKey)
                        }
                    }
                }
            } catch {
                if !stopped, modeRevision == revision { presentFailure(error, cancelled: Task.isCancelled) }
            }
        }
    }

    private func startOllama(writerLease: FileHandle? = nil) throws -> OwnedOllama {
        guard let executable = Self.ollamaExecutable() else { throw ModelSetupError.runtimeMissing }
        let process = Process()
        guard let panel = Bundle.main.executableURL else { throw ModelSetupError.runtimeMissing }
        process.executableURL = panel
        process.arguments = [writerLease == nil ? "--private-model-worker" : "--private-model-download-worker", executable.path]
        let lifetime = Pipe(), proof = Pipe()
        let fd = proof.fileHandleForReading.fileDescriptor
        let flags = fcntl(fd, F_GETFL)
        guard flags >= 0, fcntl(fd, F_SETFL, flags | O_NONBLOCK) == 0 else { throw ModelSetupError.runtimeStopped }
        process.standardInput = lifetime.fileHandleForReading
        process.standardOutput = proof.fileHandleForWriting
        // Foundation Process forwards an explicitly assigned standard descriptor.
        // Transfer the lock on fd 2 to the writer supervisor, which retains it
        // through EOF, child-process teardown and waitpid, even if this panel dies.
        process.standardError = writerLease ?? FileHandle.nullDevice
        let id = UUID()
        process.terminationHandler = { [weak self] _ in
            Task { @MainActor [weak self] in self?.processStopped(id) }
        }
        let port = try Self.availableLoopbackPort(excluding: configuredPort)
        process.environment = try store.workerEnvironment(inheriting: ProcessInfo.processInfo.environment, port: port)
        try process.run()
        try? lifetime.fileHandleForReading.close()
        try? proof.fileHandleForWriting.close()
        let api = LocalModelAPI(port: port)
        return OwnedOllama(id: id, process: process, api: api, lifetime: lifetime.fileHandleForWriting, proof: proof.fileHandleForReading)
    }

    // This process owns only the instance it started. EOF also arrives if the panel
    // crashes or the adapter kills a hung panel, without relying on AppKit termination.
    nonisolated static func supervise(executable: String, ownsStoreLease: Bool = false) -> Int32 {
        let child = executable.withCString { desktop_spawn_model($0, ownsStoreLease ? 1 : 0) }
        guard child > 1 else { return 1 }
        var descriptor = pollfd(fd: STDIN_FILENO, events: Int16(POLLIN), revents: 0)
        // Only the child which actually owns the listening socket can authorize setup.
        // A different user or another service winning the port reservation race leaves
        // the proof pipe empty, even if its /api/tags endpoint looks valid.
        let host = ProcessInfo.processInfo.environment["OLLAMA_HOST"] ?? ""
        let port = host.hasPrefix("127.0.0.1:") ? UInt16(host.dropFirst("127.0.0.1:".count)) : nil
        var proven = false
        while desktop_model_finished(child) == 0 {
            if !proven, let port, ownsListener(process: child, port: port) {
                let identity = desktop_model_instance(child)
                if identity == 0 { break }
                let proof = Data("\(child) \(identity)\n".utf8)
                do { try FileHandle.standardOutput.write(contentsOf: proof); proven = true } catch { break }
            }
            let result = poll(&descriptor, 1, 200)
            if result < 0 && errno == EINTR { continue }
            if result != 0 { break }
        }
        return desktop_stop_model(child)
    }

    private nonisolated static func ownsListener(process pid: Int32, port: UInt16) -> Bool {
        let probe = Process()
        probe.executableURL = URL(fileURLWithPath: "/usr/sbin/lsof")
        probe.arguments = ["-nP", "-a", "-p", String(pid), "-iTCP@127.0.0.1:\(port)", "-sTCP:LISTEN", "-Fp"]
        probe.standardInput = FileHandle.nullDevice
        probe.standardError = FileHandle.nullDevice
        let output = Pipe(); probe.standardOutput = output
        do { try probe.run() } catch { return false }
        for _ in 0..<100 where probe.isRunning { usleep(10_000) }
        if probe.isRunning { _ = Darwin.kill(probe.processIdentifier, SIGKILL) }
        probe.waitUntilExit()
        let data = output.fileHandleForReading.readDataToEndOfFile()
        return probe.terminationStatus == 0 && String(decoding: data, as: UTF8.self).split(separator: "\n").contains { $0 == "p\(pid)" }
    }

    private func processStopped(_ id: UUID) {
        guard let ownedOllama, ownedOllama.id == id else { return }
        ownedOllama.api.stop()
        self.ownedOllama = nil
        activeModel = nil
        modeRevision = UUID()
        refresh()
    }

    private func waitForOllama(_ owned: OwnedOllama, model: String) async throws -> LocalModelAPI.Status {
        let api = owned.api
        let deadline = SuspendingClock.now.advanced(by: .seconds(10))
        while SuspendingClock.now < deadline {
            try Task.checkCancellation()
            guard owned.process.isRunning else { throw ModelSetupError.runtimeStopped }
            if owned.identity == nil {
                var marker = [UInt8](repeating: 0, count: 80)
                let n = marker.withUnsafeMutableBytes { bytes in Darwin.read(owned.proof.fileDescriptor, bytes.baseAddress, bytes.count) }
                if n < 0 && (errno == EAGAIN || errno == EWOULDBLOCK || errno == EINTR) {
                    try await Task.sleep(for: .milliseconds(100)); continue
                }
                guard n > 0 else { throw ModelSetupError.runtimeStopped }
                let fields = String(decoding: marker.prefix(n), as: UTF8.self).split(whereSeparator: \.isWhitespace)
                guard fields.count == 2, let pid = Int32(fields[0]), pid > 0,
                      let instance = UInt64(fields[1]), instance != 0,
                      desktop_model_instance(pid) == instance else { throw ModelSetupError.runtimeStopped }
                owned.identity = (UInt32(pid), instance)
            }
            let inventory = try await api.inventory(model: model)
            if inventory != .offline { return inventory }
            try await Task.sleep(for: .milliseconds(250))
        }
        throw ModelSetupError.startupTimedOut
    }

    private static func availableLoopbackPort(excluding configuredPort: UInt16) throws -> UInt16 {
        for _ in 0..<3 {
            let descriptor = socket(AF_INET, SOCK_STREAM, 0)
            guard descriptor >= 0 else { throw ModelSetupError.privatePortUnavailable }
            defer { close(descriptor) }
            var address = sockaddr_in()
            var size = socklen_t(MemoryLayout<sockaddr_in>.size)
            address.sin_len = UInt8(size)
            address.sin_family = sa_family_t(AF_INET)
            address.sin_addr.s_addr = inet_addr("127.0.0.1")
            let port = withUnsafeMutablePointer(to: &address) { pointer in
                pointer.withMemoryRebound(to: sockaddr.self, capacity: 1) { socketAddress in
                    Darwin.bind(descriptor, socketAddress, size) == 0 &&
                        getsockname(descriptor, socketAddress, &size) == 0
                }
            } ? UInt16(bigEndian: address.sin_port) : 0
            if port != 0, port != configuredPort { return port }
        }
        throw ModelSetupError.privatePortUnavailable
    }

    private static func ollamaExecutable() -> URL? {
        let home = FileManager.default.homeDirectoryForCurrentUser
        let bundleCLI = "Ollama.app/Contents/Resources/ollama"
        let resources = Bundle.main.bundleURL.appendingPathComponent("Contents/Resources")
        var candidates = [resources.appendingPathComponent("Ollama/ollama"), resources.appendingPathComponent("ollama")]
        candidates.append(URL(fileURLWithPath: "/Applications", isDirectory: true).appendingPathComponent(bundleCLI))
        candidates.append(home.appendingPathComponent("Applications").appendingPathComponent(bundleCLI))
        candidates.append(URL(fileURLWithPath: "/opt/homebrew/bin/ollama"))
        candidates.append(URL(fileURLWithPath: "/usr/local/bin/ollama"))
        let path = ProcessInfo.processInfo.environment["PATH"] ?? ""
        for directory in path.split(separator: ":") where directory.hasPrefix("/") {
            candidates.append(URL(fileURLWithPath: String(directory), isDirectory: true).appendingPathComponent("ollama"))
        }
        return candidates.first { candidate in
            let resolved = candidate.resolvingSymlinksInPath()
            return (try? resolved.resourceValues(forKeys: [.isRegularFileKey]).isRegularFile) == true
                && FileManager.default.isExecutableFile(atPath: resolved.path)
        }
    }

    private func showProgress(_ event: LocalModelAPI.PullEvent) {
        guard !stopped, !Task.isCancelled else { return }
        if let digest = event.digest, let total = event.total, total > 0 {
            downloadLayers[digest] = (max(0, min(event.completed ?? 0, total)), total)
            let totals = downloadLayers.values.reduce(into: (completed: 0.0, total: 0.0)) { sum, layer in
                sum.completed += Double(layer.completed)
                sum.total += Double(layer.total)
            }
            let fraction = totals.completed / totals.total
            statusLabel.stringValue = "Downloading model files… \(Int(fraction * 100))% of known data"
            indicateProgress(fraction)
        } else if event.status?.hasPrefix("verifying") == true || event.status?.hasPrefix("writing") == true {
            statusLabel.stringValue = "Finalizing the local model…"
            indicateProgress(nil)
        }
    }

    private func indicateProgress(_ fraction: Double?) {
        progressBar.isHidden = false
        progressBar.isIndeterminate = fraction == nil
        if let fraction {
            progressBar.stopAnimation(nil)
            progressBar.doubleValue = fraction
        } else {
            progressBar.startAnimation(nil)
        }
    }

    private func present(_ status: LocalModelAPI.Status, model: String) {
        finishProgress()
        needsSetup = status != .ready
        let preset = LocalVisionModel(rawValue: model)
        let name = preset?.title ?? model
        switch status {
        case .ready:
            statusLabel.stringValue = "\(name) is ready for local descriptions."
            setupButton.title = "Check Model"
        case .offline, .missing:
            let downloadSize = preset.map { " (\($0.downloadSize) download)" } ?? ""
            statusLabel.stringValue = "Local descriptions use \(name)\(downloadSize)."
            setupButton.title = status == .offline ? "Set Up Local Descriptions" : "Download Model"
        }
    }

    private func presentFailure(_ error: Error, cancelled: Bool) {
        finishProgress()
        needsSetup = true
        if cancelled {
            statusLabel.stringValue = "Model setup cancelled. Try again to resume."
        } else {
            statusLabel.stringValue = error.localizedDescription
            if let activeModel { statusLabel.stringValue += " Continuing with \(activeModel)." }
            if case .runtimeMissing? = error as? ModelSetupError { installButton.isHidden = false }
        }
        setupButton.title = "Try Again"
    }

    private func finishProgress() {
        progressBar.stopAnimation(nil)
        progressBar.isHidden = true
        setupButton.isEnabled = isEnabled
    }

    private func presentScreenshotMode() {
        finishProgress()
        modelPicker.isEnabled = false
        installButton.isHidden = true
        setupButton.title = "Set Up Local Descriptions"
        statusLabel.stringValue = "Using screenshots. Recommended local model is \(recommended.title)."
    }
}
