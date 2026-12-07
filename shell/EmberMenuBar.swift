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
    private var dismissalMonitors: [Any] = []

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
        button.setAccessibilityLabel(L("Ember menu bar"))
        let release = Bundle.main.object(forInfoDictionaryKey: "EmberReleaseName") as? String
        button.toolTip = release.map { L("Ember %@", $0) } ?? "Ember"
        button.target = self
        button.action = #selector(statusClicked(_:))
        button.sendAction(on: [.leftMouseUp, .rightMouseUp])

        updateIcon()
        observation = model.objectWillChange.receive(on: RunLoop.main).sink { [weak self] _ in self?.updateIcon() }
        // The button toggles on mouse-up. Keep AppKit from dismissing on the preceding mouse-down.
        popover.behavior = .applicationDefined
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
        let image = NSImage(systemSymbolName: model.icon, accessibilityDescription: L("Ember menu bar"))
        image?.isTemplate = true
        button.image = image
    }

    func popoverWillShow(_ notification: Notification) { model.showMenu(true) }
    func popoverDidShow(_ notification: Notification) {
        // A status item can show its popover while another app keeps keyboard focus.
        let clicks: NSEvent.EventTypeMask = [.leftMouseDown, .rightMouseDown, .otherMouseDown]
        if let monitor = NSEvent.addGlobalMonitorForEvents(matching: clicks, handler: { [weak self] event in
            self?.dismissForOutsideClick(event)
        }) {
            dismissalMonitors.append(monitor)
        }
        if let monitor = NSEvent.addLocalMonitorForEvents(matching: clicks.union(.keyDown), handler: { [weak self] event in
            if event.type == .keyDown {
                guard event.keyCode == 53 else { return event }
                self?.popover.close()
                return nil
            }
            self?.dismissForOutsideClick(event)
            return event
        }) {
            dismissalMonitors.append(monitor)
        }
    }

    func dismissForOutsideClick(_ event: NSEvent) {
        let target = event.window
        // Menu-bar tracking can forward the button gesture after a monitor has seen its press.
        // Global events have no local window. Their Quartz position uses AppKit coordinates when unflipped.
        let point = target?.convertPoint(toScreen: event.locationInWindow)
            ?? event.cgEvent?.unflippedLocation ?? event.locationInWindow
        if let button = item?.button, let window = button.window,
           window.convertToScreen(button.convert(button.bounds, to: nil)).contains(point) { return }

        var window = target
        while let current = window {
            if current === popover.contentViewController?.view.window { return }
            window = current.parent
        }
        popover.close()
    }

    func popoverWillClose(_ notification: Notification) {
        dismissalMonitors.forEach(NSEvent.removeMonitor)
        dismissalMonitors.removeAll()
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
        let command = NSMenuItem(title: L("Settings…"), action: #selector(openSettings), keyEquivalent: ",")
        command.target = self
        return command
    }

    private func quitItem() -> NSMenuItem {
        let command = NSMenuItem(title: L("Quit Menu Bar"), action: #selector(quitMenuBar), keyEquivalent: "q")
        command.target = self
        command.toolTip = L("The background service will keep running.")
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
        window.title = L("Ember Settings")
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
        let edit = NSMenu(title: L("Edit"))
        for (title, action, key) in [(L("Undo"), "undo:", "z"), (L("Redo"), "redo:", "Z"), (L("Cut"), "cut:", "x"),
                                     (L("Copy"), "copy:", "c"), (L("Paste"), "paste:", "v"), (L("Select All"), "selectAll:", "a")] {
            edit.addItem(withTitle: title, action: NSSelectorFromString(action), keyEquivalent: key)
        }
        main.addItem(withTitle: L("Edit"), action: nil, keyEquivalent: "").submenu = edit
        NSApp.mainMenu = main
    }
}
