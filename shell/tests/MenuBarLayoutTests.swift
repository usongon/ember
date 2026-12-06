import AppKit
import SwiftUI

// Stand in for the installer so this process cannot touch the installed services.
enum EmberService {
    enum State { case absent, current, needsUpdate, needsRepair }
    enum Failure: Error { case cancelled }
    static func install() throws { throw Failure.cancelled }
    static func uninstall() throws { throw Failure.cancelled }
    static func inspect() -> State {
        setFixture("grace")
        Task { @MainActor in await MenuBarLayoutTests().run() }
        return .current
    }
}

private func setFixture(_ status: String, agents: Int = 0) {
    let rows: [[String: Any]] = (0..<agents).map { ["name": "Tool \($0)", "sessions": 1] }
    let snapshot: [String: Any] = [
        "status": status, "hold": status != "idle", "idle_protected": status != "idle",
        "manual": "auto", "agents": rows, "desired_disablesleep": false, "daemon_version": "0.0.1",
        "helper": ["connected": true, "version": "0.0.1", "actual": false] as [String: Any],
        "battery": ["present": false]
    ]
    let file = Bundle.main.resourceURL!.appendingPathComponent("status.json")
    try! JSONSerialization.data(withJSONObject: snapshot).write(to: file, options: .atomic)
}

private final class ClickProbe: NSView {
    private(set) var receivedClick = false
    override func acceptsFirstMouse(for event: NSEvent?) -> Bool { true }
    override func mouseDown(with event: NSEvent) { receivedClick = true }
}

@MainActor private final class MenuBarLayoutTests: NSObject {
    private var popover: NSPopover?
    private var shortcutMenus = 0

    private func require(_ condition: Bool, _ message: String) {
        if !condition { print("FAIL: \(message)"); exit(1) }
    }

    private func wait(for description: String, until condition: () -> Bool) async {
        let deadline = ProcessInfo.processInfo.systemUptime + 5
        while !condition() {
            require(ProcessInfo.processInfo.systemUptime < deadline, "timed out waiting for \(description)")
            try? await Task.sleep(nanoseconds: 20_000_000)
        }
    }

    private func statusButton(in view: NSView) -> NSStatusBarButton? {
        if let button = view as? NSStatusBarButton { return button }
        for child in view.subviews {
            if let button = statusButton(in: child) { return button }
        }
        return nil
    }

    private var button: NSStatusBarButton? {
        for window in NSApp.windows {
            if let view = window.contentView, let button = statusButton(in: view) { return button }
        }
        return nil
    }

    private func click(in view: NSView? = nil, at location: NSPoint? = nil, right: Bool = false, control: Bool = false) {
        let target = view ?? button!
        let point = target.convert(location ?? NSPoint(x: target.bounds.midX, y: target.bounds.midY), to: nil)
        let types: [NSEvent.EventType] = right ? [.rightMouseDown, .rightMouseUp] : [.leftMouseDown, .leftMouseUp]
        for type in types {
            let event = NSEvent.mouseEvent(with: type, location: point, modifierFlags: control ? [.control] : [],
                timestamp: ProcessInfo.processInfo.systemUptime, windowNumber: target.window!.windowNumber,
                context: nil, eventNumber: 1, clickCount: 1, pressure: 1)!
            NSApp.postEvent(event, atStart: false)
        }
    }

    @objc private func panelShown(_ note: Notification) { popover = note.object as? NSPopover }

    private func checkLayout(_ state: String) {
        let panel = popover!, view = panel.contentViewController!.view, window = view.window!
        let button = button!, anchor = button.window!.convertToScreen(button.convert(button.bounds, to: nil))
        let content = window.convertToScreen(view.convert(view.bounds, to: nil))
        // Allow for AppKit window chrome. The arrow must stay at the button as content grows or shrinks.
        let gap = anchor.minY - window.frame.maxY
        print("\(state): icon-to-panel gap \(gap), content \(content.height), popover \(panel.contentSize.height)")
        require(abs(gap) <= 8 && (window.frame.minX...window.frame.maxX).contains(anchor.midX), "\(state): detached from icon")
        require(window.frame.insetBy(dx: -1, dy: -1).contains(content), "\(state): clipped panel content")
        require(abs(content.height - panel.contentSize.height) <= 1, "\(state): stale popover size")
        require(abs(content.height - view.fittingSize.height) <= 1, "\(state): panel too small for its rows")
    }

    @objc private func shortcutOpened(_ note: Notification) {
        guard let menu = note.object as? NSMenu, menu.items.contains(where: { $0.title == "退出菜单栏" }) else { return }
        // AppKit tracks menus in a nested run loop. Inspect the window after it appears.
        let timer = Timer(timeInterval: 0.15, target: self, selector: #selector(checkShortcut(_:)), userInfo: menu, repeats: false)
        RunLoop.main.add(timer, forMode: .common)
    }

    @objc private func checkShortcut(_ timer: Timer) {
        let menu = timer.userInfo as! NSMenu
        let button = button!, icon = button.window!.convertToScreen(button.convert(button.bounds, to: nil))
        let positioned = NSApp.windows.contains { w in
            w.isVisible && w !== button.window && abs(w.frame.width - menu.size.width) <= 8 &&
                abs(w.frame.height - menu.size.height) <= 8 && (w.frame.minX...w.frame.maxX).contains(icon.midX) &&
                (0...12).contains(icon.minY - w.frame.maxY)
        }
        require(positioned && menu.item(withTitle: "退出菜单栏")?.isEnabled == true, "shortcut menu misplaced or Quit unavailable")
        shortcutMenus += 1
        menu.cancelTracking()
    }

    private func checkSettingsIntegrations() async {
        let settings = SettingsModel()
        await settings.load()
        guard let saved = settings.saved else {
            require(false, "loading fixture settings: \(settings.message)")
            return
        }
        let original = PreferencesDraft(saved)
        settings.draft.grace = String(saved.graceSecs + 5)
        settings.draft.notify.toggle()
        let unsaved = settings.draft
        await settings.refreshIntegrations()
        for tool in ["antigravity", "codex", "qoder"] {
            require(settings.integrations[tool]?.installed == false, "initial \(tool) integration status")
            await settings.changeIntegration(tool, remove: false)
            require(settings.integrations[tool]?.installed == true, "install \(tool): \(settings.integrationMessage)")
            require(!settings.updatingIntegrations && !settings.integrationMessage.isEmpty, "install result missing")
            require(settings.draft == unsaved && settings.dirty, "install lost unsaved preferences")
            await settings.changeIntegration(tool, remove: true)
            require(settings.integrations[tool]?.installed == false, "remove \(tool): \(settings.integrationMessage)")
            require(settings.draft == unsaved && settings.dirty, "remove lost unsaved preferences")
        }
        let persisted = try? EmberCLI.preferences()
        require(persisted.map(PreferencesDraft.init) == original, "integration actions saved in-progress preferences")
        await settings.save()
        require(!settings.dirty && settings.saved.map(PreferencesDraft.init) == unsaved, "draft could not be saved afterwards")
        print("Settings model integration checks passed")
    }

    func run() async {
        let watchdog = Timer(timeInterval: 30, repeats: false) { _ in print("FAIL: menu test timed out"); exit(1) }
        RunLoop.main.add(watchdog, forMode: .common)
        NotificationCenter.default.addObserver(self, selector: #selector(panelShown(_:)), name: NSPopover.didShowNotification, object: nil)
        NotificationCenter.default.addObserver(self, selector: #selector(shortcutOpened(_:)), name: NSMenu.didBeginTrackingNotification, object: nil)
        await wait(for: "status button") { self.button != nil }
        // Start with cached grace, as when the user opens an already running app.
        try? await Task.sleep(nanoseconds: 700_000_000)
        click()
        await wait(for: "left panel") { self.popover?.isShown == true }
        let host = popover!.contentViewController as! NSHostingController<MenuPanel>
        let model = host.rootView.model
        checkLayout("waiting for refresh")
        await wait(for: "initial grace") { model.live?.status == "grace" }
        try? await Task.sleep(nanoseconds: 80_000_000)
        checkLayout("opening into grace")
        for (status, count) in [("holding", 6), ("idle", 0), ("grace", 0), ("holding", 2)] {
            setFixture(status, agents: count)
            model.refresh(force: true)
            await wait(for: status) { model.live?.status == status && model.live?.agents.count == count }
            try? await Task.sleep(nanoseconds: 80_000_000)
            checkLayout("\(status)/\(count)")
        }
        let fixture = Bundle.main.resourceURL!.appendingPathComponent("status.json")
        try! FileManager.default.removeItem(at: fixture)
        model.refresh(force: true)
        await wait(for: "backend offline") { model.live == nil && !model.checking }
        try? await Task.sleep(nanoseconds: 80_000_000)
        checkLayout("offline")
        setFixture("holding", agents: 2)
        click(right: true)
        await wait(for: "right menu") { self.shortcutMenus == 1 }
        // Let AppKit finish tracking and treat each click as a separate gesture.
        try? await Task.sleep(nanoseconds: UInt64(NSEvent.doubleClickInterval * 1_000_000_000))
        click(control: true)
        await wait(for: "Control-click menu") { self.shortcutMenus == 2 }
        try? await Task.sleep(nanoseconds: UInt64(NSEvent.doubleClickInterval * 1_000_000_000))
        click()
        await wait(for: "reopened panel") { self.popover?.isShown == true && model.live?.status == "holding" }
        try? await Task.sleep(nanoseconds: 80_000_000)
        checkLayout("reopened")
        let panelView = popover!.contentViewController!.view
        var insideMouseUp = false
        let probe = NSEvent.addLocalMonitorForEvents(matching: .leftMouseUp) { event in
            if event.window === panelView.window { insideMouseUp = true }
            return event
        }!
        click(in: panelView, at: NSPoint(x: 3, y: 3))
        await wait(for: "panel to receive inside click") { insideMouseUp }
        NSEvent.removeMonitor(probe)
        require(popover!.isShown, "a click inside the panel closed it")
        click()
        await wait(for: "second icon click to dismiss") { !self.popover!.isShown }
        click()
        await wait(for: "icon to reopen after toggling") { self.popover!.isShown }

        // This panel accepts clicks without taking focus, just like other menu bar utilities.
        let outside = NSPanel(contentRect: NSRect(x: 40, y: 80, width: 100, height: 50),
                              styleMask: [.borderless, .nonactivatingPanel], backing: .buffered, defer: false)
        outside.becomesKeyOnlyIfNeeded = true
        outside.isReleasedWhenClosed = false
        let destination = ClickProbe(frame: outside.contentView!.bounds)
        outside.contentView = destination
        outside.orderFrontRegardless()
        click(in: destination)
        await wait(for: "outside click to dismiss and reach its target") {
            !self.popover!.isShown && destination.receivedClick
        }
        outside.close()
        click()
        await wait(for: "panel before opening settings") { self.popover!.isShown }
        host.rootView.openSettings()
        await wait(for: "settings to replace panel") {
            !self.popover!.isShown && NSApp.windows.contains { $0.isVisible && $0.title == "Ember 设置" }
        }
        await checkSettingsIntegrations()
        print("Menu bar layout checks passed")
        exit(0)
    }
}
