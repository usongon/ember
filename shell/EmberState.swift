import Foundation

struct InputError: LocalizedError {
    let detail: String
    var errorDescription: String? { detail }
}

struct Preferences: Decodable {
    let graceSecs: UInt64
    let batteryThreshold: Int
    let notify: Bool
    let disabledPresets: Set<String>
    let keepAwakeOnBattery: Bool
    let keepAwakeWithLidClosed: Bool

    enum CodingKeys: String, CodingKey {
        case graceSecs = "grace_secs", batteryThreshold = "battery_threshold", notify
        case disabledPresets = "disabled_presets", keepAwakeOnBattery = "keep_awake_on_battery"
        case keepAwakeWithLidClosed = "keep_awake_with_lid_closed"
    }
}

struct PreferencesDraft: Equatable {
    var grace = ""
    var threshold = ""
    var notify = true
    var disabled: Set<String> = []
    var onBattery = true
    var withLidClosed = true

    init() {}
    init(_ saved: Preferences) {
        grace = String(saved.graceSecs)
        threshold = String(saved.batteryThreshold)
        notify = saved.notify
        disabled = saved.disabledPresets
        onBattery = saved.keepAwakeOnBattery
        withLidClosed = saved.keepAwakeWithLidClosed
    }

    func changes(from saved: Preferences) throws -> [String: Any] {
        guard let seconds = UInt64(grace.trimmingCharacters(in: .whitespaces)) else {
            throw InputError(detail: L("Enter a whole number of seconds, 0 or greater."))
        }
        guard let percent = Int(threshold.trimmingCharacters(in: .whitespaces)), (1...99).contains(percent) else {
            throw InputError(detail: L("Enter a whole number between 1 and 99 for the battery level."))
        }
        var patch: [String: Any] = [:]
        if seconds != saved.graceSecs { patch["grace_secs"] = seconds }
        if percent != saved.batteryThreshold { patch["battery_threshold"] = percent }
        if notify != saved.notify { patch["notify"] = notify }
        if disabled != saved.disabledPresets { patch["disabled_presets"] = disabled.sorted() }
        if onBattery != saved.keepAwakeOnBattery { patch["keep_awake_on_battery"] = onBattery }
        if withLidClosed != saved.keepAwakeWithLidClosed { patch["keep_awake_with_lid_closed"] = withLidClosed }
        return patch
    }
}

struct LiveStatus: Decodable {
    struct Battery: Decodable {
        let present: Bool?
        let percent: Int?
        let charging: Bool?
        let stale: Bool?
    }
    struct Helper: Decodable {
        let connected: Bool
        let version: String?
        let build: UInt32?
        let actual: Bool?
        let last_error: String?
    }
    struct Agent: Decodable {
        let name: String
        let sessions: Int

        var displayName: String {
            switch name {
            case "千问办公": return L("QwenWork")
            case "transcript": return L("Session log")
            default: return name
            }
        }
    }

    let status: String
    let hold: Bool
    let manual: String
    let agents: [Agent]
    let helper: Helper
    let battery: Battery
    let desired_disablesleep: Bool
    let idle_protected: Bool?
    let daemon_version: String
    let daemon_build: UInt32?
    let blocked_reason: String?
    let battery_threshold: Int?
    let manual_until: String?
    let warnings: [String]?

    enum MenuWarning {
        case codex, settings, diagnostic

        var title: String {
            switch self {
            case .codex: return L("Review Codex hooks")
            case .settings: return L("Review Ember settings")
            case .diagnostic: return L("Run ember doctor for details")
            }
        }
    }

    // Keep one actionable line. The daemon's diagnostic text may use a different
    // language, and the headline and repair button already explain some failures.
    var menuWarning: MenuWarning? {
        var result: MenuWarning?
        for warning in warnings ?? [] {
            let text = warning.trimmingCharacters(in: .whitespacesAndNewlines)
            if text.isEmpty { continue }
            if text.hasPrefix("[codex-hooks]") { return .codex }
            if text.hasPrefix("[helper]"), !helper.connected || helper.last_error != nil { continue }
            if text.hasPrefix("[battery]"), blocked_reason == "low_battery" { continue }
            if text.hasPrefix("[power]"),
               blocked_reason == "battery_unknown" || battery.stale == true || (hold && idle_protected == false) { continue }
            if text.hasPrefix("[config]") {
                if blocked_reason != "invalid_config" { result = .settings }
            } else if result == nil {
                result = .diagnostic
            }
        }
        return result
    }

    static func date(_ value: String?) -> Date? {
        guard let value else { return nil }
        let formatter = ISO8601DateFormatter()
        formatter.formatOptions = [.withInternetDateTime, .withFractionalSeconds]
        if let date = formatter.date(from: value) { return date }
        formatter.formatOptions = [.withInternetDateTime]
        return formatter.date(from: value)
    }

    var headline: String {
        if !hold {
            if helper.actual == true { return L("Restoring system sleep settings") }
            if helper.actual == nil || !helper.connected || helper.last_error != nil {
                return L("Unable to confirm sleep status")
            }
        }
        if hold && idle_protected != true {
            return idle_protected == nil ? L("Checking sleep protection") : L("Sleep protection is inactive")
        }
        switch (status, blocked_reason) {
        case ("blocked", "thermal"): return L("Too hot with the lid closed. Sleep is allowed.")
        case ("blocked", "battery_policy"): return L("On battery power. Sleep is allowed.")
        case ("blocked", "battery_unknown"): return L("Battery level unknown. Sleep is allowed.")
        case ("blocked", "invalid_config"): return L("Invalid settings. Sleep is allowed.")
        case ("blocked", _):
            if battery.stale != true, let level = battery.percent, let limit = battery_threshold, level < limit {
                return L("Battery below %lld%%. Sleep is allowed.", limit)
            }
            return L("Low battery. Sleep is allowed.")
        case ("grace", _): return L("No tasks detected")
        case ("holding", _): return L("Keeping your Mac awake")
        default: return L("macOS manages sleep")
        }
    }

    var batteryDescription: String? {
        guard battery.present == true else { return nil }
        guard let percent = battery.percent else { return L("Battery level unavailable") }
        if battery.stale == true { return L("Last battery reading: %lld%%", percent) }
        return battery.charging == true
            ? L("Power adapter · %lld%%", percent)
            : L("On battery · %lld%%", percent)
    }

    var lidDescription: String? {
        guard battery.present != false else { return nil }
        if desired_disablesleep {
            return helper.connected && helper.actual == true && helper.last_error == nil
                ? L("Your Mac can run with the lid closed") : L("Keep the lid open. Lid-closed protection is unavailable.")
        }
        if helper.actual == true { return L("Restoring lid-closed sleep settings") }
        if !helper.connected || helper.actual == nil || helper.last_error != nil {
            return L("Unable to confirm lid-closed sleep status")
        }
        return hold ? L("Closing the lid follows system sleep settings") : nil
    }
}

enum IntegrationAction: String {
    case connect, update, repair, disconnect

    var title: String {
        switch self {
        case .connect: return L("Connect")
        case .update: return L("Update")
        case .repair: return L("Repair")
        case .disconnect: return L("Disconnect")
        }
    }

    func isEnabled(presetEnabled: Bool, serviceCurrent: Bool) -> Bool {
        self == .disconnect || (presetEnabled && serviceCurrent)
    }

    func arguments(for tool: String) -> [String] {
        self == .disconnect ? ["integrate", tool, "--remove"] : ["integrate", tool]
    }
}

struct IntegrationStatus: Decodable {
    let installed: Bool?
    let update_available: Bool?
    let error: String?
    let warning: String?
    let last_event_at: String?
    let preset_enabled: Bool?
    private let actions: [String]?

    var availableActions: [IntegrationAction] {
        // Only fall back for older status rows. An empty list explicitly forbids changes.
        if let actions { return actions.compactMap(IntegrationAction.init(rawValue:)) }
        guard let installed else { return [] }
        if !installed { return [.connect] }
        return update_available == true ? [.update, .disconnect] : [.disconnect]
    }

    func label(enabled: Bool, tool: String) -> String? {
        guard let installed else { return nil }
        if !enabled { return installed ? L("Connected · events ignored") : L("Auto-detection off") }
        if warning != nil { return L("Review hooks") }
        if installed && last_event_at != nil { return L("Event received") }
        if installed && tool == "codex" { return L("Approvals verified") }
        return installed ? L("Configured") : nil
    }
}

enum EmberCLI {
    // Read stdout/stderr before waiting; a large custom config can fill a pipe.
    static func run(_ args: [String]) throws -> Data {
        guard let resources = Bundle.main.resourceURL else { throw InputError(detail: L("App resources could not be found.")) }
        let process = Process()
        process.executableURL = resources.appendingPathComponent("bin/ember")
        process.arguments = args
        var environment = ProcessInfo.processInfo.environment
        environment["EMBER_UI_LANGUAGE"] = EmberLocalization.language
        process.environment = environment
        process.standardInput = FileHandle.nullDevice
        let pipe = Pipe()
        process.standardOutput = pipe
        process.standardError = pipe
        try process.run()
        let data = pipe.fileHandleForReading.readDataToEndOfFile()
        process.waitUntilExit()
        guard process.terminationStatus == 0 else {
            let detail = String(decoding: data.prefix(2048), as: UTF8.self).trimmingCharacters(in: .whitespacesAndNewlines)
            throw InputError(detail: detail.isEmpty ? L("Command failed. Please try again.") : detail)
        }
        return data
    }

    static func preferences() throws -> Preferences {
        try JSONDecoder().decode(Preferences.self, from: run(["config", "get"]))
    }

    static func liveStatus() throws -> LiveStatus {
        try JSONDecoder().decode(LiveStatus.self, from: run(["status", "--live", "--json"]))
    }
}
