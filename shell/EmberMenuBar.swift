import AppKit
import Combine
import SwiftUI

@main
@MainActor
final class EmberMenuBar: NSObject, NSApplicationDelegate, NSWindowDelegate, NSPopoverDelegate, NSMenuItemValidation {
    private let model = Model()
    private let popover = NSPopover()
    private var item: NSStatusItem?
    private var settingsWindow: NSWindow?
    private var observation: AnyCancellable?
    private var iconName: String?
    private var clickMonitors: [Any] = []

    static func main() {
        let app = NSApplication.shared
        let delegate = EmberMenuBar()
        app.delegate = delegate
        app.setActivationPolicy(.accessory)
        withExtendedLifetime(delegate) { app.run() }
    }

    func applicationDidFinishLaunching(_ notification: Notification) {
        let status = NSStatusBar.system.statusItem(withLength: NSStatusItem.squareLength)
        item = status
        guard let button = status.button else { return }
        button.setAccessibilityLabel("Ember")
        let release = Bundle.main.object(forInfoDictionaryKey: "EmberReleaseName") as? String
        button.toolTip = release.map { "Ember " + $0 } ?? "Ember"
        button.target = self
        button.action = #selector(statusClicked(_:))
        button.sendAction(on: [.leftMouseUp, .rightMouseUp])

        updateIcon()
        observation = model.objectWillChange.receive(on: RunLoop.main).sink { [weak self] _ in self?.updateIcon() }
        popover.behavior = .transient
        popover.animates = false
        popover.delegate = self
        let panel = NSHostingController(rootView: MenuPanel(model: model) { [weak self] in
            self?.openSettings()
        })
        // Let the popover follow the SwiftUI content's preferred size as live status changes.
        panel.sizingOptions = [.preferredContentSize]
        popover.contentViewController = panel
        installMainMenu()
    }

    private func updateIcon() {
        guard let button = item?.button, iconName != model.icon else { return }
        iconName = model.icon
        let image = NSImage(systemSymbolName: model.icon, accessibilityDescription: "Ember")
        image?.isTemplate = true
        button.image = image
    }

    func popoverWillShow(_ notification: Notification) { model.showMenu(true) }
    func popoverDidShow(_ notification: Notification) {
        // A status item can show its popover while another app keeps keyboard focus.
        // Observe mouse-down only while it is visible and let the target handle the click.
        let clicks: NSEvent.EventTypeMask = [.leftMouseDown, .rightMouseDown, .otherMouseDown]
        if let monitor = NSEvent.addGlobalMonitorForEvents(matching: clicks, handler: { [weak self] _ in
            self?.popover.close()
        }) {
            clickMonitors.append(monitor)
        }
        if let monitor = NSEvent.addLocalMonitorForEvents(matching: clicks, handler: { [weak self] event in
            guard let self, let target = event.window, target !== self.item?.button?.window else { return event }
            // Controls and any child windows opened by the popover belong to the panel.
            var window: NSWindow? = target
            while let current = window {
                if current === self.popover.contentViewController?.view.window { return event }
                window = current.parent
            }
            self.popover.close()
            return event
        }) {
            clickMonitors.append(monitor)
        }
    }

    func popoverWillClose(_ notification: Notification) {
        clickMonitors.forEach(NSEvent.removeMonitor)
        clickMonitors.removeAll()
    }

    func popoverDidClose(_ notification: Notification) { model.showMenu(false) }

    @objc private func statusClicked(_ button: NSStatusBarButton) {
        let event = NSApp.currentEvent
        if event?.type == .rightMouseUp || (event?.type == .leftMouseUp && event?.modifierFlags.contains(.control) == true) {
            popover.close()
            let menu = NSMenu()
            menu.addItem(settingsItem())
            menu.addItem(.separator())
            menu.addItem(quitItem())
            // Let the status item anchor its pull-down menu on the current screen.
            // Restore the button action after tracking so left click opens the panel.
            guard let item else { return }
            item.menu = menu
            button.performClick(nil)
            item.menu = nil
        } else if popover.isShown {
            popover.close()
        } else {
            popover.show(relativeTo: button.bounds, of: button, preferredEdge: .minY)
        }
    }

    private func settingsItem() -> NSMenuItem {
        let command = NSMenuItem(title: "设置…", action: #selector(openSettings), keyEquivalent: ",")
        command.target = self
        return command
    }

    private func quitItem() -> NSMenuItem {
        let command = NSMenuItem(title: "退出菜单栏", action: #selector(quitMenuBar), keyEquivalent: "q")
        command.target = self
        command.toolTip = "后台服务将继续运行"
        return command
    }

    @objc private func openSettings() {
        popover.close()
        NSApp.activate(ignoringOtherApps: true)
        if let settingsWindow {
            settingsWindow.makeKeyAndOrderFront(nil)
            return
        }
        let host = NSHostingController(rootView: SettingsView(model: model))
        let window = NSWindow(contentViewController: host)
        window.title = "Ember 设置"
        window.styleMask = [.titled, .closable, .miniaturizable]
        window.isReleasedWhenClosed = false
        window.delegate = self
        window.center()
        settingsWindow = window
        window.makeKeyAndOrderFront(nil)
        window.makeFirstResponder(nil)
    }

    func windowWillClose(_ notification: Notification) {
        if notification.object as? NSWindow === settingsWindow { settingsWindow = nil }
    }

    @objc private func quitMenuBar() {
        if !model.busy { NSApp.terminate(nil) }
    }

    func validateMenuItem(_ menuItem: NSMenuItem) -> Bool {
        menuItem.action != #selector(quitMenuBar) || !model.busy
    }

    func applicationShouldTerminateAfterLastWindowClosed(_ sender: NSApplication) -> Bool { false }

    private func installMainMenu() {
        let main = NSMenu()
        let appMenu = NSMenu()
        appMenu.addItem(settingsItem())
        appMenu.addItem(.separator())
        appMenu.addItem(quitItem())
        main.addItem(withTitle: "Ember", action: nil, keyEquivalent: "").submenu = appMenu

        // Provide the standard responder-chain shortcuts for the settings text fields.
        let edit = NSMenu(title: "编辑")
        for (title, action, key) in [("撤销", "undo:", "z"), ("重做", "redo:", "Z"), ("剪切", "cut:", "x"),
                                     ("复制", "copy:", "c"), ("粘贴", "paste:", "v"), ("全选", "selectAll:", "a")] {
            edit.addItem(withTitle: title, action: NSSelectorFromString(action), keyEquivalent: key)
        }
        main.addItem(withTitle: "编辑", action: nil, keyEquivalent: "").submenu = edit
        NSApp.mainMenu = main
    }
}
