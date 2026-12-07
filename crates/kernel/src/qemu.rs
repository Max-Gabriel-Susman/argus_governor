//! Ending a QEMU run with a status the run script can check, through the
//! isa-debug-exit device (governor_platform::qemu has the codes).
//!
//! Built only with the `qemu` feature. The real box has no such device, so
//! the hardware image halts instead.

pub use governor_platform::qemu::ExitCode;

/// Ends the QEMU run with `code`.
///
/// Returns only when there is no isa-debug-exit device, which is why callers
/// follow it with their own way of stopping.
pub fn exit(code: ExitCode) {
    // SAFETY: this module exists only with the `qemu` feature, which the
    // xtask turns on only for QEMU, where the run script puts isa-debug-exit
    // on its port.
    unsafe { governor_platform::qemu::exit(code) };
}

/// What a fault does in the QEMU image, after its line: the fault's exit
/// code, or, without isa-debug-exit, a halt.
pub fn fault_exit() -> ! {
    exit(ExitCode::Fault);
    governor_platform::fault::halt()
}

/// The fault drill the run asks the kernel for, if any.
pub fn drill() -> Option<governor_platform::drill::Drill> {
    // SAFETY: only under QEMU, as above, where ports 0x510 and 0x511 are
    // fw_cfg; nothing else reads fw_cfg once the kernel runs.
    let registers = unsafe { governor_platform::fw_cfg::PortIo::new() };
    governor_platform::drill::requested(registers, "kernel")
}

/// fw_cfg's file of time base limits, words separated by spaces or commas.
const TIME_FILE: &str = "opt/governor/time";

/// The time base limits the run asks for: none unless fw_cfg's
/// `opt/governor/time` names some. An unknown word ends the run, so a typo
/// in a test can't quietly check the default path instead.
pub fn time_limits() -> governor_platform::clock::Limits {
    use governor_platform::clock::Limits;
    use governor_platform::fw_cfg::FwCfg;

    // SAFETY: as in drill().
    let registers = unsafe { governor_platform::fw_cfg::PortIo::new() };
    let mut text = [0u8; 64];
    let length = FwCfg::probe(registers)
        .and_then(|mut fw_cfg| fw_cfg.read_file(TIME_FILE, &mut text))
        .unwrap_or(0);
    let Some(text) = text
        .get(..length)
        .and_then(|bytes| core::str::from_utf8(bytes).ok())
    else {
        panic!("{TIME_FILE} is longer than 64 bytes or isn't UTF-8");
    };
    match Limits::parse(text) {
        Ok(limits) => limits,
        Err(word) => panic!("{TIME_FILE} has an unknown word: {word}"),
    }
}

/// fw_cfg's file with the node's configuration, as `node-config` writes it.
const NODE_FILE: &str = "opt/governor/node";

/// The node's configuration the run gives, into `out`: how many bytes, 0
/// when there's none. One longer than `out` ends the run, so it can't be
/// read cut short and then refused for a reason that hides the real one.
pub fn node_config(out: &mut [u8]) -> usize {
    use governor_platform::fw_cfg::FwCfg;

    // SAFETY: as in drill().
    let registers = unsafe { governor_platform::fw_cfg::PortIo::new() };
    let length = FwCfg::probe(registers)
        .and_then(|mut fw_cfg| fw_cfg.read_file(NODE_FILE, out))
        .unwrap_or(0);
    if length > out.len() {
        panic!("{NODE_FILE} is {length} bytes, more than a configuration can be");
    }
    length
}

/// The hang the run asks the node to put on itself, if any. A file that
/// doesn't parse ends the run, as in time_limits().
pub fn stall() -> Option<governor_platform::drill::Stall> {
    use governor_platform::drill::{STALL_FILE, stall_requested};

    // SAFETY: as in drill().
    let registers = unsafe { governor_platform::fw_cfg::PortIo::new() };
    match stall_requested(registers) {
        Ok(stall) => stall,
        Err(bad) => panic!("{STALL_FILE}: {bad}"),
    }
}

/// fw_cfg's file that asks for the port check.
const NIC_FILE: &str = "opt/governor/nic";

/// Whether the run asks for the port check (src/nic.rs): `opt/governor/nic`
/// says `reflect`. Anything else in it ends the run, as in time_limits().
pub fn port_check() -> bool {
    use governor_platform::fw_cfg::FwCfg;

    // SAFETY: as in drill().
    let registers = unsafe { governor_platform::fw_cfg::PortIo::new() };
    let mut text = [0u8; 16];
    let length = FwCfg::probe(registers)
        .and_then(|mut fw_cfg| fw_cfg.read_file(NIC_FILE, &mut text))
        .unwrap_or(0);
    match text.get(..length).map(|t| t.trim_ascii()) {
        Some(b"") => false,
        Some(b"reflect") => true,
        _ => panic!("{NIC_FILE} says something other than reflect"),
    }
}
