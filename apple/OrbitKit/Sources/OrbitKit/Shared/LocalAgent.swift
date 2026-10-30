import Foundation
import os

private let log = Logger(subsystem: "dev.orbit", category: "local-join")

/// Same-machine enrollment (macOS): an owner agent on this Mac keeps a one-time client
/// join token in `~/.orbit/local-join.json` (mode 0600, rotated after use). The app
/// reads it on first launch and joins without the user copying a token.
///
/// Sandboxed builds can read the file through a home-relative read-only entitlement
/// exception for exactly that path.
public enum LocalAgent {
    public static func note(_ message: String) { log.notice("\(message, privacy: .public)") }

    public struct Invite: Decodable, Sendable, Equatable {
        public var token: String
        public var expiresMs: Int64
        public var node: String

        enum CodingKeys: String, CodingKey { case token, expiresMs = "expires_ms", node }
    }

    /// The user's real home (in the sandbox `NSHomeDirectory()` is the app container).
    static var realHome: URL {
        #if os(macOS)
        if let pw = getpwuid(getuid()), let dir = pw.pointee.pw_dir {
            return URL(fileURLWithPath: String(cString: dir), isDirectory: true)
        }
        #endif
        return URL(fileURLWithPath: NSHomeDirectory(), isDirectory: true)
    }

    public static var inviteURL: URL {
        if let home = ProcessInfo.processInfo.environment["ORBIT_HOME"], !home.isEmpty {
            return URL(fileURLWithPath: (home as NSString).expandingTildeInPath).appendingPathComponent("local-join.json")
        }
        return realHome.appendingPathComponent(".orbit/local-join.json")
    }

    /// A current invite from an agent on this Mac, if there is one.
    public static func invite(now: Date = Date()) -> Invite? {
        #if os(macOS)
        guard ProcessInfo.processInfo.environment["ORBIT_NO_LOCAL_JOIN"] != "1" else { return nil }
        let data: Data
        do { data = try Data(contentsOf: inviteURL) } catch {
            log.notice("no local agent invite at \(inviteURL.path, privacy: .public): \(error.localizedDescription, privacy: .public)")
            return nil
        }
        guard let invite = try? JSONDecoder().decode(Invite.self, from: data) else {
            log.error("unreadable local agent invite at \(inviteURL.path, privacy: .public)")
            return nil
        }
        guard Double(invite.expiresMs) / 1000 > now.timeIntervalSince1970 + 5 else {
            log.notice("local agent invite expired (agent not running?)")
            return nil
        }
        log.notice("found local agent invite from \(invite.node, privacy: .public)")
        return invite
        #else
        return nil
        #endif
    }
}
