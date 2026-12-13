# Milestones 5 to 7

**The boot work before milestone 5 and milestones 5, 6 and 7 are built and checked in QEMU. None of them has run on the box.** This document says what each milestone moved where, what it builds on, and what's left for the box. It started as the plan for them; where the build differs from the plan, it says so. The hardware checks it names are in the documents it links, with their steps.

Until milestone 5 the gateway, a Linux service, was also the site controller: it ran `governor_core` and drove the simulated battery over Modbus TCP. The three milestones move control onto the Supermicro box as a bare-metal node and leave the gateway as the uplink and the store.

| Milestone | What moved | Builds on | State |
| --- | --- | --- | --- |
| Boot | Our own GDT, IDT, page tables and stack after `ExitBootServices`, the kernel carried in the loader, the time base and the interrupt controllers | the loader's UEFI hello and inventory | Built, checked in QEMU under TCG, not run on the box |
| 5 | The core onto the node under Embassy; Modbus RTU to the gateway on COM3 and to the field on COM2; a watchdog | `governor_core` (`no_std`, no allocator, time passed in), `governor_modbus`'s RTU framing, the boot work | Built, checked in QEMU under TCG, not run on the box |
| 6 | The kernel out of the loader, signed, with two slots, and the node's updates; Secure Boot and attestation | the boot work, [docs/ota.md](ota.md)'s image path | Built, checked in QEMU under TCG, not run on the box |
| 7 | An I210 driver, and Modbus TCP to the field from the node, with no OS | milestone 5's node, embassy-net | Built, checked in QEMU under TCG, not run on the box |

## Before milestone 5: the UEFI handoff

After `ExitBootServices` the CPU still runs on the firmware's GDT, IDT, page tables and stack, all in memory the memory map now calls free. The first exception, or the first reuse of that memory, fails one way on OVMF and another on the box's AMI firmware. So the boot does this, in order:

1. **Our own GDT and TSS**, with an IST stack for double faults, and an IDT whose handlers print the vector, the error code, RIP and CR2 on COM1, loaded before anything can fault or interrupt.
2. **Our own page tables and kernel stack**, in pages allocated as loader data before `ExitBootServices`: RAM, plus the MMIO the node touches (the local APIC, the I/O APIC, the HPET, the PCI configuration space, the I210s' BARs, the TPM), with devices uncached.
3. **Reserved, ACPI NVS and runtime-services memory is never handed out.** EDK II based firmware parks the other cores in reserved memory, and the boot variables need the runtime code mapped.
4. **The kernel embedded in the loader** (`include_bytes!`), so one `BOOTX64.EFI` boots the same way from QEMU, a USB stick and PXE. The loader copies it into pages allocated as loader code and relocates it there, and never runs it from its own data section, which firmware may map non-executable. It hands over the memory map and the boot information in a `Handoff` the kernel checks.
5. **Idle with `sti; hlt`** once interrupts work, instead of spinning: the box is fanless, and under KVM a spinning guest takes a core the gateway needs.
6. **Rules for bare-metal code**, in the README's [Rules for bare-metal code](../README.md#rules-for-bare-metal-code): every device re-initialized after `ExitBootServices`, `SetWatchdogTimer(0)` before any wait inside boot services, and COM3's and COM4's addresses from ACPI, not from constants.

The time base came with it: the invariant TSC, with its frequency from CPUID leaf 0x15 or measured against the HPET, local APIC wake-ups in TSC-deadline or one-shot mode, both 8259s masked, and the I/O APIC routing the COM ports' IRQs. The README's [How it boots](../README.md#how-it-boots) and [Time and interrupts](../README.md#time-and-interrupts) walk through it, and fault drills in `scripts/ci.sh` show each exception ending in its line from our own IDT.

Netboot came with it too ([docs/netboot.md](netboot.md)): DHCP and TFTP from the workstation on a USB Ethernet adapter used for nothing else, on a direct cable to the box's first I210, never on the home network.

**Left for the box:** the first boot with these tables on the AMI firmware, and the PXE boot from the bench's dnsmasq.

## Milestone 5: the core on bare metal

**What moved.** The dispatch state machine runs as Embassy tasks on the node. The control step, with the lease check, runs in the local APIC timer's interrupt, so a stalled task can't hold a lapsed lease. The backstop is a watchdog with an 8 s countdown, fed from the control step only while the tasks are alive: the Super I/O's on the box, with the firmware's WDAT as the second choice ([the README](../README.md#the-watchdog)). The firmware's 5-minute watchdog is no backstop.

The node has two serial roles:

- **COM3, to the gateway**: the node is the Modbus RTU slave the gateway writes leases to. A lease is one function code 16 write of the lease registers, applied only when the whole frame arrives with a good CRC. The gateway keeps the uplink, the store and the host's session; it relays leases and never issues one.
- **COM2, to the field**: the node is the master of the RS-485 field bus, talking to the battery simulator and the PLC at separate unit IDs and writing the PLC's heartbeat. The gateway's Modbus TCP links to the field are retired.

The node clamps every setpoint to the limits built into its image, and nothing over either link changes them. In QEMU both ports are sockets, with the battery simulator serving RTU over TCP on the field side, and the [outage drill](../README.md#the-outage-drill) runs against the node with each battery profile.

### The RTU checklist

Each item is built in the 16550 driver (`crates/uart/src/uart16550.rs`, reached through I/O ports in `crates/platform/src/serial/uart16550.rs`) or in `governor_modbus`'s line rules (`crates/modbus/src/rtu/line.rs`), and checked in QEMU. Where an item depends on the box's wiring, the check on the box is named.

- **Line settings.** Parity and stop bits are configurable. RTU's default character is 8 data bits, even parity and 1 stop bit (8N2 when there's no parity), and the node runs 19200 8E1.
- **Direction control.** Supermicro's manual says the box's RS-485 mode "supports auto flow control", which should mean the hardware turns the line around by itself. The driver can also drive the direction with RTS, and then releases the bus only after the last stop bit has left (the line status register's transmitter-empty bit, not the holding-register-empty bit, or the last byte is cut off). Which one the box needs is a check on the box: bytes pass both ways with RTS left alone.
- **Inter-frame timing.** A frame ends after 3.5 character times of silence: about 2 ms at 19200 baud (11 bits a character), and a fixed 1.75 ms at any rate above 19200. A gap of more than 1.5 character times inside a frame makes it incomplete. The gaps are timed with the TSC, and frames with a bad CRC are dropped.
- **Receive path.** The 16550's FIFO interrupts at 14 bytes, which fills in about 8 ms at 19200 baud. Every received byte is checked for overrun, parity and framing errors, and the port runs on its IRQ through the I/O APIC.
- **Wiring.** One master on the bus, daisy-chained, with no stubs: COM2 at one end, the workstation's isolated USB adapter at the other, and the Opta landing two cables on its terminals between them. A signal ground conductor runs to all three nodes, and nothing on the bus is wired to earth. Polarity is wired by signal (DATA+ and DATA-), not by the A and B letters, since the three devices letter them differently, and the box's pinout is checked with a meter before the first cable is made.
- **Termination and biasing.** 120 ohm across DATA+ and DATA- at both ends of the bus. Termination needs bias, or the idle bus sits near 0 mV, where receivers can read either value. The bias is one pair at COM2's end, 560 ohm from 5 V to DATA+ and 560 ohm from DATA- to ground, which puts about 254 mV across the two terminators' 60 ohm (1 kohm pulls would give only about 145 mV). The box documents no termination or bias on COM2, so the 5 V comes from one of its USB ports, on COM2's ground, and the bias exists only while the box is on. The check is a measurement with every node powered and idle: about 250 mV, and anything under 200 mV, the receivers' threshold, means a wrong value or a loose end.
- **Timing budget.** The slave timeout times the retries times the number of slaves stays well under the lease duration, and polling the field never delays the lease check. `node-config` refuses a field whose worst cycle doesn't fit ([docs/register-map.md](register-map.md)).

[docs/register-map.md](register-map.md) has the registers both links carry. Milestone 5b, the Opta running the PLC's trip as a second slave on the same bus, is written up in [docs/opta.md](opta.md) and comes after this milestone's link works on the box.

**Left for the box:** RS-485 on COM2 and its direction control, RTU's timing on the real lines, the bias measurement, and the Super I/O's watchdog resetting the box through JWD1.

## Milestone 6: the kernel split and the node's updates

**What moved.** The kernel left the loader: relocation, the handoff of the memory map and the boot information, and Embassy's executor in the kernel instead of the loader, all with the boot work above. The loader checks an Ed25519 signature on the kernel before it jumps, chooses between two slots and its built-in kernel, keeps a security floor in a UEFI variable, and arms the watchdog for a kernel on trial ([docs/signed-boot.md](signed-boot.md)). The updater takes the node's kernel through a trial and rolls back one that never starts its node or hangs ([docs/ota.md](ota.md#the-nodes-kernel)). The image comes over netboot from the gateway's host, which serves the slot to try.

Verified kernel loading is rooted in Secure Boot only once the box has keys of our own enrolled. Secure Boot with our own keys is built and checked in QEMU ([docs/secure-boot.md](secure-boot.md)). Enrolling on the box waits for its BIOS 2.0 update, and until then anyone who can write the boot medium can replace the loader that does the checking.

A TPM measurement proves nothing unless something checks it. So the loader measures the kernel into PCR 12 and has the TPM quote PCRs 7 and 12 over a nonce the gateway left, with an ECC P-256 key, since the box's TPM has the ROCA flaw in RSA key generation. The gateway checks the quote and can withhold leases from a start that fails ([docs/attestation.md](attestation.md)). That's checked in QEMU with swtpm.

**Left for the box:** its PXE boot from the bench's dnsmasq, its flash keeping the floor across a power cut, its Super I/O's watchdog resetting a kernel on trial, Secure Boot enrolled after the BIOS update, and its TPM's quote checked by the gateway.

## Milestone 7: networking on bare metal

**What moved.** An Intel I210 driver, `governor_nic`, and embassy-net over it on the second I210, the field network, with the node's field master speaking Modbus TCP to each slave through `governor_modbus`.

The driver is developed against QEMU's `igb` device (an 82576), which has the same igb-family registers and advanced descriptors as the I210, with what differs behind its `Variant` trait: device IDs, the NVM, the PHY's bring-up and the queue count. It is `no_std`, implements the embassy-net-driver interface, and has MSI, IEEE 1588 timestamps both ways and the I210's LaunchTime, tested against a simulated device. QEMU 6.2, Ubuntu 22.04's, has no `igb`, so the kernel's port check (`scripts/nic-check.sh`) runs in CI's `ubuntu:24.04` job, on two `igb` ports. The KVM option can pass the second I210 through to the guest with VFIO, its IOMMU group checked first.

The field network is embassy-net on the second port, with 0BSD allowed in `deny.toml` for smoltcp and `managed` alone. `governor_modbus` gathers MBAP frames from a TCP stream with the same rules and no allocator, and the field master keeps one connection to each slave, made again when it breaks. A reply that comes late is a stray and is never taken for the next request's. `scripts/field-net-check.sh` runs the node in the same job against the battery simulator and a simulated PLC: both links come up, a killed battery goes silent while the PLC stays fresh, and a restarted one comes back on a new connection. [docs/nic.md](nic.md) has the driver and the field network.

Two things in the plan were left: the gateway's link stays on COM3, since its rules, drills and the gateway's `--node` options are built on RS-485 framing and the box has both; and the field network doesn't use IEEE 1588 or LaunchTime yet ([docs/nic.md](nic.md#what-comes-next)).

**Left for the box:** the I210's own bring-up and its PHY, LaunchTime on the wire, the field network on real cables to the Opta's own Modbus TCP server, and VFIO on the box. [docs/nic.md](nic.md) lists them as hardware checks.
