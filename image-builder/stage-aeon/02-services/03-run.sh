#!/bin/bash -e
# OrbNet — install the homeserver control script + its system user.
#
# OrbNet (anonymous Matrix federation over Tor) is OFF by default. This only
# stages the control script + a low-privilege user; nothing runs until the admin
# enables OrbNet from the dashboard, which provisions the onion + homeserver via
# `aeon-orbnet up`. The patched Conduit binary is staged separately as
# /usr/local/bin/aeon-conduit (01-base/01-run.sh, built by scripts/build-conduit.sh).

THIS_DIR="$(dirname "$0")"

install -m 0755 "${THIS_DIR}/files/aeon-orbnet.sh" "${ROOTFS_DIR}/usr/local/bin/aeon-orbnet"
install -m 0755 "${THIS_DIR}/files/aeon-onions.sh" "${ROOTFS_DIR}/usr/local/bin/aeon-onions"
install -m 0755 "${THIS_DIR}/files/aeon-ipfs.sh"   "${ROOTFS_DIR}/usr/local/bin/aeon-ipfs"
# Pre-package kubo (the IPFS implementation). IPFS is core now — Model Share and
# the whole decentralized model network ride on it, and it's default-on — so bake
# the binary straight into the image instead of downloading it on the first
# `aeon-ipfs up`. That first boot then needs NO internet round-trip (the failure
# mode we hit in the field), and aeon-ipfs.sh's ensure_bin() sees /usr/local/bin/
# ipfs already present and skips the download. arm64 covers both Pi 4 and Pi 5.
KUBO_VERSION="${KUBO_VERSION:-v0.42.0}"
_kubo_tmp="$(mktemp -d)"
echo "baking kubo ${KUBO_VERSION} into the image…"
curl -fsSL --retry 3 --max-time 300 \
  "https://dist.ipfs.tech/kubo/${KUBO_VERSION}/kubo_${KUBO_VERSION}_linux-arm64.tar.gz" \
  | tar -xz -C "${_kubo_tmp}"
install -m 0755 "${_kubo_tmp}/kubo/ipfs" "${ROOTFS_DIR}/usr/local/bin/ipfs"
rm -rf "${_kubo_tmp}"
# External USB/SSD storage helper (detect / prepare / adopt a data drive).
install -m 0755 "${THIS_DIR}/files/aeon-storage.sh" "${ROOTFS_DIR}/usr/local/bin/aeon-storage"
# Optional LAN NAS (Samba) helper — installs samba on first enable, off by default.
install -m 0755 "${THIS_DIR}/files/aeon-nas.sh" "${ROOTFS_DIR}/usr/local/bin/aeon-nas"
# Model Share: auto-enroll boot oneshot + fleet-free pubsub gossip daemon.
install -m 0755 "${THIS_DIR}/files/aeon-ipfs-boot.sh" "${ROOTFS_DIR}/usr/local/bin/aeon-ipfs-boot"
install -m 0755 "${THIS_DIR}/files/aeon-modelshare"   "${ROOTFS_DIR}/usr/local/bin/aeon-modelshare"
# Model Share's BitTorrent side: pull a directory listing from a torrent swarm
# and seed it back. Off until the first pull.
install -m 0755 "${THIS_DIR}/files/aeon-torrent.sh"   "${ROOTFS_DIR}/usr/local/bin/aeon-torrent"
# Git Share: an optional git forge in a container, and git repositories on IPFS.
# Off until the operator starts it.
install -m 0755 "${THIS_DIR}/files/aeon-forge.sh"     "${ROOTFS_DIR}/usr/local/bin/aeon-forge"
# Well-known Model Share rendezvous beacon (same CID on every Orb). aeon-ipfs
# also writes this at `up`; baking it means a fresh image has the bytes on disk
# even before the daemon starts.
install -d -m 0755 "${ROOTFS_DIR}/usr/share/aeon"
printf '%s\n' '{"protocol":"aeon-model-share","topic":"aeon-model-share/v1","v":1}' \
  > "${ROOTFS_DIR}/usr/share/aeon/modelshare-rendezvous.json"
chmod 0644 "${ROOTFS_DIR}/usr/share/aeon/modelshare-rendezvous.json"
install -m 0644 "${THIS_DIR}/files/aeon-ipfs-boot.service"  "${ROOTFS_DIR}/etc/systemd/system/aeon-ipfs-boot.service"
install -m 0644 "${THIS_DIR}/files/aeon-modelshare.service" "${ROOTFS_DIR}/etc/systemd/system/aeon-modelshare.service"
on_chroot <<'MODELSHARE'
systemctl enable aeon-ipfs-boot.service aeon-modelshare.service
MODELSHARE
install -m 0755 "${THIS_DIR}/files/aeon-mysterium.sh" "${ROOTFS_DIR}/usr/local/bin/aeon-mysterium"
install -m 0755 "${THIS_DIR}/files/aeon-myst-route.sh" "${ROOTFS_DIR}/usr/local/bin/aeon-myst-route"
install -m 0755 "${THIS_DIR}/files/aeon-orbnet-backup.sh" "${ROOTFS_DIR}/usr/local/bin/aeon-orbnet-backup"

on_chroot << 'EOF'
id aeon-orbnet >/dev/null 2>&1 || \
    useradd -r -s /usr/sbin/nologin -d /var/lib/aeon/orbnet -M aeon-orbnet
install -d -m 0700 -o aeon-orbnet -g aeon-orbnet /var/lib/aeon/orbnet
# Belt-and-suspenders: OrbNet ships OFF, and every device MUST mint its own onion
# keys / Conduit DB / reg-token on first `up` (no two flashes may share keys).
# Scrub any OrbNet state that leaked into the build rootfs from a prior
# incremental build — an early bake-wiring once left /etc/aeon/orbnet.toml
# (enabled=true) + provisioned keys here, which shipped in v100 and auto-started
# Tor on every flash with SHARED keys + OOM-looped the supervisor.
rm -f /etc/aeon/orbnet.toml
rm -rf /var/lib/aeon/orbnet/db /var/lib/aeon/orbnet/tls /var/lib/aeon/orbnet/tor \
       /var/lib/aeon/orbnet/reg-token /var/lib/aeon/orbnet/conduit.toml \
       /var/lib/aeon/orbnet/owner.json /var/lib/aeon/orbnet/personas.json
EOF
