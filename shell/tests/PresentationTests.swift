import Foundation

@main
struct PresentationTests {
    static func main() throws {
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
            precondition(waiting.headline == "暂未检测到任务")
        }
        let portable = snapshot.replacingOccurrences(of: "\"present\":false", with: "\"present\":true")
        let degraded = try JSONDecoder().decode(LiveStatus.self, from: Data(portable.utf8))
        precondition(degraded.lidDescription == "合盖保护不可用，请保持开盖")
        let releasing = portable.replacingOccurrences(of: "\"status\":\"holding\"", with: "\"status\":\"idle\"")
            .replacingOccurrences(of: "\"hold\":true", with: "\"hold\":false")
            .replacingOccurrences(of: "\"desired_disablesleep\":true", with: "\"desired_disablesleep\":false")
            .replacingOccurrences(of: "\"actual\":null", with: "\"actual\":true")
        let pending = try JSONDecoder().decode(LiveStatus.self, from: Data(releasing.utf8))
        precondition(pending.headline == "正在恢复系统休眠设置")
        let released = releasing.replacingOccurrences(of: "\"actual\":true", with: "\"actual\":false")
            .replacingOccurrences(of: "\"connected\":false", with: "\"connected\":true")
        let idle = try JSONDecoder().decode(LiveStatus.self, from: Data(released.utf8))
        precondition(idle.headline == "休眠由 macOS 管理")
        let low = releasing.replacingOccurrences(of: "\"idle\"", with: "\"blocked\",\"blocked_reason\":\"low_battery\",\"battery_threshold\":30")
            .replacingOccurrences(of: "\"actual\":true", with: "\"actual\":false")
            .replacingOccurrences(of: "\"connected\":false", with: "\"connected\":true")
            .replacingOccurrences(of: "\"percent\":null", with: "\"percent\":24")
        let blocked = try JSONDecoder().decode(LiveStatus.self, from: Data(low.utf8))
        precondition(blocked.headline == "电量低于 30%，已允许休眠")
        print("Settings changes and live protection states passed.")
    }
}
