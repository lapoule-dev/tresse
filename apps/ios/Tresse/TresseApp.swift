// Why this file is Swift: an iOS app's entry point and its views are
// SwiftUI. Display and input only: one switch, the configuration text and
// the state the Rust tunnel reports.

import NetworkExtension
import SwiftUI

@main
struct TresseApp: App {
    @StateObject private var tunnel = TunnelController()

    var body: some Scene {
        WindowGroup {
            ContentView()
                .environmentObject(tunnel)
                .task { await tunnel.load() }
        }
    }
}

struct ContentView: View {
    @EnvironmentObject private var tunnel: TunnelController

    private var isOn: Bool {
        [.connected, .connecting, .reasserting].contains(tunnel.connection)
    }

    var body: some View {
        NavigationStack {
            Form {
                Section {
                    Toggle("Tunnel", isOn: Binding(
                        get: { isOn },
                        set: { on in
                            if on { Task { await tunnel.start() } } else { tunnel.stop() }
                        }))
                    if let s = tunnel.status {
                        LabeledContent("State", value: s.state)
                        if let session = s.session {
                            LabeledContent("Session", value: session)
                        }
                        if let e = s.error {
                            Text(e).foregroundStyle(.red)
                        }
                    }
                    if let e = tunnel.error {
                        Text(e).foregroundStyle(.red)
                    }
                }
                if let s = tunnel.status {
                    Section("Paths") {
                        ForEach(s.paths) { p in
                            VStack(alignment: .leading) {
                                Text("Path \(p.id): \(p.state)")
                                Text(
                                    "\(p.srtt_us / 1000) ms, \(p.bandwidth_kbps) kbit/s, " +
                                    "loss \(p.loss_pct) %, acked \(p.acked), lost \(p.lost)")
                                    .font(.caption)
                                    .foregroundStyle(.secondary)
                            }
                        }
                    }
                    Section("Counters") {
                        LabeledContent("Packets in / out", value: "\(s.device_rx) / \(s.device_tx)")
                        LabeledContent("Datagrams in / out", value: "\(s.udp_rx) / \(s.udp_tx)")
                        LabeledContent("Dropped", value: "\(s.dropped)")
                    }
                }
                Section("Configuration") {
                    TextEditor(text: $tunnel.config)
                        .font(.system(.footnote, design: .monospaced))
                        .frame(minHeight: 220)
                        .autocorrectionDisabled()
                        #if os(iOS)
                        .textInputAutocapitalization(.never)
                        #endif
                        .disabled(isOn)
                }
            }
            .navigationTitle("Tresse")
        }
    }
}
