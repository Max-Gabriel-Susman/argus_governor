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

/// The fault drill the run asks the loader for, if any.
pub fn drill() -> Option<governor_platform::drill::Drill> {
    // SAFETY: only under QEMU, as above, where ports 0x510 and 0x511 are
    // fw_cfg; nothing else reads fw_cfg after ExitBootServices.
    let registers = unsafe { governor_platform::fw_cfg::PortIo::new() };
    governor_platform::drill::requested(registers, "loader")
}
