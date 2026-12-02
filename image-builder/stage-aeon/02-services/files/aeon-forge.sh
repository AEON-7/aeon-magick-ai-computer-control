#!/bin/bash
# aeon-forge — a self-hosted git forge on this Orb, and the Git Share index.
#
# The forge is Forgejo (its long-term-support release, rootless image) in a
# container run by Podman, with:
#   * a hard memory limit, so a large push or clone cannot starve the Orb;
#   * its own network, and no capabilities;
#   * an id mapping that makes every user inside the container — root
#     included — an unprivileged id with no account on the Orb;
#   * SQLite inside its own volume: no second container, no database server.
#
# Git Share is the second copy of the Model Share gossip daemon, on its own
# topic. An Orb can run it without the forge, to mirror other people's
# repositories.
#
# Everything here that touches a repository does so the way a visitor would:
# over the forge's HTTP port, without credentials. A private repository does
# not answer, so it cannot be exported.
#
# OFF by default. Self-bootstrapping like aeon-ipfs: an image without Podman
# installs it on the first `up`, and the first `up` downloads the forge.
#
# Subcommands:
#   up | down | restart | status
#   set memory <MB> | set root-url <url> | set port <n> | set image <ref>
#   admin-create <user> <email>      prints a one-time password
#   ls-remote <owner/repo>           branches and tags a visitor can see
#   export <owner/repo> <branch>     prepare /export/<owner>/<repo>.git for cloning
#   drop <owner/repo>                delete that prepared copy
#   share-up | share-down | share-status
set -uo pipefail

DIR=/var/lib/aeon/forge
DATA="$DIR/data"        # Forgejo's volume: repositories, SQLite database, attachments
ETC="$DIR/etc"          # Forgejo's own app.ini
EXPORT="$DIR/export"    # bare copies prepared for Git Share (written by the container)
ENVFILE="$DIR/forge.env"
CONF=/etc/aeon/forge.conf
UNIT=/etc/systemd/system/aeon-forge.service
NAME=aeon-forge
NET=aeon-forge
# Container id 0 is host id 200000, container id 1000 (the forge) is 201000.
IDMAP_BASE=200000
CUID=1000

SHARE_UNIT=/etc/systemd/system/aeon-gitshare.service
SHARE_DIR=/var/lib/aeon/git-share
SHARE_TOPIC=aeon-git-share/v1
# MUST stay in lockstep with GIT_RENDEZVOUS_CID in aeon-ipfs.
SHARE_RENDEZVOUS=bafkreibc5ebue7c6nhzyfomwech2xyo6loxkdqr3zazfppbpwlxoth6x6y

# Defaults; /etc/aeon/forge.conf (written only by this script) overrides them.
IMAGE=codeberg.org/forgejo/forgejo:15-rootless
MEMORY_MB=768
HTTP_PORT=3300
ROOT_URL=""
# shellcheck disable=SC1090
[ -r "$CONF" ] && . "$CONF"

log() { echo "aeon-forge: $*" >&2; }
have_systemd() { [ -d /run/systemd/system ]; }

write_conf() {
  install -d -m 0755 /etc/aeon
  ( umask 022
    printf 'IMAGE=%q\nMEMORY_MB=%q\nHTTP_PORT=%q\nROOT_URL=%q\n' "$IMAGE" "$MEMORY_MB" "$HTTP_PORT" "$ROOT_URL" >"$CONF.tmp" ) \
    && mv -f "$CONF.tmp" "$CONF"
}

# "owner/repo": the characters a forge allows, no dot-segments, no ".git".
valid_name() {
  local n="${1:-}"
  [[ "$n" =~ ^[A-Za-z0-9][A-Za-z0-9._-]{0,99}/[A-Za-z0-9][A-Za-z0-9._-]{0,99}$ ]] || return 1
  case "$n" in *..*|*.git|*./*|*.) return 1 ;; esac
  return 0
}

ensure_runtime() {
  command -v podman >/dev/null 2>&1 && return 0
  log "installing podman…"
  local pk="podman crun conmon netavark aardvark-dns"
  # shellcheck disable=SC2086
  DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends $pk >/dev/null 2>&1 \
    || { DEBIAN_FRONTEND=noninteractive apt-get update >/dev/null 2>&1 \
         && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends $pk >/dev/null 2>&1; } \
    || { log "could not install podman (no network?)"; return 1; }
  command -v podman >/dev/null 2>&1
}

# Memory limits need the kernel's memory controller. Raspberry Pi OS ships it
# switched off unless the boot command line turns it on.
memory_controller_ok() {
  grep -qw memory /sys/fs/cgroup/cgroup.controllers 2>/dev/null
}

ensure_dirs() {
  local id=$((IDMAP_BASE + CUID))
  install -d -m 0755 "$DIR"
  install -d -m 0750 -o "$id" -g "$id" "$DATA" "$ETC"
  install -d -m 0755 -o "$id" -g "$id" "$EXPORT"
}

default_root_url() {
  local host
  host="$(hostname 2>/dev/null || echo aeon-magick)"
  echo "http://${host}.local:${HTTP_PORT}/"
}

# Settings the forge reads at start. Nothing here is a secret.
write_env() {
  local url="${ROOT_URL:-$(default_root_url)}"
  local domain="${url#*://}"; domain="${domain%%/*}"; domain="${domain%%:*}"
  local gomem=$((MEMORY_MB * 7 / 10))
  ( umask 077; cat >"$ENVFILE.tmp" <<EOF
FORGEJO__database__DB_TYPE=sqlite3
FORGEJO__log__LEVEL=Warn
FORGEJO__server__HTTP_PORT=3000
FORGEJO__server__ROOT_URL=$url
FORGEJO__server__DOMAIN=$domain
FORGEJO__server__DISABLE_SSH=true
FORGEJO__server__START_SSH_SERVER=false
FORGEJO__server__OFFLINE_MODE=true
FORGEJO__security__INSTALL_LOCK=true
FORGEJO__service__DISABLE_REGISTRATION=true
FORGEJO__service__REQUIRE_SIGNIN_VIEW=false
FORGEJO__repository__DEFAULT_PRIVATE=private
FORGEJO__picture__DISABLE_GRAVATAR=true
FORGEJO__federation__ENABLED=false
FORGEJO__indexer__ISSUE_INDEXER_TYPE=db
FORGEJO__cache__ADAPTER=twoqueue
FORGEJO__cache__HOST={"size":100,"recent_ratio":0.25,"ghost_ratio":0.5}
FORGEJO__cron_0X2E_update_checker__ENABLED=false
FORGEJO__git_0X2E_config__pack_0X2E_windowMemory=64m
FORGEJO__git_0X2E_config__pack_0X2E_threads=1
FORGEJO__git_0X2E_config__core_0X2E_packedGitLimit=128m
FORGEJO__git_0X2E_config__core_0X2E_packedGitWindowSize=32m
FORGEJO__git_0X2E_config__core_0X2E_bigFileThreshold=64m
GOMEMLIMIT=${gomem}MiB
EOF
  ) && mv -f "$ENVFILE.tmp" "$ENVFILE"
}

ensure_net() {
  podman network exists "$NET" 2>/dev/null || podman network create "$NET" >/dev/null 2>&1 \
    || { log "could not create the container network"; return 1; }
}

ensure_unit() {
  # memory.max is the hard limit (the forge is stopped and restarted past it);
  # memory.high, a little lower, makes the kernel reclaim and slow it first.
  local high=$((MEMORY_MB * 85 / 100 * 1048576))
  cat >"$UNIT" <<EOF
[Unit]
Description=Aeon Magick — git forge (Forgejo, in a container with a memory limit)
After=network-online.target
Wants=network-online.target
RequiresMountsFor=$DIR
StartLimitIntervalSec=600
StartLimitBurst=5
[Service]
ExecStartPre=-/usr/bin/podman rm -f --ignore $NAME
ExecStart=/usr/bin/podman run --name $NAME --rm --replace \\
  --network $NET --hostname forge \\
  --uidmap 0:$IDMAP_BASE:65536 --gidmap 0:$IDMAP_BASE:65536 \\
  --memory ${MEMORY_MB}m --memory-swap ${MEMORY_MB}m --cgroup-conf=memory.high=${high} \\
  --pids-limit 512 --cpus 2 \\
  --cap-drop all --security-opt no-new-privileges \\
  --read-only --tmpfs /tmp:rw,size=128m,mode=1777 \\
  --publish ${HTTP_PORT}:3000 \\
  --volume $DATA:/var/lib/gitea --volume $ETC:/etc/gitea --volume $EXPORT:/export \\
  --env-file $ENVFILE --log-driver journald \\
  $IMAGE
ExecStop=/usr/bin/podman stop -t 30 $NAME
Restart=on-failure
RestartSec=15
TimeoutStartSec=300
TimeoutStopSec=60
[Install]
WantedBy=multi-user.target
EOF
  systemctl daemon-reload 2>/dev/null || true
}

daemon_state() {
  case " $(systemctl show -p ActiveState -p SubState --value "${1:-aeon-forge.service}" 2>/dev/null | tr '\n' ' ') " in
    *" active "*)            echo active ;;
    *failed*|*auto-restart*) echo failed ;;
    *activating*)            echo starting ;;
    *)                       echo inactive ;;
  esac
}

# Run a command inside the forge container as the forge's own user.
pe() { podman exec --user "$CUID" --env GIT_TERMINAL_PROMPT=0 --env HOME=/tmp "$NAME" "$@"; }

wait_ready() {
  local i=0
  while [ $i -lt 90 ]; do
    curl -fsS -o /dev/null --max-time 3 "http://127.0.0.1:${HTTP_PORT}/api/v1/version" 2>/dev/null && return 0
    [ "$(daemon_state)" = failed ] && return 1
    sleep 2; i=$((i + 1))
  done
  return 1
}

cmd_up() {
  have_systemd || { log "the git forge needs systemd (it is not available in the container build)"; return 1; }
  memory_controller_ok || { log "this kernel has no memory controller, so the memory limit cannot be enforced — add cgroup_enable=memory to the boot command line"; return 1; }
  ensure_runtime || return 1
  ensure_dirs
  [ -f "$CONF" ] || write_conf
  if [ "$(daemon_state)" = active ]; then echo ok; return 0; fi
  if ! podman image exists "$IMAGE" 2>/dev/null; then
    log "downloading $IMAGE…"
    podman pull -q "$IMAGE" >/dev/null 2>&1 || { log "could not download the forge image $IMAGE"; return 1; }
  fi
  ensure_net || return 1
  write_env || { log "could not write the forge settings"; return 1; }
  ensure_unit
  systemctl reset-failed aeon-forge.service 2>/dev/null || true
  systemctl enable --now aeon-forge.service 2>/dev/null || { log "the forge did not start"; return 1; }
  wait_ready || { log "the forge started but is not answering — see: journalctl -u aeon-forge"; return 1; }
  echo ok
}

cmd_down() {
  systemctl disable --now aeon-forge.service 2>/dev/null || true
  echo ok
}

cmd_restart() {
  [ "$(daemon_state)" = active ] || { echo ok; return 0; }
  write_env && ensure_unit
  systemctl restart aeon-forge.service 2>/dev/null || { log "the forge did not restart"; return 1; }
  wait_ready || { log "the forge restarted but is not answering"; return 1; }
  echo ok
}

json_str() { printf '%s' "$1" | sed 's/\\/\\\\/g; s/"/\\"/g'; }

cmd_status() {
  local runtime=false image=false state mem="" admins=""
  command -v podman >/dev/null 2>&1 && runtime=true
  $runtime && podman image exists "$IMAGE" 2>/dev/null && image=true
  state="$(daemon_state)"
  if [ "$state" = active ]; then
    mem="$(podman stats --no-stream --format '{{.MemUsage}}' "$NAME" 2>/dev/null | head -1)"
    admins="$(pe forgejo admin user list --admin 2>/dev/null | tail -n +2 | grep -c . || true)"
  fi
  printf '{"installed":%s,"runtime":%s,"state":"%s","image":"%s","memory_mb":%s,"http_port":%s,"root_url":"%s","mem_usage":"%s","admins":%s,"memory_controller":%s}\n' \
    "$image" "$runtime" "$state" "$(json_str "$IMAGE")" "$MEMORY_MB" "$HTTP_PORT" \
    "$(json_str "${ROOT_URL:-$(default_root_url)}")" "$(json_str "$mem")" "${admins:-0}" \
    "$(memory_controller_ok && echo true || echo false)"
}

cmd_set() {
  case "${1:-}" in
    memory)
      [[ "${2:-}" =~ ^[0-9]{3,4}$ ]] && [ "$2" -ge 256 ] && [ "$2" -le 4096 ] || { log "memory is a number of MB between 256 and 4096"; return 1; }
      MEMORY_MB="$2" ;;
    port)
      [[ "${2:-}" =~ ^[0-9]{4,5}$ ]] && [ "$2" -ge 1024 ] && [ "$2" -le 65535 ] || { log "the port is a number between 1024 and 65535"; return 1; }
      HTTP_PORT="$2" ;;
    root-url)
      local u="${2:-}"
      if [ -n "$u" ]; then
        [[ "$u" =~ ^https?://[A-Za-z0-9.-]+(:[0-9]{1,5})?/?$ ]] || { log "the address looks like http://name.example/ — a host name, an optional port, nothing after it"; return 1; }
        case "$u" in */) ;; *) u="$u/" ;; esac
      fi
      ROOT_URL="$u" ;;
    image)
      [[ "${2:-}" =~ ^[a-z0-9.-]+(/[a-z0-9._-]+)+:[A-Za-z0-9._-]+$ ]] || { log "that is not an image reference"; return 1; }
      IMAGE="$2" ;;
    *) log "usage: aeon-forge set memory|port|root-url|image <value>"; return 2 ;;
  esac
  write_conf && echo ok
}

# The forge creates the account and invents the password; the operator must
# change it at first sign-in. No chosen password ever passes through here.
cmd_admin_create() {
  local user="${1:-}" mail="${2:-}" out pw
  [[ "$user" =~ ^[A-Za-z0-9][A-Za-z0-9._-]{0,39}$ ]] || { log "the user name may use letters, digits, . _ and -"; return 1; }
  [[ "$mail" =~ ^[^[:space:]@]+@[^[:space:]@]+$ ]] || { log "enter an e-mail address"; return 1; }
  [ "$(daemon_state)" = active ] || { log "start the git forge first"; return 1; }
  out="$(pe forgejo admin user create --admin --username "$user" --email "$mail" --random-password --must-change-password=true 2>&1)" \
    || { log "$(printf '%s' "$out" | tail -1)"; return 1; }
  pw="$(printf '%s\n' "$out" | sed -n "s/^generated random password is '\(.*\)'\$/\1/p" | head -1)"
  [ -n "$pw" ] || { log "the account was created but the forge did not report its password — reset it with: forgejo admin user change-password"; return 1; }
  printf '%s\n' "$pw"
}

cmd_ls_remote() {
  local name="${1:-}" out
  valid_name "$name" || { log "not an owner/repository name"; return 1; }
  [ "$(daemon_state)" = active ] || { log "the git forge is not running"; return 1; }
  out="$(pe git -c credential.helper= -c http.followRedirects=false ls-remote "http://127.0.0.1:3000/$name.git" 2>&1)" || {
    case "$out" in
      *"could not read Username"*|*"Authentication failed"*|*"not found"*|*"403"*|*"401"*|*"404"*) log "not public"; return 3 ;;
      *) log "$(printf '%s' "$out" | tail -1)"; return 1 ;;
    esac
  }
  printf '%s\n' "$out"
}

cmd_export() {
  local name="${1:-}" branch="${2:-}" d
  valid_name "$name" || { log "not an owner/repository name"; return 1; }
  [[ "$branch" =~ ^[A-Za-z0-9][A-Za-z0-9._/-]{0,199}$ ]] && [[ "$branch" != *..* ]] || { log "that branch name cannot be shared"; return 1; }
  [ "$(daemon_state)" = active ] || { log "the git forge is not running"; return 1; }
  d="/export/$name.git"
  pe mkdir -p "/export/${name%/*}" || { log "could not prepare the export folder"; return 1; }
  local fresh=false
  if ! pe test -d "$d"; then
    pe git init -q --bare "$d" || { log "could not create the snapshot"; return 1; }
    fresh=true
  fi
  # Fetched over HTTP without credentials: the forge's own access check
  # decides. Only branches and tags; pull-request refs stay behind.
  # unpackLimit=1 keeps each fetched pack as it arrived, so packs already
  # published are never rewritten and two snapshots share their blocks on IPFS.
  pe git -C "$d" -c gc.auto=0 -c fetch.unpackLimit=1 -c credential.helper= -c http.followRedirects=false \
       fetch -q --prune --no-tags --force "http://127.0.0.1:3000/$name.git" \
       '+refs/heads/*:refs/heads/*' '+refs/tags/*:refs/tags/*' 2>/dev/null \
    || { if $fresh; then pe rm -rf "$d"; pe rmdir "/export/${name%/*}" 2>/dev/null; fi; log "not public"; return 3; }
  pe git -C "$d" symbolic-ref HEAD "refs/heads/$branch" || { log "could not set the default branch"; return 1; }
  # Merge small packs once enough have piled up; a large pack is left alone.
  pe git -C "$d" repack -d -q --geometric=2 || { log "could not pack the snapshot"; return 1; }
  pe git -C "$d" pack-refs --all || true
  pe git -C "$d" update-server-info || { log "could not finish the snapshot"; return 1; }
  echo ok
}

cmd_drop() {
  local name="${1:-}"
  valid_name "$name" || { log "not an owner/repository name"; return 1; }
  rm -rf -- "$EXPORT/$name.git"
  rmdir --ignore-fail-on-non-empty "$EXPORT/${name%/*}" 2>/dev/null || true
  echo ok
}

ensure_share_unit() {
  install -d -m 0755 "$SHARE_DIR" /run/aeon
  cat >"$SHARE_UNIT" <<EOF
[Unit]
Description=Aeon Magick — Git Share gossip (git repositories on IPFS)
After=aeon-ipfs-boot.service network-online.target
Wants=network-online.target
[Service]
Type=simple
Environment=AEON_SHARE_NAME=gitshare
Environment=AEON_SHARE_TOPIC=$SHARE_TOPIC
Environment=AEON_SHARE_RENDEZVOUS=$SHARE_RENDEZVOUS
Environment=AEON_SHARE_BEACON=git
Environment=AEON_MODELS_DIR=$SHARE_DIR
Environment=AEON_SHARE_BINDING=/var/lib/aeon/ipfs-models/orb-binding.json
ExecStart=/usr/local/bin/aeon-modelshare
Restart=on-failure
RestartSec=15
[Install]
WantedBy=multi-user.target
EOF
  systemctl daemon-reload 2>/dev/null || true
}

cmd_share_up() {
  have_systemd || { log "Git Share needs systemd"; return 1; }
  [ "$(daemon_state aeon-gitshare.service)" = active ] && { echo ok; return 0; }
  ensure_share_unit
  systemctl enable --now aeon-gitshare.service 2>/dev/null || { log "Git Share did not start"; return 1; }
  echo ok
}

cmd_share_down() {
  systemctl disable --now aeon-gitshare.service 2>/dev/null || true
  echo ok
}

cmd_share_status() { printf '{"state":"%s"}\n' "$(daemon_state aeon-gitshare.service)"; }

case "${1:-}" in
  up)           cmd_up ;;
  down)         cmd_down ;;
  restart)      cmd_restart ;;
  status)       cmd_status ;;
  set)          shift; cmd_set "$@" ;;
  admin-create) shift; cmd_admin_create "$@" ;;
  ls-remote)    shift; cmd_ls_remote "$@" ;;
  export)       shift; cmd_export "$@" ;;
  drop)         shift; cmd_drop "$@" ;;
  share-up)     cmd_share_up ;;
  share-down)   cmd_share_down ;;
  share-status) cmd_share_status ;;
  *) echo "usage: aeon-forge {up|down|restart|status|set …|admin-create <user> <email>|ls-remote <owner/repo>|export <owner/repo> <branch>|drop <owner/repo>|share-up|share-down|share-status}" >&2; exit 2 ;;
esac
