// Why this file is Swift: a menu bar item is an AppKit/SwiftUI feature with
// no C interface. It holds no network logic: the switch starts and stops the
// `tresse-client` daemon (a launchd job, Rust), and the status is the text
// `tresse-ctl` prints.

import SwiftUI

@main
struct TresseApp: App {
    @StateObject private var daemon = DaemonController()

    var body: some Scene {
        MenuBarExtra("Tresse", systemImage: daemon.running ? "point.3.filled.connected.trianglepath.dotted" : "point.3.connected.trianglepath.dotted") {
            MenuView(daemon: daemon)
        }
        .menuBarExtraStyle(.window)
    }
}

struct MenuView: View {
    @ObservedObject var daemon: DaemonController
    @State private var editing = false

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            Toggle("Connected", isOn: Binding(
                get: { daemon.running },
                set: { $0 ? daemon.start() : daemon.stop() }
            ))
            .toggleStyle(.switch)
            .disabled(daemon.busy)

            if let error = daemon.error {
                Text(error).foregroundStyle(.red).font(.caption)
            }
            if daemon.running {
                ForEach(daemon.links) { link in
                    Toggle(isOn: Binding(
                        get: { link.on },
                        set: { daemon.setLink(link.name, on: $0) }
                    )) {
                        HStack {
                            Text(link.name)
                            if link.path != "-" {
                                Text("path \(link.path)").foregroundColor(.secondary)
                            }
                        }
                    }
                }
                ScrollView {
                    Text(daemon.status).font(.system(.caption, design: .monospaced))
                        .frame(maxWidth: .infinity, alignment: .leading)
                }.frame(height: 120)
            }
            Divider()
            Button(editing ? "Hide configuration" : "Configuration…") { editing.toggle() }
            if editing {
                TextEditor(text: $daemon.config)
                    .font(.system(.caption, design: .monospaced))
                    .frame(width: 360, height: 220)
                Text("Saved when you connect. Installed in \(DaemonController.systemConfig).")
                    .font(.caption2).foregroundStyle(.secondary)
            }
            Divider()
            Button("Quit") { NSApplication.shared.terminate(nil) }
        }
        .padding(12)
        .frame(width: 380)
    }
}
