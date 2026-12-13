#!/usr/bin/env bash
# The checks CI runs on every push, and the way to run them here first:
#
#     scripts/ci.sh
#
# In order, stopping at the first failure:
#   1. formatting (cargo fmt), and the Markdown (scripts/docs-check.py):
#      every relative link reaching its file and heading, no em dash and
#      no AI tool named;
#   2. lints, with warnings as errors (clippy): the host crates and their
#      tests, with every feature and the MQTT client without its I/O
#      features too, the loader for UEFI with and without its qemu feature,
#      and the kernel, the platform crate, the core, the decoder input's
#      filter, the Modbus codec and the DNP3 outstation's rules for bare
#      metal, and the core, the 16550's drivers and the Modbus codec for the
#      PSE's Cortex-M7, hard and soft float;
#   3. the tests, on the host, with every feature: unit tests, the property
#      tests for the core, the gateway's store and its register maps'
#      scaling, the stand-in host's setpoint stepping, the decoder input's
#      filter and adapter, the Sparkplug rules (the site's session and the
#      host's side of it) and the MQTT client, the
#      Sparkplug codec against its payload vectors, the MQTT client against
#      a mosquitto of its own on a loopback port, and its TLS against a
#      server in the test, with certificates openssl makes for it, and
#      against the bench's broker (scripts/broker.sh, with certificates
#      from scripts/make-certs.sh in a temporary directory), and the
#      gateway's Sparkplug uplink against that broker, with the test as
#      the primary host, and the stand-in host's Sparkplug mode, with the
#      test as a site; and the core's tests again with a 32-bit usize
#      (i686), the PSE's width; then the PSE firmware (firmware/pse, its
#      own workspace): its formatting, lints and tests on the host, its
#      lints and release builds for the Cortex-M7, hard and soft float, and
#      governor_node's lints for that target;
#   4. the battery simulator's tests, in the venv .venv/ inside the clone,
#      made here if it isn't there and given the pinned pymodbus, with the
#      core's controller in front of it through its Python bindings
#      (crates/core-py, built by scripts/core-py.sh), those of
#      the simulated field bus (sim/bus), the Modbus codec (governor_modbus)
#      against that simulator and pymodbus's framers, and the tests of the
#      SunSpec profile's check (profiles/check_sunspec.py) on
#      made-up definitions, since SunSpec's own aren't in the repository,
#      and the tests of Ignition's scripts (scada/scripts), the stepping
#      rules against step-cases.txt among them, and of the project export
#      (scada/export), with the same Python;
#      the PLC's trip (scripts/plc-check.sh): the editor project in
#      plc/governor_plc checked and compiled with STruC++ the way OpenPLC
#      Editor 4.4.0 does, with the pinned compiler fetched once into
#      target/plc/, and driven through its state table on a stepped clock,
#      the bench check's tests against a simulated Opta, the hang test's
#      project compiled and checked, the PLC stand-in (plc/standin.py)
#      checked on the compiled program, and the acceptance soak
#      (plc/soak.py) against the stand-in;
#      the outage drill's checkers on canned lines, passing and made to
#      fail (scripts/drill-checks-test.sh); and the guard that fails the run
#      when a step leaves QEMU running, against stand-ins
#      (scripts/qemu-guard-test.sh);
#   5. the Sparkplug end-to-end run (scripts/sparkplug-e2e.sh): the stand-in
#      host and the gateway, each in its Sparkplug mode, through the bench's
#      broker: the site born, a lease arriving, telemetry acknowledged, a
#      command followed, and both leaving cleanly on Ctrl-C; the model
#      predictive dispatch (scripts/mpc-check.sh): the stand-in host
#      planning from a profile and leasing the gateway over JSON lines,
#      each lease one step's, the plan looking ahead and the site following
#      it uncut; and the gateway's DNP3 outstation against opendnp3's master, pinned in
#      scripts/dnp3-requirements.txt and installed in the same venv
#      (scripts/dnp3-check.sh): over a loopback listener, dialing out, and
#      on a serial line of two pseudo-terminals, each record's events
#      confirmed and deleted from the store;
#   6. both images, debug and release;
#   7. a static check that none of those builds contains an instruction the
#      Atom x5-E3940 lacks, whatever flags built it. The xtask's target-cpu
#      guard can't see Cargo config files; this check doesn't need to;
#   8. both images booted under TCG, which checks every instruction executed
#      against the Goldmont model: the QEMU image must report success, with
#      its Embassy task's four 25 ms timers run out on the HPET clock and
#      woken by the APIC timer, once more on the TSC clock, and refuse an unknown time
#      option, and find COM3 and COM4 where QEMU's DSDT puts them, and
#      boot over PXE from QEMU's TFTP server (cargo xtask netboot); the
#      hardware image must reach its Embassy task and halt; the QEMU
#      image's fault drills (#UD, #GP, #BP, a page fault at page 0 and a
#      double fault off the end of the loader's stack), each ending in its
#      line from our own IDT; and the QEMU image booted once more with two PCIe root
#      ports and a device behind each, its inventory checked for the ACPI
#      tables and the PCI scan;
#   9. the KVM option's launch script (scripts/node-kvm-check.sh): what it
#      refuses, the command line it prints, its prepare against a stand-in
#      for sysfs, and the hardware image with a node configuration booted
#      through it under TCG, with a gateway hearing the node on COM3;
#  10. the node's watchdog in QEMU under TCG (scripts/watchdog-check.sh): a
#      WDAT for q35's TCO handed to the firmware, the node fed while healthy
#      and an NMI from the monitor counted, then the node reset by the TCO's
#      second timeout when a task never yields, when interrupts are masked,
#      and in the hardware image built with GOVERNOR_STALL; then the
#      loader's choice of signed kernel (scripts/signed-boot-check.sh): no
#      slots, the slot the try file names, a fallback past an altered slot
#      to the other and then to the built-in kernel, the security floor
#      raised by a confirmed slot and kept across boots, a medium with
#      nothing at or above it refused, and the slots read over TFTP; and
#      the gateway's restart request (scripts/node-restart-check.sh): the
#      node's boot record in the gateway's health file, a request for
#      another start dropped as stale, and one for the node's own start
#      taken, the node reset and booted again; and Secure Boot with the
#      project's own keys (scripts/secure-boot-check.sh), against OVMF's
#      Secure Boot build: test keys enrolled from setup mode by the
#      enrollment app, the loader signed with the db key booting, unsigned,
#      altered and other-key loaders refused, and a second enrollment
#      refused once setup mode is over. Without that build, sbsigntool or
#      efitools it says SKIP and passes, unless SECURE_BOOT_CHECK_STRICT is
#      1, as in CI; and the node's attestation (scripts/attest-check.sh),
#      netbooted with swtpm as its TPM: the loader's quote of PCRs 7 and 12
#      over the gateway's nonce, the gateway's check unpinned, refused for
#      another PCR 7, verified with both pins, verified again at the next
#      start, refused for a nonce it didn't leave, and refused with no TPM,
#      leases withheld from every start not verified, and the attestation
#      key worked out apart with tpm2-tools. Without swtpm and tpm2-tools
#      it says SKIP and passes, unless ATTEST_CHECK_STRICT is 1, as in CI;
#      and the network driver (scripts/nic-check.sh) on two of QEMU's igb
#      devices: both ports found on PCI Express and brought up with MSI,
#      frames echoed in order, PTP Syncs answered with receive and
#      transmit timestamps, launches refused for want of LaunchTime, and
#      each port's counts on COM1; and the node's field network
#      (scripts/field-net-check.sh): Modbus TCP from the core on the second
#      igb device to a simulated battery and PLC, both read fresh, the
#      battery stopped and read silent, then started and connected to
#      again. Both need QEMU 8.0 or later; with an older one they say SKIP
#      and pass, unless NIC_CHECK_STRICT is 1, as in the workflow's
#      ubuntu:24.04 job, which runs only these two checks;
#  11. the dependency policy in deny.toml: licenses, banned crates, RustSec
#      advisories and sources (cargo deny), for the root's Cargo.lock and
#      firmware/pse's;
#  12. the outage drill (scripts/outage-drill.sh): the stand-in host and the
#      gateway through a stopped host, a frozen host, a gateway restarted
#      while the host is down and a gateway killed, then the site's two
#      promises checked from the host's side, for real and reactive power,
#      and the link's bandwidth measured, steady and in a replay; then the
#      node in QEMU, under TCG, driving the battery simulator over Modbus
#      RTU on a simulated field bus with a PLC that doesn't answer, with
#      each device profile: its field bus's timing checked against the
#      lease, its control steps undelayed by the slave that times out, a
#      lapsed lease ramped to 0 W, and then the node killed and the
#      battery's own heartbeat timeout checked from the simulator's side;
#  13. the outage drill over Sparkplug (scripts/outage-drill.sh
#      --sparkplug): the same four outages through the bench's broker, the
#      same two promises, and from the host's side, each birth heard before
#      any data, a killed gateway's will, and history (replays and an
#      outage's backlog) flagged is_historical with its original times; and
#      the link's bandwidth measured over Sparkplug too; then drill 2
#      (scripts/outage-drill.sh --plc): the node in QEMU killed while the
#      PLC stand-in runs the compiled trip program on its field bus and the
#      battery simulator plays its part on the PLC's registers, the trip
#      checked from the PLC's and the battery's own lines, and the latch
#      held through the node's and the gateway's restart until a press,
#      over JSON lines and over Sparkplug;
#  14. the outage drill on a slow disk (scripts/outage-drill.sh
#      --slow-disk): the gateway under strace with every fsync held up 2 s,
#      its control loop still at 10 Hz and its output still at its
#      setpoints. It needs strace and ptrace; without them it says SKIP
#      and passes, unless DRILL_SLOW_DISK_STRICT is 1, as in CI;
#  15. the outage drill over a bad link (scripts/outage-drill.sh --netem),
#      with each profile: flapping, slow and lossy, each with two cuts of
#      13 s, checks 1 and 2 judged from the cuts, and check 6, the gateway
#      noticing each cut before it ends. Each needs nft and
#      CAP_NET_ADMIN, and slow and lossy a kernel with netem; without them a
#      profile says SKIP and passes, unless DRILL_NETEM_STRICT is 1, as in
#      CI, which fails on a missing nft or CAP_NET_ADMIN. Every profile,
#      skipped or not, first checks the ruleset with nft -c, in a user
#      namespace where it can't change nftables, and fails on a rule nft
#      rejects or a `ct original proto-dst` without `meta l4proto tcp` in
#      front of it, which nftables 1.0.2 rejects; this script fails if nft
#      could have checked it and the drill doesn't say it did;
#  16. the update drill (scripts/update-drill.sh): an update server, two
#      sites (each an updater supervising a gateway) and the stand-in host,
#      as plain processes on loopback, through every case docs/ota.md
#      lists: a forged targets list and expired metadata refused, a bundle
#      changed after signing refused, a killed download resumed, the canary
#      ring confirming before the fleet ring starts, a release that fails
#      its health check rolled back, and a release below the security floor
#      refused; and first, a report for one site posted with another's
#      certificate refused; then the node update drill
#      (scripts/node-update-drill.sh): the updater and the node in QEMU,
#      under TCG, netbooted from a TFTP root holding both slots, through a
#      good kernel confirmed in the other slot, one signed by another key
#      refused, one below the floor refused, one that never starts its node
#      rolled back at the deadline and reset by the watchdog the loader
#      armed for its trial, and one that hangs reset by its own watchdog
#      and rolled back;
#  17. the deployment files (scripts/deploy-check.sh): every systemd unit in
#      deploy/ through systemd-analyze verify, with nothing for it to warn
#      about, every unit they name present, the archive snapshot script's
#      sources and its refusals, and the gateway's notify messages (ready,
#      the watchdog, stopping) as systemd would hear them;
#  18. the site key in a TPM (scripts/tpm-check.sh), against swtpm: an ECC
#      P-256 key made under a PCR policy, its signature checked by openssl,
#      the updater's TLS handshake to the update server signed with it, and
#      the TPM refusing to sign once a PCR changes. Without swtpm and
#      tpm2-tools it says SKIP and passes, unless TPM_CHECK_STRICT is 1, as
#      in CI;
#  19. the remote access drill (scripts/access-drill.sh), as root, on
#      loopback: the access service, the relay's sshd, the gateway's sshd,
#      the tunnel and the reaper, through grants for the PLC and for a
#      shell, refused certificates (another site, another CA, a plain key,
#      expired), a grant running out mid-session, the relay going away and
#      coming back, and a revocation carried to the site by the updater.
#      It changes /etc/passwd and its kin for its users, so it runs in a
#      mount namespace of its own; where it can't make one (a container
#      without CAP_SYS_ADMIN) it says SKIP and passes, unless
#      ACCESS_DRILL_THROWAWAY is 1, which lets it change those files in
#      place and put them back, as in CI's throwaway container. Not root
#      or no OpenSSH also SKIP, unless ACCESS_DRILL_STRICT is 1, as in CI.
#
# Between steps, and after the last, the run fails if a step left QEMU
# running (scripts/qemu-guard.sh). QEMUs running before ci.sh started are
# left alone, so a guest of your own doesn't stop it.
#
# Needs the pinned toolchain (rustup installs it), qemu-system-x86 and ovmf,
# objdump (binutils), cargo-deny, sqlite3, nftables and iproute2, strace,
# systemd (for systemd-analyze, which runs without systemd running),
# swtpm, swtpm-tools and tpm2-tools, sbsigntool and efitools,
# openssh-client, openssh-server and autossh, mosquitto
# (with its system service disabled: the test runs its own), openssl,
# python3 with its venv module (python3-venv), git, and curl, xz and g++
# for the PLC's check; pip fetches pymodbus and yadnp3, and the PLC's
# check fetches STruC++, its packages and, without Node.js 22 or later on
# PATH, Node.js, the first time. QEMU_TIMEOUT bounds the QEMU image's boot (default 120 s
# here) and HALT_TIMEOUT the hardware image's, which only ends at the
# timeout because it halts (default 30 s).

set -euo pipefail
cd "$(dirname "$0")/.."

target="${CARGO_TARGET_DIR:-target}"
export QEMU_TIMEOUT="${QEMU_TIMEOUT:-120}"
halt_timeout="${HALT_TIMEOUT:-30}"

# Each step must stop the QEMUs it starts: one left running fails the run at
# the next step, naming the step that left it (scripts/qemu-guard.sh). QEMUs
# already running when ci.sh starts are left alone.
source scripts/qemu-guard.sh
qemu_guard_start
current_step=

step() {
    if [[ -n "$current_step" ]]; then
        qemu_guard_check "$current_step"
    fi
    current_step=$1
    printf '\n==> %s\n' "$1"
}

# Prints the instructions in a binary that the box's Goldmont cores lack, with
# a count of each. Every AVX, AVX2, FMA and AVX-512 instruction has a mnemonic
# starting with v, and of the instructions the box does have, only verr and
# verw do. The rest are BMI1, BMI2 and LZCNT. tzcnt isn't on the list: its
# encoding is bsf with a rep prefix, which LLVM emits on purpose for baseline
# x86-64 and which runs as bsf on cores without BMI1, such as the box's.
# Intel syntax, because AT&T adds size suffixes to some mnemonics.
lacking() {
    objdump --disassemble --no-show-raw-insn -M intel "$1" | awk -F'\t' '
        NF >= 2 && $1 ~ /^ *[0-9a-f]+:$/ {
            split($2, word, " ")
            m = word[1]
            if ((m ~ /^v/ && m != "verr" && m != "verw") ||
                m ~ /^(andn|bextr|blsi|blsmsk|blsr|bzhi|mulx|pdep|pext|rorx|sarx|shlx|shrx|lzcnt)$/)
                print m
        }' | sort | uniq -c
}

step "Formatting"
cargo fmt --all --check
python3 -I scripts/docs-check.py

step "Lints"
# Every feature of the host crates (governor_mqtt's tokio and tls), and
# governor_mqtt without them too, the way its no-I/O users build it.
cargo clippy --workspace --exclude governor_loader --exclude governor_kernel --exclude governor_enroll --all-targets --all-features -- -D warnings
cargo clippy --package governor_mqtt --all-targets -- -D warnings
cargo clippy --package governor_loader --target x86_64-unknown-uefi -- -D warnings
cargo clippy --package governor_loader --target x86_64-unknown-uefi --features qemu -- -D warnings
cargo clippy --package governor_enroll --target x86_64-unknown-uefi -- -D warnings
cargo clippy --package governor_enroll --target x86_64-unknown-uefi --features qemu -- -D warnings
cargo clippy --package governor_kernel --target x86_64-unknown-none -- -D warnings
cargo clippy --package governor_platform --target x86_64-unknown-none -- -D warnings
cargo clippy --package governor_core --target x86_64-unknown-none -- -D warnings
# The PSE's target, hard float as planned and soft float until the board's
# MVFR0 and MVFR1 settle the FPU, with and without alloc.
cargo clippy --package governor_core --lib --target thumbv7em-none-eabihf -- -D warnings
cargo clippy --package governor_core --lib --target thumbv7em-none-eabihf --features alloc -- -D warnings
cargo clippy --package governor_core --lib --target thumbv7em-none-eabi -- -D warnings
# The 16550's drivers, which the PSE's UART driver will build on, for the
# PSE's target in both float ABIs, and for the x86 node's.
cargo clippy --package governor_uart --target thumbv7em-none-eabihf -- -D warnings
cargo clippy --package governor_uart --target thumbv7em-none-eabi -- -D warnings
cargo clippy --package governor_uart --target x86_64-unknown-none -- -D warnings
cargo clippy --package governor_nic --target x86_64-unknown-none -- -D warnings
cargo clippy --package governor_intent --target x86_64-unknown-none -- -D warnings
cargo clippy --package governor_modbus --target x86_64-unknown-none -- -D warnings
# The RTU line rules and the codec, which the PSE's field task uses, for the
# PSE's target in both float ABIs.
cargo clippy --package governor_modbus --lib --target thumbv7em-none-eabihf -- -D warnings
cargo clippy --package governor_modbus --lib --target thumbv7em-none-eabi -- -D warnings
cargo clippy --package governor_dnp3 --target x86_64-unknown-none -- -D warnings
cargo clippy --package governor_node --target x86_64-unknown-none -- -D warnings
cargo clippy --package governor_boot --target x86_64-unknown-none -- -D warnings

step "Tests"
cargo test --workspace --exclude governor_loader --exclude governor_kernel --exclude governor_enroll --all-features
# The core with a 32-bit usize, the PSE's width.
cargo test --package governor_core --target i686-unknown-linux-gnu

step "The PSE firmware"
# firmware/pse is its own workspace, so the steps above don't reach it.
cargo clippy --package governor_node --lib --target thumbv7em-none-eabihf -- -D warnings
(
    cd firmware/pse
    cargo fmt --check
    cargo clippy --lib --tests --target x86_64-unknown-linux-gnu -- -D warnings
    cargo test --lib --target x86_64-unknown-linux-gnu
    cargo clippy --bin governor_pse --target thumbv7em-none-eabihf -- -D warnings
    cargo build --release --bin governor_pse --target thumbv7em-none-eabihf
    cargo build --release --bin governor_pse --target thumbv7em-none-eabi
)

step "Battery simulator"
# -I keeps PYTHONPATH (a sourced ROS setup, say) out of the venv's Python.
if [[ ! -x .venv/bin/python ]]; then
    python3 -m venv .venv
fi
.venv/bin/python -I -m pip install --quiet --disable-pip-version-check -r sim/battery/requirements.txt
# The core's controller in front of the simulator, through its Python
# bindings. With GOVERNOR_CORE_PY set, a module that won't load fails the
# tests instead of skipping them.
GOVERNOR_CORE_PY="$(scripts/core-py.sh)" .venv/bin/python -I -m unittest discover -s sim/battery
# The simulated field bus the outage drill puts the node in QEMU on.
.venv/bin/python -I -m unittest discover -s sim/bus
# The codec's tests that need pymodbus. They're marked ignored, so the
# Tests step, which runs before there's a venv, leaves them out.
cargo test --package governor_modbus --test pymodbus -- --ignored
.venv/bin/python -I -m unittest discover -s profiles

step "Ignition's scripts"
# The parts of the Jython in scada/scripts that don't need Ignition, on
# Python 3, so their copy of the stepping rules can't drift from
# step-cases.txt unnoticed. They need nothing beyond the standard library.
.venv/bin/python -I -m unittest discover -s scada/scripts
# The project export, written by hand, against those scripts and the
# metric table: the tags the view binds, the buttons and the alarms.
.venv/bin/python -I -m unittest discover -s scada/export

step "The PLC's trip"
# The compiled program on a stepped clock, the bench check's tests against
# a simulated Opta, and the stand-in the drills use; the board itself is
# checked by hand, with scripts/plc-check.sh bench.
scripts/plc-check.sh compile

step "The outage drill's checkers"
scripts/drill-checks-test.sh

step "The guard against a QEMU left running"
scripts/qemu-guard-test.sh

step "Sparkplug end to end"
scripts/sparkplug-e2e.sh

step "Model predictive dispatch"
scripts/mpc-check.sh

step "DNP3 against an independent master"
scripts/dnp3-check.sh

step "Images"
cargo xtask build
cargo xtask build --release

step "Instructions the box lacks"
stray=false
for image in qemu hardware; do
    for profile in debug release; do
        # The loader on the ESP, the kernel it carries inside, and the
        # Secure Boot enrollment app.
        for file in esp/EFI/BOOT/BOOTX64.EFI kernel.elf enroll/EFI/BOOT/BOOTX64.EFI; do
            path="$target/boot/$image/$profile/$file"
            found="$(lacking "$path")"
            if [[ -n "$found" ]]; then
                echo "ci: $path has instructions the box lacks:" >&2
                echo "$found" >&2
                stray=true
            else
                echo "$path: none"
            fi
        done
    done
done
if [[ "$stray" == true ]]; then
    exit 1
fi

step "QEMU image under TCG"
# The run reports success only from the kernel, after its Embassy task. The
# kernel's pointers in data (vtables, string slices, the panic locations)
# only work if the loader applied its relocations, so a count of none means
# the check proves nothing.
log="$target/qemu-boot.log"
if ! cargo xtask run --tcg >"$log" 2>&1; then
    cat "$log"
    echo "ci: the QEMU image didn't report success" >&2
    exit 1
fi
tr -d '\r' <"$log" | grep -E "^(The kernel is loaded|Handing over|Hello from|Time:)" || true
if ! grep -Eq "^The kernel is loaded: .*, [1-9][0-9]* relocations applied" <(tr -d '\r' <"$log") ||
    ! grep -q "^Hello from an Embassy task" <(tr -d '\r' <"$log"); then
    cat "$log"
    echo "ci: the kernel wasn't relocated, or its Embassy task didn't run" >&2
    exit 1
fi
check_timer() { # <log> <what the Time line must say>
    local time took
    time="$(tr -d '\r' <"$1" | grep "^Time: " || true)"
    if ! grep -Fq "$2" <<<"$time"; then
        cat "$1"
        echo "ci: the time base isn't what it should be: $2" >&2
        exit 1
    fi
    # The task's four 25 ms timers, one after another: at least 100 ms by
    # the kernel's clock and well under a second, with the CPU halted at
    # least once a timer, so the APIC timer's interrupt is what woke it, each
    # time. A missing end of interrupt holds back every timer after the
    # first, and the boot times out.
    took="$(tr -d '\r' <"$1" | sed -nE "s/^Hello from an Embassy task, after four 25 ms timers that took ([0-9]+) us by the kernel's clock, with the CPU halted ([4-9]|[1-9][0-9]+) times while it waited$/\1/p")"
    if [[ -z "$took" ]] || ((took < 100000 || took >= 1000000)); then
        cat "$1"
        echo "ci: the task's four 25 ms timers took ${took:-no} microseconds, or the CPU halted fewer than four times" >&2
        exit 1
    fi
}
# QEMU under TCG: no CPUID leaf 0x15, no invariant TSC, no TSC-deadline mode.
check_timer "$log" "The clock is the HPET at 100.000 MHz; wake-ups come from the local APIC timer in one-shot mode at"

step "Time base paths under TCG"
# opt/governor/time turns paths off in the QEMU image, and tsc-clock treats
# TCG's TSC as invariant, so the TSC clock (measured against the HPET) runs
# here too. TSC-deadline mode and x2APIC need KVM (the checkoff list). An
# unknown word must end the run rather than check the default path.
log="$target/time-tsc.log"
if ! scripts/qemu-run.sh --tcg "$target/boot/qemu/debug/esp" \
    -fw_cfg "name=opt/governor/time,string=tsc-clock" >"$log" 2>&1; then
    cat "$log"
    echo "ci: the QEMU image with tsc-clock didn't report success" >&2
    exit 1
fi
check_timer "$log" ". The clock is the TSC at "
tr -d '\r' <"$log" | grep "^Time: "
log="$target/time-unknown.log"
status=0
scripts/qemu-run.sh --tcg "$target/boot/qemu/debug/esp" \
    -fw_cfg "name=opt/governor/time,string=tsc-clock oneshot" >"$log" 2>&1 || status=$?
if [[ "$status" -ne 1 ]] || ! grep -q "^opt/governor/time has an unknown word: oneshot" <(tr -d '\r' <"$log"); then
    cat "$log"
    echo "ci: an unknown time option didn't end the run (status $status)" >&2
    exit 1
fi
echo "ci: an unknown time option ends the run, as it should"

step "COM ports from ACPI, under TCG"
# Two more UARTs as QEMU describes them in its DSDT, both on IRQ 7 as COM3
# and COM4 are on the box, and COM3 away from its legacy address, so only
# the namespace can say where it is. Without them, COM1 alone.
log="$target/com-boot.log"
if ! scripts/qemu-run.sh --tcg "$target/boot/qemu/debug/esp" \
    -chardev null,id=com3 -device isa-serial,index=2,iobase=0x2f0,irq=7,chardev=com3 \
    -chardev null,id=com4 -device isa-serial,index=3,iobase=0x2e8,irq=7,chardev=com4 >"$log" 2>&1; then
    cat "$log"
    echo "ci: the QEMU image with COM3 and COM4 didn't report success" >&2
    exit 1
fi
for expect in \
    "$target/qemu-boot.log|COM ports: COM1 at 0x3f8 on IRQ 4 (ACPI's COM1), COM2 none, COM3 none, COM4 none" \
    "$log|COM ports: COM1 at 0x3f8 on IRQ 4 (ACPI's COM1), COM2 none, COM3 at 0x2f0 on IRQ 7 (ACPI's COM3), COM4 at 0x2e8 on IRQ 7 (ACPI's COM4)"; do
    if ! tr -d '\r' <"${expect%%|*}" | grep -Fqx "${expect#*|}"; then
        cat "${expect%%|*}"
        echo "ci: no line: ${expect#*|}" >&2
        exit 1
    fi
done
tr -d '\r' <"$log" | grep "^COM ports: "

step "Netboot under TCG"
# The QEMU image staged as a TFTP root and booted with no disk at all: OVMF's
# PXE client gets the loader from QEMU's own DHCP and TFTP server, as the box
# gets it from the bench's dnsmasq. The firmware's lines show it came over
# the network, and the kernel's that the whole image works from there.
mkdir -p "$target/netboot-root"
cargo xtask netboot --qemu --root "$target/netboot-root" 2>&1 | tail -n 2
log="$target/netboot.log"
if ! scripts/qemu-run.sh --tcg --netboot "$target/netboot-root" >"$log" 2>&1; then
    cat "$log"
    echo "ci: the QEMU image didn't report success when netbooted" >&2
    exit 1
fi
for expect in \
    "NBP file downloaded successfully." \
    'BdsDxe: starting Boot0001 "UEFI PXEv4 (MAC:525400123456)"' \
    "Hello from an Embassy task, after four 25 ms timers"; do
    if ! sed 's/\x1b\[[0-9;?]*[a-zA-Z]//g; s/\r//g' "$log" | grep -Fq "$expect"; then
        cat "$log"
        echo "ci: the netboot log has no line with: $expect" >&2
        exit 1
    fi
done
sed 's/\x1b\[[0-9;?]*[a-zA-Z]//g; s/\r//g' "$log" | grep -E "^BdsDxe: starting|NBP file"

step "Fault drills under TCG"
# The QEMU image raises a fault on purpose when fw_cfg's opt/governor/fault
# asks for one, as <stage>:<fault>. Each must print its line from our own
# IDT and end the run with the fault's status (3 from qemu-run.sh), not
# reset the machine or report success. In the loader, #UD, #GP and #BP come
# before its own page tables; the page fault reads page 0, which those
# tables leave out, and the double fault runs off the end of its own stack
# into the guard page, so the handler can only report it from the stack of
# its own that IST1 gives it. The kernel's drills run on the kernel's own
# GDT, TSS and IDT, after the handoff.
hex='0x[0-9a-f]+'
ud="fault: vector 6 \(#UD, invalid opcode\), error code 0x0, rip $hex, cr2 $hex"
pf="fault: vector 14 \(#PF, page fault\), error code 0x0, rip $hex, cr2 0x0 \(read, not present\)"
df="fault: vector 8 \(#DF, double fault\), error code 0x0, rip $hex, cr2 $hex"
for drill in \
    "loader:ud|$ud" \
    "loader:gp|fault: vector 13 \(#GP, general protection\), error code 0x0, rip $hex, cr2 $hex" \
    "loader:bp|fault: vector 3 \(#BP, breakpoint\), error code 0x0, rip $hex, cr2 $hex" \
    "loader:pf|$pf" \
    "loader:df|$df" \
    "kernel:ud|$ud" \
    "kernel:pf|$pf" \
    "kernel:df|$df"; do
    name="${drill%%|*}"
    expect="${drill#*|}"
    log="$target/fault-${name/:/-}.log"
    status=0
    scripts/qemu-run.sh --tcg "$target/boot/qemu/debug/esp" \
        -fw_cfg "name=opt/governor/fault,string=$name" >"$log" 2>&1 || status=$?
    if [[ "$status" -ne 3 ]] || ! tr -d '\r' <"$log" | grep -Eqx "$expect"; then
        cat "$log"
        echo "ci: the $name drill didn't end in its fault line (status $status)" >&2
        exit 1
    fi
    if [[ "$name" == kernel:* ]] && ! grep -q "^Hello from the kernel" <(tr -d '\r' <"$log"); then
        cat "$log"
        echo "ci: the $name drill faulted before the kernel started" >&2
        exit 1
    fi
    echo "ci: the $name drill printed: $(tr -d '\r' <"$log" | grep -F "fault: vector")"
done

step "PCI scan behind root ports, under TCG"
# Two PCIe root ports, as the box's I210s sit behind, with a virtio RNG (a
# 64-bit prefetchable BAR) behind one and an e1000e (I/O and 32-bit BARs)
# behind the other. Its user-mode network is restricted, so nothing leaves
# QEMU. The checks leave out addresses, which OVMF chooses.
log="$target/pci-boot.log"
if ! scripts/qemu-run.sh --tcg "$target/boot/qemu/debug/esp" \
    -device pcie-root-port,id=rp1,chassis=1 -device virtio-rng-pci,bus=rp1 \
    -device pcie-root-port,id=rp2,chassis=2 -device e1000e,bus=rp2,netdev=n0 \
    -netdev user,id=n0,restrict=on >"$log" 2>&1; then
    cat "$log"
    echo "ci: the QEMU image with root ports didn't report success" >&2
    exit 1
fi
scripts/inventory.sh "$log" | tee "$target/pci-inventory.txt"
address='0x[0-9a-f]+'
for line in \
    "  acpi tables: APIC FACP HPET MCFG WAET, checksums good" \
    "  ecam: at $address, segment 0, buses 0 to 255" \
    "  pci: 8 functions, no I210" \
    "  pci 00:01.0: 1b36:000c, class 06.04.00, BAR0 mem32 $address 4 KiB" \
    "  pci 01:00.0: 1af4:1044, class 00.ff.00, BAR4 mem64 $address 16 KiB prefetchable" \
    "  pci 02:00.0: 8086:10d3, class 02.00.00, BAR0 mem32 $address 128 KiB, BAR1 mem32 $address 128 KiB, BAR2 io $address 32 bytes, BAR3 mem32 $address 16 KiB"; do
    if ! grep -Eqx "$line" "$target/pci-inventory.txt"; then
        echo "ci: the inventory has no line like: $line" >&2
        exit 1
    fi
done
echo "ci: the inventory shows the ACPI tables and the devices behind both root ports"

step "Hardware image under TCG"
# It halts instead of reporting to QEMU, so the run always ends at the
# timeout, with status 124. The log shows whether it got there by halting.
log="$target/hardware-boot.log"
status=0
QEMU_TIMEOUT="$halt_timeout" scripts/qemu-run.sh --tcg "$target/boot/hardware/release/esp" >"$log" 2>&1 || status=$?
cat "$log"
if [[ "$status" -ne 124 ]] || ! grep -q "Hello from an Embassy task" "$log"; then
    echo "ci: the hardware image didn't reach its Embassy task and halt (status $status)" >&2
    exit 1
fi
echo "ci: the hardware image reached its Embassy task and halted, as it should"

step "The KVM option's launch script, under TCG"
scripts/node-kvm-check.sh

step "The node's watchdog, under TCG"
scripts/watchdog-check.sh

step "Signed kernels and their slots, under TCG"
scripts/signed-boot-check.sh

step "The gateway's restart request, under TCG"
scripts/node-restart-check.sh

step "Secure Boot with our own keys, under TCG"
scripts/secure-boot-check.sh

step "The node's attestation, under TCG"
scripts/attest-check.sh

step "The network driver on QEMU's igb, under TCG"
scripts/nic-check.sh

step "The field network over Modbus TCP, under TCG"
scripts/field-net-check.sh

step "Dependency policy"
cargo deny check
cargo deny --manifest-path firmware/pse/Cargo.toml check

step "Outage drill"
scripts/outage-drill.sh

step "Outage drill over Sparkplug"
scripts/outage-drill.sh --sparkplug

step "Drill 2: the PLC trips on its own"
scripts/outage-drill.sh --plc

step "Outage drill on a slow disk"
# strace needs ptrace, which a container gets with --cap-add=SYS_PTRACE, as
# CI's is. Without strace, or where it can't trace, this says SKIP and
# passes, unless DRILL_SLOW_DISK_STRICT is 1, as in CI, which fails.
if command -v strace >/dev/null && strace -f -qq -o /dev/null true 2>/dev/null; then
    scripts/outage-drill.sh --slow-disk
elif [[ "${DRILL_SLOW_DISK_STRICT:-0}" == 1 ]]; then
    echo "ci: the slow-disk drill needs strace, and ptrace (in a container, --cap-add=SYS_PTRACE)" >&2
    exit 1
else
    echo "ci: SKIP: no strace here, or it can't trace (in a container, --cap-add=SYS_PTRACE)"
fi

# Whether nft can check a ruleset here: as a user that may change
# nftables, or in a new user and network namespace.
nft_can_check() {
    local nft
    nft=$(PATH="$PATH:/usr/sbin:/sbin" command -v nft) || return 1
    "$nft" list tables >/dev/null 2>&1 || unshare -rn "$nft" list tables >/dev/null 2>&1
}

netem_out=$(mktemp)
trap 'rm -f "$netem_out"' EXIT
for profile in flapping slow lossy; do
    step "Outage drill over a bad link: $profile"
    scripts/outage-drill.sh --netem "$profile" | tee "$netem_out"
    if nft_can_check && ! grep -Eq "nftables v[0-9.]+ .* accepts the drill's ruleset" "$netem_out"; then
        echo "ci: nft could check the drill's ruleset here, but the drill didn't say which nft accepted it" >&2
        exit 1
    fi
done

step "Update drill"
scripts/update-drill.sh

step "Node update drill, under TCG"
scripts/node-update-drill.sh

step "Deployment files"
scripts/deploy-check.sh

step "Site key in a TPM"
scripts/tpm-check.sh

step "Remote access drill"
scripts/access-drill.sh
qemu_guard_check "$current_step"

printf '\nci: all checks passed\n'
