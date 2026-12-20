import Foundation
import ServiceManagement
import Combine

protocol LoginItemService {
    var status: SMAppService.Status { get }
    func register() throws
    func unregister() async throws
}

extension SMAppService: LoginItemService {}

/// The menu bar app is independent of the background service's launch jobs.
/// Always read back the system setting, including changes made outside Ember.
@MainActor
final class LoginItem: ObservableObject {
    @Published private(set) var status: SMAppService.Status?
    @Published private(set) var updating = false
    @Published private(set) var error = ""

    private let service: LoginItemService
    let installed: Bool

    init(service: LoginItemService = SMAppService.mainApp, bundle: URL = Bundle.main.bundleURL) {
        self.service = service
        let path = bundle.resolvingSymlinksInPath().path
        let applications = FileManager.default.urls(for: .applicationDirectory, in: [.localDomainMask, .userDomainMask])
        installed = applications.contains { path.hasPrefix($0.resolvingSymlinksInPath().path + "/") }
        refresh()
    }

    // macOS can return .notFound until the first registration.
    var canToggle: Bool {
        status != nil && status != .requiresApproval && !updating
    }

    func refresh() {
        status = installed ? service.status : nil
    }

    func setEnabled(_ enabled: Bool) async {
        guard installed, !updating else { return }
        updating = true
        error = ""
        defer {
            refresh()
            updating = false
        }
        do {
            switch (enabled, service.status) {
            case (true, .notRegistered), (true, .notFound): try service.register()
            case (false, .enabled), (false, .requiresApproval): try await service.unregister()
            default: break
            }
        } catch {
            self.error = L("Couldn’t update the login item. %@", error.localizedDescription)
        }
    }
}
