//! governor_kernel: the Embassy application, built for x86_64-unknown-none.
//!
//! Empty for now. Nothing loads it yet: this step only makes sure it builds
//! into an ELF that sits on the ESP next to the loader. Step 4.2 loads it,
//! step 4.3 jumps here, and step 4.4 moves the executor in.

#![no_std]
#![no_main]

use core::panic::PanicInfo;

/// The ELF entry point, where the loader will jump in step 4.3.
///
/// `extern "sysv64"` names the calling convention the loader has to use for
/// that jump. The loader is compiled for UEFI, where plain `extern "C"` means
/// the Microsoft x64 convention instead.
#[unsafe(no_mangle)]
extern "sysv64" fn _start() -> ! {
    loop {
        core::hint::spin_loop();
    }
}

#[panic_handler]
fn panic(_info: &PanicInfo) -> ! {
    loop {
        core::hint::spin_loop();
    }
}
