import Foundation
import Darwin

@main
struct LocalModelAPITests {
    private static func testPrivateWorkerExit() throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }
        let child = dir.appendingPathComponent("service")
        let pidFile = child.appendingPathExtension("pid")
        let runnerFile = child.appendingPathExtension("runner")
        let fixture = #"""
        #!/bin/sh
        set -eu
        if [ "$OLLAMA_DEBUG_LOG_REQUESTS" != false ]; then
            printf '%s' '{"messages":[{"images":["Zml4dHVyZQ=="]}]}' > "$0.request"
        fi
        printf '%s' "$OLLAMA_MODELS" > "$0.store"
        test "$OLLAMA_NO_CLOUD" = 1 && test "$OLLAMA_NOPRUNE" = 1
        printf '%s' "$$" > "$0.pid"
        trap '' TERM
        /bin/sleep 20 &
        printf '%s' "$!" > "$0.runner"
        wait
        """#
        try fixture.write(to: child, atomically: true, encoding: .utf8)
        try FileManager.default.setAttributes([.posixPermissions:0o700],ofItemAtPath:child.path)
        let lease = Pipe(), worker = Process()
        worker.executableURL = URL(fileURLWithPath: CommandLine.arguments[0]); worker.arguments = ["--private-model-test-worker",child.path]
        worker.standardInput = lease.fileHandleForReading
        let state = dir.appendingPathComponent("state")
        let store = LocalModelStore(directory: state)
        worker.environment = try store.workerEnvironment(inheriting: [
            "OLLAMA_DEBUG_LOG_REQUESTS": "true", "OLLAMA_MODELS": "/external-store",
            "OLLAMA_NOPRUNE": "0", "OLLAMA_NO_CLOUD": "0",
        ], port: 11435)
        let lock = try PanelState.tryLock("model-writer.lock", in: state)!
        worker.standardError = lock
        try worker.run()
        try lock.close()
        try lease.fileHandleForReading.close()
        for _ in 0..<100 where !FileManager.default.fileExists(atPath:runnerFile.path) { usleep(20_000) }
        let pid = Int32(try String(contentsOf:pidFile,encoding:.utf8))!
        let runner = Int32(try String(contentsOf:runnerFile,encoding:.utf8))!
        let transferred = try PanelState.tryLock("model-writer.lock", in: state)
        precondition(transferred == nil)
        precondition(!FileManager.default.fileExists(atPath: child.appendingPathExtension("request").path))
        let actualStore = try String(contentsOf: child.appendingPathExtension("store"), encoding: .utf8)
        precondition(actualStore == state.appendingPathComponent("models").path)
        try lease.fileHandleForWriting.close()
        for _ in 0..<100 where worker.isRunning { usleep(25_000) }
        let stopped = !worker.isRunning
        if !stopped { worker.terminate(); _ = Darwin.kill(pid, SIGTERM) }
        for _ in 0..<100 where Darwin.kill(runner,0) == 0 { usleep(20_000) }
        precondition(stopped && Darwin.kill(pid,0) < 0 && errno == ESRCH)
        precondition(Darwin.kill(runner,0) < 0 && errno == ESRCH)
        let released = try PanelState.tryLock("model-writer.lock", in: state)
        precondition(released != nil)
    }

    @MainActor
    static func main() async throws {
        if CommandLine.arguments.count == 3, CommandLine.arguments[1] == "--private-model-test-worker" {
            exit(LocalModelSetup.supervise(executable: CommandLine.arguments[2], ownsStoreLease: true))
        }
        if CommandLine.arguments.count == 4, CommandLine.arguments[1] == "--race" {
            let api = LocalModelAPI(port: UInt16(CommandLine.arguments[2])!)
            defer { api.stop() }
            let store = LocalModelStore(directory: URL(fileURLWithPath: CommandLine.arguments[3]))
            let initial = try await api.inventory(model: "race:latest")
            precondition(initial == .missing)
            let result = try await store.ensureInstalled(
                inventory: { try await api.inventory(model: "race:latest") },
                pull: { _ in try await api.pull(model: "race:latest") { _ in } }
            )
            precondition(result == .ready)
            return
        }
        try testPrivateWorkerExit()
        let gibibyte: UInt64 = 1 << 30
        precondition(LocalVisionModel.recommended(appleSilicon: false, memoryBytes: 32 * gibibyte - 1) == .small)
        precondition(LocalVisionModel.recommended(appleSilicon: false, memoryBytes: 32 * gibibyte) == .medium)
        precondition(LocalVisionModel.recommended(appleSilicon: true, memoryBytes: 16 * gibibyte - 1) == .small)
        precondition(LocalVisionModel.recommended(appleSilicon: true, memoryBytes: 16 * gibibyte) == .medium)
        precondition(LocalVisionModel.recommended(appleSilicon: true, memoryBytes: 32 * gibibyte - 1) == .medium)
        precondition(LocalVisionModel.recommended(appleSilicon: true, memoryBytes: 32 * gibibyte) == .large)
        precondition(LocalVisionModel.validIdentifier("my-vision"))
        precondition(LocalVisionModel.validIdentifier("namespace/vision:8b"))
        for invalid in ["", "../bad", "/bad", "bad//model", "bad:", ":bad", "bad:x:y", "bad\n", String(repeating: "a", count: 257)] {
            precondition(!LocalVisionModel.validIdentifier(invalid))
        }
        precondition(LocalVisionModel.initialSelection(saved: nil, configured: nil) == "")
        precondition(LocalVisionModel.initialSelection(saved: nil, configured: "custom") == "custom")
        precondition(LocalVisionModel.initialSelection(saved: "", configured: "custom") == "")
        let small = LocalVisionModel.small.rawValue
        precondition(LocalVisionModel.initialSelection(saved: small, configured: "custom") == small)
        precondition(LocalVisionModel.initialSelection(saved: "removed-model", configured: nil) == "")
        precondition(!LocalVisionModel.descriptionsEnabled(saved: nil, gpuAvailable: false))
        precondition(LocalVisionModel.descriptionsEnabled(saved: nil, gpuAvailable: true))
        precondition(LocalVisionModel.descriptionsEnabled(saved: true, gpuAvailable: false))
        precondition(!LocalVisionModel.descriptionsEnabled(saved: false, gpuAvailable: true))

        let api = LocalModelAPI(port: UInt16(CommandLine.arguments[1])!)
        let model = LocalVisionModel.medium.rawValue
        defer { api.stop() }

        let initial = try await api.inventory(model: model)
        precondition(initial == .missing)
        var progressUpdates = 0
        try await api.pull(model: model) { event in
            precondition(event.status == "pulling layer")
            precondition(event.total == 100 && event.completed == 60)
            progressUpdates += 1
        }
        precondition(progressUpdates == 1)
        let updated = try await api.inventory(model: model)
        precondition(updated == .ready)
        do {
            _ = try await api.inventory(model: model)
            preconditionFailure("The Ollama client followed a redirect")
        } catch {
            precondition(error.localizedDescription.contains("307"))
        }

        try await api.preload(model: model)
        do {
            try await api.preload(model: "missing:latest")
            preconditionFailure("A failed candidate load was accepted")
        } catch { precondition(error.localizedDescription.contains("503")) }
        do {
            try await api.preload(model: "incomplete:latest")
            preconditionFailure("An incomplete model load was accepted")
        } catch { precondition(error.localizedDescription.contains("invalid")) }

        let custom = try await api.inventory(model: "namespace/vision")
        precondition(custom == .ready)
        let nextModel = LocalVisionModel.large.rawValue
        let switched = try await api.inventory(model: nextModel)
        precondition(switched == .missing)
        let download = Task { try await api.pull(model: nextModel) { _ in } }
        try await Task.sleep(for: .milliseconds(250))
        download.cancel()
        do {
            try await download.value
            preconditionFailure("The model download did not cancel")
        } catch {
            precondition(error is CancellationError || (error as? URLError)?.code == .cancelled)
        }
        print("Model recommendations, model switching, readiness, streamed progress, redirect rejection, and cancellation passed.")
    }
}
