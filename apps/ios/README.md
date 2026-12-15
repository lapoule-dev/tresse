# iOS shell

A packet tunnel extension and a one-screen app around the Rust client
(`crates/tresse-ffi`). Swift is used only where iOS leaves no choice; each
file says why in its header.

## Build

On a Mac with Xcode, Rust and XcodeGen (`brew install xcodegen`):

```
rustup target add aarch64-apple-ios aarch64-apple-ios-sim x86_64-apple-ios
scripts/build-xcframework.sh          # from the repository root
cd apps/ios
cat > Local.xcconfig <<END
TRESSE_BUNDLE_ID = com.example.tresse
TRESSE_TEAM_ID = ABCDE12345
END
xcodegen generate
open Tresse.xcodeproj
```

The Apple Developer account behind `TRESSE_TEAM_ID` needs the Network
Extensions capability (packet tunnel) on both identifiers, `…` and
`….tunnel`. A packet tunnel does not start in the simulator: run on a
device.

## Configuration

The app takes a tresse client configuration (the TOML `tresse-client`
reads), pasted in its text field:

```toml
private_key = "<64 hex digits>"
pop_public_key = "<64 hex digits>"

[tun]
address = "10.77.0.3"
prefix = 24
dns = ["1.1.1.1"]

[[path]]
id = 0
interface = "en0"        # Wi-Fi
pop = "203.0.113.10:51820"

[[path]]
id = 1
interface = "pdp_ip0"    # cellular
pop = "203.0.113.10:51820"
carrier = 20801

[udp]
stripe = true
fec = true
```

The device's public key and its `address` go in a `[[device]]` table of
the PoP's configuration.

## To verify on a device (not established yet)

- A socket bound to `pdp_ip0` carries traffic while Wi-Fi is connected.
- `NWPathMonitor` in the extension lists the physical interfaces.
- Memory stays under the extension's ceiling (50 MiB) under load.
