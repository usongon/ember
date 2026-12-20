import AppKit
import IOKit.ps
import SwiftUI
import ServiceManagement

@MainActor
final class Model: ObservableObject {
    @Published private(set) var service: EmberService.State?
    @Published private(set) var live: LiveStatus?
    @Published private(set) var busy = false
    @Published private(set) var checking = true
    @Published var message = ""
    @Published var reviewCodex = false

    let loginItem = LoginItem()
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
        if state == .needsUpdate && loginItem.installed {
            changeService()
        } else {
            refresh(force: true)
        }
    }

    var ready: Bool { service == .current }
    var statusTitle: String {
        if busy { return L("Working…") }
        switch service {
        case nil: return L("Checking background service")
        case .absent: return L("Background service is off")
        case .needsUpdate: return L("Background service needs an update")
        case .needsRepair: return L("Background service needs repair")
        case .reconnecting: return L("Waiting for the power helper")
        case .current: return live?.headline ?? (checking ? L("Connecting to background service") : L("Background service disconnected"))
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
        if remove {
            message = L("Removing background service…")
        } else {
            message = service == .absent ? L("Enabling background service…") : L("Updating or repairing background service…")
        }
        Task {
            let failure = await Task.detached { () -> String? in
                do {
                    if remove { try EmberService.uninstall() } else { try EmberService.install() }
                    return nil
                } catch EmberService.Failure.cancelled {
                    return remove ? L("Removal canceled.") : L("Authorization canceled. You can try again later.")
                } catch {
                    return error.localizedDescription
                }
            }.value
            if remove && failure == nil { await loginItem.setEnabled(false) }
            service = await Task.detached { EmberService.inspect() }.value
            message = failure ?? (remove ? L("Background service removed. Your settings were kept.") : "")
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
                    Button(L("Settings…"), action: openSettings)
                    Divider()
                    Button(L("Quit Menu Bar")) { NSApp.terminate(nil) }
                        .help(L("The background service will keep running.")).disabled(model.busy)
                } label: {
                    Image(systemName: "ellipsis.circle").font(.system(size: 16))
                }
                .menuStyle(.borderlessButton).menuIndicator(.hidden).fixedSize()
                .accessibilityLabel(L("More actions")).help(L("More actions"))
            }
            .padding(.horizontal, 10).padding(.vertical, 7)
            if let live = model.live, model.ready {
                VStack(alignment: .leading, spacing: 3) {
                    if live.status == "grace", live.hold, live.idle_protected == true {
                        Text(L("Keeping your Mac awake briefly before macOS takes over."))
                    }
                    ForEach(live.agents, id: \.name) { agent in
                        Text(agent.sessions == 1 ? L("%@ · 1 session", agent.displayName) : L("%@ · %lld sessions", agent.displayName, agent.sessions))
                    }
                    if let lid = live.lidDescription { Text(lid) }
                    if let battery = live.batteryDescription { Text(battery) }
                    if let until = LiveStatus.date(live.manual_until) {
                        Text(L("Automatic resumes at %@", until.formatted(date: .omitted, time: .shortened)))
                    }
                    if let warning = live.menuWarning {
                        let label = HStack(spacing: 5) {
                            Image(systemName: "exclamationmark.triangle.fill").foregroundStyle(.orange).accessibilityHidden(true)
                            Text(warning.title).lineLimit(1)
                        }
                        if warning == .diagnostic {
                            label
                        } else {
                            Button {
                                model.reviewCodex = warning == .codex
                                openSettings()
                            } label: { label }
                            .buttonStyle(.link).foregroundStyle(Color.accentColor)
                        }
                    }
                }
                .font(.callout).foregroundStyle(.secondary).padding(.horizontal, 10)
                modeList(live)
                if !live.helper.connected || live.helper.last_error != nil {
                    serviceButton(L("Repair background service…"))
                }
            } else if model.ready && model.checking {
                modeList(nil)
            } else if let state = model.service, !model.busy, state != .current || !model.checking {
                switch state {
                case .absent: serviceButton(L("Enable background service…"))
                case .needsUpdate: serviceButton(L("Update background service…"))
                default: serviceButton(L("Repair background service…"))
                }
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
            ModeRow(title: L("Automatic"), selected: live?.manual == "auto") { model.setMode(["auto"]) }
            ModeRow(title: L("Stay awake for one hour"), selected: live?.manual == "on" && live?.manual_until != nil) {
                model.setMode(["on", "--for", "1h"])
            }
            ModeRow(title: L("Stay awake continuously"), selected: live?.manual == "on" && live?.manual_until == nil) {
                model.setMode(["on"])
            }
            ModeRow(title: L("Allow sleep"), selected: live?.manual == "off") { model.setMode(["off"]) }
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

    // Codex replaces config.toml atomically and can add a legacy plugin
    // baseline separately. Read status only when one of these sources changes.
    func observeCodexApprovals() async {
        let env = ProcessInfo.processInfo.environment
        let home = env["HOME"] ?? NSHomeDirectory()
        let root = URL(fileURLWithPath: env["CODEX_HOME"].flatMap { $0.isEmpty ? nil : $0 } ?? home + "/.codex")
        func revisions() -> [Date?] {
            ["config.toml", "hooks.json", ".hook-trust"].map { name in
                try? root.appendingPathComponent(name)
                    .resourceValues(forKeys: [.attributeModificationDateKey]).attributeModificationDate
            }
        }
        var previous = revisions()
        while !Task.isCancelled {
            do { try await Task.sleep(for: .seconds(1)) } catch { return }
            guard !updatingIntegrations else { continue }
            let current = revisions()
            guard current != previous else { continue }
            previous = current
            await refreshIntegrations(automatic: true)
        }
    }

    func refreshIntegrations(automatic: Bool = false) async {
        guard !updatingIntegrations else { return }
        updatingIntegrations = true
        defer { updatingIntegrations = false }
        if !automatic { integrationMessage = "" }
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

    func changeIntegration(_ tool: String, _ action: IntegrationAction) async {
        guard !updatingIntegrations else { return }
        updatingIntegrations = true
        defer { updatingIntegrations = false }
        do {
            let output = try await Task.detached { try EmberCLI.run(action.arguments(for: tool)) }.value
            await readIntegrations()
            guard let status = integrations[tool] else { return }
            if action == .disconnect {
                // The CLI also reports any registrations it could not safely remove.
                let result = String(decoding: output, as: UTF8.self).trimmingCharacters(in: .whitespacesAndNewlines)
                integrationMessage = result.isEmpty ? L("Integration removed.") : result
            } else {
                switch tool {
                case "codex" where status.update_available == true:
                    integrationMessage = L("Using shared Codex hooks. Install or upgrade Codex CLI to switch to the plugin.")
                case "qoder":
                    integrationMessage = L("Integration settings saved. Restart the editor if you use Qoder IDE or its JetBrains plugin. In Qoder CLI, enter /hooks in a trusted working directory to check.")
                case "antigravity":
                    integrationMessage = L("Integration settings saved. In Antigravity, open Customizations → Installed and check that Ember is enabled, or enter /hooks in the CLI.")
                default:
                    integrationMessage = L("Integration settings saved.")
                }
            }
        } catch {
            integrationMessage = error.localizedDescription
            await readIntegrations()
        }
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
            message = L("Couldn’t load settings. %@", error.localizedDescription)
        }
    }

    func save() async {
        guard let saved, !busy, !updatingIntegrations else { return }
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
            if updated.disabledPresets != saved.disabledPresets { await refreshIntegrations() }
            message = L("Settings saved.")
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
    @ObservedObject private var login: LoginItem

    init(model: Model) {
        self.model = model
        self.login = model.loginItem
    }

    @StateObject private var settings = SettingsModel()
    @State private var toolsExpanded = false
    @State private var eventsExpanded = false
    @State private var confirmRemoval = false

    private let tools = [
        ("claude", "Claude Code"), ("codex", "Codex"), ("qoder", "Qoder"),
        ("qwenwork", L("QwenWork")), ("antigravity", "Antigravity"), ("workbuddy", "WorkBuddy CLI")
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
                    Text(L("Automatically detected tools"))
                    Spacer()
                    Text(L("%lld enabled", tools.filter { !settings.draft.disabled.contains($0.0) }.count))
                        .foregroundStyle(.secondary)
                    Image(systemName: toolsExpanded ? "chevron.down" : "chevron.right")
                        .font(.caption.weight(.semibold)).foregroundStyle(.secondary).frame(width: 12)
                }
                .frame(minHeight: 24).contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .accessibilityValue(toolsExpanded ? L("Expanded") : L("Collapsed"))
            if toolsExpanded {
                Text(L("When a tool is off, Ember skips its built-in session log rules and ignores its task events."))
                    .font(.callout).foregroundStyle(.secondary)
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

    private var loginRow: some View {
        VStack(alignment: .leading, spacing: 5) {
            switchRow(L("Open Ember at login"), value: Binding(
                get: { login.status == .enabled },
                set: { value in Task { await login.setEnabled(value) } }
            ))
            .disabled(!login.canToggle)
            .help(L("This opens the menu bar app. The background service starts separately."))

            switch login.status {
            case nil:
                Text(L("Move Ember to Applications to open it at login."))
                    .font(.callout).foregroundStyle(.secondary)
            case .requiresApproval:
                HStack {
                    Button(L("Allow Ember in Login Items…")) { SMAppService.openSystemSettingsLoginItems() }
                    Button(L("Remove Login Item")) { Task { await login.setEnabled(false) } }
                }
            default: EmptyView()
            }
            if !login.error.isEmpty { Text(login.error).foregroundStyle(.secondary) }
        }
        .disabled(model.busy || login.updating)
    }

    private var preferences: some View {
        VStack(alignment: .leading, spacing: 12) {
            loginRow
            Divider()
            if settings.saved != nil {
                if model.portable {
                    switchRow(L("Keep running with the lid closed"), value: $settings.draft.withLidClosed)
                    switchRow(L("Stay awake on battery"), value: $settings.draft.onBattery)
                }
                numberRow(L("Stay awake between tasks for"), value: $settings.draft.grace, unit: L("sec"))
                    .help(L("If the task stays idle this long, Ember lets macOS decide when your Mac sleeps."))
                if model.portable && settings.draft.onBattery {
                    Divider()
                    Text(L("Low battery protection")).font(.subheadline.weight(.semibold)).foregroundStyle(.secondary)
                    numberRow(L("Allow sleep below"), value: $settings.draft.threshold, unit: "%")
                    switchRow(L("Notify me when low battery protection starts"), value: $settings.draft.notify)
                }
                Divider()
                toolsList
                Divider()
                eventIntegrations
            } else if settings.busy {
                ProgressView(L("Loading settings…")).controlSize(.small)
            } else {
                Button(L("Reload settings")) { Task { await settings.load() } }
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
        DisclosureGroup(L("Notify Ember when tasks start and finish"), isExpanded: $eventsExpanded) {
            VStack(alignment: .leading, spacing: 8) {
                Text(L("Connected tools report task activity directly to Ember. Choose Connect to update a tool’s user configuration."))
                    .font(.callout).foregroundStyle(.secondary)
                ForEach(["Antigravity", "Codex", "Qoder"], id: \.self) { name in
                    let id = name.lowercased()
                    let state = settings.integrations[id]
                    let enabled = state?.preset_enabled ?? (settings.saved?.disabledPresets.contains(id) != true)
                    HStack {
                        Text(name)
                        Spacer()
                        if let state, state.installed != nil {
                            if let label = state.label(enabled: enabled, tool: id) {
                                Text(label).font(.caption).foregroundStyle(.secondary)
                            }
                            ForEach(state.availableActions, id: \.self) { action in
                                let button = Button(action.title) {
                                    Task { await settings.changeIntegration(id, action) }
                                }
                                .controlSize(.small)
                                .disabled(!action.isEnabled(presetEnabled: enabled, serviceCurrent: model.service == .current))
                                if action == .update {
                                    button.help(L("Move Ember’s hooks to a local Codex plugin."))
                                } else {
                                    button
                                }
                            }
                        } else if let error = state?.error {
                            Text(error).font(.caption).foregroundStyle(.secondary)
                        } else {
                            Text(settings.updatingIntegrations ? L("Loading…") : L("Unknown status")).foregroundStyle(.secondary)
                        }
                    }
                    if enabled, let warning = state?.warning {
                        Text(warning).font(.callout).textSelection(.enabled)
                    }
                }
                if model.service != .current { Text(L("Enable or update Ember’s background service to connect a tool.")).font(.callout) }
                Button(L("Refresh status")) { Task { await settings.refreshIntegrations() } }
                    .controlSize(.small)
                    .help(L("Check the current configuration without changing any hooks or approvals."))
                if !settings.integrationMessage.isEmpty { Text(settings.integrationMessage).font(.callout).textSelection(.enabled) }
            }
            .padding(.top, 6)
            .disabled(settings.updatingIntegrations)
            .task { if !model.reviewCodex { await settings.refreshIntegrations() } }
        }
    }

    var body: some View {
        let availableHeight = min(520, max(180, (NSScreen.main?.visibleFrame.height ?? 700) - 120))
        VStack(spacing: 0) {
            ScrollViewReader { reader in
                ViewThatFits(in: .vertical) {
                    preferences.fixedSize(horizontal: false, vertical: true)
                    ScrollView { preferences }.frame(height: availableHeight)
                }
                .task(id: model.reviewCodex && settings.saved != nil) {
                    guard model.reviewCodex, settings.saved != nil else { return }
                    eventsExpanded = true
                    await settings.refreshIntegrations()
                    reader.scrollTo("Codex", anchor: .center)
                    model.reviewCodex = false
                }
            }
            .frame(maxHeight: availableHeight)
            Divider()
            HStack {
                if let state = model.service, state != .absent {
                    Menu(L("Background service")) {
                        Button(L("Remove background service…"), role: .destructive) { confirmRemoval = true }
                    }
                    .menuStyle(.borderlessButton).fixedSize().disabled(model.busy || login.updating)
                }
                Spacer()
                Button(L("Save settings")) { Task { await settings.save() } }
                    .disabled(!settings.dirty || settings.busy || settings.updatingIntegrations)
            }.padding(.horizontal, 20).padding(.vertical, 10)
        }
        .frame(width: 416)
        .fixedSize(horizontal: false, vertical: true)
        .background(SettingsWindowFocus().frame(width: 0, height: 0).accessibilityHidden(true))
        .onAppear { login.refresh() }
        .onReceive(NotificationCenter.default.publisher(for: NSApplication.didBecomeActiveNotification)) { _ in
            login.refresh()
        }
        .task { await settings.load() }
        .task(id: eventsExpanded) {
            if eventsExpanded { await settings.observeCodexApprovals() }
        }
        .alert(L("Remove background service?"), isPresented: $confirmRemoval) {
            Button(L("Cancel"), role: .cancel) {}
            Button(L("Remove"), role: .destructive) { model.changeService(remove: true) }
        } message: { Text(L("Ember will stop keeping your Mac awake and opening at login. Your other settings will be kept.")) }
    }
}
