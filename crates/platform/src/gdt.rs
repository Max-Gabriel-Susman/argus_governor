//! Our own GDT and TSS, so nothing after ExitBootServices runs on the
//! firmware's, which sit in memory the memory map now calls free.
//!
//! Long mode barely uses segments: the GDT holds a null descriptor, one code
//! and one data segment for ring 0, and the TSS. The TSS matters for one
//! thing here: its interrupt stack table (IST), which gives the double fault
//! handler a stack of its own. A double fault often comes from a stack that
//! has run off its end, and a handler pushing onto that same stack would
//! fault a third time and reset the machine without a word.
//!
//! The descriptors follow the Intel SDM, volume 3A: segment descriptors
//! (3.4.5), the 64-bit TSS descriptor (8.2.3) and the 64-bit TSS (8.7).
//! The encoding is plain data, checked on the host; loading it is the only
//! part that needs the CPU.

/// The code segment's selector: GDT entry 1, ring 0.
pub const KERNEL_CODE: u16 = 0x08;
/// The data segment's selector: GDT entry 2, ring 0.
pub const KERNEL_DATA: u16 = 0x10;
/// The TSS's selector: GDT entries 3 and 4, as a 64-bit system descriptor
/// takes two.
pub const TSS: u16 = 0x18;

/// The IST slot the double fault handler's stack goes in (IST1). The IDT's
/// gate for vector 8 names it.
pub const DOUBLE_FAULT_IST: u8 = 1;

/// Size of the double fault stack. The handler formats one line and writes
/// it to COM1; 16 KiB leaves it plenty of room.
pub const DOUBLE_FAULT_STACK_SIZE: usize = 16 * 1024;

/// A 64-bit ring 0 code segment: present, code, readable, accessed, with the
/// L bit (long mode) and 4 KiB granularity, base 0 and the largest limit. In
/// long mode only the type, P, DPL and L bits count.
pub const CODE_DESCRIPTOR: u64 = 0x00AF_9B00_0000_FFFF;

/// A ring 0 data segment: present, writable, accessed, 32-bit default size
/// and 4 KiB granularity, base 0 and the largest limit. In long mode only P
/// counts, but SS must still be a writable data segment.
pub const DATA_DESCRIPTOR: u64 = 0x00CF_9300_0000_FFFF;

/// The 64-bit TSS (SDM 3A, figure 8-11): the ring stacks, the seven IST
/// stacks and the I/O permission map's offset. Packed, because RSP0 sits at
/// offset 4, which isn't 8-byte aligned; the CPU expects exactly 104 bytes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(C, packed(4))]
pub struct TaskStateSegment {
    reserved0: u32,
    /// The stacks for a change to rings 0 to 2. Unused: everything runs in
    /// ring 0.
    pub privilege_stacks: [u64; 3],
    reserved1: u64,
    /// IST1 to IST7: the stack each slot switches to, its top address. Slot
    /// N of the IDT gate's IST field is element N - 1 here.
    pub interrupt_stacks: [u64; 7],
    reserved2: u64,
    reserved3: u16,
    /// Where the I/O permission map starts. Set past the TSS's limit, there
    /// is no map, which only matters outside ring 0.
    pub io_map_base: u16,
}

/// The TSS's size, which is also its descriptor's limit plus one.
pub const TSS_SIZE: usize = 104;

impl TaskStateSegment {
    /// A TSS with no stacks and no I/O permission map.
    pub const fn new() -> Self {
        Self {
            reserved0: 0,
            privilege_stacks: [0; 3],
            reserved1: 0,
            interrupt_stacks: [0; 7],
            reserved2: 0,
            reserved3: 0,
            io_map_base: TSS_SIZE as u16,
        }
    }

    /// Points IST slot `slot` (1 to 7) at a stack whose highest address,
    /// one past its last byte, is `top`. Stacks grow down, so `top` is where
    /// the first push lands just below.
    ///
    /// # Panics
    ///
    /// If `slot` is 0 or above 7: IST 0 in a gate means "no stack switch",
    /// and there are only seven slots.
    pub fn set_interrupt_stack(&mut self, slot: u8, top: u64) {
        assert!((1..=7).contains(&slot), "IST slots run from 1 to 7");
        let mut stacks = self.interrupt_stacks;
        stacks[usize::from(slot - 1)] = top;
        self.interrupt_stacks = stacks;
    }
}

/// The two GDT entries of a 64-bit TSS descriptor (SDM 3A, figure 8-4) for a
/// TSS at `base`: an available 64-bit TSS (type 9), present, ring 0, with a
/// limit of the TSS's size minus one. The first entry holds the low 32 bits
/// of the base, the second the high 32.
pub const fn tss_descriptor(base: u64) -> [u64; 2] {
    let limit = (TSS_SIZE - 1) as u64;
    let low = (limit & 0xFFFF)
        | ((base & 0xFF_FFFF) << 16)
        | (0x89 << 40) // P = 1, DPL = 0, type 9: an available 64-bit TSS
        | (((limit >> 16) & 0xF) << 48)
        | (((base >> 24) & 0xFF) << 56);
    let high = base >> 32;
    [low, high]
}

/// The whole table: null, code, data and the TSS's two entries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C, align(16))]
pub struct GlobalDescriptorTable {
    pub entries: [u64; 5],
}

impl GlobalDescriptorTable {
    /// The table with its TSS at `tss_base`.
    pub const fn new(tss_base: u64) -> Self {
        let tss = tss_descriptor(tss_base);
        Self {
            entries: [0, CODE_DESCRIPTOR, DATA_DESCRIPTOR, tss[0], tss[1]],
        }
    }

    /// The limit LGDT takes: the table's size minus one.
    pub const fn limit() -> u16 {
        (5 * 8 - 1) as u16
    }
}

/// What LGDT and LIDT read: a 16-bit limit, then the table's 64-bit address.
#[derive(Clone, Copy, Debug)]
#[repr(C, packed(2))]
pub struct DescriptorTablePointer {
    pub limit: u16,
    pub base: u64,
}

#[cfg(not(test))]
mod cpu {
    use core::arch::asm;
    use core::cell::UnsafeCell;

    use super::*;

    /// Statics the CPU reads and, for the TSS's busy bit, writes. They're
    /// filled once, by [`load`], before anything can read them.
    struct Tables {
        gdt: UnsafeCell<GlobalDescriptorTable>,
        tss: UnsafeCell<TaskStateSegment>,
        double_fault_stack: UnsafeCell<Stack>,
    }

    #[repr(C, align(16))]
    struct Stack([u8; DOUBLE_FAULT_STACK_SIZE]);

    // SAFETY: only `load` touches the cells, once, on the one CPU that runs
    // before the kernel starts others; after that only the CPU reads them.
    unsafe impl Sync for Tables {}

    static TABLES: Tables = Tables {
        gdt: UnsafeCell::new(GlobalDescriptorTable::new(0)),
        tss: UnsafeCell::new(TaskStateSegment::new()),
        double_fault_stack: UnsafeCell::new(Stack([0; DOUBLE_FAULT_STACK_SIZE])),
    };

    /// Fills in and loads the GDT and TSS: LGDT, a far return to reload CS,
    /// the data segment registers, then LTR.
    ///
    /// # Safety
    ///
    /// Call once, on the boot CPU, with interrupts masked, and before
    /// [`crate::idt::load`], whose gates name [`KERNEL_CODE`] and the IST
    /// slot set here. The statics must stay where they are, which they do:
    /// nothing moves the loader's or the kernel's image after it starts.
    pub unsafe fn load() {
        // SAFETY: the caller makes this the only access, see above.
        unsafe {
            let stack = TABLES.double_fault_stack.get();
            let top = stack as u64 + DOUBLE_FAULT_STACK_SIZE as u64;
            let tss = TABLES.tss.get();
            (*tss).set_interrupt_stack(DOUBLE_FAULT_IST, top);
            let gdt = TABLES.gdt.get();
            *gdt = GlobalDescriptorTable::new(tss as u64);

            let pointer = DescriptorTablePointer {
                limit: GlobalDescriptorTable::limit(),
                base: gdt as u64,
            };
            asm!("lgdt [{}]", in(reg) &pointer, options(readonly, nostack, preserves_flags));

            // CS can't be moved into directly. A far return pops the new
            // RIP and CS, so push them and return to the next instruction.
            asm!(
                "push {code}",
                "lea {tmp}, [rip + 2f]",
                "push {tmp}",
                "retfq",
                "2:",
                code = in(reg) u64::from(KERNEL_CODE),
                tmp = lateout(reg) _,
                options(preserves_flags),
            );
            asm!(
                "mov ds, {0:x}",
                "mov es, {0:x}",
                "mov ss, {0:x}",
                "mov fs, {0:x}",
                "mov gs, {0:x}",
                in(reg) KERNEL_DATA,
                options(nostack, preserves_flags),
            );
            asm!("ltr {0:x}", in(reg) TSS, options(nostack, preserves_flags));
        }
    }
}

#[cfg(not(test))]
pub use cpu::load;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_tss_is_the_size_the_cpu_expects() {
        assert_eq!(core::mem::size_of::<TaskStateSegment>(), TSS_SIZE);
    }

    #[test]
    fn ist_slots_sit_where_the_sdm_puts_them() {
        // IST1 at offset 0x24, IST7 at 0x54.
        let mut tss = TaskStateSegment::new();
        tss.set_interrupt_stack(1, 0x1122_3344_5566_7788);
        tss.set_interrupt_stack(7, 0x0102_0304_0506_0708);
        let base = &tss as *const TaskStateSegment as usize;
        let bytes = unsafe { core::slice::from_raw_parts(base as *const u8, TSS_SIZE) };
        assert_eq!(&bytes[0x24..0x2C], &0x1122_3344_5566_7788u64.to_le_bytes());
        assert_eq!(&bytes[0x54..0x5C], &0x0102_0304_0506_0708u64.to_le_bytes());
        // The I/O map base, at 0x66, points past the TSS: no map.
        assert_eq!(&bytes[0x66..0x68], &104u16.to_le_bytes());
    }

    #[test]
    #[should_panic(expected = "IST slots run from 1 to 7")]
    fn ist_slot_zero_is_refused() {
        TaskStateSegment::new().set_interrupt_stack(0, 0x1000);
    }

    #[test]
    fn code_and_data_descriptors_decode_as_intended() {
        let access = |d: u64| (d >> 40) as u8;
        let flags = |d: u64| ((d >> 52) & 0xF) as u8;
        // Present, ring 0, code, readable, accessed; L set, D clear.
        assert_eq!(access(CODE_DESCRIPTOR), 0x9B);
        assert_eq!(flags(CODE_DESCRIPTOR) & 0b0110, 0b0010);
        // Present, ring 0, data, writable, accessed.
        assert_eq!(access(DATA_DESCRIPTOR), 0x93);
    }

    #[test]
    fn the_tss_descriptor_splits_its_base_and_limit() {
        let base = 0xFFFF_8000_1234_5678u64;
        let [low, high] = tss_descriptor(base);
        assert_eq!(low & 0xFFFF, 103, "limit 15:0");
        assert_eq!((low >> 16) & 0xFF_FFFF, 0x34_5678, "base 23:0");
        assert_eq!(
            (low >> 40) & 0xFF,
            0x89,
            "present, ring 0, available 64-bit TSS"
        );
        assert_eq!((low >> 48) & 0xF, 0, "limit 19:16");
        assert_eq!(low >> 56, 0x12, "base 31:24");
        assert_eq!(high, 0xFFFF_8000, "base 63:32, with the upper half zero");
    }

    #[test]
    fn the_selectors_index_the_table() {
        let gdt = GlobalDescriptorTable::new(0x1000);
        assert_eq!(gdt.entries[usize::from(KERNEL_CODE >> 3)], CODE_DESCRIPTOR);
        assert_eq!(gdt.entries[usize::from(KERNEL_DATA >> 3)], DATA_DESCRIPTOR);
        assert_eq!(
            gdt.entries[usize::from(TSS >> 3)],
            tss_descriptor(0x1000)[0]
        );
        assert_eq!(GlobalDescriptorTable::limit(), 39);
    }
}
