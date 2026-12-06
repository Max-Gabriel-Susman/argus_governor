#!/usr/bin/env bash
# The remote access drill (docs/remote-access.md), PASS or FAIL, all on this
# machine's loopback:
#
#     sudo scripts/access-drill.sh
#
# What runs: the access service (governor_access) in a directory of its own;
# the relay's sshd, from fleet/relay/sshd_config.example; the gateway's
# sshd, from deploy/ssh/sshd_config; the tunnel between them, autossh with
# deploy/governor-tunnel.service's own command line; the reaper, following
# the gateway's sshd log; a stand-in for the PLC (simulated: it answers
# "plc") and one for something else on the field network ("other"); and,
# for the revocation, the update server and the updater, which carries the
# list from one to the other. Operators connect as fleet/ssh_config.example
# says, through the relay.
#
#   1. Only loopback listens: the gateway's sshd, and the relay's port for
#      the site, which the tunnel opened.
#   2. A plc grant reaches the PLC, and its login is on the record at the
#      gateway: the grant's key ID and serial.
#   3. The same grant's forward to anything else is refused, and logged.
#   4. A plc grant gets no shell or command.
#   5. A shell grant gets a shell, and no forward.
#   6. Another site's grant, a certificate from another CA and a plain key
#      are refused.
#   7. An expired certificate is refused.
#   8. A grant that runs out mid-session: the reaper ends the session.
#   9. An uplink outage (simulated: the relay's sshd is stopped, then
#      started again): the tunnel comes back by itself, and the PLC is
#      reached through it again.
#  10. A revocation: governor_access revoke, then governor_fleet
#      revocations; the updater installs the list from the rollout, the
#      gateway's sshd refuses the certificate, and the reaper ends its open
#      session.
#
# Two settings differ from deploy/ssh/sshd_config, and the relay example:
# UsePAM no, since PAM's session modules want a login system a container
# doesn't have, and StrictModes no, since the drill's files live under a
# temporary directory sshd would otherwise refuse. The ports differ too
# (ACCESS_DRILL_PORT_BASE, default 17200), but the gateway's sshd keeps 2222,
# which the tunnel's unit and the reaper's name.
#
# It needs root, for sshd to log users in, and openssh-server,
# openssh-client, autossh, python3, iproute2 (ss) and util-linux (unshare).
# It changes nothing on the machine: it runs in a mount namespace of its own,
# where its users (governor-operator, tunnel, operator) are added to private
# copies of /etc/passwd, /etc/group and /etc/shadow. The one thing it may
# make is /run/sshd, the empty directory Ubuntu's sshd makes at boot. Where
# it can't make a namespace (a container without CAP_SYS_ADMIN, such as
# CI's), it changes those three files in place, and puts them back when it ends, but only with
# ACCESS_DRILL_THROWAWAY=1, which says the machine is a throwaway one, as in
# CI. Without root, the tools or one of those two ways, it says SKIP and
# exits 0, unless ACCESS_DRILL_STRICT is 1, as in CI.

set -euo pipefail
cd "$(dirname "$0")/.."

target="${CARGO_TARGET_DIR:-target}"
bin=$(realpath -m "$target/debug")
strict="${ACCESS_DRILL_STRICT:-0}"
base="${ACCESS_DRILL_PORT_BASE:-17200}"

say() {
    printf 'access-drill: %s\n' "$*"
}

fail() {
    printf 'access-drill: FAIL: %s\n' "$*" >&2
    if [[ -n "${dir:-}" ]]; then
        printf 'access-drill: the logs are in %s\n' "$dir" >&2
    fi
    exit 1
}

skip() {
    if [[ "$strict" == 1 ]]; then
        fail "$* (ACCESS_DRILL_STRICT=1)"
    fi
    say "SKIP: $*"
    exit 0
}

if [[ "${ACCESS_DRILL_INSIDE:-}" != 1 ]]; then
    for tool in ssh ssh-keygen autossh python3 ss unshare; do
        command -v "$tool" >/dev/null ||
            skip "no $tool here (sudo apt install openssh-server openssh-client autossh python3 iproute2 util-linux)"
    done
    [[ -x /usr/sbin/sshd ]] || skip "no /usr/sbin/sshd here (sudo apt install openssh-server)"
    ((EUID == 0)) || skip "it needs root, so sshd can log its users in (run it with sudo, or in CI's container)"
    for package in governor_access governor_fleet governor_updater; do
        cargo build --quiet -p "$package"
    done
    if unshare --mount --propagation private true 2>/dev/null; then
        exec env ACCESS_DRILL_INSIDE=1 unshare --mount --propagation private -- "$0" "$@"
    elif [[ "${ACCESS_DRILL_THROWAWAY:-0}" == 1 ]]; then
        say "no mount namespace here: changing /etc/passwd, group and shadow in place (ACCESS_DRILL_THROWAWAY=1), and putting them back after"
        exec env ACCESS_DRILL_INSIDE=1 ACCESS_DRILL_IN_PLACE=1 "$0" "$@"
    else
        skip "it can't make a mount namespace here (unshare needs CAP_SYS_ADMIN), and ACCESS_DRILL_THROWAWAY isn't 1"
    fi
fi

relay_port=$base
site1=$((base + 101))
site2=$((base + 102))
plc=$((base + 50))
other=$((base + 51))
fwd=$((base + 60))
fleet_port=$((base + 90))
gw_port=2222
for port in $relay_port $site1 $site2 $plc $other $fwd $((fwd + 1)) $fleet_port $gw_port; do
    if ss -Hltn "sport = :$port" | grep -q .; then
        fail "port $port is in use (set ACCESS_DRILL_PORT_BASE, or stop what holds 2222)"
    fi
done

dir=$(mktemp -d "${TMPDIR:-/tmp}/access-drill.XXXXXX")
# sshd reads a user's authorized keys and principals files as that user, so
# the drill's users have to be able to reach them. The private keys in it
# keep their own 0600, and the access service's directory its 0700.
chmod 755 "$dir"
secrets=
saved=
pids=()

cleanup() {
    local pid
    for pid in "${pids[@]}"; do
        kill_tree "$pid"
    done
    if [[ -n "$secrets" ]]; then
        rm -rf "$secrets"
    fi
    if [[ -n "$saved" ]]; then
        for file in passwd group shadow; do
            cat "$saved/$file" >"/etc/$file"
        done
    fi
}

# Process $1 and everything under it: sshd's per-connection processes don't
# go when the listener does.
kill_tree() {
    local pid=$1 child
    for child in $(children "$pid"); do
        kill_tree "$child"
    done
    kill -KILL "$pid" 2>/dev/null || true
    wait "$pid" 2>/dev/null || true
}

children() {
    local stat
    for stat in /proc/[0-9]*/stat; do
        sed -nE "s|^([0-9]+) \(.*\) [A-Z] $1 .*|\1|p" "$stat" 2>/dev/null || true
    done
}

trap cleanup EXIT
trap 'exit 130' INT TERM

mark() {
    if [[ -f "$1" ]]; then wc -l <"$1"; else echo 0; fi
}

# Waits up to $3 seconds for a line of file $1, past its first $4 lines,
# that matches the extended regular expression $2.
await() {
    local file=$1 pattern=$2 seconds=$3 after=${4:-0}
    local deadline=$((SECONDS + seconds))
    until tail -n "+$((after + 1))" "$file" 2>/dev/null | grep -E -q "$pattern"; do
        if ((SECONDS >= deadline)); then
            tail -n 5 "$file" 2>/dev/null | sed 's/^/    /' >&2
            fail "nothing like /$pattern/ in $(basename "$file") within $seconds s"
        fi
        sleep 0.2
    done
}

listening() {
    ss -Hltn "sport = :$1" | grep -q .
}

await_listen() {
    local port=$1 seconds=$2 deadline=$((SECONDS + $2))
    until listening "$port"; do
        ((SECONDS < deadline)) || fail "nothing listened on port $port within $seconds s"
        sleep 0.2
    done
}

alive() {
    local state
    state=$(sed -nE 's/^[0-9]+ \(.*\) ([A-Z]).*/\1/p' "/proc/$1/stat" 2>/dev/null) || return 1
    [[ -n "$state" && "$state" != Z ]]
}

# What a connection to local port $1 reads in 3 s: the stand-in's word, or
# nothing.
probe() {
    python3 -I - "$1" <<'PY'
import socket, sys
try:
    with socket.create_connection(("127.0.0.1", int(sys.argv[1])), timeout=3) as s:
        s.settimeout(3)
        print(s.recv(64).decode().strip())
except OSError:
    pass
PY
}

# The users and /run/sshd, in this namespace only.
etc="$dir/etc"
mkdir -p "$etc"
cp /etc/passwd /etc/group /etc/shadow "$etc/"
uid=61001
add_user() {
    local name=$1 shell=$2
    grep -q "^$name:" "$etc/passwd" && fail "a user $name exists already"
    while cut -d: -f3 "$etc/passwd" "$etc/group" | grep -qx "$uid"; do uid=$((uid + 1)); done
    mkdir -p "$dir/home/$name"
    printf '%s:x:%s:%s::%s:%s\n' "$name" "$uid" "$uid" "$dir/home/$name" "$shell" >>"$etc/passwd"
    printf '%s:x:%s:\n' "$name" "$uid" >>"$etc/group"
    # No password at all, rather than a locked one, which UsePAM no refuses.
    printf '%s:*:19000:0:99999:7:::\n' "$name" >>"$etc/shadow"
    chown "$uid:$uid" "$dir/home/$name"
    uid=$((uid + 1))
}
add_user governor-operator /bin/bash
add_user tunnel /bin/sh
add_user operator /bin/sh
if [[ "${ACCESS_DRILL_IN_PLACE:-0}" == 1 ]]; then
    mkdir -p "$dir/saved"
    cp /etc/passwd /etc/group /etc/shadow "$dir/saved/"
    saved="$dir/saved"
    for file in passwd group shadow; do
        cat "$etc/$file" >"/etc/$file"
    done
else
    for file in passwd group shadow; do
        mount --bind "$etc/$file" "/etc/$file"
    done
fi
mkdir -p /run/sshd

access() {
    "$bin/governor_access" "$@"
}

# The access service, its CAs, and the host certificates.
service="$dir/service"
access init "$service" >"$dir/access.log"
relay="$dir/relay"
gw="$dir/gateway"
op="$dir/operator"
mkdir -p "$relay" "$gw/state" "$gw/tunnel" "$op"
chmod 700 "$op" "$gw/tunnel"
ssh-keygen -q -t ed25519 -N '' -C relay -f "$relay/host"
access host-cert "$service" --site relay --key "$relay/host.pub" --out "$relay/host-cert.pub"
ssh-keygen -q -t ed25519 -N '' -C bench-1 -f "$gw/ssh_host_ed25519_key"
access host-cert "$service" --site bench-1 --key "$gw/ssh_host_ed25519_key.pub" \
    --out "$gw/ssh_host_ed25519_key-cert.pub"

# The relay.
printf 'bench-1 %s\nbench-2 %s\n' "$site1" "$site2" >"$dir/sites"
access relay-principals --sites "$dir/sites" >"$relay/principals"
cp "$service/user_ca.pub" "$relay/user_ca.pub"
ssh-keygen -q -t ed25519 -N '' -C bench-1-tunnel -f "$gw/tunnel/id_ed25519"
access tunnel-key --site bench-1 --port "$site1" --key "$gw/tunnel/id_ed25519.pub" >"$relay/tunnel_keys"
sed -e "s|^Port .*|Port $relay_port|" -e "s|^ListenAddress .*|ListenAddress 127.0.0.1|" \
    -e "s|^PidFile .*|PidFile $relay/sshd.pid|" -e "s|^UsePAM .*|UsePAM no|" \
    -e "s|^StrictModes .*|StrictModes no|" \
    -e "s|/etc/ssh/ssh_host_ed25519_key|$relay/host|g" \
    -e "s|/etc/governor-relay/revoked.krl|$service/revoked.krl|" \
    -e "s|/etc/governor-relay/|$relay/|g" fleet/relay/sshd_config.example >"$relay/sshd_config"
grep -v '^ *#' "$relay/sshd_config" | grep '/etc/' && fail "the relay's config names a path the drill didn't move"
/usr/sbin/sshd -t -f "$relay/sshd_config" || fail "sshd -t refused the relay's config"
start_relay() {
    /usr/sbin/sshd -D -f "$relay/sshd_config" -E "$relay/sshd.log" &
    relay_pid=$!
    pids+=("$relay_pid")
    await_listen "$relay_port" 10
}
start_relay

# The gateway.
cp "$service/user_ca.pub" "$gw/user_ca.pub"
access principals --site bench-1 --plc "127.0.0.1:$plc" >"$gw/principals"
ssh-keygen -q -k -f "$gw/state/revoked.krl"
sed -e "s|/etc/governor/ssh/|$gw/|g" -e "s|/var/lib/governor-updater/|$gw/state/|g" \
    -e "s|^PidFile .*|PidFile $gw/sshd.pid|" -e "s|^UsePAM .*|UsePAM no|" \
    deploy/ssh/sshd_config >"$gw/sshd_config"
printf 'StrictModes no\n' >>"$gw/sshd_config"
grep -v '^ *#' "$gw/sshd_config" | grep '/etc/\|/var/' && fail "the gateway's config names a path the drill didn't move"
/usr/sbin/sshd -t -f "$gw/sshd_config" || fail "sshd -t refused the gateway's config"
/usr/sbin/sshd -D -f "$gw/sshd_config" -E "$gw/sshd.log" &
pids+=($!)
await_listen "$gw_port" 10
"$bin/governor_reaper" --log "$gw/sshd.log" --revoked "$gw/state/revoked.krl" --port "$gw_port" \
    >"$dir/reaper.log" 2>&1 &
pids+=($!)

# The stand-ins on the field network (simulated).
for pair in "$plc plc" "$other other"; do
    python3 -I - $pair <<'PY' &
import socket, sys
s = socket.socket()
s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
s.bind(("127.0.0.1", int(sys.argv[1])))
s.listen()
while True:
    c, _ = s.accept()
    c.sendall(sys.argv[2].encode() + b"\n")
    c.close()
PY
    pids+=($!)
done
await_listen "$plc" 10
await_listen "$other" 10

# The tunnel, with the unit's own command line and environment.
host_ca=$(cat "$service/host_ca.pub")
printf '@cert-authority * %s\n' "$host_ca" >"$gw/tunnel/known_hosts"
unit=deploy/governor-tunnel.service
command=$(sed -n '/^ExecStart=/,/[^\\]$/p' "$unit" | sed -e 's/^ExecStart=//' -e 's/\\$//' | tr '\n' ' ')
command=${command//\/etc\/governor\/tunnel\//$gw/tunnel/}
start_tunnel() {
    (
        # shellcheck disable=SC2046
        export $(sed -n 's/^Environment=//p' "$unit")
        export RELAY_HOST=127.0.0.1 RELAY_PORT=$relay_port SITE_PORT=$site1
        eval "exec $command"
    ) >"$dir/tunnel.log" 2>&1 &
    pids+=($!)
}
start_tunnel
await_listen "$site1" 30

# 1. Listeners.
for port in $gw_port $site1 $relay_port; do
    others=$(ss -Hltn "sport = :$port" | awk '{print $4}' | grep -v '^127\.0\.0\.1:' || true)
    [[ -z "$others" ]] || fail "port $port listens beyond loopback: $others"
done
say "1: PASS: the gateway's sshd and the relay's port for the site listen on loopback only, and the tunnel opened the port"

# The operator's side.
ssh-keygen -q -t ed25519 -N '' -C operator -f "$op/key"
printf '@cert-authority * %s\n' "$host_ca" >"$op/known_hosts"
# Config $1 uses certificate $2 (none for a plain key).
config() {
    local name=$1 cert=$2
    sed -e "s|relay.example.net|127.0.0.1|" -e "s|^    Port 22$|    Port $relay_port|" \
        -e "s|^    Port 10001$|    Port $site1|" -e "s|~/.ssh/governor_known_hosts|$op/known_hosts|" \
        -e "s|~/.ssh/governor-cert.pub|$cert|" -e "s|~/.ssh/governor|$op/key|" \
        fleet/ssh_config.example >"$op/$name.config"
    if [[ "$cert" == none ]]; then
        sed -i '/CertificateFile/d' "$op/$name.config"
    fi
    printf '%s\n' "$op/$name.config"
}
# A grant: site $1, role $2, length $3; prints its serial and leaves its
# certificate in $op/grant-SERIAL-cert.pub.
grant() {
    local serial
    serial=$(access request "$service" --site "$1" --role "$2" --length "$3" --key "$op/key.pub" \
        --requester drill --reason "access drill")
    access approve "$service" "$serial" --approver drill --out "$op/grant-$serial-cert.pub" >>"$dir/access.log"
    printf '%s\n' "$serial"
}
sshx() {
    local cfg=$1
    shift
    timeout 20 ssh -F "$cfg" -o BatchMode=yes -o ConnectTimeout=5 "$@"
}
# Opens a forward from local port $2 to $3 at bench-1 with config $1, in the
# background; its pid in $forward_pid.
forward() {
    sshx "$1" -N -L "127.0.0.1:$2:$3" bench-1 >>"$dir/forward.log" 2>&1 &
    forward_pid=$!
    pids+=("$forward_pid")
    local deadline=$((SECONDS + 15))
    until listening "$2"; do
        alive "$forward_pid" || fail "the forward to $3 didn't start: $(tail -n 3 "$dir/forward.log")"
        ((SECONDS < deadline)) || fail "the forward to $3 didn't start within 15 s"
        sleep 0.2
    done
}
close_forward() {
    kill_tree "$forward_pid"
    local deadline=$((SECONDS + 5))
    while listening "$fwd" || listening "$((fwd + 1))"; do
        ((SECONDS < deadline)) || fail "a forward's local port stayed open"
        sleep 0.2
    done
}

# 2 and 3. A plc grant.
serial=$(grant bench-1 plc 30m)
cfg=$(config plc "$op/grant-$serial-cert.pub")
before=$(mark "$gw/sshd.log")
forward "$cfg" "$fwd" "127.0.0.1:$plc"
[[ "$(probe "$fwd")" == plc ]] || fail "the plc grant's forward didn't reach the PLC"
await "$gw/sshd.log" "Accepted publickey for governor-operator from .* ID grant=$serial;site=bench-1;role=plc;end=[0-9T]+Z \(serial $serial\)" 5 "$before"
await "$relay/sshd.log" "Accepted publickey for operator from .* ID grant=$serial;" 5
say "2: PASS: the plc grant reached the PLC, and the gateway's log has its key ID and serial"
close_forward
before=$(mark "$gw/sshd.log")
forward "$cfg" "$((fwd + 1))" "127.0.0.1:$other"
[[ -z "$(probe "$((fwd + 1))")" ]] || fail "the plc grant reached something that isn't the PLC"
await "$gw/sshd.log" "to connect to host 127\.0\.0\.1 port $other, but the request was denied" 5 "$before"
close_forward
say "3: PASS: the plc grant's forward to anything else was refused, and logged"

# 4. No shell for a plc grant.
out=$(sshx "$cfg" bench-1 id 2>&1) && fail "a plc grant ran a command: $out"
grep -q uid= <<<"$out" && fail "a plc grant ran id: $out"
say "4: PASS: a plc grant ran no command"

# 5. A shell grant.
serial=$(grant bench-1 shell 30m)
shell_cfg=$(config shell "$op/grant-$serial-cert.pub")
out=$(sshx "$shell_cfg" bench-1 echo shell-ok 2>&1) || fail "the shell grant got no shell: $out"
[[ "$out" == *shell-ok* ]] || fail "the shell grant's command said: $out"
forward "$shell_cfg" "$fwd" "127.0.0.1:$plc"
[[ -z "$(probe "$fwd")" ]] || fail "a shell grant reached the PLC"
close_forward
say "5: PASS: a shell grant got a shell, and no forward to the PLC"

# 6. Another site's grant, another CA, a plain key.
serial=$(grant bench-2 plc 30m)
cfg2=$(config other-site "$op/grant-$serial-cert.pub")
before=$(mark "$relay/sshd.log")
sshx "$cfg2" -N -L "127.0.0.1:$fwd:127.0.0.1:$plc" bench-1 >/dev/null 2>&1 &&
    fail "a grant for bench-2 reached bench-1"
await "$relay/sshd.log" "to connect to host 127\.0\.0\.1 port $site1, but the request was denied" 5 "$before"
ssh-keygen -q -t ed25519 -N '' -C stray -f "$dir/stray_ca"
cp "$op/key.pub" "$op/stray.pub"
ssh-keygen -q -s "$dir/stray_ca" -I "grant=99;site=bench-1;role=plc;end=20991231T000000Z" \
    -n bench-1.plc,bench-1.shell -z 99 -V -1m:+1h "$op/stray.pub"
cfg_stray=$(config stray "$op/stray-cert.pub")
sshx "$cfg_stray" bench-1 true >/dev/null 2>&1 && fail "a certificate from another CA was taken"
cfg_plain=$(config plain none)
sshx "$cfg_plain" bench-1 true >/dev/null 2>&1 && fail "a plain key was taken"
say "6: PASS: a grant for another site, a certificate from another CA and a plain key were refused"

# 7. Expired.
serial=$(grant bench-1 plc 2s)
cfg_expired=$(config expired "$op/grant-$serial-cert.pub")
sleep 3
out=$(sshx "$cfg_expired" -N -o ExitOnForwardFailure=yes -L "127.0.0.1:$fwd:127.0.0.1:$plc" bench-1 2>&1) &&
    fail "an expired certificate was taken"
grep -q "Certificate invalid: expired\|expired" "$relay/sshd.log" "$gw/sshd.log" ||
    fail "neither sshd logged an expired certificate"
say "7: PASS: an expired certificate was refused"

# 8. A grant that runs out mid-session.
serial=$(grant bench-1 plc 10s)
cfg_short=$(config short "$op/grant-$serial-cert.pub")
reaper_before=$(mark "$dir/reaper.log")
forward "$cfg_short" "$fwd" "127.0.0.1:$plc"
[[ "$(probe "$fwd")" == plc ]] || fail "the short grant didn't reach the PLC"
await "$dir/reaper.log" "^watching .*grant=$serial;" 5 "$reaper_before"
end=$(grep -oE "grant=$serial;site=bench-1;role=plc;end=[0-9T]+Z" "$dir/reaper.log" | head -n 1 | sed 's/.*end=//')
await "$dir/reaper.log" "^ended .*grant=$serial;.*\(expired\)" 20 "$reaper_before"
ended_at=$(date -u +%Y%m%dT%H%M%SZ)
deadline=$((SECONDS + 10))
while alive "$forward_pid"; do
    ((SECONDS < deadline)) || fail "the session outlived its grant, and its ssh is still running"
    sleep 0.2
done
[[ -z "$(probe "$fwd")" ]] || fail "the PLC was still reachable after the grant ran out"
say "8: PASS: the reaper ended the session when its grant ran out (end $end, ended by $ended_at)"

# 9. An outage of the uplink (simulated), and back.
serial=$(grant bench-1 plc 30m)
cfg=$(config plc2 "$op/grant-$serial-cert.pub")
kill_tree "$relay_pid"
deadline=$((SECONDS + 10))
while listening "$site1"; do
    ((SECONDS < deadline)) || fail "the relay's port for the site stayed open with the relay stopped"
    sleep 0.2
done
sleep 3
outage_end=$SECONDS
start_relay
await_listen "$site1" 60
back=$((SECONDS - outage_end))
forward "$cfg" "$fwd" "127.0.0.1:$plc"
[[ "$(probe "$fwd")" == plc ]] || fail "the PLC wasn't reached through the tunnel after the outage"
say "9: PASS: the tunnel came back $back s after the relay did, and the PLC was reached through it"

# 10. A revocation, from the access service to the site, through the
# update channel, with the session from 9 still open.
secrets=$(mktemp -d)
scripts/make-certs.sh "$secrets/certs" bench-1 >"$dir/certs.log" 2>&1 ||
    fail "scripts/make-certs.sh couldn't make the certificates: $(tail -n 2 "$dir/certs.log")"
"$bin/governor_fleet" keys "$secrets/keys" >/dev/null
"$bin/governor_fleet" init --repo "$dir/repo" --keys "$secrets/keys" --manifest fleet/rollout.json >/dev/null
"$bin/governor_fleet" serve --repo "$dir/repo" --listen "127.0.0.1:$fleet_port" \
    --cert "$secrets/certs/broker.crt" --key "$secrets/certs/broker.key" \
    --client-ca "$secrets/certs/ca.crt" --no-refresh >"$dir/server.log" 2>&1 &
pids+=($!)
await "$dir/server.log" "serving" 10
mkdir -p "$dir/slots"
"$bin/governor_updater" --server "https://127.0.0.1:$fleet_port" --ca "$secrets/certs/ca.crt" \
    --cert "$secrets/certs/bench-1.crt" --key "$secrets/certs/bench-1.key" \
    --site bench-1 --root "$dir/repo/metadata/1.root.json" --state "$gw/state" \
    --slots "$dir/slots" --health "$dir/health.json" --poll 1 \
    --revocations "$gw/state/revoked.krl" --run /bin/true >"$dir/updater.log" 2>&1 &
pids+=($!)
await "$dir/server.log" "GET.*path=/metadata/timestamp\.json.*status=200" 20
reaper_before=$(mark "$dir/reaper.log")
updater_before=$(mark "$dir/updater.log")
access revoke "$service" "$serial" --by drill --reason "access drill" >>"$dir/access.log"
"$bin/governor_fleet" revocations --repo "$dir/repo" --keys "$secrets/keys" \
    --krl "$service/revoked.krl" >>"$dir/server.log"
await "$dir/updater.log" "revocation list installed" 20 "$updater_before"
cmp -s "$service/revoked.krl" "$gw/state/revoked.krl" ||
    fail "the list the updater installed isn't the access service's"
await "$dir/reaper.log" "^ended .*grant=$serial;.*\(revoked\)" 10 "$reaper_before"
deadline=$((SECONDS + 10))
while alive "$forward_pid"; do
    ((SECONDS < deadline)) || fail "the revoked session's ssh is still running"
    sleep 0.2
done
# Straight to the gateway's sshd, so it's its own list that refuses.
before=$(mark "$gw/sshd.log")
direct=(-o HostKeyAlias=bench-1 -o UserKnownHostsFile="$op/known_hosts" -o IdentitiesOnly=yes
    -i "$op/key" -p "$gw_port" governor-operator@127.0.0.1)
timeout 20 ssh -o BatchMode=yes -o CertificateFile="$op/grant-$serial-cert.pub" "${direct[@]}" true \
    >/dev/null 2>&1 && fail "the gateway took a revoked certificate"
await "$gw/sshd.log" "revoked" 5 "$before"
live=$(grant bench-1 shell 30m)
out=$(timeout 20 ssh -o BatchMode=yes -o CertificateFile="$op/grant-$live-cert.pub" "${direct[@]}" echo still-ok 2>&1) ||
    fail "a grant that wasn't revoked was refused after the revocation: $out"
access list "$service" --all | grep -qE "^ +$serial +revoked" || fail "the record doesn't show grant $serial revoked"
say "10: PASS: the revocation reached the site through the update channel, the gateway refused the certificate, and the reaper ended its session"

say "PASS"
