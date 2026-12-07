#!/usr/bin/env bash
# Checks the files in deploy/ without installing them:
#
#     scripts/deploy-check.sh
#
#   1. every unit with `systemd-analyze verify`, with the binaries and
#      scripts it names put in their built or checked-out places (verify
#      wants each to exist and be executable). verify exits 0 on an unknown
#      key or a value it can't parse, which it only prints, so any output
#      at all fails the check;
#   2. every unit named in an OnFailure=, Conflicts= or the updater's
#      --systemd is one deploy/ has, which verify doesn't check;
#   3. the units that open serial ports (the gateway's, for --node, and the
#      KVM option's node) can see them: each allows char-ttyS and
#      char-ttyUSB under DevicePolicy=closed and none sets PrivateDevices=,
#      which would hide every serial port and pass verify;
#   4. deploy/apt-snapshot.sh writes sources pointing at the snapshot it's
#      given, and refuses a time that isn't one, as does
#      deploy/host-os-update.sh;
#   5. the gateway speaks the notify protocol its Type=notify unit and
#      WatchdogSec= rely on: started with NOTIFY_SOCKET naming a socket
#      this script listens on, it must send READY=1, then WATCHDOG=1 at
#      least every 2 s (well inside the unit's 10 s), and STOPPING=1 when
#      it's sent SIGTERM, and then exit 0;
#   6. the remote access sshd's configuration (deploy/ssh/sshd_config) passes
#      `sshd -t`, with its files put in a directory of their own: a host key
#      and its certificate, the user CA, the principals file and an empty
#      revocation list, all made here;
#   7. the bench's netboot server (deploy/netboot/): its unit passes verify
#      through an instance for a made-up adapter, `netboot.sh print` fills
#      the adapter into dnsmasq's config and nothing else, dnsmasq --test
#      takes the result, and `netboot.sh check` refuses the Arty's adapter,
#      a name that isn't one, a missing interface, loopback and the
#      interface with the default route. Then, with CAP_NET_ADMIN, on a veth
#      pair made here: check passes the bare adapter, refuses it with a
#      home-LAN address and passes it with 10.99.0.1/24; dnsmasq run with
#      the config listens for DHCP and TFTP but not DNS, offers a UEFI x86-64
#      PXE client an address in 10.99.0.50 to .60 and the boot file, offers a
#      client that isn't one an address and no file, and serves the file
#      over TFTP as its own user. Without CAP_NET_ADMIN that half says SKIP,
#      unless DRILL_NETEM_STRICT is 1 (as in CI), when it fails, as the
#      outage drill's netem profiles do for the same capability.
#
# It builds the gateway, the updater and the reaper first. It needs
# systemd-analyze (the systemd package), which runs here without systemd
# running, and sshd, ssh-keygen and autossh (openssh-server, openssh-client,
# autossh), which the units name, and dnsmasq (dnsmasq-base).

set -euo pipefail
cd "$(dirname "$0")/.."

target="${CARGO_TARGET_DIR:-target}"
bin=$(realpath -m "$target/debug")
deploy=$(pwd)/deploy

fail() {
    printf 'deploy-check: FAIL: %s\n' "$*" >&2
    exit 1
}

command -v systemd-analyze >/dev/null || fail "no systemd-analyze here: sudo apt install systemd"
command -v ssh-keygen >/dev/null && [[ -x /usr/sbin/sshd ]] && command -v autossh >/dev/null ||
    fail "no sshd, ssh-keygen or autossh here: sudo apt install openssh-server openssh-client autossh"
command -v dnsmasq >/dev/null || fail "no dnsmasq here: sudo apt install dnsmasq-base"
for package in governor_gateway governor_updater governor_access; do
    cargo build --quiet -p "$package"
done

units=$(mktemp -d)
trap 'rm -rf "$units"' EXIT
for unit in deploy/*.service; do
    sed -e "s|/opt/governor/current/governor_gateway|$bin/governor_gateway|" \
        -e "s|/opt/governor/current/governor_reaper|$bin/governor_reaper|" \
        -e "s|/opt/governor/updater/governor_updater\.previous|$bin/governor_updater|" \
        -e "s|/opt/governor/updater/governor_updater|$bin/governor_updater|" \
        -e "s|/opt/governor/deploy/|$deploy/|" "$unit" >"$units/$(basename "$unit")"
done
sed -e "s|/usr/local/lib/governor/netboot.sh|$deploy/netboot/netboot.sh|" \
    deploy/netboot/governor-netboot@.service >"$units/governor-netboot@.service"
# A template is verified through an instance of it.
cp "$units/governor-apt-snapshot@.service" "$units/governor-apt-snapshot@20261201T000000Z.service"
cp "$units/governor-netboot@.service" "$units/governor-netboot@enxbench0.service"
checked=()
for unit in "$units"/*.service; do
    [[ "$unit" == *@.service ]] || checked+=("$unit")
done
out=$(systemd-analyze verify --man=no "${checked[@]}" 2>&1) || fail "systemd-analyze verify failed: $out"
[[ -z "$out" ]] || fail "systemd-analyze verify had something to say: $out"
echo "deploy-check: systemd-analyze verify passes ${#checked[@]} units"

names=$(grep -hoE '^(OnFailure|Conflicts)=.*' deploy/*.service | cut -d= -f2- | tr ' ' '\n'
    grep -hoE -- '--systemd [^ ]+' deploy/*.service | cut -d' ' -f2)
for name in $names; do
    [[ -f "deploy/$name" ]] || fail "a unit names $name, which deploy/ doesn't have"
done
echo "deploy-check: every unit the units name is in deploy/"

for unit in deploy/governor-gateway.service deploy/governor-node.service; do
    grep -qxF 'DevicePolicy=closed' "$unit" || fail "$unit doesn't close its device policy"
    for class in char-ttyS char-ttyUSB; do
        grep -qxF "DeviceAllow=$class rw" "$unit" || fail "$unit doesn't allow $class, so it can't open the serial port it's given"
    done
done
for unit in $(grep -lE '^DeviceAllow=char-tty' deploy/*.service); do
    if grep -qE '^PrivateDevices=' "$unit"; then
        fail "$unit opens serial ports but sets PrivateDevices=, which hides them"
    fi
done
echo "deploy-check: the units that open serial ports can see them"

node=deploy/governor-node.service
for allow in '/dev/vfio/vfio rw' 'char-vfio rw'; do
    grep -qxF "DeviceAllow=$allow" "$node" || fail "$node doesn't allow $allow, so QEMU can't open the NIC's VFIO group"
done
memlock=$(sed -n 's/^LimitMEMLOCK=\([0-9]*\)G$/\1/p' "$node")
[[ -n "$memlock" && "$memlock" -ge 2 ]] ||
    fail "$node's LimitMEMLOCK isn't 2G or more, and VFIO pins the guest's 1 GiB of RAM and QEMU's own"
grep -qE -- '-m 1G$' deploy/node-kvm.sh || fail "node-kvm.sh's guest RAM changed: check $node's LimitMEMLOCK still covers it"
echo "deploy-check: the node's unit can open VFIO's devices and lock the guest's RAM for the NIC"

sources=$(deploy/apt-snapshot.sh --print 20261201T000000Z)
grep -qxF "URIs: https://snapshot.ubuntu.com/ubuntu/20261201T000000Z" <<<"$sources" ||
    fail "apt-snapshot.sh --print didn't point at the snapshot: $sources"
for bad in 20261201 20261201T000000 "20261201T000000Z; rm -rf /" ../20261201T000000Z; do
    if deploy/apt-snapshot.sh --print "$bad" >/dev/null 2>&1; then
        fail "apt-snapshot.sh took $bad for a snapshot time"
    fi
    if deploy/host-os-update.sh "$bad" >/dev/null 2>&1; then
        fail "host-os-update.sh took $bad for a snapshot time"
    fi
done
echo "deploy-check: apt-snapshot.sh writes the snapshot's sources and refuses what isn't a snapshot time"
# The notify protocol, as systemd would see it, with python3 standing in for
# systemd's socket. The gateway points at a port nothing listens on: it's
# ready once its control loop runs, whether or not its link is up.
work=$(mktemp -d)
trap 'rm -rf "$units" "$work"' EXIT
python3 -I - "$work/notify" "$work/heard" <<'PY' &
import socket, sys, time
sock = socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM)
sock.bind(sys.argv[1])
sock.settimeout(1)
end = time.monotonic() + 30
with open(sys.argv[2], "w", buffering=1) as heard:
    while time.monotonic() < end:
        try:
            message = sock.recv(4096).decode()
        except socket.timeout:
            continue
        heard.write(f"{time.monotonic():.3f} {message}\n")
        if message.startswith("STOPPING=1"):
            break
PY
listener=$!
for _ in $(seq 50); do [[ -S "$work/notify" ]] && break; sleep 0.1; done
[[ -S "$work/notify" ]] || fail "the stand-in for systemd's socket didn't start"
NOTIFY_SOCKET="$work/notify" "$bin/governor_gateway" --uplink json --upstream 127.0.0.1:9 --site notify-check \
    --store "$work/telemetry.db" --health "$work/health.json" >"$work/gateway.log" 2>&1 &
gateway=$!
sleep 6
kill -TERM "$gateway"
status=0
wait "$gateway" || status=$?
wait "$listener" || true
[[ "$status" == 0 ]] || fail "the gateway exited $status on SIGTERM, not 0: $(tail -n 3 "$work/gateway.log")"
grep -q " READY=1" "$work/heard" || fail "the gateway never sent READY=1: $(cat "$work/heard")"
grep -q " STOPPING=1" "$work/heard" || fail "the gateway didn't send STOPPING=1 on SIGTERM: $(cat "$work/heard")"
watchdogs=$(grep -c " WATCHDOG=1" "$work/heard" || true)
((watchdogs >= 3)) || fail "the gateway sent $watchdogs WATCHDOG=1 in 6 s: $(cat "$work/heard")"
gap=$(awk '/ WATCHDOG=1/ { if (last != "" && $1 - last > max) max = $1 - last; last = $1 } END { printf "%.1f", max }' "$work/heard")
awk -v gap="$gap" 'BEGIN { exit !(gap <= 2) }' || fail "the gateway went $gap s between watchdog pings"
first=$(grep -m1 -oE " (READY|WATCHDOG)=1" "$work/heard")
[[ "$first" == " READY=1" ]] || fail "the gateway's first message wasn't READY=1: $(cat "$work/heard")"
echo "deploy-check: the gateway sends READY=1, $watchdogs WATCHDOG=1 in 6 s (at most $gap s apart) and STOPPING=1 on SIGTERM"

# The remote access sshd's configuration, as sshd itself reads it.
ssh="$work/ssh"
mkdir -p "$ssh"
ssh-keygen -q -t ed25519 -N '' -C host-ca -f "$ssh/host_ca"
ssh-keygen -q -t ed25519 -N '' -C user-ca -f "$ssh/user_ca"
ssh-keygen -q -t ed25519 -N '' -C bench-1 -f "$ssh/ssh_host_ed25519_key"
ssh-keygen -q -s "$ssh/host_ca" -h -I host=bench-1 -n bench-1 -V -1m:+1h "$ssh/ssh_host_ed25519_key.pub"
"$bin/governor_access" principals --site bench-1 --plc 192.168.50.10:502 >"$ssh/principals"
ssh-keygen -q -k -f "$ssh/revoked.krl"
sed -e "s|/etc/governor/ssh/|$ssh/|g" -e "s|/var/lib/governor-updater/|$ssh/|g" \
    -e "s|^PidFile .*|PidFile $ssh/sshd.pid|" deploy/ssh/sshd_config >"$ssh/sshd_config"
moved=$(grep -v '^ *#' "$ssh/sshd_config" | grep '/etc/\|/var/' || true)
[[ -z "$moved" ]] || fail "sshd_config names a path deploy-check didn't move: $moved"
# Privilege separation's directory, which sshd -t checks for.
[[ -d /run/sshd ]] || mkdir -p /run/sshd 2>/dev/null || fail "no /run/sshd, and it can't be made here (run as root)"
out=$(/usr/sbin/sshd -t -f "$ssh/sshd_config" 2>&1) || fail "sshd -t refused deploy/ssh/sshd_config: $out"
[[ -z "$out" ]] || fail "sshd -t had something to say about deploy/ssh/sshd_config: $out"
echo "deploy-check: sshd -t takes deploy/ssh/sshd_config"

# The bench's netboot server.
netboot=deploy/netboot/netboot.sh
printed=$("$netboot" print enxbench0)
expected=$(sed 's|@INTERFACE@|enxbench0|' deploy/netboot/dnsmasq.conf)
[[ "$(sed -n '2,/^$/p' <<<"$printed" | sed '$d')" == "$expected" ]] ||
    fail "netboot.sh print didn't give dnsmasq.conf with the adapter filled in: $printed"
grep -qxF "interface=enxbench0" <<<"$printed" || fail "netboot.sh print has no interface=enxbench0"
grep -qxF "unmanaged-devices=interface-name:enxbench0" <<<"$printed" ||
    fail "netboot.sh print doesn't leave the adapter unmanaged: $printed"
! grep -q '@INTERFACE@' <<<"$printed" || fail "netboot.sh print left @INTERFACE@ in: $printed"
sed 's|@INTERFACE@|enxbench0|' deploy/netboot/dnsmasq.conf >"$work/netboot.conf"
out=$(dnsmasq --test --conf-file="$work/netboot.conf" 2>&1) || fail "dnsmasq --test refused the netboot config: $out"
default_dev=$(ip -4 route show default | awk '{for (i = 1; i < NF; i++) if ($i == "dev") {print $(i + 1); exit}}')
refusals=("enx00e04c685e7e|the Arty's adapter" "../etc|isn't an interface name" "eth0;reboot|isn't an interface name"
    "enxnosuch0|there is no interface" "lo|isn't Ethernet")
[[ -z "$default_dev" ]] || refusals+=("$default_dev|carries a default route")
for refusal in "${refusals[@]}"; do
    adapter=${refusal%%|*}
    if out=$("$netboot" check "$adapter" 2>&1); then
        fail "netboot.sh check passed $adapter: $out"
    fi
    grep -qF "${refusal#*|}" <<<"$out" || fail "netboot.sh check refused $adapter, but not for the reason expected: $out"
done
"$netboot" print enx00e04c685e7e >/dev/null 2>&1 && fail "netboot.sh print took the Arty's adapter"
echo "deploy-check: netboot.sh fills in the adapter, dnsmasq takes the config, and check refuses ${#refusals[@]} adapters it must"

# The same on a veth pair: the server's end, gvnb0, is the dedicated adapter
# and the other end, gvnb1, is the box's NIC.
if ! ip link add gvnb0 type veth peer name gvnb1 2>/dev/null; then
    why="needs CAP_NET_ADMIN to make a veth pair (run it as root, or in a container with --cap-add=NET_ADMIN)"
    [[ "${DRILL_NETEM_STRICT:-0}" != 1 ]] || fail "the netboot server's run $why, and DRILL_NETEM_STRICT is 1"
    echo "deploy-check: SKIP the netboot server's run: it $why"
else
    trap 'ip link del gvnb0 2>/dev/null || true; [[ -z "${dnsmasq_pid:-}" ]] || kill "$dnsmasq_pid" 2>/dev/null || true; rm -rf "$units" "$work"' EXIT
    ip link set gvnb1 up
    "$netboot" check gvnb0 >/dev/null || fail "netboot.sh check refused a bare adapter"
    ip address add 192.168.1.23/24 dev gvnb0
    out=$("$netboot" check gvnb0 2>&1) && fail "netboot.sh check passed an adapter with a home-LAN address"
    grep -qF "192.168.1.23/24" <<<"$out" || fail "netboot.sh check refused the home-LAN address, but said: $out"
    ip address flush dev gvnb0
    ip address replace 10.99.0.1/24 dev gvnb0
    ip link set gvnb0 up
    "$netboot" check gvnb0 >/dev/null || fail "netboot.sh check refused the adapter with 10.99.0.1/24"

    root="$work/tftp"
    mkdir -p "$root/EFI/BOOT"
    chmod 755 "$work" "$root" "$root/EFI" "$root/EFI/BOOT"
    head -c 100000 /dev/urandom >"$root/EFI/BOOT/BOOTX64.EFI"
    chmod 644 "$root/EFI/BOOT/BOOTX64.EFI"
    sed -e 's|@INTERFACE@|gvnb0|' -e "s|^tftp-root=.*|tftp-root=$root|" deploy/netboot/dnsmasq.conf >"$work/gvnb0.conf"
    dnsmasq --keep-in-foreground --conf-file="$work/gvnb0.conf" --pid-file="$work/dnsmasq.pid" \
        --dhcp-leasefile="$work/leases" --log-facility="$work/dnsmasq.log" &
    dnsmasq_pid=$!
    for _ in $(seq 50); do ss -lnu | grep -q ':69 ' && break; sleep 0.1; done
    listening=$(ss -lnup | grep '"dnsmasq"' || true)
    grep -qE '0\.0\.0\.0%gvnb0:67 |0\.0\.0\.0:67 ' <<<"$listening" || fail "dnsmasq doesn't listen for DHCP: $listening"
    grep -qF '10.99.0.1:69 ' <<<"$listening" || fail "dnsmasq doesn't listen for TFTP on 10.99.0.1 alone: $listening"
    ! grep -qE ':53 ' <<<"$listening" || fail "dnsmasq listens for DNS, which port=0 turns off: $listening"
    python3 -I - "$root/EFI/BOOT/BOOTX64.EFI" <<'PY' || fail "the netboot server's DHCP or TFTP answers were wrong: $(cat "$work/dnsmasq.log")"
import socket, struct, sys, os

# A DHCP client sends from 0.0.0.0 before it has an address, so these go
# out as whole frames on the client's end of the pair, as a PXE ROM's do.
def checksum(header):
    total = sum(struct.unpack(f"!{len(header) // 2}H", header))
    while total > 0xFFFF:
        total = (total & 0xFFFF) + (total >> 16)
    return ~total & 0xFFFF

def discover(arch):
    xid = os.urandom(4)
    with open("/sys/class/net/gvnb1/address") as f:
        mac = bytes.fromhex(f.read().strip().replace(":", ""))
    dhcp = struct.pack("!BBBB4sHH4s4s4s4s16s64s128s", 1, 1, 6, 0, xid, 0, 0x8000,
                       bytes(4), bytes(4), bytes(4), bytes(4), mac.ljust(16, b"\0"), bytes(64), bytes(128))
    dhcp += b"\x63\x82\x53\x63" + bytes([53, 1, 1])
    if arch is not None:
        dhcp += bytes([93, 2]) + struct.pack("!H", arch)
    dhcp += bytes([255])
    udp = struct.pack("!HHHH", 68, 67, 8 + len(dhcp), 0) + dhcp
    ip = struct.pack("!BBHHHBBH4s4s", 0x45, 0, 20 + len(udp), 0, 0, 64, 17, 0,
                     bytes(4), b"\xff\xff\xff\xff")
    ip = ip[:10] + struct.pack("!H", checksum(ip)) + ip[12:]
    frame = b"\xff" * 6 + mac + b"\x08\x00" + ip + udp
    sock = socket.socket(socket.AF_PACKET, socket.SOCK_RAW, socket.htons(0x0800))
    sock.bind(("gvnb1", 0))
    sock.settimeout(5)
    sock.send(frame)
    while True:
        reply = sock.recv(2048)[14:]
        ihl = (reply[0] & 0x0F) * 4
        if reply[9] != 17 or struct.unpack("!H", reply[ihl + 2:ihl + 4])[0] != 68:
            continue
        reply = reply[ihl + 8:]
        if reply[0] == 2 and reply[4:8] == xid:
            sock.close()
            yiaddr = socket.inet_ntoa(reply[16:20])
            siaddr = socket.inet_ntoa(reply[20:24])
            file = reply[108:236].rstrip(b"\0").decode()
            return yiaddr, siaddr, file

def in_range(address):
    parts = address.split(".")
    return parts[:3] == ["10", "99", "0"] and 50 <= int(parts[3]) <= 60

for arch in (7, 9):
    yiaddr, siaddr, file = discover(arch)
    assert in_range(yiaddr), f"client-arch {arch} was offered {yiaddr}"
    assert file == "EFI/BOOT/BOOTX64.EFI", f"client-arch {arch} was offered the file {file!r}"
    assert siaddr == "10.99.0.1", f"client-arch {arch} was sent to {siaddr} for the file"
for arch in (None, 0):
    yiaddr, siaddr, file = discover(arch)
    assert in_range(yiaddr), f"a client with arch {arch} was offered {yiaddr}"
    assert file == "", f"a client with arch {arch} was offered the file {file!r}"

sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
sock.settimeout(5)
sock.sendto(b"\0\x01EFI/BOOT/BOOTX64.EFI\0octet\0", ("10.99.0.1", 69))
got = b""
while True:
    data, peer = sock.recvfrom(1024)
    opcode, block = struct.unpack("!HH", data[:4])
    assert opcode == 3, f"TFTP answered {data[:64]!r}"
    got += data[4:]
    sock.sendto(struct.pack("!HH", 4, block), peer)
    if len(data) < 516:
        break
with open(sys.argv[1], "rb") as f:
    assert got == f.read(), f"TFTP served {len(got)} bytes that aren't the file"
print("deploy-check: dnsmasq offers 10.99.0.x and the boot file to UEFI x86-64 clients, no file to others, and serves it over TFTP")
PY
    kill "$dnsmasq_pid"
    wait "$dnsmasq_pid" || true
    dnsmasq_pid=
    ip link del gvnb0
fi

echo "deploy-check: PASS"
