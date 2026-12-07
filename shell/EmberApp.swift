import AppKit
import IOKit.ps
import SwiftUI

@MainActor
final class Model: ObservableObject {
    @Published private(set) var service: EmberService.State?
    @Published private(set) var live: LiveStatus?
    @Published private(set) var busy = false
    @Published private(set) var checking = true
    @Published var message = ""

    private var menuOpen = false
    private var fetching = false
    private var inspecting = false
    private var generation = 0
    private var lastCheck = Date.distantPast
    private var lastChange: Date?
    private var timer: Timer?
    private let snapshot = FileManager.default.homeDirectoryForCurrentUser
        .appendingPathComponent("Library/Application Support/ember/state.json")
    private let hasBattery: Bool? = {
        guard let info = IOPSCopyPowerSourcesInfo()?.takeRetainedValue(),
              let sources = IOPSCopyPowerSourcesList(info)?.takeRetainedValue() as? [CFTypeRef] else { return nil }
        return sources.contains {
            let details = IOPSGetPowerSourceDescription(info, $0)?.takeUnretainedValue() as? [String: Any]
            return details?[kIOPSTypeKey] as? String == kIOPSInternalBatteryType
        }
    }()

    var portable: Bool { (live?.battery.present ?? hasBattery) != false }

    init() {
        Task { await inspectOnLaunch() }
        timer = Timer.scheduledTimer(withTimeInterval: 2, repeats: true) { [weak self] _ in
            Task { @MainActor in self?.refresh() }
        }
    }

    private func inspectOnLaunch() async {
        let state = await Task.detached { EmberService.inspect() }.value
        service = state
        checking = false
        // Opening a disk image for inspection must not update the installed copy.
        let applications = FileManager.default.urls(for: .applicationDirectory, in: [.localDomainMask, .userDomainMask])
        let installedApp = applications.contains {
            Bundle.main.bundleURL.resolvingSymlinksInPath().path.hasPrefix($0.resolvingSymlinksInPath().path + "/")
        }
        if state == .needsUpdate && installedApp {
            changeService()
        } else {
            refresh(force: true)
        }
    }

    var ready: Bool { service == .current }
    var statusTitle: String {
        if busy { return "正在处理…" }
        switch service {
        case nil: return "正在检查后台服务"
        case .absent: return "后台服务未启用"
        case .needsUpdate: return "后台服务需要更新"
        case .needsRepair: return "后台服务需要修复"
        case .reconnecting: return "正在等待电源助手连接"
        case .current: return live?.headline ?? (checking ? "正在连接后台服务" : "后台服务未连接")
        }
    }
    var icon: String {
        guard ready, let live else { return service == .absent ? "moon.zzz" : "exclamationmark.circle" }
        if live.status == "blocked" || (live.hold && live.idle_protected != true) ||
            (live.desired_disablesleep && (!live.helper.connected || live.helper.actual != true || live.helper.last_error != nil)) {
            return "exclamationmark.triangle"
        }
        return live.status == "grace" ? "flame" : live.hold ? "flame.fill" : "moon.zzz"
    }

    func showMenu(_ open: Bool) {
        menuOpen = open
        if open {
            live = nil
            checking = true
            if service == .needsRepair, !busy, !inspecting {
                inspecting = true
                let current = generation
                Task {
                    let state = await Task.detached { EmberService.inspect() }.value
                    inspecting = false
                    guard current == generation else { return }
                    service = state
                    checking = false
                    refresh(force: true)
                }
            } else { refresh(force: true) }
        }
    }

    func refresh(force: Bool = false) {
        guard ready || service == .reconnecting, !busy, !fetching else { return }
        let modified = try? snapshot.resourceValues(forKeys: [.contentModificationDateKey]).contentModificationDate
        guard force || menuOpen || modified != lastChange || Date().timeIntervalSince(lastCheck) >= 30 else { return }
        lastChange = modified
        lastCheck = Date()
        fetching = true
        let requestGeneration = generation
        Task {
            let status = await Task.detached(priority: .utility) { try? EmberCLI.liveStatus() }.value
            fetching = false
            guard requestGeneration == generation else { refresh(force: true); return }
            let build = (Bundle.main.object(forInfoDictionaryKey: "CFBundleVersion") as? String).flatMap(UInt32.init)
            if let status, let version = Bundle.main.object(forInfoDictionaryKey: "CFBundleShortVersionString") as? String,
               status.daemon_version != version || status.daemon_build != build ||
               (status.helper.connected && (status.helper.version != version || status.helper.build != build)) {
                live = nil
                service = .needsUpdate
                checking = false
                return
            }
            if service == .reconnecting, let status, status.helper.connected,
               status.helper.last_error == nil, status.helper.actual == status.desired_disablesleep {
                service = .current
            }
            live = status
            checking = false
        }
    }

    func changeService(remove: Bool = false) {
        guard !busy else { return }
        busy = true
        generation += 1
        live = nil
        message = remove ? "正在移除后台服务…" : (service == .absent ? "正在启用后台服务…" : "正在更新或修复后台服务…")
        Task {
            let (state, result) = await Task.detached { () -> (EmberService.State, String) in
                let text: String
                do {
                    if remove { try EmberService.uninstall() } else { try EmberService.install() }
                    text = remove ? "后台服务已移除，设置已保留。" : ""
                } catch EmberService.Failure.cancelled {
                    text = remove ? "已取消移除。" : "已取消授权，可稍后重试。"
                } catch {
                    text = error.localizedDescription
                }
                return (EmberService.inspect(), text)
            }.value
            service = state
            message = result
            busy = false
            checking = false
            refresh(force: true)
        }
    }

    func setMode(_ args: [String]) {
        guard ready, !busy else { return }
        busy = true
        generation += 1
        Task {
            message = await Task.detached {
                do { _ = try EmberCLI.run(args); return "" }
                catch { return error.localizedDescription }
            }.value
            busy = false
            refresh(force: true)
        }
    }
}

private struct ModeRow: View {
    let title: String
    let selected: Bool
    let action: () -> Void
    @State private var hovering = false

    var body: some View {
        Button(action: action) {
            HStack {
                Text(title)
                Spacer()
                if selected {
                    Image(systemName: "checkmark").font(.body.weight(.semibold))
                        .foregroundStyle(Color.accentColor).accessibilityHidden(true)
                }
            }
            .padding(.horizontal, 10).frame(minHeight: 28)
            .background(RoundedRectangle(cornerRadius: 5).fill(Color.primary.opacity(hovering ? 0.08 : 0)))
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .onHover { hovering = $0 }
        .accessibilityAddTraits(selected ? .isSelected : [])
    }
}

struct MenuPanel: View {
    @ObservedObject var model: Model
    let openSettings: () -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            HStack(spacing: 8) {
                Image(systemName: model.icon)
                    .foregroundStyle(model.live?.hold == true ? Color.accentColor : Color.secondary)
                    .accessibilityHidden(true)
                Text(model.statusTitle).font(.headline)
                Spacer(minLength: 4)
                Menu {
                    Button("设置…", action: openSettings)
                    Divider()
                    Button("退出菜单栏") { NSApp.terminate(nil) }
                        .help("后台服务将继续运行").disabled(model.busy)
                } label: {
                    Image(systemName: "ellipsis.circle").font(.system(size: 16))
                }
                .menuStyle(.borderlessButton).menuIndicator(.hidden).fixedSize()
                .accessibilityLabel("更多操作").help("更多操作")
            }
            .padding(.horizontal, 10).padding(.vertical, 7)
            if let live = model.live, model.ready {
                VStack(alignment: .leading, spacing: 3) {
                    if live.status == "grace", live.hold, live.idle_protected == true {
                        Text("暂时保持唤醒，稍后由 macOS 管理休眠。")
                    }
                    ForEach(live.agents, id: \.name) { agent in
                        Text("\(agent.name) · \(agent.sessions) 个会话")
                    }
                    if let lid = live.lidDescription { Text(lid) }
                    if let battery = live.batteryDescription { Text(battery) }
                    if let until = LiveStatus.date(live.manual_until) {
                        Text("\(until.formatted(date: .omitted, time: .shortened)) 恢复自动模式")
                    }
                }
                .font(.callout).foregroundStyle(.secondary).padding(.horizontal, 10)
                modeList(live)
                if !live.helper.connected || live.helper.last_error != nil {
                    serviceButton("修复后台服务…")
                }
            } else if model.ready && model.checking {
                modeList(nil)
            } else if let state = model.service, !model.busy, state != .current || !model.checking {
                serviceButton(state == .absent ? "启用后台服务…" : state == .needsUpdate ? "更新后台服务…" : "修复后台服务…")
            }
            if !model.message.isEmpty {
                Text(model.message).font(.caption).textSelection(.enabled).padding(10)
            }
        }
        .padding(7).frame(width: 260)
        .background(Color(nsColor: .windowBackgroundColor))
    }

    private func modeList(_ live: LiveStatus?) -> some View {
        VStack(spacing: 0) {
            Divider().padding(.horizontal, 8).padding(.vertical, 5)
            ModeRow(title: "自动", selected: live?.manual == "auto") { model.setMode(["auto"]) }
            ModeRow(title: "保持唤醒 1 小时", selected: live?.manual == "on" && live?.manual_until != nil) {
                model.setMode(["on", "--for", "1h"])
            }
            ModeRow(title: "持续保持唤醒", selected: live?.manual == "on" && live?.manual_until == nil) {
                model.setMode(["on"])
            }
            ModeRow(title: "允许休眠", selected: live?.manual == "off") { model.setMode(["off"]) }
        }
        .disabled(model.busy || live == nil)
    }

    private func serviceButton(_ title: String) -> some View {
        Button(title) { model.changeService() }
            .disabled(model.busy).padding(.horizontal, 10).padding(.vertical, 6)
    }
}

@MainActor
final class SettingsModel: ObservableObject {
    @Published var draft = PreferencesDraft()
    @Published private(set) var saved: Preferences?
    @Published private(set) var busy = false
    @Published private(set) var message = ""
    @Published private(set) var integrations: [String: IntegrationStatus] = [:]
    @Published private(set) var integrationMessage = ""
    @Published private(set) var updatingIntegrations = false
    var dirty: Bool { saved.map { PreferencesDraft($0) != draft } ?? false }

    func refreshIntegrations() async {
        guard !updatingIntegrations else { return }
        updatingIntegrations = true
        defer { updatingIntegrations = false }
        integrationMessage = ""
        await readIntegrations()
    }

    private func readIntegrations() async {
        do {
            integrations = try await Task.detached {
                try JSONDecoder().decode([String: IntegrationStatus].self, from: EmberCLI.run(["integrate", "status", "--json"]))
            }.value
        } catch {
            integrations = [:]
            integrationMessage = error.localizedDescription
        }
    }

    func changeIntegration(_ tool: String, remove: Bool) async {
        guard !updatingIntegrations else { return }
        updatingIntegrations = true
        defer { updatingIntegrations = false }
        do {
            integrationMessage = try await Task.detached {
                let args = remove ? ["integrate", tool, "--remove"] : ["integrate", tool]
                return String(decoding: try EmberCLI.run(args), as: UTF8.self)
                    .trimmingCharacters(in: .whitespacesAndNewlines)
            }.value
        } catch { integrationMessage = error.localizedDescription }
        await readIntegrations()
    }

    func load() async {
        guard !busy else { return }
        busy = true
        defer { busy = false }
        do {
            let settings = try await Task.detached { try EmberCLI.preferences() }.value
            saved = settings
            draft = PreferencesDraft(settings)
            message = ""
        } catch {
            saved = nil
            message = "无法读取设置。\(error.localizedDescription)"
        }
    }

    func save() async {
        guard let saved, !busy else { return }
        busy = true
        defer { busy = false }
        do {
            let changes = try draft.changes(from: saved)
            guard !changes.isEmpty else { return }
            let json = try JSONSerialization.data(withJSONObject: changes)
            let args = ["config", "set", "--json", String(decoding: json, as: UTF8.self)]
            let updated = try await Task.detached {
                _ = try EmberCLI.run(args)
                return try EmberCLI.preferences()
            }.value
            self.saved = updated
            draft = PreferencesDraft(updated)
            message = "设置已保存。"
        } catch { message = error.localizedDescription }
    }
}
private struct SettingsWindowFocus: NSViewControllerRepresentable {
    final class Controller: NSViewController {
        override func loadView() { view = NSView() }

        override func viewDidAppear() {
            super.viewDidAppear()
            // SwiftUI 会在设置窗口显示时自动编辑首个数值，再次打开时也会恢复编辑。
            guard let window = view.window,
                  let editor = window.firstResponder as? NSTextView, editor.isFieldEditor else { return }
            window.makeFirstResponder(nil)
        }
    }

    func makeNSViewController(context: Context) -> Controller { Controller() }
    func updateNSViewController(_ controller: Controller, context: Context) {}
}

struct SettingsView: View {
    @ObservedObject var model: Model
    @StateObject private var settings = SettingsModel()
    @State private var toolsExpanded = false
    @State private var eventsExpanded = false
    @State private var confirmRemoval = false

    private let tools = [
        ("claude", "Claude Code"), ("codex", "Codex"), ("qoder", "Qoder"),
        ("qwenwork", "千问办公"), ("antigravity", "Antigravity"), ("workbuddy", "WorkBuddy CLI")
    ]
    private func numberRow(_ title: String, value: Binding<String>, unit: String) -> some View {
        HStack(spacing: 6) {
            Text(title)
            Spacer()
            TextField(title, text: value).labelsHidden().multilineTextAlignment(.trailing)
                .textFieldStyle(.roundedBorder).frame(width: 68)
            Text(unit).foregroundStyle(.secondary).frame(minWidth: 14, alignment: .leading)
        }
    }

    private func switchRow(_ title: String, value: Binding<Bool>) -> some View {
        Toggle(isOn: value) { Text(title).frame(maxWidth: .infinity, alignment: .leading) }
            .toggleStyle(.switch).controlSize(.small)
    }

    private var toolsList: some View {
        VStack(alignment: .leading, spacing: 12) {
            Button { toolsExpanded.toggle() } label: {
                HStack(spacing: 6) {
                    Text("自动识别的工具")
                    Spacer()
                    Text("已启用 \(tools.filter { !settings.draft.disabled.contains($0.0) }.count) 个")
                        .foregroundStyle(.secondary)
                    Image(systemName: toolsExpanded ? "chevron.down" : "chevron.right")
                        .font(.caption.weight(.semibold)).foregroundStyle(.secondary).frame(width: 12)
                }
                .frame(minHeight: 24).contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .accessibilityValue(toolsExpanded ? "已展开" : "已收起")
            if toolsExpanded {
                LazyVGrid(columns: [GridItem(.flexible(), alignment: .leading), GridItem(.flexible(), alignment: .leading)],
                          alignment: .leading, spacing: 10) {
                    ForEach(tools, id: \.0) { id, name in
                        Toggle(name, isOn: Binding(
                            get: { !settings.draft.disabled.contains(id) },
                            set: { enabled in
                                if enabled { settings.draft.disabled.remove(id) }
                                else { settings.draft.disabled.insert(id) }
                            }
                        )).toggleStyle(.checkbox)
                    }
                }
            }
        }
    }

    private var preferences: some View {
        VStack(alignment: .leading, spacing: 12) {
            if settings.saved != nil {
                if model.portable {
                    switchRow("合盖时继续运行", value: $settings.draft.withLidClosed)
                    switchRow("使用电池时也保持唤醒", value: $settings.draft.onBattery)
                }
                numberRow("任务间歇时，继续保持唤醒", value: $settings.draft.grace, unit: "秒")
                    .help("如果这段时间内任务没有继续，Ember 会结束保护。Mac 何时休眠由系统决定。")
                if model.portable && settings.draft.onBattery {
                    Divider()
                    Text("低电量保护").font(.subheadline.weight(.semibold)).foregroundStyle(.secondary)
                    numberRow("电量低于此值时允许休眠", value: $settings.draft.threshold, unit: "%")
                    switchRow("触发低电量保护时通知我", value: $settings.draft.notify)
                }
                Divider()
                toolsList
                Divider()
                eventIntegrations
            } else if settings.busy {
                ProgressView("正在读取设置…").controlSize(.small)
            } else {
                Button("重新读取设置") { Task { await settings.load() } }
            }
            if !settings.message.isEmpty { Text(settings.message).font(.callout).textSelection(.enabled) }
            if !model.message.isEmpty { Text(model.message).font(.callout).textSelection(.enabled) }
        }
        .font(.body)
        .frame(maxWidth: .infinity, alignment: .leading)
        .padding(.horizontal, 20).padding(.vertical, 16)
        .disabled(settings.busy)
    }

    private var eventIntegrations: some View {
        DisclosureGroup("任务开始和结束时通知 Ember", isExpanded: $eventsExpanded) {
            VStack(alignment: .leading, spacing: 8) {
                Text("接入后，工具会直接告诉 Ember 任务状态。点击「接入」会更新该工具的个人配置。")
                    .font(.callout).foregroundStyle(.secondary)
                ForEach(["Antigravity", "Codex", "Qoder"], id: \.self) { name in
                    let id = name.lowercased()
                    let state = settings.integrations[id]
                    let disabled = settings.saved?.disabledPresets.contains(id) == true
                    HStack {
                        Text(name)
                        Spacer()
                        if let configured = state?.installed {
                            if disabled {
                                Text("自动识别已关闭").font(.caption).foregroundStyle(.secondary)
                            } else if configured {
                                Text(state?.last_event_at == nil ? "已配置" : "已收到事件")
                                    .font(.caption).foregroundStyle(.secondary)
                            }
                            Button(configured ? "移除接入" : "接入") {
                                Task { await settings.changeIntegration(id, remove: configured) }
                            }
                            .disabled(!configured && (model.service != .current || disabled))
                        } else if let error = state?.error {
                            Text(error).font(.caption).foregroundStyle(.secondary)
                        } else {
                            Text(settings.updatingIntegrations ? "读取中…" : "状态未知").foregroundStyle(.secondary)
                        }
                    }
                }
                if model.service != .current { Text("启用或更新 Ember 后台服务后即可接入。").font(.callout) }
                Button("刷新状态") { Task { await settings.refreshIntegrations() } }
                    .controlSize(.small)
                if !settings.integrationMessage.isEmpty { Text(settings.integrationMessage).font(.callout).textSelection(.enabled) }
            }
            .padding(.top, 6)
            .disabled(settings.updatingIntegrations)
            .task { await settings.refreshIntegrations() }
        }
    }

    var body: some View {
        let availableHeight = min(520, max(180, (NSScreen.main?.visibleFrame.height ?? 700) - 120))
        VStack(spacing: 0) {
            ViewThatFits(in: .vertical) {
                preferences.fixedSize(horizontal: false, vertical: true)
                ScrollView { preferences }.frame(height: availableHeight)
            }
            .frame(maxHeight: availableHeight)
            Divider()
            HStack {
                if let state = model.service, state != .absent {
                    Menu("后台服务") {
                        Button("移除后台服务…", role: .destructive) { confirmRemoval = true }
                    }
                    .menuStyle(.borderlessButton).fixedSize().disabled(model.busy)
                }
                Spacer()
                Button("保存设置") { Task { await settings.save() } }
                    .disabled(!settings.dirty || settings.busy)
            }.padding(.horizontal, 20).padding(.vertical, 10)
        }
        .frame(width: 416)
        .fixedSize(horizontal: false, vertical: true)
        .background(SettingsWindowFocus().frame(width: 0, height: 0).accessibilityHidden(true))
        .task { await settings.load() }
        .alert("移除后台服务？", isPresented: $confirmRemoval) {
            Button("取消", role: .cancel) {}
            Button("移除", role: .destructive) { model.changeService(remove: true) }
        } message: { Text("Ember 将停止保持唤醒。你的设置会保留，之后可以重新启用。") }
    }
}
