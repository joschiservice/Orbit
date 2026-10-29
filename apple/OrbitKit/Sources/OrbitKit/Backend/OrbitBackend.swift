import Foundation

/// The JSON-centric client API exposed by `orbit-ffi` (see docs/ARCHITECTURE.md,
/// "Client API"). `CoreBackend` adapts the UniFFI `OrbitClient`; `MockBackend`
/// simulates a small Orbit for demos, previews and tests.
public protocol OrbitBackend: AnyObject, Sendable {
    var deviceId: String { get }
    var isEnrolled: Bool { get }
    func join(token: String, deviceName: String) async throws
    /// `method` + params JSON → result JSON. Throws `OrbitError`.
    func call(_ method: String, _ paramsJSON: String) async throws -> String
    /// Subscribe with event-name globs; `onEvent` receives `orbit_core::Event` JSON.
    func subscribe(_ patterns: [String], _ onEvent: @escaping @Sendable (String) -> Void) -> UInt64
    func unsubscribe(_ id: UInt64)
}

/// Which concrete backend is in use (shown in Settings).
public enum BackendKind: String, Sendable {
    case mock, core
    public var label: String { self == .mock ? "Simulated (mock)" : "Orbit core" }
}

/// `orbit_core::ErrorCode`
public enum ErrorCode: String, LenientStringEnum {
    case notFound = "not_found"
    case invalidInput = "invalid_input"
    case unavailable
    case permissionDenied = "permission_denied"
    case approvalRequired = "approval_required"
    case rateLimited = "rate_limited"
    case unauthenticated
    case conflict
    case `internal`
    public static var fallback: ErrorCode { .internal }
}

/// Errors surfaced by the backend (`OrbitFfiError { code, message }`).
public struct OrbitError: Error, LocalizedError, Sendable, Hashable, Codable {
    public var code: ErrorCode
    public var message: String
    public var data: JSONValue = .null

    enum CodingKeys: String, CodingKey { case code, message, data }

    public init(_ code: ErrorCode, _ message: String, data: JSONValue = .null) {
        self.code = code; self.message = message; self.data = data
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        code = c.lenient(.code, .internal); message = c.lenient(.message, ""); data = c.lenient(.data, .null)
    }

    public var errorDescription: String? { message.isEmpty ? code.rawValue : message }

    /// `approval_required` errors carry `{"approval_id": "..."}`.
    public var approvalID: String? { data["approval_id"].stringValue }

    public static func notFound(_ m: String) -> OrbitError { .init(.notFound, m) }
    public static func invalid(_ m: String) -> OrbitError { .init(.invalidInput, m) }
}
