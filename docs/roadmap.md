# Milestones 5 to 7

**The boot work before milestone 5, milestone 5 and milestone 6 are built, checked in QEMU and not run on the box; milestone 7 is planned.** It says what milestones 5, 6 and 7 move where, what has to be true of the boot before any of them, and what milestone 5's serial links have to get right. Each section names what already exists that it builds on. Figures marked "to start" are starting points that a test or a measurement on the bench sets.

Until milestone 5 the gateway, a Linux service, was also the site controller: it ran `governor_core` and drove the simulated battery over Modbus TCP. The three milestones move control onto the Supermicro box as a bare-metal node and leave the gateway as the uplink and the store. Milestone 5's serial links are built and checked in QEMU, with the gateway relaying leases to the node; none of it has run on the box.

| Milestone | What moves | Builds on |
| --- | --- | --- |
| 5 | The core onto the node under Embassy; Modbus RTU to the gateway on COM3 and to the field on COM2 | `governor_core` (`no_std`, no allocator, time passed in), `governor_modbus`'s RTU framing, the boot handoff below |
| 6 | The kernel out of the loader, and the node's over-the-air updates | the boot handoff below, [docs/ota.md](ota.md)'s image path |
| 7 | An I210 driver and Modbus TCP from the node, with no OS | milestone 5's node, embassy-net |

## Before milestone 5: the UEFI handoff

**Built (Dec 7), checked in QEMU under TCG, not run on the box.** The README's [How it boots](../README.md#how-it-boots) walks through it as built, [Time and interrupts](../README.md#time-and-interrupts) has the time base, and [docs/netboot.md](netboot.md) the netboot path. Items 1 to 5 are built as written, with the kernel's relocation (step 4.2), the handoff (4.3) and Embassy in the kernel (4.4) between items 4 and 5, and the rules in item 6 are in the README's [Rules for bare-metal code](../README.md#rules-for-bare-metal-code). The time base and the interrupt controllers milestone 5 names below came with it: the invariant TSC with its frequency from leaf 0x15 or the HPET, local APIC wake-ups in TSC-deadline or one-shot mode, both 8259s masked, and the I/O APIC routing the COM ports' IRQs, with COM3's and COM4's addresses from ACPI. The plan as it was written:

After `ExitBootServices` the CPU still runs on the firmware's GDT, IDT, page tables and stack, all in memory the memory map now calls free. The first exception, or the first reuse of that memory, fails one way on OVMF and another on the box's AMI firmware. So before milestone 5, in this order:

1. **Our own GDT and TSS**, with an IST stack for double faults, and an IDT whose handlers print the vector, the error code, RIP and CR2 on COM1, loaded before anything can fault or interrupt.
2. **Our own page tables and kernel stack**, in pages allocated as loader data before `ExitBootServices`: RAM, plus the MMIO the node touches (the local APIC, the IOAPIC, the HPET, the PCI configuration space, the I210s' BARs, the TPM), with devices uncached. Switch CR3 and RSP, and only then hand boot-services memory to an allocator.
3. **Never reclaim reserved, ACPI NVS or runtime-services memory.** EDK II based firmware parks the other cores in reserved memory, and a boot-variable A/B scheme needs the runtime code mapped.
4. **The kernel embedded in the loader** (`include_bytes!`), so one `BOOTX64.EFI` boots the same way from QEMU, a USB stick and PXE. The loader copies it into pages allocated as loader code and relocates it there, and never runs it from its own data section, which firmware may map non-executable.
5. **Idle with `sti; hlt`** once interrupts work, instead of spinning: the box is fanless, and under KVM a spinning guest takes a core the gateway needs.
6. **Rules the README will record**: re-initialize every device after `ExitBootServices` (the 16550 already is); call `SetWatchdogTimer(0)` before any wait inside boot services, since UEFI arms a 5-minute watchdog for boot options; take COM3's and COM4's addresses from ACPI, not from constants.

Netboot comes with this work (built: [docs/netboot.md](netboot.md)), for faster iteration and later for the node's images: DHCP and TFTP from the workstation on a USB Ethernet adapter used for nothing else, on a direct cable to the box's first I210, never on the home network. [docs/ota.md](ota.md) says how the node's image path uses it.

## Milestone 5: the core on bare metal

**What moves.** The dispatch state machine runs as Embassy tasks on the node. The lease check runs in the run loop first, then in the local APIC timer's interrupt, so a stalled task can't hold a lapsed lease. The time base is the invariant TSC, with its frequency from CPUID leaf 0x15 or calibrated against the HPET (built with the boot work). The backstop is a driver for the Super I/O's watchdog timer with a timeout of a few seconds (to start); the firmware's 5-minute watchdog is no backstop. As built, the countdown is 8 s, fed from the control step only while the tasks are alive, with the firmware's WDAT as the second choice ([the README](../README.md#the-watchdog)).

The node has two serial roles:

- **COM3, to the gateway**: the node is the Modbus RTU slave the gateway writes leases to. A lease is one function code 16 write of the lease registers, applied only when the whole frame arrives with a good CRC. The gateway keeps the uplink, the store and the host's session; it relays leases and never issues one.
- **COM2, to the field**: the node is the master of the RS-485 field bus, talking to the battery simulator and the PLC at separate unit IDs and writing the PLC's heartbeat. The gateway's Modbus TCP links to the field are retired.

The node clamps every setpoint to the limits built into its image, exactly as the gateway does today, and nothing over either serial link changes them. It runs in QEMU first, with both ports as sockets to pymodbus serving RTU over TCP, then on the box.

**What exists for it.** Built, checked in QEMU under TCG, not run on the box: the node runs `governor_core` unchanged as Embassy tasks in the kernel, with the control step in the local APIC timer's interrupt, both serial roles below over the 16550 with parity, stop bits and RTU's timing, and the watchdog. The [README's Status table](../README.md#status) has what was checked where. Before it, `governor_core` was already `no_std` with no allocator and took time as an argument, so it was written to move without changes, and `governor_modbus` framed RTU messages with their CRC.

### The RTU checklist

- **Line settings.** RTU's default character is 8 data bits, even parity and 1 stop bit (8N2 when there's no parity). The 16550 driver's 8N1 becomes configurable parity and stop bits.
- **Direction control.** Supermicro's manual says the box's RS-485 mode "supports auto flow control", which should mean the hardware turns the line around by itself. A check on the box confirms it before any code relies on it: bytes pass both ways with RTS left alone. If the direction turns out to be driven by RTS, the driver releases the bus only after the line status register's transmitter-empty bit (TEMT, 0x40) is set, not the holding-register-empty bit (THRE, 0x20), or the last byte is cut off.
- **Inter-frame timing.** A frame ends after 3.5 character times of silence: about 2 ms at 19200 baud (11 bits a character), and a fixed 1.75 ms at any rate above 19200. A gap of more than 1.5 character times inside a frame makes it incomplete. The driver times the gaps with the TSC and drops frames with a bad CRC.
- **Receive path.** With the 16550's FIFO interrupting at 14 bytes, the FIFO fills in about 8 ms at 19200 baud. The driver checks for overrun and framing errors on every read, and moves to IRQ 3 now that the local APIC and the IOAPIC work (the kernel routes IRQ 3 and IRQ 7, masked until a driver takes them).
- **Wiring.** One master on the bus, daisy-chained, with no stubs: COM2 at one end, the workstation's isolated USB adapter at the other, and the Opta landing two cables on its terminals between them. A signal ground conductor runs to all three nodes, and nothing on the bus is wired to earth. Polarity is wired by signal (DATA+ and DATA-), not by the A and B letters, since the three devices letter them differently, and the box's pinout is checked with a meter before the first cable is made.
- **Termination and biasing.** 120 ohm across DATA+ and DATA- at both ends of the bus. Termination needs bias, or the idle bus sits near 0 mV, where receivers can read either value. The bias is one pair at COM2's end, 560 ohm from 5 V to DATA+ and 560 ohm from DATA- to ground, which puts about 254 mV across the two terminators' 60 ohm (1 kohm pulls would give only about 145 mV). The box documents no termination or bias on COM2, so the 5 V comes from one of its USB ports, on COM2's ground, and the bias exists only while the box is on. The check is a measurement with every node powered and idle: about 250 mV, and anything under 200 mV, the receivers' threshold, means a wrong value or a loose end.
- **Timing budget.** The slave timeout times the retries times the number of slaves stays well under the lease duration, and polling the field never delays the lease check.

[docs/register-map.md](register-map.md) has the registers both links carry. Milestone 5b, the Opta running the PLC's trip as a second slave on the same bus, comes after this milestone's link works.

## Milestone 6: the kernel split and the node's updates

**What moves.** The kernel leaves the loader: relocation, the handoff of the memory map and the boot information, and Embassy's executor in the kernel instead of the loader. That part is built, with the boot work above. The loader checks an Ed25519 signature on the kernel before it jumps, with A/B fallback to the previous kernel.

Built, checked in QEMU under TCG, not run on the box: [docs/signed-boot.md](signed-boot.md), with the updater's node trial and its drill ([docs/ota.md](ota.md#the-nodes-kernel)). That's verified kernel loading, and it's rooted in Secure Boot only once the box has keys of our own enrolled. Secure Boot with our own keys is built and checked in QEMU ([docs/secure-boot.md](secure-boot.md)); enrolling on the box waits for its BIOS 2.0 update, and until then anyone who can write the boot medium can replace the loader that does the checking, and this document doesn't claim otherwise. [docs/ota.md](ota.md) decides the image path: netboot from the gateway's host, which serves the slot to try and falls back if the node doesn't report healthy over the serial link in time.

The TPM measures the image only alongside something that checks the measurement: a key sealed to expected PCR values, or a remote attestation quote. A measurement nothing checks proves nothing. Built as a quote: the loader measures the kernel into PCR 12 and has the TPM quote PCRs 7 and 12 over a nonce the gateway left, and the gateway checks it and can withhold leases from a start that fails ([docs/attestation.md](attestation.md)), checked in QEMU with swtpm and not run on the box.

**What's left for the box.** Its PXE boot from the bench's dnsmasq, its flash keeping the floor across a power cut, its Super I/O's watchdog resetting a kernel on trial, Secure Boot enrolled after the BIOS update, and its TPM's quote checked by the gateway: each is on the checkoff list.

## Milestone 7: networking on bare metal

**What moves.** An Intel I210 driver, embassy-net over it, and Modbus TCP from the core on the second I210, the field network. The link to the gateway's host can move to the first I210 then.

The driver is developed against QEMU's `igb` device (QEMU 8.0 and later), which has the same igb-family registers and advanced descriptors as the I210, with what differs behind a trait: device IDs, the NVM, the PHY's bring-up and the queue count (the I210 has 4 transmit and 4 receive queues). QEMU 6.2, Ubuntu 22.04's, has no `igb`, so those tests run with a newer QEMU.

**What exists for it.** `governor_modbus` frames Modbus TCP (MBAP) messages today, without an allocator, and the gateway uses it over a tokio stream, so the node's side is the same codec over a different stream. The PCI scan (H1.3) lists the I210s with their BARs; it is built and checked in QEMU, not yet run on the box.

**As built so far.** The driver, `governor_nic`, with the 82576 and the I210 behind its `Variant` trait as planned, the embassy-net-driver interface, MSI, IEEE 1588 timestamps and the I210's LaunchTime; the kernel's port check on two `igb` ports, run in CI's `ubuntu:24.04` job by `scripts/nic-check.sh`; and the KVM option's passthrough of the second I210 with VFIO. Then the field network: embassy-net on the second port, with 0BSD allowed in `deny.toml` for smoltcp and `managed` alone, and the node's field master over Modbus TCP, one connection to each slave, run against the battery simulator and a simulated PLC in the same job by `scripts/field-net-check.sh`. [docs/nic.md](nic.md) has them, and the hardware checks left for the box. Not done: the gateway's link stays on COM3, and the field network doesn't use IEEE 1588 or LaunchTime yet.
