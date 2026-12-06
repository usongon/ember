import SwiftUI
import AppKit

// EmberBar：菜单栏监控 + 图形安装器。
// 安装：点按钮 → osascript 原生管理员密码框 → root 装 helper/二进制；用户级 LaunchAgent 由 app 直接装。
// 监控：读 state.json + 调 ember CLI（协议知识只在 Rust）。
// shortcut: Timer 2s 读小快照而非 FSEvents, 读取开销可忽略

let helperPath = "/Library/PrivilegedHelperTools/com.usongon.ember.helper"
let agentLabel = "com.usongon.ember"

/// shell 单引号转义，杜绝路径注入。
func shellQuote(_ s: String) -> String {
    "'" + s.replacingOccurrences(of: "'", with: "'\\''") + "'"
}

final class Model: ObservableObject {
    @Published var status = "未安装"
    @Published var battery = "—"
    @Published var reasons: [String] = []
    @Published var warnings: [String] = []
    @Published var icon = "moon.zzz.fill"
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
                self.status = isInstalled ? "启动中" : "未安装"
                self.icon = isInstalled ? "moon.zzz.fill" : "arrow.down.circle"
            }
            return
        }
        let st = obj["status"] as? String ?? "idle"
        let bat = obj["battery"] as? [String: Any]
        let pct = bat?["percent"] as? Int ?? 0
        let charging = bat?["charging"] as? Bool ?? true
        let rs = (obj["reasons"] as? [[String: Any]] ?? []).map { "[\($0["source"] ?? "")] \($0["tool"] ?? "") \($0["task"] ?? "")" }
        let ws = obj["warnings"] as? [String] ?? []
        DispatchQueue.main.async {
            self.installed = isInstalled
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

    /// 经 osascript 弹原生管理员密码框运行内置脚本（root）。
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

    /// 用户级 LaunchAgent（app 以当前用户直接装，无需 root）。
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
        busy = true; message = "正在安装…"
        DispatchQueue.global().async { [self] in
            let ok = runPrivileged("install-helper.sh")
            if ok { setupUserAgent(load: true) }
            DispatchQueue.main.async {
                self.busy = false
                self.message = ok ? "安装完成" : "安装失败或已取消"
                self.refresh()
            }
        }
    }

    func uninstall() {
        busy = true; message = "正在卸载…"
        DispatchQueue.global().async { [self] in
            self.setupUserAgent(load: false)
            let ok = runPrivileged("uninstall-helper.sh")
            DispatchQueue.main.async {
                self.busy = false
                self.message = ok ? "已卸载" : "卸载失败或已取消"
                self.refresh()
            }
        }
    }
}

@main
struct EmberBarApp: App {
    @StateObject private var model = Model()
    var body: some Scene {
        MenuBarExtra {
            VStack(alignment: .leading, spacing: 6) {
                Text("ember · \(model.status)").font(.headline)
                if model.installed {
                    Text("电量 \(model.battery)")
                    ForEach(model.reasons, id: \.self) { Text($0).font(.caption) }
                    ForEach(model.warnings, id: \.self) { Text($0).font(.caption).foregroundStyle(.orange) }
                    Divider()
                    Button("保持唤醒 (On)") { model.run("on") }
                    Button("释放 (Off)") { model.run("off") }
                    Button("自动 (Auto)") { model.run("auto") }
                    Divider()
                    Button("卸载 ember") { model.uninstall() }
                } else {
                    Text("尚未安装。点击下方按钮，输入一次管理员密码即可。").font(.caption)
                    Button("安装 ember…") { model.install() }
                }
                if !model.message.isEmpty { Text(model.message).font(.caption).foregroundStyle(.secondary) }
                Divider()
                Button("退出 EmberBar") { NSApplication.shared.terminate(nil) }
            }.padding(10).frame(width: 300)
        } label: {
            Image(systemName: model.icon)
        }
        .menuBarExtraStyle(.window)
    }
}