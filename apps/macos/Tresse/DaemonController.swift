// Why this file is Swift: it asks macOS for administrator rights
// (NSAppleScript), which has no C interface. It runs `launchctl`,
// `tresse-client keygen` and `tresse-ctl`, nothing else; the tunnel is the
// Rust daemon.

import Foundation

/// One uplink, as `tresse-ctl paths` describes it.
struct Link: Identifiable, Equatable {
    let name: String        // en0
    let kind: String        // wifi, ethernet, phone, cellular, usb, unknown
    let label: String       // "Wi-Fi", "iPhone USB"
    let address: String
    let router: String
    let on: Bool
    let path: String        // path id, or "-"
    let state: String       // Active, Probing, Suspect, Closed, or "-"
    let rttMs: Double
    let lossPct: Int
    let kbps: Int
    let note: String        // "", "unplugged", "retrying"
    var id: String { name }

    init?(line: Substring) {
        let f = line.split(separator: "\t", omittingEmptySubsequences: false).map(String.init)
        guard f.count == 12 else { return nil }
        name = f[0]; kind = f[1]; label = f[2]; address = f[3]; router = f[4]
        on = f[5] == "on"; path = f[6]; state = f[7]
        rttMs = Double(f[8]) ?? 0; lossPct = Int(f[9]) ?? 0; kbps = Int(f[10]) ?? 0
        note = f[11]
    }
}

@MainActor
final class DaemonController: ObservableObject {
    static let systemConfig = "/usr/local/etc/tresse/client.toml"
    private static let label = "dev.tresse.client"
    private static let plist = "/Library/LaunchDaemons/dev.tresse.client.plist"
    private static let socket = "/var/run/tresse-client.sock"
    private static let ctl = "/usr/local/bin/tresse-ctl"

    @Published var settings = Settings()
    @Published var running = false
    @Published var busy = false
    @Published var links: [Link] = []
    @Published var error: String?

    private let dir: URL
    private var timer: Timer?

    init() {
        dir = FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask)[0]
            .appendingPathComponent("Tresse")
        try? FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        if let data = try? Data(contentsOf: dir.appendingPathComponent("settings.json")),
           let s = try? JSONDecoder().decode(Settings.self, from: data) {
            settings = s
        } else if let old = try? String(contentsOf: dir.appendingPathComponent("client.toml")) {
            settings = Settings.from(toml: old)   // a configuration from before this form
        }
        if settings.privateKey.isEmpty { generateKeys() }
        timer = Timer.scheduledTimer(withTimeInterval: 2, repeats: true) { [weak self] _ in
            Task { @MainActor in self?.refresh() }
        }
        refresh()
    }

    /// A new key pair for this Mac (`tresse-client keygen`).
    func generateKeys() {
        let out = Self.run("/usr/local/bin/tresse-client", ["keygen"]).text
        func field(_ k: String) -> String {
            out.split(separator: "\n").compactMap { l -> String? in
                let p = l.split(separator: "=", maxSplits: 1).map { $0.trimmingCharacters(in: .whitespaces) }
                return p.count == 2 && p[0] == k ? p[1].trimmingCharacters(in: CharacterSet(charactersIn: "\"")) : nil
            }.first ?? ""
        }
        settings.privateKey = field("private_key")
        settings.publicKey = field("public_key")
        save()
    }

    func save() {
        guard let data = try? JSONEncoder().encode(settings) else { return }
        let url = dir.appendingPathComponent("settings.json")
        try? data.write(to: url, options: .atomic)
        try? FileManager.default.setAttributes([.posixPermissions: 0o600], ofItemAtPath: url.path)
    }

    func refresh() {
        let out = Self.run(Self.ctl, ["-s", Self.socket, "paths"])
        running = out.code == 0
        links = running ? out.text.split(separator: "\n").compactMap(Link.init) : []
    }

    func start() {
        busy = true
        error = nil
        save()
        let file = dir.appendingPathComponent("client.toml")
        do { try settings.toml.write(to: file, atomically: true, encoding: .utf8) } catch {
            self.error = "\(error)"; busy = false; return
        }
        privileged("""
        mkdir -p /usr/local/etc/tresse && \
        install -m 600 \(quoted(file.path)) \(Self.systemConfig) && \
        (launchctl bootout system/\(Self.label) 2>/dev/null; true) && \
        launchctl bootstrap system \(Self.plist) && \
        launchctl kickstart -k system/\(Self.label)
        """)
    }

    func stop() {
        busy = true
        error = nil
        privileged("launchctl bootout system/\(Self.label)")
    }

    /// Pool or release one uplink; the daemon applies it within a second and
    /// remembers it, also when the uplink is unplugged and plugged again.
    func setLink(_ name: String, on: Bool) {
        _ = Self.run(Self.ctl, ["-s", Self.socket, on ? "enable" : "disable", name])
        refresh()
    }

    private func privileged(_ shell: String) {
        let escaped = shell.replacingOccurrences(of: "\\", with: "\\\\").replacingOccurrences(of: "\"", with: "\\\"")
        let source = "do shell script \"\(escaped)\" with administrator privileges"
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
