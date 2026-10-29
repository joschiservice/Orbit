#if canImport(OrbitCoreFFI)
import Foundation
import OrbitCoreFFI

/// Adapter over the UniFFI-generated `OrbitClient` from `crates/orbit-ffi`.
///
/// Expected generated Swift surface (UniFFI proc macros, see docs/ARCHITECTURE.md):
///
/// ```swift
/// public class OrbitClient {
///     public convenience init(dataDir: String) throws
///     public func deviceId() -> String
///     public func isEnrolled() -> Bool
///     public func join(token: String, deviceName: String) async throws
///     public func call(method: String, paramsJson: String) async throws -> String
///     public func subscribe(patterns: [String], listener: EventListener) -> UInt64
///     public func unsubscribe(id: UInt64)
/// }
/// public protocol EventListener: AnyObject { func onEvent(eventJson: String) }
/// public enum OrbitFfiError: Error { ... code: String, message: String ... }
/// ```
public final class CoreBackend: OrbitBackend, @unchecked Sendable {
    private let client: OrbitClient

    public init(dataDir: URL) throws {
        try FileManager.default.createDirectory(at: dataDir, withIntermediateDirectories: true)
        do {
            client = try OrbitClient(dataDir: dataDir.path)
        } catch {
            throw CoreBackend.map(error)
        }
    }

    public var deviceId: String { client.deviceId() }
    public var isEnrolled: Bool { client.isEnrolled() }

    public func join(token: String, deviceName: String) async throws {
        do { try await client.join(token: token, deviceName: deviceName) } catch { throw CoreBackend.map(error) }
    }

    public func call(_ method: String, _ paramsJSON: String) async throws -> String {
        do { return try await client.call(method: method, paramsJson: paramsJSON) } catch { throw CoreBackend.map(error) }
    }

    public func subscribe(_ patterns: [String], _ onEvent: @escaping @Sendable (String) -> Void) -> UInt64 {
        client.subscribe(patterns: patterns, listener: Listener(onEvent))
    }

    public func unsubscribe(_ id: UInt64) { client.unsubscribe(id: id) }

    private final class Listener: EventListener, @unchecked Sendable {
        let handler: @Sendable (String) -> Void
        init(_ handler: @escaping @Sendable (String) -> Void) { self.handler = handler }
        func onEvent(eventJson: String) { handler(eventJson) }
    }

    /// Maps `OrbitFfiError` (whatever shape UniFFI generated: an enum case with
    /// `code`/`message` associated values, or a flat error) into `OrbitError`.
    static func map(_ error: Error) -> OrbitError {
        if let e = error as? OrbitError { return e }
        var code: String?
        var message: String?
        func scan(_ value: Any, depth: Int) {
            guard depth < 4 else { return }
            for child in Mirror(reflecting: value).children {
                switch child.label {
                case "code": code = code ?? (child.value as? String)
                case "message": message = message ?? (child.value as? String)
                default: scan(child.value, depth: depth + 1)
                }
            }
        }
        scan(error, depth: 0)
        let data: JSONValue = message.flatMap { try? JSONValue(parsing: $0) }?.objectValue.map { .object($0) } ?? .null
        return OrbitError(ErrorCode(rawValue: code ?? "") ?? .internal, message ?? String(describing: error), data: data)
    }
}
#endif
