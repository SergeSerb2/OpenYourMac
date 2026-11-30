import AppKit
import ApplicationServices

/// Tracks the Accessibility permission via macOS's distributed Accessibility
/// notification plus a low-frequency fallback timer (60 s while trusted, 5 s
/// when untrusted, 1 s while actively waiting for a grant).
@MainActor
final class PermissionManager: ObservableObject {
    @Published private(set) var isTrusted = AXIsProcessTrusted()
    @Published private(set) var isTranslocated = PermissionManager.bundleIsTranslocated
    /// Callbacks for `waitForGrant`, each run once.
    private var callbacks: [() -> Void] = []
    private var timer: Timer?
    private var scheduledInterval: TimeInterval = 0
    private var activation: NSObjectProtocol?
    private var accessibilityObserver: NSObjectProtocol?

    init() {
        guard !AppPaths.isSnapshot else { return }
        scheduleForCurrentState()
        activation = NotificationCenter.default.addObserver(
            forName: NSApplication.didBecomeActiveNotification, object: nil, queue: .main
        ) { [weak self] _ in
            MainActor.assumeIsolated { self?.refresh() }
        }
        accessibilityObserver = DistributedNotificationCenter.default().addObserver(
            forName: NSNotification.Name("com.apple.accessibility.api"),
            object: nil,
            queue: .main
        ) { [weak self] _ in
            // macOS broadcasts this slightly before TCC updates AXIsProcessTrusted.
            DispatchQueue.main.asyncAfter(deadline: .now() + 0.15) {
                MainActor.assumeIsolated { self?.refresh() }
            }
        }
    }

    deinit {
        timer?.invalidate()
        if let activation {
            NotificationCenter.default.removeObserver(activation)
        }
        if let accessibilityObserver {
            DistributedNotificationCenter.default().removeObserver(accessibilityObserver)
        }
    }

    func refresh() {
        let nextTrusted = AXIsProcessTrusted()
        if nextTrusted != isTrusted { isTrusted = nextTrusted }
        let nextTranslocated = Self.bundleIsTranslocated
        if nextTranslocated != isTranslocated { isTranslocated = nextTranslocated }
        if isTrusted, !callbacks.isEmpty {
            let waiting = callbacks
            callbacks = []
            waiting.forEach { $0() }
        }
        scheduleForCurrentState()
    }

    /// Offscreen snapshots can show the missing-permission states.
    func setPreview(trusted: Bool) {
        guard AppPaths.isSnapshot else { return }
        isTrusted = trusted
    }

    /// Shows the macOS permission prompt.
    func request() {
        guard !AppPaths.isSnapshot else { return }
        let options = [kAXTrustedCheckOptionPrompt.takeUnretainedValue() as String: true] as CFDictionary
        isTrusted = AXIsProcessTrustedWithOptions(options)
        refresh()
    }

    func openAccessibilitySettings() {
        guard !AppPaths.isSnapshot,
              let url = URL(string: "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility")
        else { return }
        NSWorkspace.shared.open(url)
    }

    /// Clears a stale permission entry (for example after an update), then asks again.
    func repair() {
        guard !AppPaths.isSnapshot else { return }
        Task {
            let bundleID = Bundle.main.bundleIdentifier ?? AppPaths.bundleIdentifier
            _ = await ProcessRunner.run(URL(fileURLWithPath: "/usr/bin/tccutil"), arguments: ["reset", "Accessibility", bundleID], timeout: 5)
            request()
            openAccessibilitySettings()
        }
    }

    /// Calls `onGranted` once the permission is granted, immediately if it already is.
    func waitForGrant(onGranted: @escaping () -> Void) {
        refresh()
        if isTrusted {
            onGranted()
            return
        }
        callbacks.append(onGranted)
        scheduleForCurrentState()
    }

    private func scheduleForCurrentState() {
        guard !AppPaths.isSnapshot else { return }
        let desired: TimeInterval = if !callbacks.isEmpty {
            1
        } else if isTrusted {
            60
        } else {
            5
        }
        guard scheduledInterval != desired || timer == nil else { return }
        schedule(interval: desired)
    }

    private func schedule(interval: TimeInterval) {
        timer?.invalidate()
        scheduledInterval = interval
        let timer = Timer(timeInterval: interval, repeats: true) { [weak self] _ in
            MainActor.assumeIsolated { self?.refresh() }
        }
        timer.tolerance = interval >= 60 ? 10 : (interval >= 5 ? 1 : 0.2)
        RunLoop.main.add(timer, forMode: .common)
        self.timer = timer
    }

    /// macOS runs a quarantined app from a random read-only path until it is moved.
    nonisolated static var bundleIsTranslocated: Bool {
        Bundle.main.bundleURL.path.contains("/AppTranslocation/")
    }
}
