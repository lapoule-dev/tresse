// Why this file is Swift: a menu bar item is an AppKit/SwiftUI feature with
// no C interface. It holds no network logic: the switch starts and stops the
// `tresse-client` daemon (a launchd job, Rust), and what it shows is what
// `tresse-ctl paths` reports.

import SwiftUI
import AppKit

@main
struct TresseApp: App {
    @StateObject private var daemon = DaemonController()

    var body: some Scene {
        MenuBarExtra {
            MenuView(daemon: daemon)
        } label: {
            Image(systemName: daemon.running ? "point.3.filled.connected.trianglepath.dotted" : "point.3.connected.trianglepath.dotted")
        }
        .menuBarExtraStyle(.window)
    }
}

struct MenuView: View {
    @ObservedObject var daemon: DaemonController
    @State private var showSettings = false

    private var active: [Link] { daemon.links.filter { $0.on && $0.state == "Active" } }

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            header
            if let error = daemon.error {
                Text(error).font(.caption).foregroundColor(.red)
            }
            if !daemon.settings.isComplete && !showSettings {
                setupCard
            }
            if daemon.running {
                linksSection
            }
            Divider()
            HStack {
                Button(showSettings ? "Done" : "Server & keys…") { showSettings.toggle() }
                Spacer()
                Button("Quit") { NSApplication.shared.terminate(nil) }
            }
            if showSettings { SettingsForm(daemon: daemon) }
        }
        .padding(14)
        .frame(width: 400)
    }

    private var header: some View {
        HStack(alignment: .center) {
            VStack(alignment: .leading, spacing: 2) {
                Text("Tresse").font(.headline)
                Text(summary).font(.caption).foregroundColor(.secondary)
            }
            Spacer()
            Toggle("", isOn: Binding(
                get: { daemon.running },
                set: { $0 ? daemon.start() : daemon.stop() }
            ))
            .toggleStyle(.switch)
            .labelsHidden()
            .disabled(daemon.busy || !daemon.settings.isComplete)
        }
    }

    private var summary: String {
        if daemon.busy { return "Working…" }
        if !daemon.running { return daemon.settings.isComplete ? "Off" : "Not set up" }
        switch active.count {
        case 0: return "Connecting…"
        case 1: return "Connected over 1 link · \(daemon.settings.server)"
        default: return "Connected over \(active.count) links · \(daemon.settings.server)"
        }
    }

    private var setupCard: some View {
        VStack(alignment: .leading, spacing: 6) {
            Text("Set up").font(.subheadline).bold()
            Text("Enter your server's address and key under “Server & keys…”, then add this Mac to the server.")
                .font(.caption).foregroundColor(.secondary)
        }
        .padding(10)
        .background(RoundedRectangle(cornerRadius: 8).fill(Color.orange.opacity(0.12)))
    }

    private var linksSection: some View {
        VStack(alignment: .leading, spacing: 6) {
            Text("Links").font(.subheadline).bold()
            if daemon.links.isEmpty {
                Text("No link found. Wi-Fi, Ethernet and phones plugged in over USB-C are added by themselves.")
                    .font(.caption).foregroundColor(.secondary)
            }
            ForEach(daemon.links) { link in LinkRow(link: link, daemon: daemon) }
        }
    }
}

struct LinkRow: View {
    let link: Link
    @ObservedObject var daemon: DaemonController

    private var icon: String {
        switch link.kind {
        case "wifi": return "wifi"
        case "phone": return "iphone"
        case "cellular": return "antenna.radiowaves.left.and.right"
        case "ethernet": return "cable.connector"
        default: return "network"
        }
    }

    private var badge: (String, Color) {
        if !link.on { return (link.note == "unplugged" ? "Off · unplugged" : "Off", .gray) }
        if link.note == "retrying" { return ("No answer, retrying", .orange) }
        switch link.state {
        case "Active": return ("Active", .green)
        case "Probing": return ("Testing…", .orange)
        case "Suspect": return ("Unstable", .orange)
        case "Closed": return ("No answer", .red)
        default: return ("Waiting", .gray)
        }
    }

    var body: some View {
        HStack(spacing: 10) {
            Image(systemName: icon).frame(width: 22).foregroundColor(link.on ? .accentColor : .secondary)
            VStack(alignment: .leading, spacing: 1) {
                Text(link.label.isEmpty ? link.name : link.label)
                Text(detail).font(.caption).foregroundColor(.secondary)
            }
            Spacer()
            VStack(alignment: .trailing, spacing: 1) {
                HStack(spacing: 4) {
                    Circle().fill(badge.1).frame(width: 7, height: 7)
                    Text(badge.0).font(.caption)
                }
                if link.state == "Active" && link.on {
                    Text(String(format: "%.0f ms · %d%% loss", link.rttMs, link.lossPct))
                        .font(.caption2).foregroundColor(.secondary)
                }
            }
            Toggle("", isOn: Binding(
                get: { link.on },
                set: { daemon.setLink(link.name, on: $0) }
            ))
            .toggleStyle(.switch).labelsHidden().controlSize(.small)
        }
    }

    private var detail: String {
        link.address.isEmpty ? link.name : "\(link.name) · \(link.address) via \(link.router)"
    }
}

struct SettingsForm: View {
    @ObservedObject var daemon: DaemonController
    @State private var advanced = false

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            field("Server", "203.0.113.10:51820", $daemon.settings.server)
            field("Server key", "64 hex digits (tresse-pop pubkey)", $daemon.settings.serverKey)
            field("This Mac in the tunnel", "10.77.0.2", $daemon.settings.tunnelAddress)
            field("…and in IPv6", "fd77::2", $daemon.settings.tunnelAddress6)
            Toggle("Send all traffic through the server", isOn: $daemon.settings.routeAll)

            Divider()
            Text("This Mac's key").font(.subheadline).bold()
            Text(daemon.settings.publicKey).font(.system(.caption, design: .monospaced)).textSelection(.enabled)
            HStack {
                Button("Copy for the server") { copy(daemon.settings.deviceSnippet) }
                Button("New key") { daemon.generateKeys() }
            }
            Text("Paste what it copies into the server's configuration, then restart the server.")
                .font(.caption2).foregroundColor(.secondary)

            Divider()
            Button(advanced ? "Hide configuration file" : "Configuration file") { advanced.toggle() }
            if advanced {
                Text(daemon.settings.toml.replacingOccurrences(
                    of: daemon.settings.privateKey, with: "…"))
                    .font(.system(.caption2, design: .monospaced)).textSelection(.enabled)
            }
        }
        .onChange(of: daemon.settings) { _ in daemon.save() }
    }

    private func field(_ title: String, _ hint: String, _ text: Binding<String>) -> some View {
        VStack(alignment: .leading, spacing: 2) {
            Text(title).font(.caption).foregroundColor(.secondary)
            TextField(hint, text: text).textFieldStyle(.roundedBorder)
        }
    }

    private func copy(_ s: String) {
        NSPasteboard.general.clearContents()
        NSPasteboard.general.setString(s, forType: .string)
    }
}
