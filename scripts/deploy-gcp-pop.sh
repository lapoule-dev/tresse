#!/bin/sh
# Create an e2-micro VM on GCP, install the released PoP package on it and
# print what a device needs. Keys are generated on the VM; no private key is
# printed. Usage: scripts/deploy-gcp-pop.sh <device-public-key> [tag]
# Needs gcloud (logged in, project set) and gh.
set -eu
dev_pub="$1"; tag="${2:-v0.1.0}"; vm="${VM:-tresse-pop}"; zone="${ZONE:-europe-west2-a}"
tmp="$(mktemp -d)"; trap 'rm -rf "$tmp"' EXIT
gh release download "$tag" -R valdo404/tresse -p 'tresse-pop_*_amd64.deb' -D "$tmp"
gcloud compute firewall-rules describe tresse-pop-udp >/dev/null 2>&1 ||
  gcloud compute firewall-rules create tresse-pop-udp --allow=udp:51820 --target-tags=tresse-pop
gcloud compute instances describe "$vm" --zone "$zone" >/dev/null 2>&1 ||
  gcloud compute instances create "$vm" --zone "$zone" --machine-type=e2-micro \
    --image-family=debian-12 --image-project=debian-cloud --tags=tresse-pop --can-ip-forward
until gcloud compute ssh "$vm" --zone "$zone" --quiet --command true 2>/dev/null; do sleep 5; done
gcloud compute scp "$tmp"/*.deb "$vm":/tmp/ --zone "$zone" --quiet
gcloud compute ssh "$vm" --zone "$zone" --quiet --command "
set -e
sudo apt-get update -qq >/dev/null
sudo DEBIAN_FRONTEND=noninteractive apt-get install -y -qq /tmp/tresse-pop_*_amd64.deb >/dev/null
K=\$(tresse-pop keygen)
PRIV=\$(echo \"\$K\" | sed -n 's/^private_key = \"\(.*\)\"/\1/p')
sudo install -d -m 750 /etc/tresse
sudo sh -c 'cat > /etc/tresse/pop.toml' <<TOML
listen = \"0.0.0.0:51820\"
private_key = \"\$PRIV\"
crypto = \"wireguard\"
[tun]
name = \"tresse0\"
address = \"10.77.0.1\"
prefix = 24
mtu = 1340
[[device]]
name = \"mac\"
public_key = \"$dev_pub\"
address = \"10.77.0.2\"
TOML
sudo chmod 640 /etc/tresse/pop.toml
sudo systemctl enable --now tresse-pop
echo \"pop_public_key = \$(echo \"\$K\" | sed -n 's/^public_key = \"\(.*\)\"/\1/p')\"
"
echo "pop = \"$(gcloud compute instances describe "$vm" --zone "$zone" --format='value(networkInterfaces[0].accessConfigs[0].natIP)'):51820\""
