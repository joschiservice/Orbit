import Foundation
import OrbitKit
import UserNotifications

/// Install progress as a local notification that updates in place (identifier
/// `apps-<job id>`, the same collapse id the agent's final push uses, so the push
/// replaces it rather than adding a second one).
///
/// Posts when a job starts, when it moves to another step, every 10% of a download,
/// and when it finishes. Updates are `.passive` (no sound, no banner in the
/// foreground); the start and the result are regular notifications.
@MainActor
final class InstallNotifier {
    private struct Posted { var step: String; var bucket: Int; var finished: Bool }
    private var posted: [String: Posted] = [:]

    /// Only inside an app bundle (not in tests or previews).
    private let enabled = Bundle.main.bundleURL.pathExtension == "app"
        && ProcessInfo.processInfo.environment["XCODE_RUNNING_FOR_PREVIEWS"] != "1"

    static let progressKey = "orbit.install.progress"

    func update(_ job: AppJob) {
        guard enabled else { return }
        let step = job.current
        let bucket = Int(((step?.progress ?? 0) * 10).rounded(.down))
        let now = Posted(step: step?.id ?? "", bucket: bucket, finished: job.state.finished)
        let before = posted[job.id]
        if let before, before.step == now.step, before.bucket == now.bucket, before.finished == now.finished { return }
        if before?.finished == true { return }
        posted[job.id] = now

        let content = UNMutableNotificationContent()
        content.threadIdentifier = "apps"
        content.userInfo = ["url": "orbit://apps/\(job.app.rawValue)"]
        switch job.state {
        case .done:
            content.title = "\(job.app.title) is ready on \(job.node)"
            content.body = job.message
            content.sound = .default
        case .failed:
            content.title = "Couldn't finish setting up \(job.app.title) on \(job.node)"
            content.body = job.message
            content.sound = .default
        case .cancelled:
            content.title = "\(job.title) on \(job.node) cancelled"
            content.body = ""
            content.interruptionLevel = .passive
        default:
            content.title = "\(job.title) on \(job.node)"
            let index = job.steps.firstIndex { $0.id == step?.id }.map { $0 + 1 } ?? 1
            var body = "Step \(index) of \(job.steps.count): \(step?.title ?? "Starting")"
            if let d = step?.detail, !d.isEmpty { body += "\n\(d)" }
            content.body = body
            content.userInfo[Self.progressKey] = true
            // The first update announces the install; the rest update it quietly.
            content.interruptionLevel = before == nil ? .active : .passive
        }
        let request = UNNotificationRequest(identifier: "apps-\(job.id)", content: content, trigger: nil)
        UNUserNotificationCenter.current().add(request)
        if job.state.finished { posted[job.id]?.finished = true }
    }
}
