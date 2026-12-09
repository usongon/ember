import Foundation

@main
struct PresentationTests {
    static func main() throws {
        let expected = ProcessInfo.processInfo.environment["EMBER_EXPECTED_LANGUAGE"] ?? "en"
        precondition(EmberLocalization.language == expected, "Expected \(expected), got \(EmberLocalization.language)")
        let chinese = expected == "zh-Hans"
        precondition(L("Settings…") == (chinese ? "设置…" : "Settings…"))
        precondition(L("%@ · 1 session", "Codex") == (chinese ? "Codex · 1 个会话" : "Codex · 1 session"))
        precondition(L("%@ · %lld sessions", "Codex", 2) == (chinese ? "Codex · 2 个会话" : "Codex · 2 sessions"))
        precondition(LiveStatus.Agent(name: "transcript", sessions: 1).displayName == (chinese ? "会话日志" : "Session log"))
        precondition(LiveStatus.Agent(name: "custom-agent", sessions: 2).displayName == "custom-agent")
        let hookStatus = #"{"installed":true,"warning":"Check /hooks"}"#
        let awaitingReview = try JSONDecoder().decode(IntegrationStatus.self, from: Data(hookStatus.utf8))
        precondition(awaitingReview.label(enabled: true) == L("Review hooks"))
        let withEvent = hookStatus.replacingOccurrences(of: "{", with: #"{"last_event_at":"2026-12-09T08:00:00Z","#)
        let received = try JSONDecoder().decode(IntegrationStatus.self, from: Data(withEvent.utf8))
        precondition(received.label(enabled: true) == L("Event received") && received.warning != nil)
        precondition(received.label(enabled: false) == L("Connected · events ignored"))
        let json = """
        {"grace_secs":900,"battery_threshold":80,"notify":true,"disabled_presets":[],
         "keep_awake_on_battery":true,"keep_awake_with_lid_closed":true}
        """
        let original = try JSONDecoder().decode(Preferences.self, from: Data(json.utf8))
        var draft = PreferencesDraft(original)
        draft.notify = false
        let patch = try draft.changes(from: original)
        precondition(Set(patch.keys) == ["notify"])
        draft.threshold = "100"
        do {
            _ = try draft.changes(from: original)
            fatalError("invalid battery threshold was accepted")
        } catch is InputError {}
        let snapshot = """
        {"status":"holding","hold":true,"manual":"auto","agents":[],"desired_disablesleep":true,
         "daemon_version":"0.0.1","idle_protected":true,"helper":{"connected":false,"actual":null},
         "battery":{"present":false,"charging":true,"percent":null}}
        """
        let state = try JSONDecoder().decode(LiveStatus.self, from: Data(snapshot.utf8))
        precondition(state.lidDescription == nil) // no lid on a desktop
        precondition(state.batteryDescription == nil)
        let grace = snapshot.replacingOccurrences(of: "\"holding\"", with: "\"grace\"")
        for delay in [27.0, 90_000.0] {
            let deadline = ISO8601DateFormatter().string(from: Date().addingTimeInterval(delay))
            let timed = grace.replacingOccurrences(of: "\"agents\":[]", with: "\"agents\":[],\"grace_until\":\"\(deadline)\"")
            let waiting = try JSONDecoder().decode(LiveStatus.self, from: Data(timed.utf8))
            precondition(waiting.headline == (chinese ? "暂未检测到任务" : "No tasks detected"))
        }
        let portable = snapshot.replacingOccurrences(of: "\"present\":false", with: "\"present\":true")
        let degraded = try JSONDecoder().decode(LiveStatus.self, from: Data(portable.utf8))
        precondition(degraded.lidDescription == (chinese ? "合盖保护不可用，请保持开盖" : "Keep the lid open. Lid-closed protection is unavailable."))
        let releasing = portable.replacingOccurrences(of: "\"status\":\"holding\"", with: "\"status\":\"idle\"")
            .replacingOccurrences(of: "\"hold\":true", with: "\"hold\":false")
            .replacingOccurrences(of: "\"desired_disablesleep\":true", with: "\"desired_disablesleep\":false")
            .replacingOccurrences(of: "\"actual\":null", with: "\"actual\":true")
        let pending = try JSONDecoder().decode(LiveStatus.self, from: Data(releasing.utf8))
        precondition(pending.headline == (chinese ? "正在恢复系统休眠设置" : "Restoring system sleep settings"))
        let released = releasing.replacingOccurrences(of: "\"actual\":true", with: "\"actual\":false")
            .replacingOccurrences(of: "\"connected\":false", with: "\"connected\":true")
        let idle = try JSONDecoder().decode(LiveStatus.self, from: Data(released.utf8))
        precondition(idle.headline == (chinese ? "休眠由 macOS 管理" : "macOS manages sleep"))
        let low = releasing.replacingOccurrences(of: "\"idle\"", with: "\"blocked\",\"blocked_reason\":\"low_battery\",\"battery_threshold\":30")
            .replacingOccurrences(of: "\"actual\":true", with: "\"actual\":false")
            .replacingOccurrences(of: "\"connected\":false", with: "\"connected\":true")
            .replacingOccurrences(of: "\"percent\":null", with: "\"percent\":24")
        let blocked = try JSONDecoder().decode(LiveStatus.self, from: Data(low.utf8))
        precondition(blocked.headline == (chinese ? "电量低于 30%，已允许休眠" : "Battery below 30%. Sleep is allowed."))
        print("Settings and live protection states passed in \(expected).")
    }
}
