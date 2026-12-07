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
            throw InputError(detail: "等待时间需要填写 0 或更大的整数。")
        }
        guard let percent = Int(threshold.trimmingCharacters(in: .whitespaces)), (1...99).contains(percent) else {
            throw InputError(detail: "电量需要填写 1 到 99 之间的整数。")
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
    struct Agent: Decodable { let name: String; let sessions: Int }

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
            if helper.actual == true { return "正在恢复系统休眠设置" }
            if helper.actual == nil || !helper.connected || helper.last_error != nil {
                return "暂时无法确认休眠状态"
            }
        }
        if hold && idle_protected != true {
            return idle_protected == nil ? "正在确认唤醒保护" : "唤醒保护未生效"
        }
        switch (status, blocked_reason) {
        case ("blocked", "thermal"): return "合盖时温度过高，已允许休眠"
        case ("blocked", "battery_policy"): return "使用电池，已允许休眠"
        case ("blocked", "battery_unknown"): return "无法确认电量，已允许休眠"
        case ("blocked", "invalid_config"): return "设置有误，已允许休眠"
        case ("blocked", _):
            if battery.stale != true, let level = battery.percent, let limit = battery_threshold, level < limit {
                return "电量低于 \(limit)%，已允许休眠"
            }
            return "低电量保护中，已允许休眠"
        case ("grace", _): return "暂未检测到任务"
        case ("holding", _): return "正在保持唤醒"
        default: return "休眠由 macOS 管理"
        }
    }

    var batteryDescription: String? {
        guard battery.present == true else { return nil }
        guard let percent = battery.percent else { return "暂时无法读取电量" }
        if battery.stale == true { return "上次读到的电量为 \(percent)%" }
        return "\(battery.charging == true ? "已接电源" : "使用电池") · \(percent)%"
    }

    var lidDescription: String? {
        guard battery.present != false else { return nil }
        if desired_disablesleep {
            return helper.connected && helper.actual == true && helper.last_error == nil
                ? "合盖后仍可运行" : "合盖保护不可用，请保持开盖"
        }
        if helper.actual == true { return "正在恢复合盖休眠设置" }
        if !helper.connected || helper.actual == nil || helper.last_error != nil {
            return "暂时无法确认合盖状态"
        }
        return hold ? "合盖后按系统设置休眠" : nil
    }
}

struct IntegrationStatus: Decodable {
    let installed: Bool?
    let error: String?
    let last_event_at: String?
}

enum EmberCLI {
    // Read stdout/stderr before waiting; a large custom config can fill a pipe.
    static func run(_ args: [String]) throws -> Data {
        guard let resources = Bundle.main.resourceURL else { throw InputError(detail: "找不到应用资源。") }
        let process = Process()
        process.executableURL = resources.appendingPathComponent("bin/ember")
        process.arguments = args
        process.standardInput = FileHandle.nullDevice
        let pipe = Pipe()
        process.standardOutput = pipe
        process.standardError = pipe
        try process.run()
        let data = pipe.fileHandleForReading.readDataToEndOfFile()
        process.waitUntilExit()
        guard process.terminationStatus == 0 else {
            let detail = String(decoding: data.prefix(2048), as: UTF8.self).trimmingCharacters(in: .whitespacesAndNewlines)
            throw InputError(detail: detail.isEmpty ? "命令执行失败，请重试。" : detail)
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
