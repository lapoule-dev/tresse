// Why this file is Swift: installing and starting a VPN configuration goes
// through NETunnelProviderManager, an Apple framework with no C interface.
// It holds no tunnel logic: it stores the configuration text, starts and
// stops the extension, and asks it for its state.

import Foundation
import NetworkExtension

/// The tunnel's state as the extension reports it (`tresse_status`).
struct TunnelStatus: Decodable {
    struct Path: Decodable, Identifiable {
        let id: Int
        let state: String
        let srtt_us: Int
        let loss_pct: Int
        let acked: Int
        let lost: Int
        let bandwidth_kbps: Int
    }

    let state: String
    let session: String?
    let error: String?
    let paths: [Path]
    let device_rx: Int
    let device_tx: Int
    let udp_rx: Int
    let udp_tx: Int
    let dropped: Int
}

@MainActor
final class TunnelController: ObservableObject {
    @Published var config: String = ""
    @Published var connection: NEVPNStatus = .invalid
    @Published var status: TunnelStatus?
    @Published var error: String?

    private var manager: NETunnelProviderManager?
    private var observer: NSObjectProtocol?
    private var poll: Timer?

    func load() async {
        do {
            let all = try await NETunnelProviderManager.loadAllFromPreferences()
            let m = all.first ?? NETunnelProviderManager()
            manager = m
            if let p = m.protocolConfiguration as? NETunnelProviderProtocol,
               let c = p.providerConfiguration?["config"] as? String {
                config = c
            }
            connection = m.connection.status
            observer = NotificationCenter.default.addObserver(
                forName: .NEVPNStatusDidChange, object: m.connection, queue: .main
            ) { [weak self] _ in
                Task { @MainActor in self?.connection = m.connection.status }
            }
            poll = Timer.scheduledTimer(withTimeInterval: 1, repeats: true) { [weak self] _ in
                Task { @MainActor in self?.refresh() }
            }
        } catch {
            self.error = error.localizedDescription
        }
    }

    func start() async {
        guard let manager else { return }
        let proto = NETunnelProviderProtocol()
        proto.providerBundleIdentifier = (Bundle.main.bundleIdentifier ?? "") + ".tunnel"
        proto.serverAddress = "tresse"
        proto.providerConfiguration = ["config": config]
        manager.protocolConfiguration = proto
        manager.localizedDescription = "Tresse"
        manager.isEnabled = true
        do {
            try await manager.saveToPreferences()
            // The system rejects a start on a configuration it has not
            // read back.
            try await manager.loadFromPreferences()
            try manager.connection.startVPNTunnel()
            error = nil
        } catch {
            self.error = error.localizedDescription
        }
    }

    func stop() {
        manager?.connection.stopVPNTunnel()
    }

    private func refresh() {
        guard connection == .connected,
              let session = manager?.connection as? NETunnelProviderSession
        else {
            status = nil
            return
        }
        try? session.sendProviderMessage(Data([0])) { [weak self] data in
            let s = data.flatMap { try? JSONDecoder().decode(TunnelStatus.self, from: $0) }
            Task { @MainActor in self?.status = s }
        }
    }
}
