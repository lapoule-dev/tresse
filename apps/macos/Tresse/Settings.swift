// Why this file is Swift: it keeps what the user typed in the app (the
// server, its key) and writes the TOML the Rust daemon reads. No network
// logic.

import Foundation

/// What the user gives the app. The daemon's configuration is made from it.
struct Settings: Codable, Equatable {
    /// The server (PoP): `host:port`.
    var server = ""
    /// The server's public key, 64 hex digits.
    var serverKey = ""
    /// This Mac's keys, generated on first use.
    var privateKey = ""
    var publicKey = ""
    /// Address of this Mac inside the tunnel; the server gives it in its `[[device]]`.
    var tunnelAddress = "10.77.0.2"
    /// The same in IPv6, so that IPv6 goes through the server too and does not
    /// leave by the links directly. The server's `[[device]]` has it as `address6`.
    var tunnelAddress6 = "fd77::2"
    /// Send all traffic through the server, not only the tunnel's own.
    var routeAll = true

    var isComplete: Bool {
        !server.isEmpty && serverKey.count == 64 && privateKey.count == 64
    }

    /// The daemon's configuration. No `[[path]]`: the Mac's uplinks are found by itself.
    var toml: String {
        var t = """
        private_key = "\(privateKey)"
        pop_public_key = "\(serverKey)"
        pop = "\(server)"
        crypto = "wireguard"
        control = "/var/run/tresse-client.sock"

        """
        if routeAll {
            t += "routes = [\"0.0.0.0/1\", \"128.0.0.0/1\", \"::/1\", \"8000::/1\"]\n"
        }
        t += "\n[tun]\naddress = \"\(tunnelAddress)\"\nprefix = 24\nmtu = 1340\n"
        t += "address6 = \"\(tunnelAddress6)\"\nprefix6 = 64\n"
        return t
    }

    /// What the server needs to know this Mac, to paste into its configuration.
    var deviceSnippet: String {
        "[[device]]\nname = \"mac\"\npublic_key = \"\(publicKey)\"\naddress = \"\(tunnelAddress)\"\naddress6 = \"\(tunnelAddress6)\"\n"
    }

    /// Settings read back from a daemon configuration written before this app had a form.
    static func from(toml: String) -> Settings {
        func value(_ key: String) -> String? {
            toml.split(separator: "\n").lazy
                .compactMap { line -> String? in
                    let p = line.split(separator: "=", maxSplits: 1).map { $0.trimmingCharacters(in: .whitespaces) }
                    guard p.count == 2, p[0] == key else { return nil }
                    return p[1].trimmingCharacters(in: CharacterSet(charactersIn: "\""))
                }.first
        }
        var s = Settings()
        s.server = value("pop") ?? ""
        s.serverKey = value("pop_public_key") ?? ""
        s.privateKey = value("private_key") ?? ""
        s.routeAll = toml.contains("0.0.0.0/1")
        s.tunnelAddress = value("address") ?? s.tunnelAddress
        s.tunnelAddress6 = value("address6") ?? s.tunnelAddress6
        return s
    }
}
