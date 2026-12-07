//! governor_platform: the node's hardware access, shared by the loader and,
//! after the kernel split, the kernel.
//!
//! Nothing here goes through the firmware, so all of it works before and
//! after ExitBootServices. It builds for any x86-64 target: the loader's, the
//! kernel's, and the host's, where its unit tests run.

// std only for the unit tests, which run on the host.
#![cfg_attr(not(test), no_std)]

pub mod acpi;
pub mod apic;
pub mod clock;
pub mod comports;
pub mod cpuid;
pub mod devices;
pub mod drill;
pub mod elf;
pub mod fault;
pub mod frames;
pub mod fw_cfg;
pub mod gdt;
pub mod hpet;
pub mod idt;
pub mod inventory;
pub mod ioapic;
pub mod msr;
pub mod paging;
pub mod pci;
pub mod phys;
pub mod pic;
pub mod port;
pub mod qemu;
pub mod random;
pub mod reset;
pub mod serial;
pub mod superio;
pub mod wdat;
