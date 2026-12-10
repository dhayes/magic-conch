import Darwin
import Foundation

// These linked lock files live for the lifetime of the installation's user data.
// Normal release, cancellation, and process exit close descriptors without unlinking.
enum PanelState {
    static var directory: URL {
        FileManager.default.homeDirectoryForCurrentUser
            .appendingPathComponent("Library/Application Support/org.desktopmcp", isDirectory: true)
    }

    static func prepare(_ directory: URL) throws {
        try FileManager.default.createDirectory(
            at: directory, withIntermediateDirectories: true, attributes: [.posixPermissions: 0o700]
        )
        var info = stat()
        guard lstat(directory.path, &info) == 0, info.st_uid == geteuid(),
              (info.st_mode & mode_t(S_IFMT)) == mode_t(S_IFDIR), (info.st_mode & 0o077) == 0 else {
            throw CocoaError(.fileWriteNoPermission)
        }
    }

    static func tryLock(_ name: String, in directory: URL) throws -> FileHandle? {
        try prepare(directory)
        let path = directory.appendingPathComponent(name).path
        let fd = Darwin.open(path, O_RDWR | O_CREAT | O_CLOEXEC | O_NOFOLLOW | O_NONBLOCK, 0o600)
        guard fd >= 0 else { throw POSIXError(POSIXErrorCode(rawValue: errno) ?? .EIO) }
        let handle = FileHandle(fileDescriptor: fd, closeOnDealloc: true)
        var info = stat()
        guard fstat(fd, &info) == 0, info.st_uid == geteuid(),
              (info.st_mode & mode_t(S_IFMT)) == mode_t(S_IFREG), (info.st_mode & 0o077) == 0 else {
            throw CocoaError(.fileWriteNoPermission)
        }
        if flock(fd, LOCK_EX | LOCK_NB) == 0 { return handle }
        if errno == EWOULDBLOCK { return nil }
        throw POSIXError(POSIXErrorCode(rawValue: errno) ?? .EIO)
    }
}
