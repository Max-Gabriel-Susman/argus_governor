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
- SQLite documentation: write-ahead logging, `PRAGMA synchronous`, `PRAGMA locking_mode`, `PRAGMA user_version`, STRICT tables and `ALTER TABLE ... ADD COLUMN`, for the gateway's telemetry store.
- RFC 8259, the JSON data interchange format, for the uplink's messages and the stand-in host's record file.
- Linux man pages: `fsync(2)` and `fdatasync(2)`, for the stand-in host's record file.
- J. E. O'Doherty, M. M. B. Cardoso, J. G. Makin and P. N. Sabes, "Nonhuman Primate Reaching with Multichannel Sensorimotor Cortex Electrophysiology", Zenodo, doi:10.5281/zenodo.583331 (CC-BY-4.0): session indy_20161005_06, whose cursor and target positions give the decoder input's labels. Its broadband recording, from which the features are computed, is in the companion record doi:10.5281/zenodo.1419774. The data isn't in this repository.
- scikit-learn's documentation: `LinearDiscriminantAnalysis` (its `priors_` and `predict_proba`), `StandardScaler` and pipelines, for the decoder's cross-validated probabilities.
- The documentation of the `uefi`, `embassy-executor`, `tokio`, `rusqlite`, `serde_json`, `tracing`, `tracing-appender` and `proptest` crates.

## For the planned work

- Modbus Application Protocol Specification V1.1b3, and Modbus over Serial Line Specification and Implementation Guide V1.02 (Modbus Organization).
- SunSpec information models, and SunSpec's IEEE 1547-2018 Modbus profile.
- IEEE 1547-2018, interconnection and interoperability of distributed energy resources.
- Eclipse Sparkplug 3.0.0 specification (ISO/IEC 20237:2023).
- IEC 61131-3, for the PLC's Structured Text.
- ISA/IEC 62443 zones and conduits, and the Purdue Enterprise Reference Architecture.
- The Update Framework (TUF) specification.
- OpenSSH manual pages: `sshd_config(5)`, `sshd(8)` and `ssh-keygen(1)`.
