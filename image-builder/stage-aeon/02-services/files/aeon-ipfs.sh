#!/bin/bash
# aeon-ipfs — stand up a local IPFS (kubo) node + HTTP gateway on this Orb, so
# you can host content on the decentralized web and reach the gateway from any
# device (LAN, Tailscale, or WAN via Amino DHT + hole-punch/relays).
# Self-bootstrapping: downloads the kubo arm64 binary,
# inits the repo (lowpower profile — tuned for a Pi), binds the gateway to all
# interfaces (API stays localhost-only), sets a storage cap, and installs its
# systemd unit on first `up`. OFF by default.
#
# Subcommands:
#   up | down | status
#   storage <size>     e.g. 10GB   (sets Datastore.StorageMax; restarts daemon)
#   pin <cid> | unpin <cid> | pins
#   add <path>         add a file/dir to IPFS, prints the root CID
#   gateway            prints the gateway port
set -uo pipefail

DIR=/var/lib/aeon/ipfs
SVCUSER=aeon-ipfs
IPFSBIN=/usr/local/bin/ipfs
UNIT=/etc/systemd/system/aeon-ipfs.service
GATEWAY_PORT=8080
API_PORT=5001
# Well-known Model Share rendezvous beacon. Identical bytes on every Orb → the
# same CID. Amino `routing findprovs` of this CID is how two NATed strangers
# find each other without knowing IPs (then hole-punch / circuit-relay).
# MUST stay in lockstep with aeon-modelshare. Bytes are JSON + trailing newline.
RENDEZVOUS_CID=bafkreidgutrbna4c363izsplxfzimihkz2fv3svoewwqcdqfmtczzfm46i
RENDEZVOUS_JSON='{"protocol":"aeon-model-share","topic":"aeon-model-share/v1","v":1}'
# Git Share has its own index and so its own rendezvous block (`beacon git`).
# MUST stay in lockstep with aeon-gitshare.service.
GIT_RENDEZVOUS_CID=bafkreibc5ebue7c6nhzyfomwech2xyo6loxkdqr3zazfppbpwlxoth6x6y
GIT_RENDEZVOUS_JSON='{"protocol":"aeon-git-share","topic":"aeon-git-share/v1","v":1}'
# Absolute path to this script, so the systemd unit's ExecStartPre can call back
# into it (aeon-ipfs prestart) to clear a stale lock before the daemon starts.
SELF="$(readlink -f "$0" 2>/dev/null || echo /usr/local/bin/aeon-ipfs)"

log() { echo "aeon-ipfs: $*" >&2; }
# Drop to the service user WITHOUT opening a PAM session. `runuser` logs two
# journal lines ("session opened" / "session closed") for every call, and the
# gossip daemon makes these calls all day: on a live Orb that was ~95% of the
# unit's journal, written to the SD card around the clock. `setpriv` just
# switches ids. Falls back to runuser where setpriv is missing.
if command -v setpriv >/dev/null 2>&1; then
  as_ipfs() { setpriv --reuid "$SVCUSER" --regid "$SVCUSER" --init-groups -- "$@"; }
else
  as_ipfs() { runuser -u "$SVCUSER" -- "$@"; }
fi
ipfs_cmd() { as_ipfs env IPFS_PATH="$DIR" HOME="$DIR" "$IPFSBIN" "$@"; }

ensure_user() {
  id "$SVCUSER" >/dev/null 2>&1 || \
    useradd -r -s /usr/sbin/nologin -d "$DIR" -M "$SVCUSER" 2>/dev/null || true
  install -d -m 0750 -o "$SVCUSER" -g "$SVCUSER" "$DIR"
}

ensure_bin() {
  [ -x "$IPFSBIN" ] && return 0
  log "downloading kubo…"
  local kver tmp
  kver=$(curl -fsSL --max-time 30 https://dist.ipfs.tech/kubo/versions 2>/dev/null | tail -1)
  [ -z "$kver" ] && { log "could not resolve latest kubo version"; return 1; }
  tmp=$(mktemp -d)
  if ! curl -fsSL --max-time 180 "https://dist.ipfs.tech/kubo/${kver}/kubo_${kver}_linux-arm64.tar.gz" -o "$tmp/kubo.tgz"; then
    log "kubo download failed"; rm -rf "$tmp"; return 1
  fi
  tar xzf "$tmp/kubo.tgz" -C "$tmp" 2>/dev/null || { rm -rf "$tmp"; return 1; }
  install -m 0755 "$tmp/kubo/ipfs" "$IPFSBIN"
  rm -rf "$tmp"
  log "installed kubo $kver"
}

ensure_init() {
  [ -f "$DIR/config" ] && return 0
  ipfs_cmd init --profile=lowpower >/dev/null 2>&1 || { log "ipfs init failed"; return 1; }
}

# Extra swarm addresses to advertise (Docker host LAN IP, an operator-set WAN
# IP, etc.). Kubo's own detect often sees only 172.17.0.0/16 inside a container,
# which other Orbs cannot dial. AEON_IPFS_ANNOUNCE is comma/space-separated
# IPv4s or multiaddrs. host.docker.internal is appended when it resolves.
configure_announce() {
  local items=() tok ip raw
  raw="${AEON_IPFS_ANNOUNCE:-}"
  raw=${raw//,/ }
  for tok in $raw; do
    [ -z "$tok" ] && continue
    case "$tok" in
      /*) items+=("\"$tok\"") ;;
      *)  items+=("\"/ip4/${tok}/tcp/4001\"" "\"/ip4/${tok}/udp/4001/quic-v1\"") ;;
    esac
  done
  ip=$(getent hosts host.docker.internal 2>/dev/null | awk '{print $1; exit}')
  case "$ip" in
    127.*|"") ;;
    *) items+=("\"/ip4/${ip}/tcp/4001\"" "\"/ip4/${ip}/udp/4001/quic-v1\"") ;;
  esac
  [ ${#items[@]} -eq 0 ] && return 0
  local IFS=,
  ipfs_cmd config --json Addresses.AppendAnnounce "[${items[*]}]" >/dev/null 2>&1 || true
}

configure() {
  # Gateway reachable from any device; API stays localhost-only (it's powerful).
  ipfs_cmd config Addresses.Gateway "/ip4/0.0.0.0/tcp/${GATEWAY_PORT}" >/dev/null 2>&1 || true
  ipfs_cmd config Addresses.API "/ip4/127.0.0.1/tcp/${API_PORT}" >/dev/null 2>&1 || true
  # Pubsub — the substrate for fleet-free Model Share discovery: every Orb
  # gossips its model catalog on a well-known topic and converges on a global
  # index with no shared token. Needs a daemon restart to take effect. We use
  # FLOODSUB (not gossipsub): on a sparse topic like ours — a handful of Orbs,
  # not thousands — gossipsub's mesh is slow/unreliable to form and drops
  # messages, whereas floodsub delivers every announcement to every connected
  # subscriber. Small, infrequent messages make the O(N) fan-out a non-issue.
  ipfs_cmd config --json Pubsub.Enabled true >/dev/null 2>&1 || true
  ipfs_cmd config Pubsub.Router floodsub >/dev/null 2>&1 || true
  # Keep peers CONNECTED. The lowpower init profile sets a tiny ConnMgr
  # HighWater, so once an Orb has a few dozen peers it aggressively prunes
  # connections — including the very links Model Share pubsub rides on, making
  # delivery intermittent. Raise the watermarks so inter-Orb links survive.
  ipfs_cmd config --json Swarm.ConnMgr.LowWater 200 >/dev/null 2>&1 || true
  ipfs_cmd config --json Swarm.ConnMgr.HighWater 500 >/dev/null 2>&1 || true
  # Do NOT enable Routing.AcceleratedDHTClient. It crawls the entire DHT
  # every hour. Kubo's low-memory guide says that OOM-kills a Pi, and Amino
  # findprovs of the rendezvous beacon does not need a full routing table.
  # The old Experimental.AcceleratedDHTClient key was removed in 0.21; setting
  # it makes `ipfs config` error and must not be written.
  ipfs_cmd config --json Routing.AcceleratedDHTClient false >/dev/null 2>&1 || true
  # WAN mesh with no router changes. A node behind NAT dials out to the public
  # relay network and gets a /p2p-circuit address; other Orbs dial that. Hole
  # punching and UPnP stay on only as a silent upgrade when the network allows
  # it — the operator never opens a port. Reachable Orbs also serve a bounded
  # relay (not the lowpower default of "off") so one public instance can carry
  # the NATed ones. Do not set RelayClient.StaticRelays: a static list disables
  # kubo's automatic discovery of the public relays.
  ipfs_cmd config --json Swarm.Transports.Network.Relay true >/dev/null 2>&1 || true
  ipfs_cmd config --json Swarm.RelayClient.Enabled true >/dev/null 2>&1 || true
  ipfs_cmd config --json Swarm.EnableHolePunching true >/dev/null 2>&1 || true
  ipfs_cmd config --json Swarm.DisableNatPortMap false >/dev/null 2>&1 || true
  ipfs_cmd config --json Swarm.RelayService.Enabled true >/dev/null 2>&1 || true
  ipfs_cmd config --json Swarm.RelayService.MaxReservations 24 >/dev/null 2>&1 || true
  ipfs_cmd config --json Swarm.RelayService.MaxCircuits 48 >/dev/null 2>&1 || true
  ipfs_cmd config --json Swarm.RelayService.ConnectionDataLimit 1073741824 >/dev/null 2>&1 || true
  ipfs_cmd config --json Swarm.RelayService.ConnectionDurationLimit '"2h"' >/dev/null 2>&1 || true
  ipfs_cmd config --json Provide.Enabled true >/dev/null 2>&1 || true
  # kubo ≥0.42 deleted Reprovider.*. `ipfs config Reprovider.Interval` writes
  # that object back, and the daemon then exits immediately with
  # "Deprecated configuration detected". Provide.DHT.Interval is the replacement.
  ipfs_cmd config --json Provide.DHT.Interval '"22h"' >/dev/null 2>&1 || true
  configure_announce
  # NB: the branded gateway landing page is NOT set here — it needs to `ipfs add`
  # content, which is unreliable offline (before the daemon is up) on newer kubo.
  # It's handled by ensure_landing() AFTER daemon_up instead.
}

# kubo serves a bare 404 at the gateway root ("/") — it only resolves
# /ipfs/<cid> paths. So the console's "gateway" QR / link (which points at the
# base URL) opened a 404. Host a tiny branded landing page on IPFS and point
# Gateway.RootRedirect at it, so the root — for the QR and any client — shows a
# real "this gateway works" page instead.
#
# Must run with the daemon ONLINE: on kubo ≥0.42 an offline `ipfs add` during
# configure (before the daemon starts) silently fails, so the CID never gets set
# and the QR 404s on a fresh boot. So we wait for the API, add the page online,
# then restart ONCE so the gateway picks up the new RootRedirect. Idempotent:
# once RootRedirect points at an /ipfs/ path we return immediately (no restart),
# so only the very first boot pays the extra restart.
ensure_landing() {
  case "$(ipfs_cmd config Gateway.RootRedirect 2>/dev/null)" in
    /ipfs/*) return 0 ;;
  esac
  # Wait (≤30s) for the daemon API before adding content.
  local i=0; while [ $i -lt 30 ] && ! ipfs_cmd id >/dev/null 2>&1; do sleep 1; i=$((i + 1)); done
  local cid
  cid=$(landing_html | ipfs_cmd add -Q 2>/dev/null)
  [ -n "$cid" ] || return 0
  ipfs_cmd pin add "$cid" >/dev/null 2>&1 || true
  ipfs_cmd config Gateway.RootRedirect "/ipfs/$cid" >/dev/null 2>&1 || true
  # RootRedirect is read at gateway startup — restart once so it takes effect.
  daemon_restart
}

# Pin + provide the well-known rendezvous beacon so other Orbs can find this
# node with `routing findprovs` (no shared token, no LAN IP, no port-forward
# required for *discovery*). Provide runs in the background — it talks to the
# DHT and can take tens of seconds; must not block boot.
ensure_rendezvous() {
  local beacon=/usr/share/aeon/modelshare-rendezvous.json cid
  install -d -m 0755 /usr/share/aeon 2>/dev/null || true
  printf '%s\n' "$RENDEZVOUS_JSON" > "$beacon" 2>/dev/null || true
  chmod 0644 "$beacon" 2>/dev/null || true
  local i=0
  while [ $i -lt 30 ] && ! ipfs_cmd id >/dev/null 2>&1; do sleep 1; i=$((i + 1)); done
  # block put with raw codec → CIDv1 bafkrei… of the exact bytes (matches RENDEZVOUS_CID).
  cid=$(printf '%s\n' "$RENDEZVOUS_JSON" | ipfs_cmd block put --cid-codec=raw --mhtype=sha2-256 --pin 2>/dev/null || true)
  [ -z "$cid" ] && cid=$(ipfs_cmd add -Q --cid-version=1 --raw-leaves --hash=sha2-256 --pin=true "$beacon" 2>/dev/null || true)
  [ -n "$cid" ] || { log "rendezvous pin failed (daemon not ready?)"; return 0; }
  if [ "$cid" != "$RENDEZVOUS_CID" ]; then
    log "rendezvous CID $cid != expected $RENDEZVOUS_CID (providing both)"
  else
    log "rendezvous beacon pinned $cid"
  fi
  (
    ipfs_cmd routing provide "$cid" >/dev/null 2>&1 || ipfs_cmd dht provide "$cid" >/dev/null 2>&1 || true
    if [ "$cid" != "$RENDEZVOUS_CID" ]; then
      ipfs_cmd routing provide "$RENDEZVOUS_CID" >/dev/null 2>&1 || true
    fi
  ) &
}

landing_html() {
  cat <<'HTML'
<!doctype html><html lang=en><head><meta charset=utf-8>
<title>Aeon Orb · IPFS gateway</title>
<meta name=viewport content="width=device-width,initial-scale=1">
<style>
  :root{color-scheme:dark}
  body{background:#0c0d14;color:#c4b5fd;font:16px/1.65 system-ui,-apple-system,sans-serif;
       max-width:34rem;margin:0 auto;min-height:100vh;display:flex;flex-direction:column;
       justify-content:center;padding:2rem 1.5rem}
  h1{font-weight:600;font-size:1.4rem;margin:0 0 .25rem;color:#a78bfa}
  p{color:#9ca3af;margin:.5rem 0}
  code{background:#1a1c28;padding:.15em .45em;border-radius:.35em;color:#a78bfa;font-size:.95em}
  .dot{display:inline-block;width:.55em;height:.55em;border-radius:50%;background:#34d399;margin-right:.4em;vertical-align:middle}
</style></head><body>
<h1>🔮 Aeon Orb — IPFS gateway</h1>
<p><span class=dot></span>This gateway is live.</p>
<p>Fetch any content by its CID at <code>/ipfs/&lt;CID&gt;</code>, or set this as your
gateway in IPFS Companion. Models shared from the Orb's console open here.</p>
</body></html>
HTML
}

ensure_units() {
  cat > "$UNIT" <<EOF
[Unit]
Description=Aeon Magick — IPFS (kubo) node + gateway
After=network-online.target
Wants=network-online.target
# When an external drive is adopted, /var/lib/aeon/ipfs is a BIND MOUNT of the
# drive. Require + wait for it so the daemon can NEVER start on the stale SD repo
# underneath if the USB drive is slow or absent at boot — that would silently run
# a months-old empty repo and look like total data loss. On a non-adopted Orb this
# path is on the root fs, so the dependency is always already satisfied.
RequiresMountsFor=/var/lib/aeon/ipfs
# Bound the crash-loop: if the daemon fails 5x in 10 min (e.g. a stale lock we
# somehow can't clear, a corrupt repo, a port collision) give up and land in
# 'failed' — a state the status endpoint surfaces — instead of retrying forever
# behind an eternal amber "starting". (StartLimit* live in [Unit] on systemd ≥229.)
StartLimitIntervalSec=600
StartLimitBurst=5
[Service]
User=$SVCUSER
Environment=IPFS_PATH=$DIR
# Clear a repo.lock left by an unclean shutdown before kubo runs; '-' = ignore
# failure so a first boot with no lock is fine.
ExecStartPre=-$SELF prestart
ExecStart=$IPFSBIN daemon --migrate=true --enable-gc
Restart=on-failure
RestartSec=10
# Allow a real fs-repo migration / large-repo open on a slow SD card, but don't
# let a wedged start hang indefinitely.
TimeoutStartSec=900
[Install]
WantedBy=multi-user.target
EOF
  systemctl daemon-reload 2>/dev/null || true
}

# ── Daemon lifecycle: systemd on a Pi, direct process in a container ─────────
# In the headless server container there's no systemd, so run kubo directly
# (detached, tracked by a PID file) instead of `systemctl`.
PIDFILE=/run/aeon/ipfs.pid
have_systemd() { [ -d /run/systemd/system ]; }

# Richer than a bare boolean: active | starting | failed | inactive. On a Pi we
# read systemd's sub-state so a crash-loop (auto-restart) or a hard failure is
# distinguishable from a genuine slow startup — the web UI keys off this so a
# dead daemon no longer shows an eternal amber "starting".
daemon_state() {
  if have_systemd; then
    case " $(systemctl show -p ActiveState -p SubState --value aeon-ipfs.service 2>/dev/null | tr '\n' ' ') " in
      *" active "*)              echo active ;;
      *failed*|*auto-restart*)   echo failed ;;
      *deactivating*)            echo inactive ;;
      *activating*)              echo starting ;;
      *)                         echo inactive ;;
    esac
    return
  fi
  if [ -f "$PIDFILE" ] && kill -0 "$(cat "$PIDFILE" 2>/dev/null)" 2>/dev/null; then echo active; else echo inactive; fi
}

daemon_active() { [ "$(daemon_state)" = active ]; }

# Remove a repo lock left by an unclean shutdown/crash — but ONLY when no ipfs
# daemon is actually alive against this repo, so we never yank the lock from a
# running (or legitimately starting) daemon. Called on the `up` path and by the
# unit's ExecStartPre (`prestart`).
clear_stale_lock() {
  if pgrep -f "$IPFSBIN daemon" >/dev/null 2>&1; then return 0; fi
  if have_systemd && systemctl is-active --quiet aeon-ipfs.service; then return 0; fi
  if [ -e "$DIR/repo.lock" ]; then
    log "clearing stale repo.lock (no live daemon)"
    rm -f "$DIR/repo.lock" "$DIR/api" 2>/dev/null || true
  fi
}

# Time-boxed ipfs call for status reads: a crash-looping or lock-blocked daemon
# must never hang GET /api/ipfs/status (which has no timeout upstream).
ipfs_cmd_to() {
  local secs="$1"; shift
  if command -v setpriv >/dev/null 2>&1; then
    timeout "$secs" setpriv --reuid "$SVCUSER" --regid "$SVCUSER" --init-groups -- env IPFS_PATH="$DIR" HOME="$DIR" "$IPFSBIN" "$@"
  else
    timeout "$secs" runuser -u "$SVCUSER" -- env IPFS_PATH="$DIR" "$IPFSBIN" "$@"
  fi
}

daemon_up() {
  if have_systemd; then
    ensure_units
    systemctl enable --now aeon-ipfs.service 2>/dev/null || true
    return 0
  fi
  daemon_active && return 0
  clear_stale_lock
  install -d /run/aeon 2>/dev/null || true
  setsid runuser -u "$SVCUSER" -- env IPFS_PATH="$DIR" HOME="$DIR" "$IPFSBIN" daemon --migrate=true --enable-gc \
    </dev/null >/var/log/aeon-ipfs.log 2>&1 &
  echo $! > "$PIDFILE"
  # Wait (≤10s) for the API socket so a following command doesn't race the boot.
  local i=0; while [ $i -lt 20 ] && ! ipfs_cmd id >/dev/null 2>&1; do sleep 0.5; i=$((i + 1)); done
}

daemon_down() {
  if have_systemd; then systemctl disable --now aeon-ipfs.service 2>/dev/null || true; return; fi
  [ -f "$PIDFILE" ] && kill "$(cat "$PIDFILE" 2>/dev/null)" 2>/dev/null || true
  rm -f "$PIDFILE"
  pkill -f "$IPFSBIN daemon" 2>/dev/null || true
}

daemon_restart() {
  if have_systemd; then systemctl restart aeon-ipfs.service 2>/dev/null || true; return; fi
  daemon_down; sleep 1; daemon_up
}

# kubo ≥0.42 refuses to start while the removed Reprovider (or Provider) object
# is in the repo config. v118's configure() wrote Reprovider.Interval on every
# `up`, so the daemon crash-looped and the console hid the drive controls
# (those only render once the daemon is active). Delete the dead keys. Run this
# with the daemon stopped — a live kubo rewrites config from memory on shutdown.
scrub_legacy_provide() {
  [ -f "$DIR/config" ] || return 0
  python3 - "$DIR/config" <<'PY'
import json, os, sys
p = sys.argv[1]
try:
    with open(p) as f:
        c = json.load(f)
except Exception:
    sys.exit(0)
changed = False
for dead in ("Reprovider", "Provider"):
    if dead in c:
        c.pop(dead, None)
        changed = True
if changed:
    with open(p, "w") as f:
        json.dump(c, f, indent=2)
        f.write("\n")
    os.chmod(p, 0o600)
PY
  chown "$SVCUSER:$SVCUSER" "$DIR/config" 2>/dev/null || true
}

# Stop without disabling the unit. daemon_down() also `systemctl disable`s,
# which would turn IPFS off across reboot just to rewrite config.
stop_daemon_for_reconfig() {
  if have_systemd; then
    systemctl stop aeon-ipfs.service 2>/dev/null || true
    return
  fi
  if [ -f "$PIDFILE" ] && kill -0 "$(cat "$PIDFILE" 2>/dev/null)" 2>/dev/null; then
    kill "$(cat "$PIDFILE" 2>/dev/null)" 2>/dev/null || true
    rm -f "$PIDFILE"
  fi
  pkill -f "$IPFSBIN daemon" 2>/dev/null || true
  sleep 0.5
}

cmd_up() {
  ensure_user || return 1
  ensure_bin || return 1
  ensure_init || return 1
  # RelayClient / Provide / hole-punch are read at daemon start. Stop first so
  # a crash-looping unit isn't rewriting config while we scrub it.
  stop_daemon_for_reconfig
  clear_stale_lock
  configure
  scrub_legacy_provide
  daemon_up
  ensure_landing
  ensure_rendezvous
}

cmd_down() { daemon_down; }

cmd_status() {
  local installed daemon ver pid peers repo smax dfree dtotal dfout
  installed=$([ -x "$IPFSBIN" ] && echo true || echo false)
  daemon=$(daemon_state)
  ver=""; pid=""; peers=0; repo=0; smax=""
  # Free/total bytes on the filesystem that backs the IPFS repo — lets the web
  # slider cap the allocation at what the disk can physically hold. df -PB1 →
  # POSIX columns in 1-byte blocks: field 2 = total, field 4 = available.
  dfree=0; dtotal=0
  dfout=$(df -PB1 "$DIR" 2>/dev/null | awk 'NR==2{print $2" "$4}')
  if [ -n "$dfout" ]; then dtotal=${dfout%% *}; dfree=${dfout##* }; fi
  [ -z "$dtotal" ] && dtotal=0; [ -z "$dfree" ] && dfree=0
  if [ "$installed" = true ] && [ -f "$DIR/config" ]; then
    # These are local config reads (fast), but time-box them anyway so a wedged
    # repo can't stall the status endpoint.
    ver=$(ipfs_cmd_to 5 version --number 2>/dev/null)
    pid=$(ipfs_cmd_to 5 config Identity.PeerID 2>/dev/null)
    smax=$(ipfs_cmd_to 5 config Datastore.StorageMax 2>/dev/null)
    # `repo stat` walks the datastore and can be slow / lock-blocked, so only run
    # it (and swarm peers, which needs the API) when the daemon is actually up.
    if [ "$daemon" = active ]; then
      repo=$(ipfs_cmd_to 5 repo stat 2>/dev/null | awk '/RepoSize/{print $2; exit}')
      peers=$(ipfs_cmd_to 5 swarm peers 2>/dev/null | wc -l | tr -d ' ')
    fi
  fi
  printf '{"installed":%s,"daemon":"%s","version":"%s","peer_id":"%s","peers":%d,"repo_bytes":%s,"storage_max":"%s","disk_free_bytes":%s,"disk_total_bytes":%s,"gateway_port":%d}\n' \
    "$installed" "$daemon" "${ver:-}" "${pid:-}" "${peers:-0}" "${repo:-0}" "${smax:-}" "${dfree:-0}" "${dtotal:-0}" "$GATEWAY_PORT"
}

cmd_storage() {
  local size="${1:-}"
  [ -z "$size" ] && { log "usage: storage <size e.g. 10GB>"; return 1; }
  case "$size" in *[!0-9GMKTBgmktb]*) log "bad size"; return 1;; esac
  ipfs_cmd config Datastore.StorageMax "$size" >/dev/null 2>&1 || { log "set storage failed"; return 1; }
  # Restart to pick up the new cap (and, on systemd hosts, re-assert the unit so
  # nodes provisioned before --enable-gc landed get periodic GC — without it
  # StorageMax is just a number kubo reports but never enforces: pinned models
  # are always kept; only unpinned cached/shared blocks are reclaimed).
  daemon_restart
  echo "$size"
}

# A CID is base58/base32 text. Refusing anything else here means an argument
# can never be read by kubo as an option (a leading "-") no matter who calls.
is_cid() { case "${1:-}" in ''|*[!A-Za-z0-9]*) return 1 ;; esac; return 0; }
cmd_pin()   { is_cid "${1:-}" || { log "bad cid"; return 1; }; ipfs_cmd pin add -- "$1" 2>&1; }
cmd_unpin() { is_cid "${1:-}" || { log "bad cid"; return 1; }; ipfs_cmd pin rm -- "$1" 2>&1; }
cmd_pins()  { ipfs_cmd pin ls --type=recursive 2>/dev/null | awk '{print $1}'; }
cmd_add()   { ipfs_cmd add -rQ -- "${1:-}" 2>/dev/null; }
# add-fixed <path> — add with the import parameters spelled out, so the CID of
# given bytes is the same on every Orb whatever kubo version or config defaults
# it runs. Used for vendor mirrors (e.g. Hailo .hef files): every Orb that
# mirrors the same file must land on the same CID to share one swarm. 1 MiB
# chunks also mean 4x fewer blocks to store, index and announce than the
# 256 KiB default.
cmd_add_fixed() {
  ipfs_cmd add -rQ --cid-version=1 --raw-leaves=true --chunker=size-1048576 --hash=sha2-256 -- "${1:-}" 2>/dev/null
}
# cat <path> [max-bytes] — with a limit, return at most that many bytes and
# give up after 60 s. Cards, READMEs and thumbnails are fetched just by
# browsing the index and name content published by strangers, so an unbounded
# cat let any peer make the caller buffer gigabytes or wait forever.
cmd_cat() {
  local path="${1:-}" max="${2:-}"
  case "$max" in
    ''|*[!0-9]*) ipfs_cmd_to 300 cat -- "$path" 2>/dev/null ;;
    *)           ipfs_cmd_to 60 cat --length="$max" -- "$path" 2>/dev/null ;;
  esac
}
# Best-effort direct swarm connection (multiaddr), used before pinning a
# peer's model so LAN/tailnet fetches don't wait on DHT routing.
cmd_connect() { ipfs_cmd swarm connect "${1:-}" 2>&1 || true; }
cmd_id()      { ipfs_cmd id -f='<id>' 2>/dev/null; }
cmd_addrs()   { ipfs_cmd id -f='<addrs>' 2>/dev/null; }
cmd_peers()   { ipfs_cmd swarm peers 2>/dev/null; }
# Amino DHT: list PeerIDs currently providing the rendezvous beacon (or a CID).
cmd_findprovs() {
  local cid="${1:-$RENDEZVOUS_CID}"
  # -n is a cap, not a guarantee. The modelshare daemon unions this with the
  # peer ids other Orbs gossip, so one partial DHT answer still reaches the mesh.
  ipfs_cmd routing findprovs -n 200 "$cid" 2>/dev/null || ipfs_cmd dht findprovs "$cid" 2>/dev/null
}

# Pin the rendezvous beacon and re-announce it. Safe to call on a live daemon
# (modelshare does, every few minutes) so a node is findable without waiting
# for the 22h reprovide cycle. Provide runs in the background.
cmd_beacon() {
  local cid json="$RENDEZVOUS_JSON" want="$RENDEZVOUS_CID"
  if [ "${1:-}" = git ]; then json="$GIT_RENDEZVOUS_JSON"; want="$GIT_RENDEZVOUS_CID"; fi
  cid=$(printf '%s\n' "$json" | ipfs_cmd block put --cid-codec=raw --mhtype=sha2-256 --pin 2>/dev/null || true)
  [ -n "$cid" ] || { log "beacon pin failed"; return 1; }
  ( ipfs_cmd routing provide "$want" >/dev/null 2>&1 || true ) &
  echo "$cid"
}
# Bitswap ledger (bytes served vs received) — powers the Model Karma gauge.
cmd_bitswap_stat() { ipfs_cmd bitswap stat 2>/dev/null; }
# Model Share gossip primitives (used by aeon-modelshare):
#   pub <topic>    publish stdin to a pubsub topic
#   sub <topic>    stream messages on a pubsub topic (one per line, blocks)
#   peer <maddr>   add a persistent peer (kept connected across ConnMgr pruning)
cmd_pub() { ipfs_cmd pubsub pub "${1:-}" 2>/dev/null; }
# EXEC (not a child): replace this bash with ipfs so its stdout is the caller's
# fd directly. Going through an extra bash+runuser layer buffers the stream so
# small, infrequent announcements never flush to a reader's pipe — the reason
# subscribers silently received nothing. `exec` fixes that.
cmd_sub() {
  if command -v setpriv >/dev/null 2>&1; then
    exec setpriv --reuid "$SVCUSER" --regid "$SVCUSER" --init-groups -- env IPFS_PATH="$DIR" HOME="$DIR" "$IPFSBIN" pubsub sub "${1:-}"
  fi
  exec runuser -u "$SVCUSER" -- env IPFS_PATH="$DIR" "$IPFSBIN" pubsub sub "${1:-}"
}
# sub-json <topic> — the same stream as JSON envelopes, one per line, each with
# the `from` peer id that libp2p authenticated for the message. Plain `sub`
# prints only the payload, so a subscriber had to believe whatever peer id the
# payload claimed — letting any node rewrite any Orb's catalog.
cmd_sub_json() {
  if command -v setpriv >/dev/null 2>&1; then
    exec setpriv --reuid "$SVCUSER" --regid "$SVCUSER" --init-groups -- env IPFS_PATH="$DIR" HOME="$DIR" "$IPFSBIN" pubsub sub --enc=json "${1:-}"
  fi
  exec runuser -u "$SVCUSER" -- env IPFS_PATH="$DIR" "$IPFSBIN" pubsub sub --enc=json "${1:-}"
}
# Keep discovered Orbs persistently connected: kubo's Peering survives the
# lowpower ConnMgr's aggressive pruning, which otherwise drops the inter-Orb
# link and makes pubsub delivery intermittent.
cmd_peer() { ipfs_cmd swarm peering add "${1:-}" >/dev/null 2>&1 || true; }
# MFS (mutable filesystem) primitives — used to build/EDIT a model directory
# while reusing the (multi-GB) weights by CID reference, so editing a model's
# card/readme/image never re-uploads or re-downloads the weights. All paths are
# MFS paths (e.g. /aeon-build/<id>) except cp's /ipfs/<cid> source.
cmd_mfs_mkdir() { ipfs_cmd files mkdir -p "${1:-}" 2>&1; }
cmd_mfs_cp()    { ipfs_cmd files cp "${1:-}" "${2:-}" 2>&1; }
cmd_mfs_rm()    { ipfs_cmd files rm -r "${1:-}" 2>/dev/null || true; }
cmd_mfs_write() { ipfs_cmd files write --create --truncate "${1:-}" 2>&1; }  # stdin → file
cmd_mfs_hash()  { ipfs_cmd files stat --hash "${1:-}" 2>/dev/null; }

# get <cid> <dest> — materialize a CID (a model directory) to PLAIN files on
# local disk, so the Orb holds a re-pushable copy (rsync to connected systems).
# Runs as root (the supervisor invokes this script as root) reading the
# aeon-ipfs-owned repo, then hands ownership of the output to root so rsync can
# read it. Fetches from the network on demand if the blocks aren't local yet.
cmd_get() {
  local cid="${1:-}" dest="${2:-}"
  [ -z "$cid" ] || [ -z "$dest" ] && { log "usage: get <cid> <dest>"; return 1; }
  case "$cid" in *[!A-Za-z0-9]*) log "bad cid"; return 1;; esac
  install -d "$(dirname "$dest")"
  rm -rf "$dest"
  # Root can read the 0750 aeon-ipfs repo; write the materialized tree to dest.
  env IPFS_PATH="$DIR" "$IPFSBIN" get "$cid" -o "$dest" >/dev/null 2>&1 || { log "ipfs get failed"; return 1; }
  du -sb "$dest" 2>/dev/null | awk '{print $1}'
}

# NOTE on reclaiming space: both `repo gc` and `block rm` must first work out
# what is still pinned, which means walking every pinned model's block tree.
# Measured on an Orb holding ~120 GB of models, EITHER takes minutes, pushes
# the load average past 30, and stalls every other pin/add behind kubo's lock.
# So neither is ever run as a side effect (e.g. of rejecting a download) —
# rejecting just unpins, which is instant. Reclaiming is an explicit action.
#
# gc — reclaim unpinned blocks (failed/partial downloads, unshared models) up to
# the storage cap. Pinned (shared) models are always kept.
cmd_gc() { ipfs_cmd repo gc >/dev/null 2>&1; echo ok; }

# purge <cid> — recover from a failed/stuck download of <cid>: kill any in-flight
# client still fetching it, drop the pin if one exists, then GC to reclaim the
# orphaned blocks. Successfully-shared (pinned) models are otherwise untouched.
cmd_purge() {
  local cid="${1:-}"
  case "$cid" in ''|*[!A-Za-z0-9]*) : ;; *)
    pkill -f "pin add $cid" 2>/dev/null || true
    pkill -f "get $cid"     2>/dev/null || true
    ipfs_cmd pin rm "$cid" >/dev/null 2>&1 || true ;;
  esac
  ipfs_cmd repo gc >/dev/null 2>&1 || true
  echo ok
}

case "${1:-}" in
  up)      cmd_up ;;
  down)    cmd_down ;;
  prestart) clear_stale_lock; scrub_legacy_provide ;;
  status)  cmd_status ;;
  storage) shift; cmd_storage "$@" ;;
  pin)     shift; cmd_pin "$@" ;;
  unpin)   shift; cmd_unpin "$@" ;;
  gc)      cmd_gc ;;
  purge)   shift; cmd_purge "$@" ;;
  pins)    cmd_pins ;;
  add)     shift; cmd_add "$@" ;;
  add-fixed) shift; cmd_add_fixed "$@" ;;
  cat)     shift; cmd_cat "$@" ;;
  connect) shift; cmd_connect "$@" ;;
  id)      cmd_id ;;
  addrs)   cmd_addrs ;;
  peers)   cmd_peers ;;
  findprovs) shift; cmd_findprovs "$@" ;;
  beacon)  shift; cmd_beacon "$@" ;;
  bitswap-stat) cmd_bitswap_stat ;;
  pub)     shift; cmd_pub "$@" ;;
  sub)     shift; cmd_sub "$@" ;;
  sub-json) shift; cmd_sub_json "$@" ;;
  peer)    shift; cmd_peer "$@" ;;
  mfs-mkdir) shift; cmd_mfs_mkdir "$@" ;;
  mfs-cp)    shift; cmd_mfs_cp "$@" ;;
  mfs-rm)    shift; cmd_mfs_rm "$@" ;;
  mfs-write) shift; cmd_mfs_write "$@" ;;
  mfs-hash)  shift; cmd_mfs_hash "$@" ;;
  get)     shift; cmd_get "$@" ;;
  gateway) echo "$GATEWAY_PORT" ;;
  *) echo "usage: aeon-ipfs {up|down|status|storage <size>|pin <cid>|unpin <cid>|pins|gc|purge <cid>|add <path>|cat <path>|get <cid> <dest>|connect <multiaddr>|id|addrs|peers|findprovs [cid]|pub <topic>|sub <topic>|mfs-{mkdir,cp,rm,write,hash} <path…>|gateway}" >&2; exit 1 ;;
esac
