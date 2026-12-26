#!/usr/bin/env bash
# Provision a Linux server as a hosted-runners host: the motor-vm-helper
# root service, the unprivileged motor-host TLS agent, their configs and keys,
# and the agent's one firewall exception. Run as root on the server, from a
# checkout of this repository. docs/hosted-host.md has the full procedure.
#
#   install.sh --checkout DIR --host-id ID --uplink IFACE --per-job-settings FILE
#              [--job-vm-settings FILE] [--jwks-url URL] [--build]
#              [--target-dir DIR] [--port N] [--public-ip IPV4]
#   install.sh --checkout DIR --check [--public-ip IPV4]
#   install.sh --checkout DIR --start [--public-ip IPV4]
#   install.sh --checkout DIR --stop
#
# Installing is idempotent and never enables or starts a motor unit. It restarts
# journald and applies inotify limits after installing the host drop-ins.
# A config or unit that differs from what this script would write is shown as a
# diff and replaced only after a y answer (end of input is no); the old file is kept as
# <file>.bak-<UTC time>. Keys are created only when none exist and are never
# replaced. The installed helper keeps its job VM settings unless the operator
# passes --job-vm-settings. --check validates the installed configs and jobs
# slice without changing them.
# --start runs the same checks,
# then opens the agent's firewall port and enables and starts both units: the
# broker places work on this host from its first signed heartbeat, so this is
# the only step that puts it into service, and an enabled unit would otherwise
# start on the next reboot. --stop takes the host out of service: it disables and
# stops both units and closes the port, keeping keys, journal, configs and job
# storage. It doesn't end jobs: job VMs keep running and the next start takes
# them over. Wait until none is left before stopping.
set -euo pipefail

HOST_USER=motor-host
HOST_BINARY=/usr/local/bin/motor-host
HELPER_BINARY=/usr/local/libexec/motor-vm-helper
FIRECRACKER_DIR=/usr/local/lib/firecracker/1.17.0
HOST_CONFIG=/etc/motor-host/host.json
HELPER_CONFIG=/etc/motor-vm-helper.json
NETWORK_CONFIG=/etc/motor-network.json
KEY_DIR=/etc/motor-host/keys
SIGNING_KEY=$KEY_DIR/host-signing.key
TLS_CERT=$KEY_DIR/tls.crt
TLS_KEY=$KEY_DIR/tls.key
JOURNAL_DIR=/var/lib/motor-host
STORAGE=/var/lib/motor-vm
HELPER_SOCKET=/run/motor-vm-helper.sock
UNIT_DIR=/etc/systemd/system

usage() {
  sed -n '2,/^set -euo pipefail/{ /^set -euo pipefail/d; s/^# \{0,1\}//; p; }' "$0" >&2
  exit 2
}

checkout='' target_dir=/srv/build/target build=0 mode=install
port='' host_id='' public_ip='' uplink=''
host_mode='' per_job_settings='' job_vm_settings='' jwks_url=''
while [ $# -gt 0 ]; do
  case "$1" in
    --checkout) checkout=${2:?}; shift 2 ;;
    --target-dir) target_dir=${2:?}; shift 2 ;;
    --build) build=1; shift ;;
    --check|--start|--stop)
      [ "$mode" = install ] || { echo "--check, --start and --stop are exclusive" >&2; exit 2; }
      mode=${1#--}; shift ;;
    --port) port=${2:?}; shift 2 ;;
    --host-id) host_id=${2:?}; shift 2 ;;
    --public-ip) public_ip=${2:?}; shift 2 ;;
    --job-vm-settings) job_vm_settings=${2:?}; shift 2 ;;
    --jwks-url) jwks_url=${2:?}; shift 2 ;;
    --uplink) uplink=${2:?}; shift 2 ;;
    --mode) host_mode=${2:?}; shift 2 ;;
    --per-job-settings) per_job_settings=${2:?}; shift 2 ;;
    -h|--help) usage ;;
    *) echo "unknown argument: $1" >&2; usage ;;
  esac
done
[ -n "$checkout" ] || usage
if [ "$mode" = install ]; then
  [ -n "$host_id" ] || { echo "installing needs --host-id" >&2; exit 2; }
  [ -n "$uplink" ] || { echo "installing needs --uplink (no default)" >&2; exit 2; }
  [ -n "$per_job_settings" ] || { echo "installing needs --per-job-settings (no defaults)" >&2; exit 2; }
  [ "${host_mode:-per_job}" = per_job ] || { echo "--mode must be per_job" >&2; exit 2; }
elif [ "$build" = 1 ] || [ -n "$host_id$port$uplink$host_mode$per_job_settings$job_vm_settings$jwks_url" ]; then
  echo "--$mode uses the installed configs; --build, --host-id, --uplink, --port, --mode, --per-job-settings, --job-vm-settings and --jwks-url are install options" >&2
  exit 2
fi
# Changes are made only when installing; --start changes nothing until every
# check has passed.
check=1
[ "$mode" = install ] && check=0
[ "$(uname -s)" = Linux ] || { echo "hosted hosts are Linux" >&2; exit 1; }
[ "$(id -u)" = 0 ] || { echo "run as root (sudo)" >&2; exit 1; }
checkout=$(cd "$checkout" && pwd -P)
here=$checkout/script/hosted-host
[ -f "$here/hosted_host.py" ] || { echo "$checkout is not a motor checkout" >&2; exit 1; }

problems=0
skipped=0
fail() { echo "FAIL: $*" >&2; problems=$((problems + 1)); }
ok() { echo "ok: $*"; }
render() { python3 "$here/hosted_host.py" "$@"; }
# One field of an installed JSON config; for "listen", just its port.
installed() {
  python3 -c '
import json, sys
value = json.load(open(sys.argv[1]))[sys.argv[2]]
print(value.rsplit(":", 1)[1] if sys.argv[2] == "listen" else value)' "$1" "$2"
}
# The helper refuses a config below a folder that others can write to, as /tmp
# is, so its config can't be staged and checked there.
scratch=$(mktemp -d /run/motor-install.XXXXXX)
trap 'rm -rf "$scratch"' EXIT

# The mode string stat prints for a file: owner:group octal-mode.
attrs() { stat -c '%U:%G %a' "$1"; }

# Install one file, or report whether it is installed. kind is "config" (diff and
# ask before replacing) or "binary" (replace a different build without asking).
place() {
  local kind=$1 src=$2 dest=$3 owner=$4 mode=$5
  if [ -f "$dest" ] && [ ! -L "$dest" ] && cmp -s "$src" "$dest"; then
    if [ "$(attrs "$dest")" = "$owner $mode" ]; then
      ok "$dest"
    elif [ "$check" = 1 ]; then
      fail "$dest is $(attrs "$dest"), expected $owner $mode"
    else
      chown "$owner" "$dest" && chmod "$mode" "$dest" && ok "$dest (ownership and mode fixed)"
    fi
    return
  fi
  if [ "$check" = 1 ]; then
    if [ -e "$dest" ] && [ "$kind" = config ]; then diff -u "$dest" "$src" || true; fi
    fail "$dest is $( [ -e "$dest" ] && echo 'different from this checkout' || echo missing )"
    return
  fi
  if [ "$kind" = config ]; then
    echo "== $dest"
    if [ -e "$dest" ]; then diff -u "$dest" "$src" || true; else echo "(new file)"; fi
    local answer=
    read -r -p "Install $dest? [y/N] " answer || true
    if [ "$answer" != y ]; then
      echo "skipped $dest"
      skipped=$((skipped + 1))
      return
    fi
  fi
  [ -e "$dest" ] && cp -p "$dest" "$dest.bak-$(date -u +%Y%m%dT%H%M%SZ)"
  if [ "$dest" = "$NETWORK_CONFIG" ]; then
    render install-network-settings --source "$src"
  else
    install -o "${owner%%:*}" -g "${owner##*:}" -m "$mode" "$src" "$dest"
  fi
  echo "installed $dest"
}

# Create a directory with an exact owner and mode, or report that it is so.
directory() {
  local path=$1 owner=$2 mode=$3
  if [ -d "$path" ] && [ ! -L "$path" ] && [ "$(attrs "$path")" = "$owner $mode" ]; then
    ok "$path/"
  elif [ "$check" = 1 ]; then
    fail "$path/ is $( [ -d "$path" ] && attrs "$path" || echo missing ), expected $owner $mode"
  else
    install -d -o "${owner%%:*}" -g "${owner##*:}" -m "$mode" "$path"
    ok "$path/ created or corrected"
  fi
}

preflight() {
  if render check-uplink --uplink "$uplink" --public-ip "$public_ip"; then
    ok "uplink $uplink is ready"
  else
    fail "uplink $uplink is not ready"
  fi
  for tool in python3 ufw runuser systemctl findmnt; do
    command -v "$tool" >/dev/null || fail "missing $tool"
  done
  local version
  for name in firecracker jailer; do
    version=$("$FIRECRACKER_DIR/$name" --version 2>/dev/null || true)
    if [[ "$version" == *1.17.0* ]]; then
      ok "$FIRECRACKER_DIR/$name is 1.17.0"
    else
      fail "$FIRECRACKER_DIR/$name is missing or not 1.17.0"
    fi
  done
  # The storage view is installed by the VM storage step and must already be a
  # private bind mount; this script never changes it.
  # The mount unit's installed name must be the systemd escape of its path,
  # which contains a backslash; the checkout keeps it under a portable name
  # because Windows checkouts cannot hold a backslash in a file name.
  local source unit
  for pair in 'motor-vm-storage.mount:var-lib-motor\x2dvm.mount' \
    motor-vm-storage-private.service:motor-vm-storage-private.service; do
    source=${pair%%:*}
    unit=${pair#*:}
    if cmp -s "$checkout/crates/motor-vm-helper/systemd/$source" "$UNIT_DIR/$unit"; then
      ok "$UNIT_DIR/$unit matches the checkout"
    else
      fail "$UNIT_DIR/$unit is missing or differs; see docs/linux-microvm.md#install"
    fi
  done
  if mountpoint -q "$STORAGE" && [ "$(findmnt -n -o PROPAGATION "$STORAGE")" = private ]; then
    ok "$STORAGE is a private mount"
  else
    fail "$STORAGE is not a mounted private view"
  fi
  if render check-capacity; then
    ok "host capacity and jobs slice"
  else
    fail "host capacity or jobs slice; see docs/hosted-host.md#host-capacity"
  fi
}

build_binaries() {
  local owner
  owner=$(stat -c %U "$checkout")
  [ "$owner" != root ] || { echo "refusing to build a root-owned checkout as root" >&2; exit 1; }
  echo "building as $owner in $checkout (target dir $target_dir)"
  # shellcheck disable=SC2016 # expanded by the inner shell from its arguments
  runuser -u "$owner" -- bash -c '
    set -euo pipefail
    [ -f /srv/build/runner.env ] && source /srv/build/runner.env
    # A dedicated host has no SSH runner environment; rustup installs here.
    if ! command -v cargo >/dev/null && [ -f "$HOME/.cargo/env" ]; then source "$HOME/.cargo/env"; fi
    export CARGO_TARGET_DIR=$2
    cd "$1"
    cargo build --release --locked -p motor-host -p motor-vm-helper
  ' _ "$checkout" "$target_dir"
}

account() {
  if id -u "$HOST_USER" >/dev/null 2>&1; then
    local uid shell
    uid=$(id -u "$HOST_USER")
    shell=$(getent passwd "$HOST_USER" | cut -d: -f7)
    if [ "$uid" -gt 0 ] && [ "$uid" -lt 1000 ] && [ "$shell" = /usr/sbin/nologin ]; then
      ok "system account $HOST_USER ($uid)"
    else
      fail "$HOST_USER exists but is not a nologin system account (uid $uid, shell $shell)"
    fi
  elif [ "$check" = 1 ]; then
    fail "account $HOST_USER is missing"
  else
    useradd --system --user-group --no-create-home --home-dir /nonexistent --shell /usr/sbin/nologin "$HOST_USER"
    ok "created system account $HOST_USER ($(id -u "$HOST_USER"))"
  fi
}

binaries() {
  local release=$target_dir/release
  for built in "$release/motor-host" "$release/motor-vm-helper"; do
    [ -x "$built" ] || { fail "missing build output $built; run with --build or build it first"; return; }
  done
  if [ "$check" = 0 ] && [ ! -d /usr/local/libexec ]; then
    install -d -o root -g root -m 755 /usr/local/libexec
  fi
  place binary "$release/motor-host" "$HOST_BINARY" root:root 755
  place binary "$release/motor-vm-helper" "$HELPER_BINARY" root:root 755
}

stage_host_config() {
  render host --host-id "$host_id" --port "$port" --per-job-settings "$per_job_settings" > "$scratch/host.json"
  if [ "$check" = 1 ]; then
    "$HOST_BINARY" check-config "$HOST_CONFIG"
  else
    "$target_dir/release/motor-host" check-config "$scratch/host.json"
  fi
}

# The binary checks the full file; the field comparison ignores formatting.
managed_config() {
  local source=$1 target=$2 validator=$3
  if [ "$check" = 1 ]; then
    if [ ! -f "$target" ] || [ -L "$target" ] || [ "$(attrs "$target")" != 'root:root 644' ]; then
      fail "$target must be a root:root 644 regular file"
    elif render verify-installed "$target" "$source"; then
      ok "$target"
    else
      fail "$target does not match the host settings"
    fi
  elif [ -f "$target" ] && [ ! -L "$target" ] && [ "$(attrs "$target")" = 'root:root 644' ] &&
       render verify-installed "$target" "$source" 2>/dev/null && "$validator" check-config "$target"; then
    ok "$target"
  else
    place config "$source" "$target" root:root 644
  fi
}

# Render the helper config and let the helper binary that will read it check it:
# the built one when installing, the installed one otherwise.
helper_staged=0
stage_helper_config() {
  local uid gid
  uid=$(id -u "$HOST_USER" 2>/dev/null) || { fail "cannot render configs without $HOST_USER"; return; }
  gid=$(id -g "$HOST_USER")
  local helper_args=(helper --uid "$uid" --gid "$gid" --host-id "$host_id" --uplink "$uplink"
    --public-ip "$public_ip" --per-job-settings "$per_job_settings")
  [ -z "$job_vm_settings" ] || helper_args+=(--job-vm-settings "$job_vm_settings")
  [ -z "$jwks_url" ] || helper_args+=(--jwks-url "$jwks_url")
  render "${helper_args[@]}" > "$scratch/helper.json" || { fail "cannot render helper config"; return; }
  if [ "$check" = 1 ]; then
    "$HELPER_BINARY" check-config "$HELPER_CONFIG" || { fail "installed helper configuration"; return; }
  else
    "$target_dir/release/motor-vm-helper" check-config "$scratch/helper.json" || { fail "rendered helper configuration"; return; }
  fi
  helper_staged=1
}

configs() {
  [ "$helper_staged" = 1 ] || return 0
  local host_validator=$HOST_BINARY helper_validator=$HELPER_BINARY
  if [ "$check" = 0 ]; then
    host_validator=$target_dir/release/motor-host
    helper_validator=$target_dir/release/motor-vm-helper
  fi
  directory /etc/motor-host root:root 755
  directory "$KEY_DIR" "$HOST_USER:$HOST_USER" 700
  directory "$JOURNAL_DIR" "$HOST_USER:$HOST_USER" 700
  managed_config "$scratch/host.json" "$HOST_CONFIG" "$host_validator"
  managed_config "$scratch/helper.json" "$HELPER_CONFIG" "$helper_validator"
  render network --uplink "$uplink" --public-ip "$public_ip" > "$scratch/network.json" || { fail "cannot render network settings"; return; }
  place config "$scratch/network.json" "$NETWORK_CONFIG" root:root 644
}

host_configs() {
  if [ -d /etc/needrestart ]; then
    directory /etc/needrestart/conf.d root:root 755
    cat > "$scratch/needrestart.conf" <<'NEEDRESTART'
# Never let package installs restart services on a hosted host: restarting
# motor-vm-helper also restarts motor-host and cuts every connected client off.
# Job VMs keep running and the next start takes them over. List only.
$nrconf{restart} = "l";
NEEDRESTART
    place config "$scratch/needrestart.conf" /etc/needrestart/conf.d/90-motor-list-only.conf root:root 644
  fi
  directory /etc/systemd/journald.conf.d root:root 755
  directory /etc/sysctl.d root:root 755
  place config "$checkout/script/runner/journald/60-motor-retention.conf" /etc/systemd/journald.conf.d/60-motor-retention.conf root:root 644
  place config "$checkout/script/runner/sysctl/60-motor-inotify.conf" /etc/sysctl.d/60-motor-inotify.conf root:root 644
  if [ "$check" = 0 ] && [ "$problems" = 0 ] && [ "$skipped" = 0 ]; then
    systemctl restart systemd-journald
    sysctl -p /etc/sysctl.d/60-motor-inotify.conf
  fi
}

units() {
  place config "$checkout/crates/motor-vm-helper/systemd/motor-vm-helper.service" "$UNIT_DIR/motor-vm-helper.service" root:root 644
  place config "$checkout/crates/motor-host/systemd/motor-host.service" "$UNIT_DIR/motor-host.service" root:root 644
  if [ "$check" = 0 ]; then
    systemctl daemon-reload || fail "systemctl daemon-reload failed"
  fi
  for unit in motor-vm-helper.service motor-host.service; do
    echo "status: $unit $(systemctl is-enabled "$unit" 2>/dev/null || true) $(systemctl is-active "$unit" 2>/dev/null || true)"
  done
}

keys() {
  local present=0
  for file in "$SIGNING_KEY" "$TLS_CERT" "$TLS_KEY"; do
    if [ -e "$file" ] || [ -L "$file" ]; then
      present=$((present + 1))
      [ "$(attrs "$file")" = "$HOST_USER:$HOST_USER 600" ] || fail "$file is $(attrs "$file"), expected $HOST_USER:$HOST_USER 600"
    fi
  done
  if [ "$present" = 3 ]; then
    ok "host keys exist (never replaced)"
  elif [ "$present" != 0 ]; then
    fail "only $present of the 3 host key files exist; investigate before generating new keys"
  elif [ "$check" = 1 ]; then
    fail "host keys are missing"
  else
    if (cd / && runuser -u "$HOST_USER" -- "$HOST_BINARY" keygen --signing-key "$SIGNING_KEY" \
      --tls-cert "$TLS_CERT" --tls-key "$TLS_KEY" --host-id "$host_id" --endpoint "$public_ip:$port") >/dev/null; then
      ok "generated host keys"
    else
      fail "keygen failed"
    fi
  fi
}

# The inbound policy holds: SSH, plus (when given) the agent's port. The rule
# itself is added by --start and removed by --stop.
firewall() {
  if python3 "$checkout/script/runner/inbound_policy.py" ${1:+--host-agent-port "$1"}; then
    ok "inbound policy: SSH${1:+ and $1/tcp (IPv4)} only"
  else
    fail "inbound policy check failed"
  fi
}

enrollment() {
  echo "== enrollment facts for the broker's register-host"
  (cd / && runuser -u "$HOST_USER" -- "$HOST_BINARY" show-enrollment "$HOST_CONFIG" --endpoint "$public_ip:$port") \
    || fail "show-enrollment failed"
}

start_units() {
  # The one inbound exception besides SSH: IPv4 TCP to the agent's port, named
  # motor-host-agent. script/runner/inbound_policy.py (also run by setup.sh
  # with RUNNER_HOST_AGENT_PORT) accepts exactly this rule.
  ufw allow in proto tcp from any to 0.0.0.0/0 port "$port" comment motor-host-agent
  python3 "$checkout/script/runner/inbound_policy.py" --host-agent-port "$port"
  systemctl enable --now motor-vm-helper.service
  for _ in $(seq 1 50); do [ -S "$HELPER_SOCKET" ] && break; sleep 0.2; done
  [ -S "$HELPER_SOCKET" ] || { systemctl status --no-pager motor-vm-helper.service || true; echo "helper socket did not appear" >&2; exit 1; }
  systemctl enable --now motor-host.service
  sleep 2
  systemctl is-active motor-host.service || { journalctl -u motor-host.service -n 50 --no-pager; exit 1; }
  echo "started: motor-vm-helper.service and motor-host.service; the host is placeable after its first heartbeat"
}

stop_units() {
  # Stop the agent first so it sends no further heartbeat, then the helper.
  # Job VMs keep running and the next start takes them over. Nothing on disk is
  # removed.
  systemctl disable --now motor-host.service || fail "cannot stop motor-host.service"
  systemctl disable --now motor-vm-helper.service || fail "cannot stop motor-vm-helper.service"
  # Delete the agent rule by number, highest first so earlier numbers stay valid.
  local numbers
  numbers=$(ufw status numbered | sed -n "s/^\[ *\([0-9]*\)\] $port\/tcp .*# motor-host-agent\$/\1/p" | sort -rn)
  for number in $numbers; do
    ufw --force delete "$number" || fail "cannot delete firewall rule $number"
  done
  firewall ""
  if [ "$problems" != 0 ]; then
    echo "$problems problem(s) while stopping" >&2
    exit 1
  fi
  echo "stopped: both units disabled and stopped, port $port closed"
}

if [ "$mode" != install ]; then
  [ -f "$HOST_CONFIG" ] || { echo "--$mode needs the installed $HOST_CONFIG; install first" >&2; exit 1; }
  port=$(installed "$HOST_CONFIG" listen)
  host_id=$(installed "$HOST_CONFIG" host_id)
  if [ "$mode" != stop ]; then
    [ "$(installed "$HOST_CONFIG" mode)" = per_job ] || { echo "host config must specify mode per_job" >&2; exit 1; }
    per_job_settings=$scratch/per-job.json
    python3 -c 'import json,sys; print(json.dumps(json.load(open(sys.argv[1]))["per_job"]))' "$HOST_CONFIG" > "$per_job_settings"
    uplink=$(installed "$HELPER_CONFIG" uplink)
    installed_ip=$(installed "$HELPER_CONFIG" public_ipv4)
    [ -z "$public_ip" ] || [ "$public_ip" = "$installed_ip" ] || { echo "--public-ip differs from the installed uplink address" >&2; exit 2; }
    public_ip=$installed_ip
  fi
fi
port=${port:-8443}
[[ "$port" =~ ^[1-9][0-9]{3,4}$ ]] || { echo "invalid port $port" >&2; exit 2; }
if [ "$mode" = stop ]; then
  stop_units
  exit 0
fi

[ -n "$public_ip" ] || public_ip=$(render public-ip)
echo "hosted host $host_id endpoint $public_ip:$port ($mode)"
[ "$build" = 1 ] && build_binaries
# Stage and validate per-job settings before installing binaries, accounts or
# configs. The built host supplies the schema and the host's online CPU rule.
stage_host_config
preflight
# Check and start can keep collecting read-only diagnostics after a failure.
# Install must stop before account creation or writes to installed files.
if [ "$mode" = install ] && [ "$problems" != 0 ]; then
  echo "$problems preflight problem(s); not installed" >&2
  exit 1
fi
account
stage_helper_config
if [ "$mode" = install ] && [ "$problems" != 0 ]; then
  echo "$problems problem(s); no binary, config or unit was replaced" >&2
  exit 1
fi
binaries
configs
host_configs
units
keys
firewall "$port"
enrollment
if [ "$problems" != 0 ] || [ "$skipped" != 0 ]; then
  echo "$problems problem(s), $skipped declined change(s); not complete" >&2
  exit 1
fi
if [ "$mode" = start ]; then
  start_units
else
  echo "hosted host $( [ "$mode" = check ] && echo verified || echo installed ); no motor services were enabled or started"
fi
