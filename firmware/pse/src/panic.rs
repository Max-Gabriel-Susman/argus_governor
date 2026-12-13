//! A panic stops the firmware, as the x86 kernel's does, the control step
//! with it. What the site does then is the Opta's trip and the battery's own
//! timeout; nothing here claims more.

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    cortex_m::interrupt::disable();
    loop {
        cortex_m::asm::wfi();
    }
}
