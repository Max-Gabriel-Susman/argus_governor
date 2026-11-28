# References

The public specifications and documents this repository is written from. Nothing here comes from an employer's code, register maps or designs.

## Used so far

- UEFI Specification (UEFI Forum): boot services, `ExitBootServices` and the memory map it returns, the configuration table, the Serial I/O protocol, and the removable-media fallback path `\EFI\BOOT\BOOTX64.EFI`.
- ACPI Specification (UEFI Forum): the RSDP, found through the UEFI configuration table.
- Intel 64 and IA-32 Architectures Software Developer's Manual: CPUID, port I/O and the TSC.
- Texas Instruments PC16550D UART datasheet: the 16550's registers, its FIFOs and the scratch register.
- Intel Atom processor E3900 series (Apollo Lake) datasheets.
- Supermicro A2SAN-E motherboard and SYS-E100-9AP-IA system manuals.
- Linux `arch/x86/kernel/tsc.c`: CPUID leaf 0x15 on Goldmont.
- QEMU documentation (the q35 machine, CPU models, `isa-debug-exit`) and TianoCore EDK II's OVMF.
- The documentation of the `uefi` and `embassy-executor` crates.

## For the planned work

- Modbus Application Protocol Specification V1.1b3, and Modbus over Serial Line Specification and Implementation Guide V1.02 (Modbus Organization).
- SunSpec information models, and SunSpec's IEEE 1547-2018 Modbus profile.
- IEEE 1547-2018, interconnection and interoperability of distributed energy resources.
- Eclipse Sparkplug 3.0.0 specification (ISO/IEC 20237:2023).
- IEC 61131-3, for the PLC's Structured Text.
- ISA/IEC 62443 zones and conduits, and the Purdue Enterprise Reference Architecture.
- The Update Framework (TUF) specification.
- OpenSSH manual pages: `sshd_config(5)`, `sshd(8)` and `ssh-keygen(1)`.
