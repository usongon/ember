import SwiftUI
import AppKit

// Ember：菜单栏监控 + 图形安装器。
// 安装：点按钮 → osascript 原生管理员密码框 → root 装 helper/二进制；用户级 LaunchAgent 由 app 直接装。
// 监控：读 state.json + 调 ember CLI（协议知识只在 Rust）。
// shortcut: Timer 2s 读小快照而非 FSEvents, 读取开销可忽略

let helperPath = "/Library/PrivilegedHelperTools/com.usongon.ember.helper"
let agentLabel = "com.usongon.ember"

func shellQuote(_ s: String) -> String {
    "'" + s.replacingOccurrences(of: "'", with: "'\\''") + "'"
}

final class Model: ObservableObject {
    @Published var status = "未安装"
    @Published var stateWord = "未安装"
    @Published var stateColor = Color.secondary
    @Published var battery = "—"
    @Published var agents: [String] = []
    @Published var mode = "auto"
    @Published var installed = FileManager.default.fileExists(atPath: helperPath)
    @Published var busy = false
    @Published var message = ""

    private var timer: Timer?
    private let home = NSHomeDirectory()
    private var statePath: String { home + "/Library/Application Support/ember/state.json" }

    init() {
        refresh()
        timer = Timer.scheduledTimer(withTimeInterval: 2.0, repeats: true) { [weak self] _ in self?.refresh() }
    }

    func refresh() {
        let isInstalled = FileManager.default.fileExists(atPath: helperPath)
        guard let data = FileManager.default.contents(atPath: statePath),
              let obj = try? JSONSerialization.jsonObject(with: data) as? [String: Any] else {
            DispatchQueue.main.async {
                self.installed = isInstalled
                self.stateWord = isInstalled ? "启动中" : "未安装"
                self.stateColor = .secondary
                self.agents = []
            }
            return
        }
        let st = obj["status"] as? String ?? "idle"
        let bat = obj["battery"] as? [String: Any]
        let pct = bat?["percent"] as? Int ?? 0
        let charging = bat?["charging"] as? Bool ?? true
        let manual = obj["manual"] as? String ?? "auto"
        let agentList = (obj["agents"] as? [[String: Any]] ?? []).map { a -> String in
            let n = a["sessions"] as? Int ?? 1
            return "\(a["name"] ?? "") · \(n) 个会话"
        }
        let (word, color): (String, Color) = {
            switch st {
            case "holding": return ("保持中", .orange)
            case "grace": return ("宽限", .yellow)
            case "blocked": return ("低电放行", .red)
            default: return ("空闲", .secondary)
            }
        }()
        DispatchQueue.main.async {
            self.installed = isInstalled
            self.status = st
            self.stateWord = word
            self.stateColor = color
            self.battery = "\(pct)%\(charging ? "" : " 电池")"
            self.agents = agentList
            self.mode = manual
        }
    }

    func setMode(_ m: String) {
        run(m == "auto" ? "auto" : m)
    }

    func run(_ arg: String) {
        DispatchQueue.global().async { [self] in
            let p = Process()
            p.executableURL = URL(fileURLWithPath: "/usr/local/bin/ember")
            p.arguments = [arg]
            try? p.run()
            p.waitUntilExit()
            DispatchQueue.main.async { self.refresh() }
        }
    }

    private func runPrivileged(_ scriptName: String) -> Bool {
        guard let res = Bundle.main.resourcePath else { return false }
        let script = res + "/" + scriptName
        let expr = "do shell script \"/bin/bash " + shellQuote(script) + " " + shellQuote(home) + "\" with administrator privileges"
        let p = Process()
        p.executableURL = URL(fileURLWithPath: "/usr/bin/osascript")
        p.arguments = ["-e", expr]
        do { try p.run(); p.waitUntilExit(); return p.terminationStatus == 0 }
        catch { return false }
    }

    private func setupUserAgent(load: Bool) {
        let runtime = home + "/Library/Application Support/ember"
        try? FileManager.default.createDirectory(atPath: runtime + "/leases", withIntermediateDirectories: true)
        let agentPath = home + "/Library/LaunchAgents/\(agentLabel).plist"
        if load {
            let plist = """
            <?xml version="1.0" encoding="UTF-8"?>
            <!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
            <plist version="1.0"><dict>
              <key>Label</key><string>\(agentLabel)</string>
              <key>ProgramArguments</key><array><string>/usr/local/bin/emberd</string></array>
              <key>RunAtLoad</key><true/>
              <key>KeepAlive</key><true/>
              <key>StandardErrorPath</key><string>\(runtime)/emberd.log</string>
            </dict></plist>
            """
            try? plist.write(toFile: agentPath, atomically: true, encoding: .utf8)
        }
        let p = Process()
        p.executableURL = URL(fileURLWithPath: "/bin/launchctl")
        p.arguments = [load ? "load" : "unload", agentPath]
        try? p.run(); p.waitUntilExit()
        if !load { try? FileManager.default.removeItem(atPath: agentPath) }
    }

    func install() {
        busy = true; message = "安装中…"
        DispatchQueue.global().async { [self] in
            let ok = runPrivileged("install-helper.sh")
            if ok { setupUserAgent(load: true) }
            DispatchQueue.main.async {
                self.busy = false
                self.message = ok ? "" : "安装失败或已取消"
                self.refresh()
            }
        }
    }

    func uninstall() {
        busy = true; message = "卸载中…"
        DispatchQueue.global().async { [self] in
            self.setupUserAgent(load: false)
            let ok = runPrivileged("uninstall-helper.sh")
            DispatchQueue.main.async {
                self.busy = false
                self.message = ok ? "" : "卸载失败或已取消"
                self.refresh()
            }
        }
    }
}

/// 分段模式选择：图标+两字，当前生效高亮，hover 有释义。不堆句子。
struct ModeSegment: View {
    let value: String
    let label: String
    let icon: String
    let tip: String
    @ObservedObject var model: Model
    var selected: Bool { model.mode == value }
    var body: some View {
        Button { model.setMode(value) } label: {
            HStack(spacing: 4) {
                Image(systemName: icon).font(.system(size: 11))
                Text(label).font(.system(size: 12, weight: selected ? .semibold : .regular))
            }
            .frame(maxWidth: .infinity)
            .padding(.vertical, 6)
            .background(RoundedRectangle(cornerRadius: 6).fill(selected ? Color.accentColor : Color.clear))
            .foregroundStyle(selected ? Color.white : Color.primary)
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .help(tip)
    }
}

@main
struct EmberApp: App {
    @StateObject private var model = Model()
    var body: some Scene {
        MenuBarExtra {
            VStack(alignment: .leading, spacing: 8) {
                HStack {
                    Text("Ember").font(.headline)
                    Spacer()
                    Circle().fill(model.stateColor).frame(width: 7, height: 7)
                    Text(model.stateWord).font(.subheadline).foregroundStyle(.secondary)
                }
                if model.installed {
                    ForEach(model.agents, id: \.self) { a in
                        Label(a, systemImage: "flame.fill").font(.caption).foregroundStyle(.orange)
                    }
                    Label(model.battery, systemImage: "battery.100").font(.caption).foregroundStyle(.secondary)
                    HStack(spacing: 2) {
                        ModeSegment(value: "auto", label: "自动", icon: "wand.and.stars", tip: "跟随 agent 自动判断", model: model)
                        ModeSegment(value: "on", label: "保持", icon: "flame.fill", tip: "强制保持唤醒", model: model)
                        ModeSegment(value: "off", label: "释放", icon: "moon.zzz.fill", tip: "强制允许休眠", model: model)
                    }
                    .padding(2)
                    .background(RoundedRectangle(cornerRadius: 8).fill(Color.gray.opacity(0.12)))
                    Divider()
                    HStack {
                        Button("卸载") { model.uninstall() }.font(.caption).foregroundStyle(.secondary)
                        Spacer()
                        Button("退出") { NSApplication.shared.terminate(nil) }.font(.caption).foregroundStyle(.secondary)
                    }
                } else {
                    Button(action: { model.install() }) {
                        Text(model.busy ? "安装中…" : "安装 Ember")
                            .frame(maxWidth: .infinity)
                            .padding(.vertical, 6)
                    }
                    .buttonStyle(.borderedProminent)
                    .disabled(model.busy)
                }
                if !model.message.isEmpty { Text(model.message).font(.caption).foregroundStyle(.red) }
            }.padding(12).frame(width: 260)
        } label: {
            Image(systemName: model.installed ? (model.status == "holding" ? "flame.fill" : "moon.zzz.fill") : "arrow.down.circle")
        }
        .menuBarExtraStyle(.window)
    }
}