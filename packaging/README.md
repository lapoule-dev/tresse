# Packages

| What | How it is built | How it is installed |
|---|---|---|
| PoP, Debian/Ubuntu | `packaging/build-deb.sh pop` | `apt install ./tresse-pop_*.deb` |
| PoP, container | `docker build -f packaging/docker/Dockerfile.pop -t tresse-pop .` | see the Dockerfile's header |
| Linux client, Debian/Ubuntu | `packaging/build-deb.sh client` | `apt install ./tresse-client_*.deb` |

The Linux workflow builds the packages for amd64 and arm64 and keeps them
as artifacts of each run. A tag `v<version>` runs the release workflow,
which attaches the packages and `Tresse.xcframework` to the GitHub release
of that tag. There is no apt repository yet: `apt install` takes the
downloaded file.

Each package installs a systemd unit, disabled, and an example
configuration, `/usr/share/tresse/pop.toml.example` or
`client.toml.example`: copy it to
`/etc/tresse/`, set the keys (`tresse-pop keygen`, `tresse-client
keygen`), then `systemctl enable --now <package>`.

The PoP's unit sets up forwarding and NAT towards the interface of the
default route when the tunnel comes up (`/etc/default/tresse-pop` to
change that). Open the PoP's UDP port (51820) in the host's firewall and
in the cloud's.

The client runs on the host, not in a container: it needs the host's
interfaces, routes and tethered phones.
