import Darwin
import Foundation

// The pipe has one ordered JSON line per command. A revoked partial line must
// end the connection so that its prefix cannot be mistaken for another reply.
final class PanelReplyWriter: @unchecked Sendable {
    enum Failure: Error {
        case partialReplyRevoked
        case timedOut
        case pipe(Int32)
    }

    private let queue = DispatchQueue(label: "desktop-mcp.panel-replies")
    private let grantLock = NSLock()
    private var currentSession: UUID?
    private let output: FileHandle
    private let timeout: DispatchTimeInterval

    init(output: FileHandle, timeout: DispatchTimeInterval = .seconds(20)) {
        self.output = output
        self.timeout = timeout
    }

    func setSession(_ id: UUID?) {
        grantLock.withLock { currentSession = id }
    }

    // Returns false only when the grant ended before any bytes were emitted.
    func send<T: Encodable & Sendable>(_ reply: T, for session: UUID?) async throws -> Bool {
        try await withCheckedThrowingContinuation { continuation in
            queue.async {
                do {
                    let deadline = DispatchTime.now() + self.timeout
                    let encoder = JSONEncoder()
                    encoder.outputFormatting = .withoutEscapingSlashes
                    var line = try encoder.encode(reply)
                    line.append(0x0a)
                    continuation.resume(returning: try self.write(line, for: session, until: deadline))
                } catch {
                    try? self.output.close()
                    continuation.resume(throwing: error)
                }
            }
        }
    }

    private func write(_ line: Data, for session: UUID?, until deadline: DispatchTime) throws -> Bool {
        let fd = output.fileDescriptor
        let flags = fcntl(fd, F_GETFL)
        guard flags >= 0, fcntl(fd, F_SETFL, flags | O_NONBLOCK) == 0,
              fcntl(fd, F_SETNOSIGPIPE, 1) == 0 else { throw Failure.pipe(errno) }

        return try line.withUnsafeBytes { (bytes: UnsafeRawBufferPointer) in
            var offset = 0
            while offset < bytes.count {
                guard DispatchTime.now() < deadline else { throw Failure.timedOut }
                // Only the nonblocking syscall is inside the grant check. Stop
                // Sharing never waits for pipe capacity, encoding, or a reader.
                let result: (Int, Int32)? = grantLock.withLock {
                    guard session == nil || currentSession == session else { return nil }
                    let count = Darwin.write(fd, bytes.baseAddress!.advanced(by: offset),
                                             min(64 * 1024, bytes.count - offset))
                    return (count, errno)
                }
                guard let (count, error) = result else {
                    if offset == 0 { return false }
                    throw Failure.partialReplyRevoked
                }
                if count > 0 {
                    offset += count
                    continue
                }
                if error == EINTR { continue }
                guard count < 0, error == EAGAIN || error == EWOULDBLOCK else {
                    throw Failure.pipe(error)
                }
                var ready = pollfd(fd: fd, events: Int16(POLLOUT), revents: 0)
                if poll(&ready, 1, 50) < 0 && errno != EINTR { throw Failure.pipe(errno) }
            }
            return true
        }
    }
}
