# argus_governor

The edge node of Argus Cybernetics: a bare-metal Rust controller for the Intel Atom x7425E (AAEON UP Squared Pro 7000) that will turn decoded intent from the Argus pipeline into bounded commands for an industrial site.

There is no operating system on the node. The boot chain is:

```text
UEFI firmware → governor_loader (UEFI app, uefi crate) → Embassy application (x86_64-unknown-none)
```

Development happens in QEMU first, on a q35 machine with OVMF firmware.

## Status

| Step | What runs | State |
| --- | --- | --- |
| 1. UEFI hello | Greeting on the UEFI console and the serial port | Done |
| 2. Off the firmware | Exit boot services, print through the 16550 UART directly, end QEMU through isa-debug-exit | Done |
| 3. Embassy hello | One Embassy task on a raw executor, spin-polled | Done |
| 4.1 Build tool | `cargo xtask` builds the loader and an empty kernel for their own targets and lays out the ESP | Done |
| 4.2 Kernel loading | The loader reads `kernel.elf` from the ESP and loads it into memory | Planned |
| 4.3 Handoff | The loader exits boot services and jumps to the kernel, passing the memory map | Planned |
| 4.4 Embassy in the kernel | The executor and the hello task move into the kernel | Planned |

Next: CI on every push. Then a shared `no_std` core for leased dispatch, store-and-forward telemetry and Modbus, used by this node and by a Linux gateway on the same board. Later: an IDT and the local APIC timer, a TSC-based `embassy-time` driver, and virtio-net.

## Layout

```text
argus_governor/
├── .cargo/config.toml          the `cargo xtask` alias
├── Cargo.toml                  workspace and pinned dependency versions
├── Cargo.lock
├── rust-toolchain.toml         pinned stable toolchain plus both targets
├── crates/
│   ├── kernel/                 governor_kernel (x86_64-unknown-none), EFI/governor/kernel.elf
│   │   └── src/main.rs             the entry point, empty for now
│   └── loader/                 governor_loader (x86_64-unknown-uefi), EFI/BOOT/BOOTX64.EFI
│       └── src/
│           ├── main.rs
│           ├── executor.rs         raw Embassy executor: the __pender and the poll loop
│           ├── panic.rs            panic handler: COM1 directly, then isa-debug-exit
│           ├── port.rs             x86 I/O port access
│           ├── qemu.rs             isa-debug-exit codes
│           ├── serial.rs           SerialPort trait and the write!/writeln! adapter
│           └── serial/
│               ├── firmware.rs     SerialPort over the UEFI Serial I/O protocol
│               └── uart16550.rs    SerialPort over a 16550, registers behind a trait
├── scripts/
│   └── qemu-run.sh             boots an ESP directory in QEMU and maps the exit code
└── xtask/                      the build tool: builds both crates and lays out the ESP
    └── src/main.rs
```

`crates/proto`, for types shared by the loader, the kernel and the host side, comes with the handoff in step 4.3.

## Setup (Ubuntu)

```bash
sudo apt install qemu-system-x86 ovmf
# rustup itself, if it isn't installed yet: https://rustup.rs
rustup toolchain install 1.100.0 --profile minimal \
    --target x86_64-unknown-uefi,x86_64-unknown-none --component rustfmt,clippy
```

## Build and run

```bash
cargo run                    # build both crates, lay out the ESP, boot it in QEMU
cargo xtask run --release    # the same, optimized
cargo xtask build            # build and lay out the ESP, without booting
cargo xtask help             # the commands and options
```

Cargo on stable builds for one target per invocation, and this workspace has two. So `cargo xtask`, an alias for the build tool in `xtask/`, runs cargo once per crate: the kernel for `x86_64-unknown-none`, the loader for `x86_64-unknown-uefi`. It copies the results into an ESP directory, `target/boot/<profile>/esp`, as `EFI/BOOT/BOOTX64.EFI` and `EFI/governor/kernel.elf`. `run` then hands that directory to `scripts/qemu-run.sh`, which puts a fresh writable copy of the OVMF variable store next to it, boots QEMU with the directory as a FAT drive and the serial port on your terminal, and turns the result into its exit status. Arguments after `--` go to QEMU, for example `cargo xtask run -- -d cpu_reset -D qemu.log`.

Plain cargo commands only touch the build tool, and `cargo run` runs it with no command, which means `run`. There's no global target, so rust-analyzer checks every crate for the host.

Expected output, without the firmware's terminal escape sequences (the sizes vary with the toolchain):

```text
xtask: ESP ready at target/boot/debug/esp
  EFI/BOOT/BOOTX64.EFI         161280 bytes
  EFI/governor/kernel.elf     1021032 bytes
BdsDxe: loading Boot0001 "UEFI QEMU HARDDISK QM00001 " from PciRoot(0x0)/Pci(0x1F,0x2)/Sata(0x0,0xFFFF,0x0)
BdsDxe: starting Boot0001 "UEFI QEMU HARDDISK QM00001 " from PciRoot(0x0)/Pci(0x1F,0x2)/Sata(0x0,0xFFFF,0x0)
Hello, Atom! (UEFI)
Hello, Atom! (UEFI)
Hello from bare metal: boot services exited
Hello from an Embassy task
qemu-run: PASS
```

The first greeting goes to the UEFI console (ConOut), which OVMF routes to COM1 through its terminal driver. The second goes through the firmware's Serial I/O protocol. The third is written after ExitBootServices, straight to the 16550's registers. The fourth comes from an Embassy task that owns COM1 from then on. The kernel is on the ESP, but nothing loads it yet.

### Exit status

The loader ends the run by writing to QEMU's isa-debug-exit device at port `0xf4`. Writing `v` makes QEMU exit with `(v << 1) | 1`, and the script maps that to its own status:

| The guest | QEMU exits with | `cargo run` exits with |
| --- | --- | --- |
| writes `0x10` (success) | 33 | 0 |
| panics, and the panic handler writes `0x11` | 35 | 1 |
| powers off, resets or triple-faults without writing | 0 | 2 |
| is still running after `QEMU_TIMEOUT` seconds (default 60) | stopped, 124 | 124 |

`QEMU_TIMEOUT=0 cargo run` waits forever, which is what you want when poking around the firmware by hand.

## How it boots

1. QEMU starts OVMF from the read-only code flash. OVMF keeps its settings in the separate, writable variable flash.
2. With a fresh variable store, OVMF's boot manager creates an entry for each device. For a disk with no boot entry of its own, it loads the fallback path `\EFI\BOOT\BOOTX64.EFI`. QEMU presents the `esp` directory as that disk. The same disk holds `\EFI\governor\kernel.elf`, which the loader will read in step 4.2.
3. OVMF loads the PE image and calls its entry point with the image handle and the system table. The uefi crate's `#[entry]` stores both, and `main` runs with boot services (console, protocols, memory allocation) available.
4. `main` greets through the firmware: once on the console, once through the Serial I/O protocol, which it closes again.
5. `main` calls ExitBootServices. The firmware stops its drivers and timer, boot-services memory becomes free, and only runtime services (time, variables, reset) remain. The loader masks interrupts, since the IDT still points at firmware handlers.
6. From here only code in this repo drives the hardware. The loader programs COM1's 16550 itself and prints.
7. COM1 moves into an Embassy task, spawned on a raw executor. The executor calls our `__pender` when the task is ready, and a loop polls it until the task reports that it has printed. With no interrupts configured, the loop spins rather than halting.
8. The loader writes the success code to isa-debug-exit.

## Embassy without a platform

`embassy-executor` 0.10 is built with no `platform-*` feature (the older releases' `arch-*`), so it brings no run loop of its own. `src/executor.rs` supplies the two pieces it needs: a function exported as `__pender`, which the executor calls whenever a task is spawned or woken, and a loop that calls `poll` after that. The pender only raises a flag, because `poll` must never run inside it. Task storage is static on stable Rust, so nothing here needs nightly or an allocator. The `&'static` executor comes from a `StaticCell`.

## QEMU settings

- `-machine q35`: a PCIe chipset with memory-mapped PCI configuration space, which virtio-drivers will need.
- OVMF from Ubuntu's `ovmf` package: `OVMF_CODE_4M.fd` (the build without Secure Boot), read-only, plus a writable copy of `OVMF_VARS_4M.fd`. If the 4M pair is missing, the script uses the 2 MB `OVMF_CODE.fd` and `OVMF_VARS.fd`. Check your names with `dpkg -L ovmf | grep -E 'OVMF_(CODE|VARS)'` and override with `OVMF_CODE=... OVMF_VARS=... cargo run`.
- `-accel kvm` when `/dev/kvm` is readable and writable, TCG otherwise.
- `-smp 4 -m 512M`: four cores, like the x7425E. Only the first one runs our code so far.
- `-nodefaults`: no default VGA, NIC, CD-ROM or monitor, so the VM has only the devices the script lists. The firmware never tries a PXE or DVD boot first, and the boot log is the same on QEMU 6.2 and 8.2. virtio-net gets added explicitly later.
- `-display none -serial stdio -no-reboot`: COM1 on the terminal, and any reset, including a triple fault, ends QEMU instead of looping.
- `-device isa-debug-exit,iobase=0xf4,iosize=0x04`: lets the guest end QEMU with a status it picks, as in the table above.

### CPU model: `Skylake-Client-v4`

The x7425E's Gracemont cores support AVX2, FMA, BMI1/2, ADX, RDSEED, SHA, GFNI, VAES and AVX-VNNI, but not AVX-512, TSX or MPX. The guest should only see features from that set, so anything that runs in QEMU also runs on the board. `-cpu host` and `-cpu max` fail that test on any host with AVX-512.

`Skylake-Client-v4` is the newest Intel model in `qemu-system-x86_64 -cpu help` that passes:

- Every feature it exposes (AVX2, FMA, BMI1/2, ADX, RDSEED, XSAVEC/XSAVES, SMEP/SMAP, INVPCID and the baseline ones) is in the CPU flags of an Alder Lake-N part.
- Version 3 and later turn TSX off, and the model has no MPX.
- QEMU 6.2 (Ubuntu 22.04) and 8.2 (Ubuntu 24.04) define it identically. The versioned name pins it; the bare `Skylake-Client` alias can change with the machine type.

Rejected: Icelake-Server, Cascadelake-Server, Cooperlake, SapphireRapids and GraniteRapids (AVX-512); SierraForest (newer E-core instructions such as AVX-IFMA and CMPCCXADD); Snowridge (CLDEMOTE, which Gracemont lacks, and no AVX); Denverton (a safe subset, but it stops at SSE4.2). The model under-approximates the real chip, which is the safe direction.

The Rust target's default CPU features are left alone. `x86_64-unknown-uefi` compiles with soft-float and no SSE, so the code itself uses no SIMD at all.

Under TCG, QEMU can't emulate some of the model's features (PCID, x2APIC, XSAVEC and others, depending on the version) and drops them. The script adds `check=off` in that case, so QEMU doesn't print one warning per feature per core.

## Troubleshooting

**`qemu-run: OVMF firmware not found.`**
Run `sudo apt install ovmf`. If it's installed under other names, find them with `dpkg -L ovmf | grep -E 'OVMF_(CODE|VARS)'` and set `OVMF_CODE` and `OVMF_VARS`.

**`Could not open '/usr/share/OVMF/OVMF_VARS_4M.fd': Permission denied`**
QEMU was given the packaged variable store, which is read-only for users. It needs a writable copy, which the script makes for you.

**`error[E0463]: can't find crate for 'core'` with `the 'x86_64-unknown-uefi' target may not be installed`, or the same for `x86_64-unknown-none`**
Run `rustup target add x86_64-unknown-uefi x86_64-unknown-none --toolchain 1.100.0`, or rerun the toolchain install above.

**`error: unwinding panics are not supported without std`, from rust-analyzer or a plain `cargo check`**
Those check every crate for the host, where panics unwind by default. Keep the two `[profile]` sections in `Cargo.toml`, which set `panic = "abort"`.

**`cargo run --release` still boots the unoptimized build**
A `--release` before the `--` belongs to cargo, so it optimizes the build tool, not the firmware. Use `cargo xtask run --release`.

**`xtask: unexpected argument -d`, from something like `cargo run -- -d cpu_reset`**
After `cargo run --`, the arguments go to the build tool, which only passes on what follows a second `--`. Use `cargo xtask run -- -d cpu_reset`.

**`qemu-run: ... has no EFI/BOOT/BOOTX64.EFI`**
`scripts/qemu-run.sh` was given a directory that isn't a built ESP. Run it through `cargo run`, or run `cargo xtask build` first.

**No output for a few seconds**
That's normal under TCG, where the firmware takes a few seconds to reach the boot manager.

**The terminal clears, or the output has stray characters**
OVMF's terminal driver sends clear-screen and cursor escapes over serial. Scroll back, or capture the run with `cargo xtask run > boot.log` and read it with `cat -v boot.log`.

**No output at all**
Start the run with `cargo xtask run`, because `scripts/qemu-run.sh` supplies `-serial stdio`. If you start QEMU by hand, keep `-serial stdio` and don't add `-nographic`, since both claim the terminal. `cargo xtask run -- -d cpu_reset,guest_errors -D qemu.log` records resets and faults.

**`qemu-run: FAIL, the loader panicked`**
The panic message is printed just above it, as `panic: panicked at <file>:<line>:<column>:` followed by the message.

**`qemu-run: FAIL, the guest stopped without reporting`**
The guest powered off, reset or triple-faulted before reaching isa-debug-exit. If the bare-metal greeting is missing, the crash happened between ExitBootServices and the UART. `cargo xtask run -- -d cpu_reset -D qemu.log` writes the CPU state at each reset to `qemu.log`.

**`qemu-run: FAIL, no result after 60 s`**
The guest is stuck: in a loop, or in the firmware's boot manager or shell after a failed boot (see the next two entries). If the last line is the bare-metal greeting, the Embassy task never ran: check that the pender raises the flag the run loop waits for. Run with `QEMU_TIMEOUT=0` to keep it alive and look around.

**`rust-lld: error: undefined symbol: __pender`**
The executor calls a function named `__pender` that the program has to export. It lives in `src/executor.rs`, so check that `main.rs` has `mod executor;` and that the function keeps its `#[unsafe(export_name = "__pender")]` attribute.

**`BdsDxe: failed to load Boot0001 ... Not Found`, then a `Shell>` prompt**
The loader isn't at `EFI/BOOT/BOOTX64.EFI` on the drive. Run `QEMU_TIMEOUT=0 cargo xtask run`, then at the shell type `fs0:` and `ls EFI\BOOT` to see what is there. Ctrl-C quits QEMU.

**`BdsDxe: failed to load Boot0001 ... Access Denied`, then `No bootable option or device was found`**
Secure Boot is on, so the firmware refuses the unsigned loader. A `secboot` code file or the `.ms` or `snakeoil` variable store was used. Use `OVMF_CODE_4M.fd` with `OVMF_VARS_4M.fd`. On the real board, turn Secure Boot off in the firmware setup.

**`qemu-run: /dev/kvm is not usable`**
If `/dev/kvm` exists, run `sudo usermod -aG kvm "$USER"`, log out and back in, and check with `groups`. If it doesn't exist, enable VT-x in the PC's firmware setup. `kvm-ok` from the `cpu-checker` package tells you which. TCG works in the meantime.

**`warning: host doesn't support requested feature: ...` under KVM**
The host CPU lacks one of the model's features, and QEMU drops it. That's harmless here.

## Later

The same `BOOTX64.EFI` will boot the UP Squared Pro 7000 from a FAT32 USB stick, at `EFI/BOOT/BOOTX64.EFI`, with its console on the board's UART header at 115200 baud. There, isa-debug-exit doesn't exist, and the serial driver may need a memory-mapped `Registers` implementation instead of `PortIo`.

## License

Apache-2.0
