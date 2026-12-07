//! Our own IDT: every vector goes to a handler of ours, so a fault after
//! ExitBootServices prints what happened on COM1 instead of jumping into
//! firmware code that may already be overwritten.
//!
//! Each of the 256 vectors has a small stub, generated in assembly below,
//! that pushes the vector number (and a zero where the CPU pushes no error
//! code), saves the registers the System V ABI lets a call clobber, and calls
//! [`handle`] with a pointer to everything on the stack as a [`Frame`].
//! Vectors 0 to 31 are the CPU's exceptions: [`handle`] reports them with
//! [`crate::fault`] and never returns, except the NMI once a handler is
//! registered for it ([`set_nmi_handler`]). Vectors 32 to 255 go to a
//! handler registered with [`set_handler`], and back to the interrupted
//! code; a vector with no handler is reported as a fault too, since nothing
//! should raise it.
//!
//! Gates follow the Intel SDM, volume 3A: the 64-bit interrupt gate (6.14.1,
//! figure 6-8), the stack frame (6.14.2, figure 6-9), which exceptions push
//! an error code (table 6-1), and the IST (6.14.5).

use core::sync::atomic::{AtomicUsize, Ordering};

use crate::gdt;

/// How many vectors an IDT has.
pub const VECTORS: usize = 256;

/// The exceptions for which the CPU pushes an error code: #DF, #TS, #NP,
/// #SS, #GP, #PF, #AC, #CP, #VC and #SX.
pub const ERROR_CODE_VECTORS: [u8; 10] = [8, 10, 11, 12, 13, 14, 17, 21, 29, 30];

/// Whether the CPU pushes an error code for `vector`.
pub fn pushes_error_code(vector: u8) -> bool {
    ERROR_CODE_VECTORS.contains(&vector)
}

/// The double fault's vector, the one gate with a stack of its own.
pub const DOUBLE_FAULT: u8 = 8;

/// The first vector that isn't a CPU exception.
pub const FIRST_INTERRUPT: u8 = 32;

/// One 64-bit interrupt gate (SDM 3A, figure 6-8), as its two quadwords: a
/// present, ring 0 interrupt gate (type 0xE, so IF is cleared on entry) to
/// `handler` through `selector`, switching to IST slot `ist` (0 for none).
pub const fn interrupt_gate(handler: u64, selector: u16, ist: u8) -> [u64; 2] {
    let low = (handler & 0xFFFF)
        | ((selector as u64) << 16)
        | (((ist & 0x7) as u64) << 32)
        | (0x8E << 40) // P = 1, DPL = 0, type 0xE: a 64-bit interrupt gate
        | (((handler >> 16) & 0xFFFF) << 48);
    let high = handler >> 32;
    [low, high]
}

/// The table: one gate per vector.
#[repr(C, align(16))]
pub struct InterruptDescriptorTable {
    pub gates: [[u64; 2]; VECTORS],
}

impl InterruptDescriptorTable {
    /// Every vector pointing at its stub, the stubs being `STUB_SIZE` bytes
    /// apart from `stubs` on, through the kernel code segment. The double
    /// fault switches to its own stack.
    pub fn new(stubs: u64) -> Self {
        let mut gates = [[0; 2]; VECTORS];
        for (vector, gate) in gates.iter_mut().enumerate() {
            let ist = if vector == usize::from(DOUBLE_FAULT) {
                gdt::DOUBLE_FAULT_IST
            } else {
                0
            };
            *gate = interrupt_gate(stubs + (vector * STUB_SIZE) as u64, gdt::KERNEL_CODE, ist);
        }
        Self { gates }
    }

    /// The limit LIDT takes: the table's size minus one.
    pub const fn limit() -> u16 {
        (VECTORS * 16 - 1) as u16
    }
}

/// How far apart the stubs are. Each is at most 12 bytes (two pushes and a
/// jump), padded to 16, so a vector's stub is at `stubs + 16 * vector` and
/// no table of addresses is needed.
pub const STUB_SIZE: usize = 16;

/// What a stub leaves on the stack, lowest address first: the registers it
/// saved, the vector and error code it pushed, then the CPU's own frame.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub struct Frame {
    pub r11: u64,
    pub r10: u64,
    pub r9: u64,
    pub r8: u64,
    pub rdi: u64,
    pub rsi: u64,
    pub rdx: u64,
    pub rcx: u64,
    pub rax: u64,
    pub vector: u64,
    /// The CPU's error code, or 0 for a vector without one.
    pub error_code: u64,
    pub rip: u64,
    pub cs: u64,
    pub rflags: u64,
    pub rsp: u64,
    pub ss: u64,
}

/// A handler for vectors 32 to 255. It runs with interrupts masked, on the
/// interrupted code's stack, and must not block. It sends the end of
/// interrupt itself, if its source needs one.
pub type Handler = fn(&Frame);

/// The registered handlers, as function pointers cast to usize, 0 for none.
static HANDLERS: [AtomicUsize; VECTORS] = [const { AtomicUsize::new(0) }; VECTORS];

/// Registers `handler` for `vector`.
///
/// # Panics
///
/// If `vector` is a CPU exception (below 32): those always end in a fault
/// report.
pub fn set_handler(vector: u8, handler: Handler) {
    assert!(
        vector >= FIRST_INTERRUPT,
        "vectors below 32 are the CPU's exceptions"
    );
    HANDLERS[usize::from(vector)].store(handler as usize, Ordering::Release);
}

/// The non-maskable interrupt's vector, the one exception a handler can
/// take ([`set_nmi_handler`]).
pub const NMI: u8 = 2;

/// Registers `handler` for the non-maskable interrupt, so an NMI is counted
/// and the interrupted code carries on, rather than ending in a fault
/// report. A watchdog's first timeout raises one (QEMU's TCO does, before
/// its second timeout resets the machine), as can other hardware, at any
/// moment: with interrupts masked and inside another handler. So the
/// handler must touch nothing but atomics, and sends no end of interrupt.
pub fn set_nmi_handler(handler: Handler) {
    HANDLERS[usize::from(NMI)].store(handler as usize, Ordering::Release);
}

/// The handler registered for `vector`, if any.
fn handler(vector: u8) -> Option<Handler> {
    let raw = HANDLERS[usize::from(vector)].load(Ordering::Acquire);
    if raw == 0 {
        None
    } else {
        // SAFETY: only `set_handler` stores a non-zero value, and it stores
        // a `Handler` cast to usize, so this turns it back into one.
        Some(unsafe { core::mem::transmute::<usize, Handler>(raw) })
    }
}

/// Where every stub's call ends up, through the assembly's `dispatch`.
/// Exceptions and unexpected vectors don't come back; a registered handler
/// does, and the stub returns with IRETQ. It's in the Rust ABI so the host's
/// tests can call it and see a fault's panic.
pub(crate) fn handle(frame: &Frame) {
    let vector = frame.vector as u8;
    if (vector >= FIRST_INTERRUPT || vector == NMI)
        && let Some(handler) = handler(vector)
    {
        handler(frame);
        return;
    }
    crate::fault::report(frame)
}

#[cfg(not(test))]
mod cpu {
    use core::arch::{asm, global_asm};
    use core::cell::UnsafeCell;

    use super::*;

    // The stubs, 16 bytes apart from governor_interrupt_stubs on, then the
    // common part. A vector with no error code pushes a zero first, so
    // every frame has the same layout.
    //
    // On entry the CPU has aligned RSP to 16 and pushed 40 bytes (SS, RSP,
    // RFLAGS, CS, RIP). The stub's two quadwords and the nine saved
    // registers bring that to 128 bytes, so RSP is 16-byte aligned again
    // at the call, as the ABI wants. Only the registers a call may clobber
    // are saved: the Rust code saves the rest itself. The handlers run in
    // the kernel, whose target uses no SSE registers; in the loader nothing
    // but faults, which never return, comes here.
    global_asm!(
        ".balign 16",
        ".global governor_interrupt_stubs",
        "governor_interrupt_stubs:",
        ".set governor_vector, 0",
        ".rept 256",
        ".balign 16",
        ".if (governor_vector == 8) || (governor_vector == 10) || (governor_vector == 11) || (governor_vector == 12) || (governor_vector == 13) || (governor_vector == 14) || (governor_vector == 17) || (governor_vector == 21) || (governor_vector == 29) || (governor_vector == 30)",
        "pushq $governor_vector",
        ".else",
        "pushq $0",
        "pushq $governor_vector",
        ".endif",
        "jmp governor_interrupt_common",
        ".set governor_vector, governor_vector + 1",
        ".endr",
        ".balign 16",
        "governor_interrupt_common:",
        "pushq %rax",
        "pushq %rcx",
        "pushq %rdx",
        "pushq %rsi",
        "pushq %rdi",
        "pushq %r8",
        "pushq %r9",
        "pushq %r10",
        "pushq %r11",
        "movq %rsp, %rdi",
        "cld",
        "call {dispatch}",
        "popq %r11",
        "popq %r10",
        "popq %r9",
        "popq %r8",
        "popq %rdi",
        "popq %rsi",
        "popq %rdx",
        "popq %rcx",
        "popq %rax",
        "addq $16, %rsp",
        "iretq",
        dispatch = sym dispatch,
        options(att_syntax),
    );

    unsafe extern "C" {
        static governor_interrupt_stubs: [u8; VECTORS * STUB_SIZE];
    }

    /// What the stubs call, with RDI pointing at the frame they built.
    extern "sysv64" fn dispatch(frame: &mut Frame) {
        handle(frame)
    }

    struct Table(UnsafeCell<InterruptDescriptorTable>);

    // SAFETY: only `load` writes the table, once, before LIDT; after that
    // only the CPU reads it.
    unsafe impl Sync for Table {}

    static TABLE: Table = Table(UnsafeCell::new(InterruptDescriptorTable {
        gates: [[0; 2]; VECTORS],
    }));

    /// Fills in and loads the IDT.
    ///
    /// # Safety
    ///
    /// Call once, on the boot CPU, with interrupts masked, after
    /// [`crate::gdt::load`]: the gates name its code segment and its double
    /// fault stack.
    pub unsafe fn load() {
        // SAFETY: the stubs are a symbol of this crate; only their address
        // is taken. The table is written once, before the CPU reads it.
        unsafe {
            let stubs = core::ptr::addr_of!(governor_interrupt_stubs) as u64;
            let table = TABLE.0.get();
            *table = InterruptDescriptorTable::new(stubs);
            let pointer = gdt::DescriptorTablePointer {
                limit: InterruptDescriptorTable::limit(),
                base: table as u64,
            };
            asm!("lidt [{}]", in(reg) &pointer, options(readonly, nostack, preserves_flags));
        }
    }
}

#[cfg(not(test))]
pub use cpu::load;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_gate_splits_its_handler_address() {
        let [low, high] = interrupt_gate(0xFFFF_8000_DEAD_BEEF, 0x08, 1);
        assert_eq!(low & 0xFFFF, 0xBEEF, "offset 15:0");
        assert_eq!((low >> 16) & 0xFFFF, 0x08, "selector");
        assert_eq!((low >> 32) & 0x7, 1, "IST");
        assert_eq!((low >> 35) & 0x1F, 0, "reserved bits");
        assert_eq!((low >> 40) & 0xFF, 0x8E, "present, ring 0, interrupt gate");
        assert_eq!(low >> 48, 0xDEAD, "offset 31:16");
        assert_eq!(high, 0xFFFF_8000, "offset 63:32");
    }

    #[test]
    fn only_the_double_fault_switches_stacks() {
        let idt = InterruptDescriptorTable::new(0x10_0000);
        for (vector, gate) in idt.gates.iter().enumerate() {
            let ist = (gate[0] >> 32) & 0x7;
            let expected = if vector == 8 { 1 } else { 0 };
            assert_eq!(ist, expected, "vector {vector}");
            let offset = (gate[0] & 0xFFFF) | ((gate[0] >> 48) << 16) | (gate[1] << 32);
            assert_eq!(offset, 0x10_0000 + 16 * vector as u64, "vector {vector}");
            assert_eq!((gate[0] >> 16) & 0xFFFF, u64::from(gdt::KERNEL_CODE));
        }
        assert_eq!(InterruptDescriptorTable::limit(), 4095);
    }

    #[test]
    fn the_frame_matches_what_the_stubs_push() {
        // Nine saved registers, the vector, the error code, then the CPU's
        // five quadwords: 128 bytes, which keeps the call aligned.
        assert_eq!(core::mem::size_of::<Frame>(), 128);
        assert_eq!(core::mem::offset_of!(Frame, vector), 72);
        assert_eq!(core::mem::offset_of!(Frame, rip), 88);
    }

    #[test]
    fn error_codes_come_with_the_sdm_s_list_only() {
        let with: Vec<u8> = (0..=255u8).filter(|&v| pushes_error_code(v)).collect();
        assert_eq!(with, [8, 10, 11, 12, 13, 14, 17, 21, 29, 30]);
    }

    fn mark(_: &Frame) {
        MARKED.store(true, Ordering::SeqCst);
    }
    static MARKED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

    #[test]
    fn a_registered_handler_gets_its_vector() {
        set_handler(200, mark);
        let frame = Frame {
            vector: 200,
            ..Frame::default()
        };
        handle(&frame);
        assert!(MARKED.load(Ordering::SeqCst));
    }

    static NMIS: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

    fn count_nmi(frame: &Frame) {
        assert_eq!(frame.vector, u64::from(NMI));
        NMIS.fetch_add(1, Ordering::SeqCst);
    }

    #[test]
    fn an_nmi_handler_takes_the_nmi_and_returns() {
        set_nmi_handler(count_nmi);
        handle(&Frame {
            vector: u64::from(NMI),
            ..Frame::default()
        });
        assert_eq!(NMIS.load(Ordering::SeqCst), 1);
    }

    #[test]
    #[should_panic(expected = "vectors below 32")]
    fn exceptions_take_no_handler() {
        set_handler(14, mark);
    }
}
