import SwiftUI
import AppKit

// EmberBar：极薄菜单栏壳。只读 state.json + 调 ember CLI 子进程做控制（协议知识只在 Rust）。
// shortcut: Timer 2s 读小快照而非 FSEvents, 读取开销可忽略, 需要零轮询时改 DispatchSource

final class Model: ObservableObject {
    @Published var status = "Idle"
    @Published var battery = "—"
    @Published var reasons: [String] = []
    @Published var warnings: [String] = []
    @Published var icon = "moon.zzz.fill"

    private var timer: Timer?
    private let statePath: String = {
        let home = ProcessInfo.processInfo.environment["HOME"] ?? NSHomeDirectory()
        return home + "/Library/Application Support/ember/state.json"
    }()

    init() {
        refresh()
        timer = Timer.scheduledTimer(withTimeInterval: 2.0, repeats: true) { [weak self] _ in self?.refresh() }
    }

    func refresh() {
        guard let data = FileManager.default.contents(atPath: statePath),
              let obj = try? JSONSerialization.jsonObject(with: data) as? [String: Any] else {
            DispatchQueue.main.async { self.status = "未运行"; self.icon = "questionmark.circle" }
            return
        }
        let st = obj["status"] as? String ?? "idle"
        let bat = obj["battery"] as? [String: Any]
        let pct = bat?["percent"] as? Int ?? 0
        let charging = bat?["charging"] as? Bool ?? true
        let rs = (obj["reasons"] as? [[String: Any]] ?? []).map { "[\($0["source"] ?? "")] \($0["tool"] ?? "") \($0["task"] ?? "")" }
        let ws = obj["warnings"] as? [String] ?? []
        DispatchQueue.main.async {
            self.status = st
            self.battery = "\(pct)% \(charging ? "AC" : "电池")"
            self.reasons = rs
            self.warnings = ws
            switch st {
            case "holding": self.icon = "flame.fill"
            case "grace": self.icon = "flame"
            case "blocked": self.icon = "exclamationmark.triangle.fill"
            default: self.icon = "moon.zzz.fill"
            }
        }
    }

    func run(_ arg: String) {
        let p = Process()
        p.executableURL = URL(fileURLWithPath: "/usr/local/bin/ember")
        p.arguments = [arg]
        try? p.run()
        p.waitUntilExit()
        refresh()
    }
}

@main
struct EmberBarApp: App {
    @StateObject private var model = Model()
    var body: some Scene {
        MenuBarExtra {
            VStack(alignment: .leading, spacing: 6) {
                Text("ember · \(model.status)").font(.headline)
                Text("电量 \(model.battery)")
                ForEach(model.reasons, id: \.self) { Text($0).font(.caption) }
                ForEach(model.warnings, id: \.self) { Text($0).font(.caption).foregroundStyle(.orange) }
                Divider()
                Button("保持唤醒 (On)") { model.run("on") }
                Button("释放 (Off)") { model.run("off") }
                Button("自动 (Auto)") { model.run("auto") }
                Divider()
                Button("退出 EmberBar") { NSApplication.shared.terminate(nil) }
            }.padding(10).frame(width: 280)
        } label: {
            Image(systemName: model.icon)
        }
        .menuBarExtraStyle(.window)
    }
}