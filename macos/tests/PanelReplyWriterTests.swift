import Darwin
import Foundation

@main
struct PanelReplyWriterTests {
    static func main() async throws {
        // Bound failures including a regression to a blocking write under the grant lock.
        _ = alarm(10)
        defer { _ = alarm(0) }
        let grant = UUID()
        let pipe = Pipe()
        let writer = PanelReplyWriter(output: pipe.fileHandleForWriting)
        writer.setSession(grant)

        let skipped = try await writer.send("stale", for: UUID())
        precondition(!skipped)
        let first = try await writer.send("first", for: grant)
        let second = try await writer.send("second", for: nil)
        precondition(first && second)
        let expected = Data("\"first\"\n\"second\"\n".utf8)
        let small = try pipe.fileHandleForReading.read(upToCount: expected.count)
        precondition(small == expected)

        let payload = Data(repeating: 0x58, count: 4 * 1024 * 1024)
        let sending = Task.detached { try await writer.send(payload, for: grant) }
        var readable = pollfd(fd: pipe.fileHandleForReading.fileDescriptor, events: Int16(POLLIN), revents: 0)
        precondition(poll(&readable, 1, 3000) == 1)
        // Keep the reader open and stop the grant after the line has begun.
        writer.setSession(nil)
        do {
            _ = try await sending.value
            preconditionFailure("A revoked partial screenshot completed")
        } catch PanelReplyWriter.Failure.partialReplyRevoked {}
        let prefix = try pipe.fileHandleForReading.readToEnd()
        precondition(prefix?.isEmpty == false && prefix?.contains(0x0a) == false)

        let stalledPipe = Pipe()
        let timed = PanelReplyWriter(output: stalledPipe.fileHandleForWriting, timeout: .milliseconds(300))
        do {
            _ = try await timed.send(payload, for: nil)
            preconditionFailure("A nonreading peer exceeded the delivery deadline")
        } catch PanelReplyWriter.Failure.timedOut {}

        let closedPipe = Pipe()
        let closed = PanelReplyWriter(output: closedPipe.fileHandleForWriting)
        try closedPipe.fileHandleForReading.close()
        do {
            _ = try await closed.send("disconnected", for: nil)
            preconditionFailure("A closed peer accepted a reply")
        } catch PanelReplyWriter.Failure.pipe(let error) {
            precondition(error == EPIPE)
        }
        print("Panel reply delivery checks passed")
    }
}
