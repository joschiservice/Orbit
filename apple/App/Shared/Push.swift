import Foundation
import OrbitKit
import OrbitUI
import UserNotifications
#if os(macOS)
import AppKit
#else
import UIKit
#endif

/// Notification authorization, APNs registration (`push.register`) and tap handling.
@MainActor
enum Push {
    static let delegate = NotificationDelegate()

    static func setUp(model: AppModel) async {
        let center = UNUserNotificationCenter.current()
        center.delegate = delegate
        #if os(macOS)
        DebugSnapshotHook.schedule()
        #endif
        // ORBIT_NO_PUSH_PROMPT=1: skip the permission prompt (simulator screenshots, UI demos).
        guard model.notificationsEnabled, ProcessInfo.processInfo.environment["ORBIT_NO_PUSH_PROMPT"] != "1" else { return }
        let granted = (try? await center.requestAuthorization(options: [.alert, .badge, .sound])) ?? false
        guard granted else { return }
        #if os(macOS)
        NSApplication.shared.registerForRemoteNotifications()
        #else
        UIApplication.shared.registerForRemoteNotifications()
        #endif
    }

    static func didRegister(token: Data) {
        AppState.model.registerPush(token: token)
    }

    /// Notification payloads carry `url` (deep link or service web URL).
    static func handleTap(userInfo: [AnyHashable: Any]) {
        guard let s = userInfo["url"] as? String, let url = URL(string: s) else { return }
        let model = AppState.model
        if model.open(url) { return }
        if let task = userInfo["task_id"] as? String, !task.isEmpty {
            model.screen = .tasks
            model.selectedTaskID = task
        }
        #if os(macOS)
        NSWorkspace.shared.open(url)
        #else
        UIApplication.shared.open(url)
        #endif
    }
}

final class NotificationDelegate: NSObject, UNUserNotificationCenterDelegate, Sendable {
    func userNotificationCenter(_ center: UNUserNotificationCenter, willPresent notification: UNNotification)
        async -> UNNotificationPresentationOptions {
        // Install progress updates: the Apps tab already shows them while the app is open.
        if notification.request.content.userInfo["orbit.install.progress"] as? Bool == true { return [.list] }
        return [.banner, .list, .sound]
    }

    func userNotificationCenter(_ center: UNUserNotificationCenter, didReceive response: UNNotificationResponse) async {
        let info = response.notification.request.content.userInfo
        let url = info["url"] as? String
        let task = info["task_id"] as? String
        await MainActor.run {
            var payload: [AnyHashable: Any] = [:]
            if let url { payload["url"] = url }
            if let task { payload["task_id"] = task }
            Push.handleTap(userInfo: payload)
        }
    }
}

#if os(macOS)
final class MacAppDelegate: NSObject, NSApplicationDelegate {
    func application(_ application: NSApplication, didRegisterForRemoteNotificationsWithDeviceToken deviceToken: Data) {
        Push.didRegister(token: deviceToken)
    }

    func application(_ application: NSApplication, didFailToRegisterForRemoteNotificationsWithError error: Error) {
        // Unsigned / development builds can't get an APNs token; push stays off.
    }

    /// Files dropped on the Dock icon → capture to paperless.
    func application(_ application: NSApplication, open urls: [URL]) {
        for url in urls {
            if url.isFileURL {
                CaptureSupport.capture(fileURL: url, model: AppState.model)
            } else {
                _ = AppState.model.open(url)
            }
        }
    }

    func applicationShouldTerminateAfterLastWindowClosed(_ sender: NSApplication) -> Bool { true }
}
#else
final class IOSAppDelegate: NSObject, UIApplicationDelegate {
    func application(_ application: UIApplication, didRegisterForRemoteNotificationsWithDeviceToken deviceToken: Data) {
        Push.didRegister(token: deviceToken)
    }

    func application(_ application: UIApplication, didFailToRegisterForRemoteNotificationsWithError error: Error) {}
}
#endif
