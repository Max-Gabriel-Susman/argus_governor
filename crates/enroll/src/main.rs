//! governor_enroll: enrolls the project's own Secure Boot keys
//! (docs/secure-boot.md).
//!
//! A UEFI application, booted once from a stick (or QEMU's FAT drive) that
//! carries the three signed variable files scripts/secure-boot-keys.sh
//! makes:
//!
//! ```text
//! EFI/BOOT/BOOTX64.EFI             this application
//! governor/secure-boot/db.auth     the db certificate, signed by KEK
//! governor/secure-boot/KEK.auth    the KEK certificate, signed by PK
//! governor/secure-boot/PK.auth     the PK certificate, signed by itself
//! ```
//!
//! It only writes in setup mode, and only once all three files check out
//! (governor_boot::secure_boot::plan). Then it writes db, KEK and PK, in
//! that order, with the time-based authenticated write; the firmware checks
//! each signature. Once PK is written the firmware leaves setup mode, and
//! from the next start it boots only images signed by a key in db: the
//! loader signed with `cargo xtask sign-loader`.
//!
//! With the `qemu` feature it ends the run through isa-debug-exit, success
//! once all three are written and failure otherwise. Without it, as on the
//! box, it returns to the firmware's boot manager, and the box is restarted
//! by hand.

#![no_std]
#![no_main]

use core::fmt::Write;
use core::panic::PanicInfo;

use governor_boot::secure_boot::{self, ATTRIBUTES, ORDER, State, Variable};
use governor_platform::serial::SerialWriter;
use governor_platform::serial::uart16550::{BAUD_115200, COM1_BASE, PortIo, Uart16550};
use uefi::boot::{self, ScopedProtocol};
use uefi::prelude::*;
use uefi::proto::loaded_image::LoadedImage;
use uefi::proto::media::file::{File, FileAttribute, FileMode, RegularFile};
use uefi::proto::media::fs::SimpleFileSystem;
use uefi::runtime::{self, VariableAttributes, VariableVendor};
use uefi::{CStr16, Guid, cstr16};

/// The longest file it reads. Each holds a certificate or two and a PKCS #7
/// signature: some 2 to 4 KiB with RSA-2048.
const FILE_MAX: usize = 16 * 1024;

/// The longest path, with its terminating zero.
const PATH_MAX: usize = 64;

#[entry]
fn main() -> Status {
    uefi::println!("governor_enroll: enrolling this project's Secure Boot keys");
    let before = read_state();
    uefi::println!("Secure Boot is {before}");

    let mut bufs = [[0_u8; FILE_MAX]; 3];
    let lens = match own_volume() {
        Some(mut fs) => {
            let [a, b, c] = &mut bufs;
            [
                read(&mut fs, ORDER[0].file(), a),
                read(&mut fs, ORDER[1].file(), b),
                read(&mut fs, ORDER[2].file(), c),
            ]
        }
        None => [None; 3],
    };
    let files = [0, 1, 2].map(|i| lens[i].map(|n| &bufs[i][..n]));
    let plan = match secure_boot::plan(before, files) {
        Ok(plan) => plan,
        Err(refusal) => {
            uefi::println!("Not enrolled: {refusal}.");
            return finish(false);
        }
    };
    for (variable, auth) in plan {
        let result = runtime::set_variable(
            name(variable),
            &vendor(variable),
            VariableAttributes::from_bits_retain(ATTRIBUTES),
            auth.bytes,
        );
        match result {
            Ok(()) => uefi::println!(
                "Wrote {variable}: {} certificate{}",
                auth.certificates,
                if auth.certificates == 1 { "" } else { "s" }
            ),
            Err(e) => {
                // PK goes last, so a failure here leaves setup mode on and
                // the enrollment can be run again once the cause is fixed.
                uefi::println!(
                    "Not enrolled: the firmware refused {variable} ({:?}){}.",
                    e.status(),
                    if variable == Variable::Pk {
                        ""
                    } else {
                        ", and PK wasn't written, so the firmware is still in setup mode"
                    }
                );
                return finish(false);
            }
        }
    }
    // The firmware leaves setup mode as soon as PK is written, and turns
    // Secure Boot on at the next start.
    if read_state() == State::Setup {
        uefi::println!("Not enrolled: the firmware took PK but is still in setup mode.");
        return finish(false);
    }
    uefi::println!("Enrolled db, KEK and PK, and the firmware has left setup mode.");
    uefi::println!("From the next start, it boots only images signed by the db key.");
    finish(true)
}

/// Ends the run: under QEMU with its status, on the box back to the
/// firmware.
fn finish(ok: bool) -> Status {
    #[cfg(feature = "qemu")]
    {
        use governor_platform::qemu::ExitCode;
        let code = if ok {
            ExitCode::Success
        } else {
            ExitCode::Failure
        };
        // SAFETY: the qemu feature is on only for QEMU builds, where the
        // run script puts isa-debug-exit on its port.
        unsafe { governor_platform::qemu::exit(code) };
    }
    if ok { Status::SUCCESS } else { Status::ABORTED }
}

fn name(variable: Variable) -> &'static CStr16 {
    match variable {
        Variable::Db => cstr16!("db"),
        Variable::Kek => cstr16!("KEK"),
        Variable::Pk => cstr16!("PK"),
    }
}

fn vendor(variable: Variable) -> VariableVendor {
    VariableVendor(Guid::from_bytes(variable.vendor()))
}

/// The firmware's SecureBoot and SetupMode variables, read.
fn read_state() -> State {
    let global = VariableVendor(Guid::from_bytes(secure_boot::GLOBAL_VARIABLE));
    let mut a = [0_u8; 4];
    let mut b = [0_u8; 4];
    let secure = runtime::get_variable(cstr16!("SecureBoot"), &global, &mut a)
        .ok()
        .map(|(d, _)| &*d);
    let setup = runtime::get_variable(cstr16!("SetupMode"), &global, &mut b)
        .ok()
        .map(|(d, _)| &*d);
    secure_boot::state(secure, setup)
}

/// The file system this application was loaded from.
fn own_volume() -> Option<ScopedProtocol<SimpleFileSystem>> {
    let image = boot::open_protocol_exclusive::<LoadedImage>(boot::image_handle()).ok()?;
    let device = image.device()?;
    drop(image);
    boot::open_protocol_exclusive::<SimpleFileSystem>(device).ok()
}

/// Reads the file at `path` (forward slashes, from the root) whole into
/// `buf`. None if it isn't there, can't be read or is longer than `buf`.
fn read(fs: &mut ScopedProtocol<SimpleFileSystem>, path: &str, buf: &mut [u8]) -> Option<usize> {
    let mut wide = [0_u16; PATH_MAX];
    let mut backslashed = [0_u8; PATH_MAX];
    let bytes = path.as_bytes();
    if bytes.len() >= PATH_MAX {
        return None;
    }
    for (to, &from) in backslashed.iter_mut().zip(bytes) {
        *to = if from == b'/' { b'\\' } else { from };
    }
    let text = core::str::from_utf8(&backslashed[..bytes.len()]).ok()?;
    let name = CStr16::from_str_with_buf(text, &mut wide).ok()?;
    let mut root = fs.open_volume().ok()?;
    let mut file: RegularFile = root
        .open(name, FileMode::Read, FileAttribute::empty())
        .ok()?
        .into_regular_file()?;
    file.set_position(RegularFile::END_OF_FILE).ok()?;
    let size = usize::try_from(file.get_position().ok()?).ok()?;
    if size > buf.len() {
        return None;
    }
    file.set_position(0).ok()?;
    let read = file.read(&mut buf[..size]).ok()?;
    (read == size).then_some(size)
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    // SAFETY: nothing else runs after a panic, so COM1 is ours to report on.
    let regs = unsafe { PortIo::new(COM1_BASE) };
    let mut com1 = Uart16550::new(regs, BAUD_115200);
    let _ = writeln!(SerialWriter(&mut com1), "\npanic: {info}");
    #[cfg(feature = "qemu")]
    // SAFETY: as in finish.
    unsafe {
        governor_platform::qemu::exit(governor_platform::qemu::ExitCode::Failure)
    };
    loop {
        // SAFETY: CLI and HLT touch no memory, and nothing runs after this.
        unsafe { core::arch::asm!("cli", "hlt", options(nomem, nostack)) };
    }
}
