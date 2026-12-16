// Why this file is Swift: NEPacketTunnelProvider is the only entry point iOS
// gives a VPN, and it must be subclassed in Swift or Objective-C. The file
// does nothing else: it hands packetFlow's packets to Rust, writes back
// those Rust returns, and reports which interfaces are up (NWPathMonitor,
// a Swift-only API). Sockets, handshake, scheduling and repair are in Rust
// (crates/tresse-ffi).

import Foundation
import Network
import NetworkExtension
import TresseFFI

/// What the system needs to bring the tunnel interface up, read from the
/// configuration by Rust (`tresse_config_json`).
private struct TunnelSettings: Decodable {
    let address: String
    let prefix: Int
    let address6: String?
    let prefix6: Int?
    let mtu: Int
    let dns: [String]
    let interfaces: [String]
    let pop: String

    init?(config: String) {
        var buf = [CChar](repeating: 0, count: 4096)
        let n = tresse_config_json(config, &buf, buf.count)
        guard n > 0, n < buf.count,
              let s = try? JSONDecoder().decode(
                  TunnelSettings.self, from: Data(String(cString: buf).utf8))
        else { return nil }
        self = s
    }

    var network: NEPacketTunnelNetworkSettings {
        let s = NEPacketTunnelNetworkSettings(tunnelRemoteAddress: pop)
        let bits = UInt32(max(0, min(32, prefix)))
        let m: UInt32 = bits == 0 ? 0 : ~UInt32(0) << (32 - bits)
        let mask = "\(m >> 24).\((m >> 16) & 255).\((m >> 8) & 255).\(m & 255)"
        let v4 = NEIPv4Settings(addresses: [address], subnetMasks: [mask])
        v4.includedRoutes = [NEIPv4Route.default()]
        s.ipv4Settings = v4
        if let address6 {
            let v6 = NEIPv6Settings(
                addresses: [address6],
                networkPrefixLengths: [NSNumber(value: prefix6 ?? 64)])
            v6.includedRoutes = [NEIPv6Route.default()]
            s.ipv6Settings = v6
        }
        if !dns.isEmpty {
            s.dnsSettings = NEDNSSettings(servers: dns)
        }
        s.mtu = NSNumber(value: mtu)
        return s
    }
}

/// The Rust tunnel, shared by the packet loop, the monitor and the app's
/// messages. Calls take the lock shared; stopping takes it alone, so the
/// handle is never freed under a call.
private final class Handle {
    private var lock = pthread_rwlock_t()
    private var tunnel: OpaquePointer?

    init() { pthread_rwlock_init(&lock, nil) }
    deinit { pthread_rwlock_destroy(&lock) }

    func set(_ t: OpaquePointer?) {
        pthread_rwlock_wrlock(&lock)
        tunnel = t
        pthread_rwlock_unlock(&lock)
    }

    func with<T>(_ body: (OpaquePointer) -> T) -> T? {
        pthread_rwlock_rdlock(&lock)
        defer { pthread_rwlock_unlock(&lock) }
        return tunnel.map(body)
    }

    func stop() {
        pthread_rwlock_wrlock(&lock)
        let t = tunnel
        tunnel = nil
        pthread_rwlock_unlock(&lock)
        tresse_stop(t)
    }
}

private let inet = NSNumber(value: AF_INET)
private let inet6 = NSNumber(value: AF_INET6)

/// `tresse_write_fn`: the packets Rust has ready for the system, written
/// in one call. `ctx` is the provider, alive until `tresse_stop` has
/// returned. Each packet is copied once, into the `Data` the system
/// takes: the bytes are Rust's only for the duration of the call.
private func writePackets(
    ctx: UnsafeMutableRawPointer?,
    packets: UnsafePointer<UnsafePointer<UInt8>?>?,
    lens: UnsafePointer<Int>?,
    count: Int
) {
    guard let ctx, let packets, let lens, count > 0 else { return }
    let provider = Unmanaged<PacketTunnelProvider>.fromOpaque(ctx).takeUnretainedValue()
    var datas: [Data] = []
    var families: [NSNumber] = []
    datas.reserveCapacity(count)
    families.reserveCapacity(count)
    for i in 0..<count {
        guard let packet = packets[i], lens[i] > 0 else { continue }
        datas.append(Data(bytes: packet, count: lens[i]))
        families.append(packet[0] >> 4 == 6 ? inet6 : inet)
    }
    provider.packetFlow.writePackets(datas, withProtocols: families)
}

final class PacketTunnelProvider: NEPacketTunnelProvider {
    private let handle = Handle()
    private let monitor = NWPathMonitor()
    private let queue = DispatchQueue(label: "tresse.monitor")
    /// Interfaces the configuration has paths on, and those of them that
    /// are up. Touched on `queue` only.
    private var watched: Set<String> = []
    private var up: Set<String> = []

    override func startTunnel(
        options: [String: NSObject]?, completionHandler: @escaping (Error?) -> Void
    ) {
        guard let proto = protocolConfiguration as? NETunnelProviderProtocol,
              let config = proto.providerConfiguration?["config"] as? String,
              let settings = TunnelSettings(config: config)
        else {
            completionHandler(failure("invalid configuration"))
            return
        }
        setTunnelNetworkSettings(settings.network) { [self] error in
            if let error {
                completionHandler(error)
                return
            }
            var err = [CChar](repeating: 0, count: 256)
            let ctx = Unmanaged.passUnretained(self).toOpaque()
            guard let tunnel = tresse_start(config, writePackets, ctx, &err, err.count) else {
                completionHandler(failure(String(cString: err)))
                return
            }
            handle.set(tunnel)
            queue.sync {
                // Rust has just bound every configured path: only changes
                // from here on are reported.
                watched = Set(settings.interfaces)
                up = watched
            }
            monitor.pathUpdateHandler = { [weak self] path in self?.interfacesChanged(path) }
            monitor.start(queue: queue)
            readPackets()
            completionHandler(nil)
        }
    }

    override func stopTunnel(
        with reason: NEProviderStopReason, completionHandler: @escaping () -> Void
    ) {
        monitor.cancel()
        handle.stop()
        completionHandler()
    }

    /// The app asks for the tunnel's state: any message is answered with
    /// `tresse_status`'s JSON.
    override func handleAppMessage(_ messageData: Data, completionHandler: ((Data?) -> Void)?) {
        var buf = [CChar](repeating: 0, count: 16384)
        let n = handle.with { tresse_status($0, &buf, buf.count) } ?? 0
        completionHandler?(n > 0 ? Data(String(cString: buf).utf8) : nil)
    }

    private func readPackets() {
        packetFlow.readPackets { [weak self] packets, _ in
            guard let self else { return }
            let alive = self.handle.with { tunnel in
                for p in packets {
                    p.withUnsafeBytes { raw in
                        if let base = raw.bindMemory(to: UInt8.self).baseAddress {
                            _ = tresse_packet_in(tunnel, base, raw.count)
                        }
                    }
                }
            }
            if alive != nil {
                self.readPackets()
            }
        }
    }

    private func interfacesChanged(_ path: Network.NWPath) {
        let now = Set(path.availableInterfaces.map(\.name)).intersection(watched)
        let (came, went) = (now.subtracting(up), up.subtracting(now))
        up = now
        _ = handle.with { tunnel in
            for name in went { tresse_interface_changed(tunnel, name, false) }
            for name in came { tresse_interface_changed(tunnel, name, true) }
        }
    }

    private func failure(_ reason: String) -> NSError {
        NSError(domain: "tresse", code: 1, userInfo: [NSLocalizedDescriptionKey: reason])
    }
}
