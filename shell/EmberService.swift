import Foundation
import CryptoKit

enum EmberService {
    enum State { case absent, current, reconnecting, needsUpdate, needsRepair }
    enum Failure: LocalizedError {
        case cancelled
        case operation(String)

        var errorDescription: String? {
            switch self {
            case .cancelled: return L("Administrator authorization was canceled.")
            case .operation(let message): return message
            }
        }
    }

    private static let agent = "com.usongon.ember"
    private static let helper = "com.usongon.ember.helper"
    private static let bin = "/usr/local/bin"
    private static let helperPath = "/Library/PrivilegedHelperTools/" + helper
    private static let helperPlist = "/Library/LaunchDaemons/" + helper + ".plist"
    private static let home = FileManager.default.homeDirectoryForCurrentUser.path
    private static let agentPlist = home + "/Library/LaunchAgents/" + agent + ".plist"
    private static let runtime = home + "/Library/Application Support/ember"
    private static let guiJob = "gui/\(getuid())/\(agent)"
    private static let systemJob = "system/" + helper
    private static let binaries = [
        "ember": bin + "/ember", "emberd": bin + "/emberd", "ember-helper": helperPath
    ]

    // The caller runs this off the main thread. The live CLI has its own IPC deadline.
    private static func run(_ path: String, _ arguments: [String]) throws -> (code: Int32, output: String) {
        let process = Process()
        let output = Pipe()
        process.executableURL = URL(fileURLWithPath: path)
        process.arguments = arguments
        process.standardOutput = output
        process.standardError = output
        try process.run()
        let data = output.fileHandleForReading.readDataToEndOfFile()
        process.waitUntilExit()
        return (process.terminationStatus, String(decoding: data, as: UTF8.self))
    }

    private static func job(_ target: String) -> String? {
        guard let result = try? run("/bin/launchctl", ["print", target]), result.code == 0 else { return nil }
        return result.output
    }

    private static func plistMatches(_ path: String, _ expected: [String: Any]) -> Bool {
        guard let data = FileManager.default.contents(atPath: path),
              let actual = try? PropertyListSerialization.propertyList(from: data, format: nil) as? NSDictionary
        else { return false }
        return actual.isEqual(to: expected)
    }

    private static func metadata(_ path: String) -> stat? {
        var info = stat()
        return lstat(path, &info) == 0 ? info : nil
    }

    private static func diskState() -> State {
        let paths = Array(binaries.values) + [agentPlist, helperPlist]
        let present = paths.compactMap { metadata($0) }
        if present.isEmpty {
            return job(guiJob) == nil && job(systemJob) == nil ? .absent : .needsRepair
        }
        for (name, path) in binaries {
            guard let info = metadata(path), (info.st_mode & S_IFMT) == S_IFREG else { continue }
            guard let data = try? Data(contentsOf: URL(fileURLWithPath: path), options: .mappedIfSafe) else {
                return .needsRepair
            }
            let hash = SHA256.hash(data: data).map { String(format: "%02x", $0) }.joined()
            guard hash == EmberPayload.sha256[name] else { return .needsUpdate }
        }

        guard present.count == paths.count,
              present.allSatisfy({ ($0.st_mode & S_IFMT) == S_IFREG }),
              [helperPath, helperPlist].allSatisfy({ path in
                  guard let info = metadata(path) else { return false }
                  return info.st_uid == 0 && (info.st_mode & 0o022) == 0
              }),
              binaries.values.allSatisfy(FileManager.default.isExecutableFile(atPath:))
        else { return .needsRepair }

        let agentOK = plistMatches(agentPlist, [
            "Label": agent, "ProgramArguments": [bin + "/emberd"], "RunAtLoad": true,
            "KeepAlive": true, "StandardErrorPath": runtime + "/emberd.log"
        ])
        let helperOK = plistMatches(helperPlist, [
            "Label": helper, "ProgramArguments": [
                helperPath, runtime + "/ember.sock", String(getuid()), EmberPayload.daemonCDHash
            ],
            "RunAtLoad": true, "KeepAlive": true
        ])
        return agentOK && helperOK ? .current : .needsUpdate
    }

    private struct LiveStatus: Decodable {
        struct Helper: Decodable {
            let connected: Bool
            let version: String?
            let build: Int?
            let actual: Bool?
            let last_error: String?
        }
        let daemon_version: String
        let daemon_build: Int?
        let desired_disablesleep: Bool
        let helper: Helper
    }

    private enum LiveIssue {
        case reconnecting
        case failure(String)

        var message: String {
            switch self {
            case .reconnecting: return L("The power helper is reconnecting.")
            case .failure(let message): return message
            }
        }
    }

    private static var backendBuild: Int? {
        (Bundle.main.object(forInfoDictionaryKey: "CFBundleVersion") as? String).flatMap(Int.init)
    }

    private static func liveProblem() -> LiveIssue? {
        for label in [guiJob, systemJob] {
            guard let description = job(label),
                  description.components(separatedBy: .newlines).contains(where: {
                      $0.trimmingCharacters(in: .whitespaces) == "state = running"
                  }) else { return .failure(L("launchd has not started %@.", label)) }
        }
        guard let version = Bundle.main.object(forInfoDictionaryKey: "CFBundleShortVersionString") as? String,
              let build = backendBuild,
              let cli = Bundle.main.resourceURL?.appendingPathComponent("bin/ember"),
              let response = try? run(cli.path, ["status", "--live", "--json"]),
              response.code == 0,
              let status = try? JSONDecoder().decode(LiveStatus.self, from: Data(response.output.utf8))
        else { return .failure(L("The daemon did not return a live status update.")) }
        guard status.daemon_version == version, status.daemon_build == build else {
            return .failure(L("The daemon is still running an older version."))
        }
        guard status.helper.connected else { return .reconnecting }
        guard status.helper.version == version, status.helper.build == build else {
            return .failure(L("The power helper is still running an older version."))
        }
        if status.helper.last_error != nil {
            return .failure(L("The power helper reported an error. Run ember doctor for details."))
        }
        guard status.helper.actual == status.desired_disablesleep else { return .failure(L("The power helper has not confirmed the current settings.")) }
        return nil
    }

    private static func waitForServices(seconds: TimeInterval) -> LiveIssue? {
        let deadline = ProcessInfo.processInfo.systemUptime + seconds
        while let problem = liveProblem() {
            if ProcessInfo.processInfo.systemUptime >= deadline { return problem }
            Thread.sleep(forTimeInterval: 0.5)
        }
        return nil
    }

    static func inspect() -> State {
        let disk = diskState()
        guard disk == .current else { return disk }
        switch waitForServices(seconds: 4) {
        case nil: return .current
        case .reconnecting: return .reconnecting
        case .failure: return .needsRepair
        }
    }

    static func install() throws {
        try authorize(script: "install-helper.sh")
        guard diskState() == .current else {
            throw Failure.operation(L("The installed background files do not match this version. Click Repair and check installation permissions."))
        }
        if let problem = waitForServices(seconds: 15) {
            throw Failure.operation(L("%@ Check Background Items in System Settings, then click Repair.", problem.message))
        }
    }

    static func uninstall() throws {
        try authorize(script: "uninstall-helper.sh")
        guard diskState() == .absent else {
            throw Failure.operation(L("Some Ember background files or services are still installed. Try removing them again."))
        }
    }

    private static func quote(_ text: String) -> String {
        "'" + text.replacingOccurrences(of: "'", with: "'\\''") + "'"
    }

    private static func authorize(script: String) throws {
        guard let resources = Bundle.main.resourceURL else { throw Failure.operation(L("Ember’s installation resources could not be found.")) }
        let payloads = ["install-helper.sh", "uninstall-helper.sh", "ember", "emberd", "ember-helper"]
        guard let version = Bundle.main.object(forInfoDictionaryKey: "CFBundleShortVersionString") as? String,
              let build = backendBuild else {
            throw Failure.operation(L("The app is missing the background service version. Copy Ember.app again."))
        }
        var arguments = [resources.path, String(getuid()), script, version, String(build), EmberLocalization.language]
        for name in payloads {
            guard let hash = EmberPayload.sha256[name], hash.count == 64, hash.allSatisfy(\.isHexDigit) else {
                throw Failure.operation(L("The app is missing the checksum for %@. Copy Ember.app again.", name))
            }
            arguments += [hash, L("Checksum verification failed for %@. Copy Ember.app again.", name)]
        }

        // Read bundle files as the login user, then authenticate the copies inside a private,
        // root-owned directory against digests embedded in the running GUI at build time.
        let bootstrap = #"""
        set -eu
        umask 077
        stage=$(/usr/bin/mktemp -d /private/tmp/com.usongon.ember.XXXXXXXX)
        trap '/bin/rm -rf "$stage"' EXIT
        resources=$1
        uid=$2
        script=$3
        version=$4
        build=$5
        export EMBER_UI_LANGUAGE="$6"
        shift 6
        for name in install-helper.sh uninstall-helper.sh ember emberd ember-helper; do
            case "$name" in *.sh) path="$resources/$name";; *) path="$resources/bin/$name";; esac
            /usr/bin/sudo -n -H -u "#$uid" /bin/cat "$path" > "$stage/$name"
            digest=$(/usr/bin/shasum -a 256 "$stage/$name")
            if [ "${digest%% *}" != "$1" ]; then
                printf '%s\n' "$2" >&2
                exit 1
            fi
            shift 2
        done
        /bin/chmod 711 "$stage"
        /bin/chmod 755 "$stage/ember" "$stage/emberd"
        /bin/bash "$stage/$script" "$uid" "$version" "$build"
        """#
        let command = "/usr/bin/env -i PATH=/usr/bin:/bin:/usr/sbin:/sbin /bin/bash -c " +
            ([bootstrap, "ember"] + arguments).map(quote).joined(separator: " ")
        let appleScript = """
        on run argv
            do shell script (item 1 of argv) with administrator privileges
        end run
        """
        let result = try run("/usr/bin/osascript", ["-e", appleScript, command])
        guard result.code != 0 else { return }
        if result.output.contains("(-128)") { throw Failure.cancelled }
        let detail = result.output.trimmingCharacters(in: .whitespacesAndNewlines)
        throw Failure.operation(detail.isEmpty ? L("The background service operation failed. Please try again.") : detail)
    }
}
