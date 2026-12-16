// Why this file is Swift: it asks macOS for administrator rights
// (NSAppleScript), which has no C interface. It runs `launchctl` and
// `tresse-ctl`, nothing else; the tunnel is the Rust daemon.

import Foundation

struct Link: Identifiable, Equatable {
    let name: String
    let on: Bool
    let path: String
    var id: String { name }
}

@MainActor
final class DaemonController: ObservableObject {
    static let systemConfig = "/usr/local/etc/tresse/client.toml"
    private static let label = "dev.tresse.client"
    private static let plist = "/Library/LaunchDaemons/dev.tresse.client.plist"
    private static let socket = "/var/run/tresse-client.sock"

    @Published var config: String
    @Published var running = false
    @Published var busy = false
    @Published var status = ""
    /// The uplinks tresse knows, from `tresse-ctl paths`: name, switched on, path id.
    @Published var links: [Link] = []
    @Published var error: String?

    private let userConfig: URL
    private var timer: Timer?

    init() {
        let dir = FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask)[0]
            .appendingPathComponent("Tresse")
        try? FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        userConfig = dir.appendingPathComponent("client.toml")
        config = (try? String(contentsOf: userConfig)) ?? ""
        timer = Timer.scheduledTimer(withTimeInterval: 2, repeats: true) { [weak self] _ in
            Task { @MainActor in self?.refresh() }
        }
        refresh()
    }

    func refresh() {
        let out = Self.run("/usr/local/bin/tresse-ctl", ["-s", Self.socket, "status"])
        running = out.code == 0 && !out.text.isEmpty
        status = running ? out.text : ""
        links = running
            ? Self.run("/usr/local/bin/tresse-ctl", ["-s", Self.socket, "paths"]).text
                .split(separator: "\n")
                .compactMap { line -> Link? in
                    let f = line.split(separator: " ")
                    guard f.count == 3 else { return nil }
                    return Link(name: String(f[0]), on: f[1] == "on", path: String(f[2]))
                }
            : []
    }

    /// Pool or release one uplink; the daemon applies it within a second and
    /// remembers it, also when the uplink is unplugged and plugged again.
    func setLink(_ name: String, on: Bool) {
        _ = Self.run("/usr/local/bin/tresse-ctl", ["-s", Self.socket, on ? "enable" : "disable", name])
        refresh()
    }

    func start() {
        busy = true
        error = nil
        do { try config.write(to: userConfig, atomically: true, encoding: .utf8) } catch {
            self.error = "\(error)"; busy = false; return
        }
        let script = """
        mkdir -p /usr/local/etc/tresse && \
        install -m 600 \(quoted(userConfig.path)) \(Self.systemConfig) && \
        (launchctl bootout system/\(Self.label) 2>/dev/null; true) && \
        launchctl bootstrap system \(Self.plist) && \
        launchctl kickstart -k system/\(Self.label)
        """
        privileged(script)
    }

    func stop() {
        busy = true
        error = nil
        privileged("launchctl bootout system/\(Self.label)")
    }

    private func privileged(_ shell: String) {
        let source = "do shell script \"\(shell.replacingOccurrences(of: "\\", with: "\\\\").replacingOccurrences(of: "\"", with: "\\\""))\" with administrator privileges"
        DispatchQueue.global().async {
            var info: NSDictionary?
            NSAppleScript(source: source)?.executeAndReturnError(&info)
            let message = info?[NSAppleScript.errorMessage] as? String
            Task { @MainActor in
                self.busy = false
                self.error = message
                try? await Task.sleep(nanoseconds: 1_500_000_000)
                self.refresh()
            }
        }
    }

    private func quoted(_ s: String) -> String { "'" + s.replacingOccurrences(of: "'", with: "'\\''") + "'" }

    private nonisolated static func run(_ path: String, _ args: [String]) -> (code: Int32, text: String) {
        let p = Process()
        p.executableURL = URL(fileURLWithPath: path)
        p.arguments = args
        let pipe = Pipe()
        p.standardOutput = pipe
        p.standardError = Pipe()
        do { try p.run() } catch { return (-1, "") }
        let data = pipe.fileHandleForReading.readDataToEndOfFile()
        p.waitUntilExit()
        return (p.terminationStatus, String(decoding: data, as: UTF8.self))
    }
}
