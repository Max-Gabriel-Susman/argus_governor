# argus_governor

[![CI](https://github.com/Max-Gabriel-Susman/argus_governor/actions/workflows/ci.yml/badge.svg)](https://github.com/Max-Gabriel-Susman/argus_governor/actions/workflows/ci.yml)

A bare-metal Rust site controller for distributed energy resources, built for the Intel Atom x5-E3940 in a Supermicro SYS-E100-9AP-IA, and being moved to one box, the AAEON UP Squared 6000 Edge, with the node as firmware on its PSE, a Cortex-M7 beside the gateway's Linux host (the PSE's steps are under `firmware/pse`, and they say what the board has yet to settle). Commands arrive as leases that expire, the node goes to 0 kW when one lapses, and telemetry, once the gateway has stored it, is kept until it is acknowledged. [Status](#status) has the steps that built it.

There is no operating system on the node. The boot chain is:

```text
UEFI firmware → governor_loader (UEFI app, uefi crate) → Embassy application (x86_64-unknown-none)
```

Development happens in QEMU first, on a q35 machine with OVMF firmware and a Goldmont CPU model like the box's, then on the box itself.

![The trip running on the Arduino Opta: the green lamp lit for the battery controller's enable, beside the 24 V relay standing in for the contactor, pulled in](docs/images/rail.jpg)

## At a glance

The site is laid out on the Purdue model, from fleet operations at the top down to the process at the bottom. Solid links are the bench's: there the gateway runs site control itself and drives the simulated battery over Modbus TCP. Dotted links are the node's configuration, which the outage drill runs with the node in QEMU: site control moves onto the node, and each level talks only to its neighbors. [The bench](#the-bench) has the hardware.

```mermaid
flowchart TB
  subgraph L45["Levels 4 and 5: fleet operations, on the dev box"]
    adapter["Decoder adapter<br>four intents"]
    host["Primary host<br>issues leases"]
    broker["Mosquitto<br>MQTT broker"]
  end
  subgraph L3["Level 3: site operations"]
    gw["The gateway<br>on Ubuntu"]
  end
  subgraph L2["Level 2: site control"]
    edgenode["The node<br>bare metal"]
  end
  subgraph L1["Level 1: basic control"]
    plc["Arduino Opta<br>the trip"]
    bat["Battery controller<br>simulated"]
  end
  subgraph L0["Level 0: the process"]
    contactor["Contactor<br>a 24 V relay"]
    cells["Battery<br>simulated"]
  end
  adapter -->|step commands| host
  host ---|leases down, telemetry up| broker
  broker ---|Sparkplug B over TLS| gw
  gw -.-|Modbus RTU over serial| edgenode
  edgenode -.-|Modbus RTU over RS-485| plc
  edgenode -.-|the same RS-485 bus| bat
  gw ---|Modbus TCP| bat
  plc ---|relay 1 and its feedback| contactor
  plc -->|relay 2, the enable| bat
  contactor --- cells
```

## Scope

This is a learning and portfolio project. The lease timeout and the local limits are protective limits: without a valid lease, the output ramps down to 0 W as fast as the limits allow. The PLC's trip is fail-safe behavior: it de-energizes, dropping the battery's enable and opening its contactor. None of them is a certified safety function, and nothing here has been evaluated against IEC 61508, UL 1741 or UL 9540. The battery and its controller are simulated.

## Status

| Step | What runs | State |
| --- | --- | --- |
| 1. UEFI hello | Greeting on the UEFI console and the serial port | Done |
| 2. Off the firmware | Exit boot services, print through the 16550 UART directly, end QEMU through isa-debug-exit | Done |
| 3. Embassy hello | One Embassy task on a raw executor, spin-polled | Done |
| 4.1 Build tool | `cargo xtask` builds the loader and an empty kernel for their own targets and lays out the ESP | Done |
| H0 Retarget | The Supermicro box: a Goldmont CPU model and 8 GB in QEMU, KVM and TCG runs, separate QEMU and hardware images | Done |
| H1.1 Inventory, part 1 | CPUID, the memory map, the ACPI root pointer and the legacy COM ports, printed over serial | Done |
| H1.2 to H1.4 Inventory, part 2 | The ACPI tables and a PCI scan, then `cargo xtask usb` and `cargo xtask console` for the box | Built, checked in QEMU under TCG: the [ACPI and PCI lines](#hardware-inventory), with unit and property tests, the same lines from `scripts/linux-report.sh` held to the loader's by tests, a scan behind two PCIe root ports in `scripts/ci.sh`, and the two commands with tests on recorded mount tables and adapter names |
| H2 First boot on the box | The hardware image on the Supermicro box, its inventory compared line by line with QEMU's | Done: the box's [inventory](docs/inventory/box.txt) and Linux's [report](docs/inventory/box-linux.txt) from the same box agree on every line they share, but for the RSDP's address, which [depends on the boot](#hardware-inventory); what else the first boot found is under [Target hardware](#target-hardware) |
| CI | `scripts/ci.sh` on every push: formatting, lints, unit and property tests, a scan for instructions the box lacks, both images booted under TCG, the dependency policy, and the outage drill | Done |
| Core | `governor_core`: leases that expire, clamps to local limits for real and reactive power within the inverter's rating, and telemetry kept until acknowledged, tested on a fake clock and by property tests | Done, with the store [thinning new samples](#store-and-forward) as it fills rather than refusing them, also property-tested |
| Gateway | `governor_gateway`, a Linux service on Ubuntu, and an outage drill that cuts the uplink, restarts and kills the gateway, and checks both promises | Done: leases for real and reactive power over a link to a stand-in host, which takes four step commands for its setpoints on a loopback port, telemetry kept in SQLite until it's acknowledged, every lost sample counted and reported, the site's [health](#store-and-forward) reported every 10 s and checked by the drill, a simulated battery, and the drill, run by `scripts/ci.sh`, which holds real and reactive power to the same promise and measures the link's [bytes per site per day](#bandwidth), steady and in a replay |
| Battery simulator | The battery as a process of its own, over Modbus, with two device profiles, driven by the node | Done: the [simulator](#the-battery-simulator), labeled simulated, with its own heartbeat timeout, serving SunSpec's models or an awkward vendor map from a profile, with tests on a fake clock run by `scripts/ci.sh`; over Modbus TCP, or RTU on a serial port or a TCP stream; the node in QEMU [driving it](#the-nodes-link) on its field bus, from either profile, with its heartbeat counting control steps; and a [drill phase](#the-outage-drill) for each profile that kills the node and checks from the simulator's own status lines that the battery reaches 0 W and 0 var by its heartbeat timeout |
| Modbus codec | Function codes 03, 06 and 16 with exceptions, MBAP and RTU framing with CRC-16, hand-written and tested against pymodbus | Done: `governor_modbus`, [Modbus at the byte level](#the-modbus-codec), `no_std` with no allocator, with the specification's examples byte for byte, property tests, and pymodbus's simulator and framers in `scripts/ci.sh`. The gateway's battery link uses it over a tokio TCP stream, in place of tokio-modbus. RTU's framing and timing run on the node's serial links and the gateway's serial port (milestone 5) |
| Sparkplug B | The gateway as a Sparkplug B edge node over MQTT, with the primary host's STATE, birth and death, and leases and acknowledgments as commands | Done: `governor_sparkplug`, the [rules with no I/O](#sparkplug-b): the topics, a protobuf codec for the parts of the payload the site uses, checked against payloads made by Google's protobuf runtime from the published schema, the site's metrics, the session as a state machine, the [host's side of it](#the-hosts-side-of-the-session), and the [decoder adapter's own edge node](#the-decoder-adapter-as-an-edge-node), its session as a state machine, and the host's check that takes each of its steps once, with `governor_input --sparkplug` running that node, tested against the bench's broker, and the stand-in host taking its steps with `--input-node`, tested with the test playing the adapter through its session; and `governor_mqtt`, the [MQTT 3.1.1 client](#the-mqtt-client): the packets and the client's session with no I/O, with unit and property tests, and behind features, the task that runs a session over a stream, tested against a real mosquitto, and TLS 1.3 from our own authority with a client certificate, tested against a TLS server in the test and against the bench's broker; and the gateway's [Sparkplug uplink](#the-gateways-sparkplug-uplink), its default, which needs only `--certs DIR`, tested against the bench's broker with the test playing the host; and the stand-in host's [Sparkplug mode](#the-stand-in-hosts-sparkplug-mode), the sites' primary host over the broker, tested the same way with the test playing a site, and the two run together through the broker by `scripts/sparkplug-e2e.sh` in CI, and through the [outage drill over Sparkplug](#over-sparkplug), also in CI: the four outages, both promises, and from the host's side each birth heard before any data, a killed gateway's will, and replays flagged with their original times, and the link's [bytes per site per day](#bandwidth) over Sparkplug beside JSON lines'. With the drill passing over Sparkplug, it's the gateway's default uplink, and `--uplink json` asks for the JSON-lines link. [docs/sparkplug.md](docs/sparkplug.md) has the rules |
| Ignition | Ignition Maker Edition as the primary host: leases as NCMDs from a timer script, the four step commands from a Perspective view and from the decoder adapter, and alarms | Built: [docs/ignition.md](docs/ignition.md), a compose file for Ignition and the broker, the Jython for the lease timer and the step handler, whose stepping is checked against a table of cases that a test holds the stand-in host's rules to, and a project export written by hand (the tags, the Perspective view and the alarms for state of charge, the lease and the PLC's trip), checked against the repository |
| Decoder input | The Argus decoder's four reach directions as the four step commands to the host, through a filter that decides when the decoder's output counts | Built: the filter, `governor_intent`, and the adapter, `governor_input`, which feeds it the decoder's output from stdin and sends its commands to the host or, offline, prints them, all with unit and property tests; the decoder's cross-validated probabilities on recorded data, offline; the sweep, which ran them through the adapter and picked the filter's defaults; the front end, which runs the decoder's saved model on the Argus receiver's frames and writes the adapter's input, with tests that don't need ROS; and [docs/argus-input.md](docs/argus-input.md), with the bench run written out terminal by terminal |
| PLC trip | The PLC's trip in Structured Text: a stale heartbeat, one that jumps, or a contactor that disagrees with its command drops the battery's enable and opens the contactor, latched until a local reset | Built for the Arduino Opta under OpenPLC v4, checked compiled, and uploaded to the Opta from the editor, where on the bench it started in TRIPPED, a reset with the heartbeat healthy took it to RUNNING through I1's feedback and lit the lamp (the photo at the top), and the register map matched (coil 0 and discrete input 0 answering, as the board's firmware has them): [`plc/governor_plc`](#the-plcs-trip), an editor project compiled with STruC++ the way OpenPLC Editor 4.4.0 does and driven through every row of [its state table](docs/register-map.md#its-states) on a stepped clock by `scripts/ci.sh`; a PLC stand-in that runs that compiled program on the real clock behind Modbus TCP and RTU, and drill 2 in the outage drill, where the gateway dies and the stand-in trips on its own, over JSON lines and over Sparkplug, both run by `scripts/ci.sh`; and for the Opta, its RTU server beside TCP, the workstation's udev rules, an optional missing-pulse output, the jump trip and its switch, a hang test, and the acceptance test as steps with a soak script that passes against the stand-in ([docs/opta.md](docs/opta.md)) |
| 4c Updates and deployment | The gateway under systemd, its updater with TUF metadata, slots, a trial and rollback, an update server with rollout rings, host OS updates from an archive snapshot, and the site's key in the TPM | Built, checked in CI's container: `governor_updater` and `governor_fleet` ([docs/ota.md](docs/ota.md#as-built)), with the update drill (`scripts/update-drill.sh`) through a report from the wrong site's certificate, a forged targets list, expired metadata, a changed bundle, a resumed download, the canary ring first, a rollback and the security floor; the units in `deploy/` ([docs/deployment.md](docs/deployment.md)), checked by `systemd-analyze verify`; the TPM key checked against swtpm (`scripts/tpm-check.sh`). The node's kernel goes through the same updater (milestone 6 below) |
| 4d Remote access | Short SSH certificates for one site and one role, an outbound tunnel to a relay, the PLC only through a grant that names it, a reaper for sessions that outlive their grant, and revocation through the update channel, with the threat model | Built, checked in CI's container: `governor_access` and `governor_reaper` ([docs/remote-access.md](docs/remote-access.md#as-built)), the gateway's sshd, the tunnel and the reaper's units in `deploy/`, and the access drill (`scripts/access-drill.sh`) through grants for the PLC and a shell, refused certificates, a grant running out mid-session, the relay going away and back, and a revocation carried by the updater |
| Secure Boot | The loader checked by the firmware: UEFI Secure Boot with the project's own platform key, key exchange key and db, made offline, enrolled by an app of our own, and the loader signed with the db key | Built, checked in QEMU under TCG: [docs/secure-boot.md](docs/secure-boot.md), `scripts/secure-boot-keys.sh` for the keys, `governor_enroll` for setup mode, `cargo xtask sign-loader`, and `scripts/secure-boot-check.sh` in `scripts/ci.sh`, which enrolls test keys into OVMF's Secure Boot build and shows a signed loader booting and unsigned, altered and other-key loaders refused. All of this is the x86 node's: a PSE node's image is loaded by the board's firmware with its signer unchecked ([one box](docs/remote-access.md#one-box-the-pse-node)) |
| Attestation | The TPM's word for what the node booted: the kernel measured into PCR 12, a quote of PCRs 7 and 12 over the gateway's nonce, checked at the gateway, and leases withheld from a start that isn't verified | Built, checked in QEMU under TCG with swtpm: [docs/attestation.md](docs/attestation.md), the loader's measurement and quote through EFI_TCG2 with an ECC P-256 key (the box's TPM has the ROCA flaw), the node's attestation block on the link, the gateway's `--attest` check with its two pins and `--attest-require`, and `scripts/attest-check.sh` in `scripts/ci.sh`. All of this is the x86 node's: nothing measures a PSE node's start, and `--attest` is refused with `--node vfio:` ([docs/attestation.md](docs/attestation.md#a-pse-node)) |
| Boot before milestone 5 | Our own GDT, TSS (an IST stack for double faults) and IDT, whose handlers print the vector, error code, RIP and CR2 on COM1; our own page tables and stack in loader data, devices uncached; reserved, ACPI NVS and runtime-services memory never handed out | Built, checked in QEMU under TCG: the [boot](#how-it-boots), with unit tests on the tables' bits, and fault drills in `scripts/ci.sh`, in the loader and in the kernel (#UD, #GP, #BP, a page fault at page 0, a double fault off the end of the stack), each ending in its line from our own IDT |
| 4.2 Kernel loading | The kernel carried inside the loader with `include_bytes!`, copied into loader-code pages and relocated before ExitBootServices | Built, checked in QEMU under TCG: an ELF loader for static position-independent kernels, with unit tests on made-up images (segments, permissions, relocations and what it refuses), its relocations counted in the boot log |
| 4.3 Handoff | The loader jumps to the kernel on its own stack and page tables, handing over a `Handoff`: the boot information and the memory map | Built, checked in QEMU under TCG: `governor_proto`'s `Handoff`, with a magic number and version the kernel checks, and its tests |
| 4.4 Embassy in the kernel | The executor and the hello task in the kernel, then interrupts, and `sti; hlt` when idle | Built, checked in QEMU under TCG: both 8259s masked, the local APIC (xAPIC, or x2APIC where the CPU has it) and the I/O APIC routing COM1's IRQ, which the boot shows arriving; the executor halts between wake-ups, and the hello task waits on four 25 ms embassy-time timers, one after another |
| Time base | The clock and timer wake-ups for embassy-time: the invariant TSC at CPUID leaf 0x15's frequency or measured against the HPET, the HPET where the TSC won't do, and the local APIC timer in TSC-deadline or one-shot mode | Built, checked in QEMU: the [rules](#time-and-interrupts) with no I/O and their unit and property tests, every path booted under TCG through test options (the HPET clock with one-shot wake-ups, the TSC clock) but TSC-deadline and x2APIC, which TCG can't emulate and KVM provides |
| COM ports from ACPI | COM1 to COM4's addresses and IRQs from the ACPI namespace, COM3 and COM4 sharing IRQ 7, routed through the I/O APIC | Built, checked in QEMU under TCG: a scan of the DSDT and SSDTs for 16550s with its tests, and a boot with COM3 away from its legacy address, found where QEMU's DSDT puts it. A `_CRS` written as a method is counted, not read |
| Netboot | The image over PXE from the workstation: `cargo xtask netboot`, dnsmasq on a dedicated adapter, and a unit bound to it | Built, checked in QEMU and in CI's container: [docs/netboot.md](docs/netboot.md), a PXE boot from QEMU's own TFTP server in `scripts/ci.sh`, and dnsmasq run with the bench's config on a veth pair, its DHCP offers and TFTP checked |
| 5 Control on the node | The core on bare-metal Embassy, with Modbus RTU to the gateway on COM3 and to the field on COM2, the 16550 with parity and RTU's timing, the control step in the timer's interrupt, and a watchdog as the backstop | Built, checked in QEMU under TCG: the node as Embassy tasks in the kernel, the gateway's [link to it](#the-nodes-link) and the node's field bus, each with its rules apart from its I/O and unit and property tests; the node in QEMU under the [outage drill](#the-outage-drill), driving the battery simulator over RTU on a simulated field bus with each profile; the [KVM option](#the-kvm-option); and the [watchdog](#the-watchdog), the firmware's reset of a hung node checked against QEMU's TCO by `scripts/watchdog-check.sh`. On the PSE, the node's link and its control step are built and tested off the board; its field bus and timings wait on the board's checks |
| 6 The node's updates | The kernel signed and checked by the loader, two slots with a fallback, the security floor, netboot from the Level 3 host with both slots there, and the updater taking the node's kernel through a trial | Built, checked in QEMU under TCG: [docs/signed-boot.md](docs/signed-boot.md) (the kernel signed with Ed25519 at build time, the loader's choice between the slots and its built-in kernel, the floor in a UEFI variable, and the watchdog armed for a kernel on trial), the node's [boot block and restart request](docs/register-map.md#the-link-between-the-gateway-and-the-node), the updater's [node trial](docs/ota.md#the-nodes-kernel), and three checks in `scripts/ci.sh`: `signed-boot-check.sh`, `node-restart-check.sh` and the [node update drill](docs/ota.md#the-node-update-drill), where a good kernel is confirmed, a forged one and one below the floor are refused, and a kernel that never starts its node and one that hangs are rolled back, the node reset by QEMU's TCO each time. All of this is the x86 node's: a PSE node's image changes only by writing the SPI flash by hand, with no slots, trial or rollback, and the updater's node trial isn't run against it |
| 7 The node's network | An I210 driver with Modbus TCP and no OS | Built, checked in QEMU under TCG: [docs/nic.md](docs/nic.md), `governor_nic` for QEMU's `igb` (an 82576) and the I210 behind one trait, `no_std`, with the embassy-net-driver interface, MSI, IEEE 1588 timestamps both ways and the I210's LaunchTime, tested against a simulated device; the kernel's port check, which `scripts/nic-check.sh` runs on two `igb` ports in CI's `ubuntu:24.04` job (frames echoed, PTP Syncs answered with both timestamps, and a request for launches refused, since `igb` has no LaunchTime); the KVM option's passthrough of the second I210 with VFIO, its IOMMU group checked first; and the [field network](docs/nic.md#the-field-network): embassy-net on the second port and the node's field master over Modbus TCP, a connection to each slave made again when it breaks, which `scripts/field-net-check.sh` runs in the same job against the battery simulator and a simulated PLC |
| Model predictive dispatch | The stand-in host planning each site's real power over a horizon of steps, each lease one step's validity window and the site's own clamps the plan's constraints | Built, checked in CI's container: `governor_upstream --dispatch mpc` ([below](#model-predictive-dispatch)), a quadratic program solved by ADMM with the node's own limits as its constraints, unit and property tests, a closed loop against the core's leases and dispatch, and `scripts/mpc-check.sh`, the host leasing the gateway over JSON lines. The core's lease and clamp logic also runs in the battery simulator, through Python bindings (`crates/core-py`), so the simulated node there and the node share one implementation ([below](#the-core-in-python)) |
| DNP3 | The site as a DNP3 outstation, its store-and-forward mapped onto event classes, unsolicited responses, confirmations and integrity polls | Built, checked in CI's container: `governor_dnp3` ([docs/dnp3.md](docs/dnp3.md)), written by hand from public descriptions of IEEE 1815 since the dependency policy bans the `dnp3` crate, `no_std` with no I/O and property-tested; the gateway's `--uplink dnp3` over TCP, dialing out or on a loopback listener, or a serial port; and `scripts/dnp3-check.sh` in `scripts/ci.sh`, against opendnp3's master over all three. Telemetry only: no lease comes over DNP3, so the node holds the battery at 0 W |

## Target hardware

A Supermicro SYS-E100-9AP-IA, board A2SAN-E (A2SAN-E-WOHS, revision 1.02A, on this box):

| Part | Details |
| --- | --- |
| CPU | Intel Atom x5-E3940: an Apollo Lake SoC with four Goldmont cores, CPUID family 6, model 0x5C, stepping 9 on this box. SSE4.2, AES-NI, SHA-NI and RDRAND; no AVX, AVX2 or BMI. Its TSC runs at 1593.6 MHz, a 19.2 MHz crystal times 249/3 (CPUID leaf 0x15) |
| RAM | 8 GB DDR3L in the one SO-DIMM socket (1.35 V, unbuffered, non-ECC), bought separately: the box ships without memory, and without it shows no picture at all. This one is a Timetec DDR3L-1600, running at 1600 MT/s |
| Storage | None for the node, which boots from a USB stick or over the network. An M.2 SATA SSD holds Ubuntu 22.04, so the box can also run the gateway itself, with the node as a KVM guest beside it |
| Serial | Four DB9 COM ports, legacy 16550s in a Nuvoton NCT6106D Super I/O. COM1 is at 0x3F8 (IRQ 4) and COM2 at 0x2F8 (IRQ 3), and either can be set to RS-232, RS-422 or RS-485 in the firmware setup. COM3 and COM4 are RS-232 only; their addresses come from the firmware (ACPI), not from constants here. On this box the firmware puts them at 0x3E8 and 0x2E8, both on IRQ 7. The panel's labels run the other way: see [The COM ports' labels](#the-com-ports-labels) |
| Ethernet | Two Intel I210-IT: igb family, with IEEE 1588 timestamping, Qav and LaunchTime. Linux names them eno1, the left jack, and eno2, the right |
| Firmware | AMI UEFI with UEFI, legacy and dual boot modes, Secure Boot, PXE and serial console redirection. This box came with BIOS 1.2 of Dec 17, 2018; Supermicro's latest for the board is 2.0, which fixes LogoFAIL (CVE-2023-39538 and CVE-2023-39539). BIOS 1.2 loads microcode revision 0x32, and Ubuntu loads 0x48 over it, so the node, which loads none, runs an older revision than Linux does. Secure Boot is in setup mode, with no platform key enrolled, and the factory default that setup enrolls when told to restore the factory keys is Supermicro's own `Super Micro Corporation ApolloLake Platform Key`, not AMI's test key |
| TPM | A discrete Infineon SLB9665, a TPM 2.0 on the FIFO (TIS) interface: the ACPI TPM2 table gives start method 6, and Linux's tpm_tis driver reads device ID 0x1A. Setup reports its firmware as 5.51, which has the ROCA flaw (CVE-2017-15361): an RSA key the TPM generates can be factored from its public half. Firmware 5.62 and later fix it, and Supermicro publishes an update package for the SLB9665. The project's TPM keys are ECC P-256, never RSA |
| Power | A 12 V, 60 W adapter into a 2-pin terminal block. The spec page lists 9 to 36 V DC in, but the manual gives 12 VDC (MNL-1985 p. 22), so the box stays on its own adapter |

The console is a USB-to-RS-232 adapter (FTDI) and a DB9 null-modem cable from the dev box to COM1, the connector labeled COM4, at 115200 8N1. On the dev box the adapter goes by its `/dev/serial/by-id/` name, which carries its serial number, rather than a `/dev/ttyUSB` number, which follows plug order. COM1 is the same kind of 16550, at the same port, as QEMU's, so the serial code is the same on both.

### The COM ports' labels

Here COM1 to COM4 name the ports by address, in the order the firmware setup and Linux (ttyS0 to ttyS3) number them. The labels on the box's panel run the other way, as the first boot found by passing bytes both ways through each connector:

| Port | Address | IRQ | Linux | Panel label |
| --- | --- | --- | --- | --- |
| COM1 | 0x3F8 | 4 | ttyS0 | COM4 |
| COM2 | 0x2F8 | 3 | ttyS1 | COM3 |
| COM3 | 0x3E8 | 7 | ttyS2 | COM2 |
| COM4 | 0x2E8 | 7 | ttyS3 | COM1 |

So the console is on the connector labeled COM4, and COM2, the port with RS-485, on the one labeled COM3.

## The bench

One DIN rail, in the photo at the top, carries Level 1 and the bench's stand-in for Level 0. The Arduino Opta runs the trip. Its relay 1 drives a 24 V relay standing in for the contactor, whose second pole comes back to input I1 as the contactor's feedback, and its relay 2 lights a green lamp standing in for the battery controller's enable, so a trip shows as the lamp going out, then the relay dropping out. The battery and its controller are simulated. In the photo the trip is in its RUNNING state, with the relay pulled in and the lamp lit. Its acceptance test is in [docs/opta.md](docs/opta.md#the-acceptance-test).

| Part | Its job |
| --- | --- |
| Arduino Opta RS485 (AFX00001) | The PLC: the trip in Structured Text, Modbus TCP on its Ethernet port and Modbus RTU on its RS-485 terminals. Its USER button is the trip's local reset |
| A DPDT relay with a 24 V DC coil (VAMRONE YJ2N-LY) in a DIN socket, with a 1N4007 across the coil | The contactor's stand-in, on relay 1, with its second pole as the feedback contact to I1. The diode keeps the coil's turn-off spike from arcing the Opta's relay contact |
| A green 22 mm pilot lamp | The battery controller's enable, on relay 2 |
| A Mean Well GST60A24, 24 V at 2.5 A | The panel's supply. It goes into hiccup mode at 105 to 150% load, before a fuse would act |
| Two fuse terminals with slow-blow fuses, 1 A and 2 A | Disconnects and branch protection: 1 A for the Opta, 2 A for the relays' loads |
| Three jumpered terminal blocks | The 0 V bus, which nothing on the panel connects to earth |
| A Waveshare USB TO RS485/422, isolated | The dev box on the RS-485 bus, at one end of it. Its isolation protects the dev box |
| A DB9 breakout with screw terminals | The bus's other end, on the box's COM2 (the connector labeled COM3), where its terminator and bias go |

Relay 1 switches +24 V to the relay's coil, and relay 2 switches it to the lamp. The relay's second pole takes +24 V on its common, so its normally open contact puts 24 V on I1 while the coil is energized. The RS-485 pair is wired by signal, not by letter, since the devices on it letter it differently: DATA+ is the Opta's B(+) and the Waveshare's TA. The 24 V supply feeds the two fuse terminals, whose supply sides are jumpered together: the 1 A fuse feeds the Opta's +, and the 2 A fuse feeds relay 1's A terminal, hopped to relay 2's. Everything returns to the 0 V bus.

### How it's cabled

- **The field network**: the dev box's second USB Ethernet adapter and the Opta's Ethernet port, through a 5-port switch. It has static addresses on a subnet of its own, with the Opta at 10.98.0.10, no DHCP, no default route, and no link to any other network. Anything on it can write the PLC's registers, so being cut off is what makes it trusted.
- **The console**: an FTDI USB to RS-232 adapter and a null modem to the connector labeled COM4, at 115200 8N1. Milestone 5's gateway link is a second adapter and null modem, on the connector labeled COM2.
- **Netboot**, with the boot work before milestone 5: the dev box's first USB Ethernet adapter on a direct cable to eno1, with DHCP and TFTP bound to that adapter alone.
- **The RS-485 bus**: from the breakout on the box's COM2 to the Opta's terminals and on to the Waveshare, so the Opta sits on the line rather than on a stub. It's terminated with 120 ohm at both ends and biased at COM2's end from one of the box's USB ports, as [the roadmap](docs/roadmap.md#the-rtu-checklist) describes, so the box stays on whenever the bus is in use.
- **Power**: the box on its own 12 V adapter, and the panel on the 24 V supply. The Opta's USB-C goes to the dev box only for uploads and the editor's debugger: with the console cable on the box, it makes a second ground path between the box and the Opta.

## Layout

```text
argus_governor/
├── .cargo/config.toml          the `cargo xtask` alias
├── .github/workflows/ci.yml    CI: runs scripts/ci.sh on every push, and weekly, and the network driver's check in Ubuntu 24.04
├── .github/workflows/fuzz.yml  the fuzz targets, weekly and by hand, on a pinned nightly
├── Cargo.toml                  workspace and pinned dependency versions
├── Cargo.lock
├── rust-toolchain.toml         pinned stable toolchain plus both targets
├── deny.toml                   the dependency policy, checked by cargo deny
├── crates/
│   ├── access/                 governor_access and governor_reaper: remote access (docs/remote-access.md)
│   │   ├── src/
│   │   │   ├── cli.rs              the commands' options
│   │   │   ├── grant.rs            a grant: its site, role and length, and the key ID that carries them
│   │   │   ├── ledger.rs           the record of grants, replayed from its JSON lines, refusing anything out of order
│   │   │   ├── krl.rs              OpenSSH's key revocation list, read, for the reaper
│   │   │   ├── principals.rs       the gateway's and the relay's principals files, and the tunnel's key line
│   │   │   ├── reaper.rs           the reaper's rules, without I/O: each session ended once, at its grant's end or its revocation
│   │   │   ├── sshd_log.rs         sshd's accepted-certificate lines, parsed
│   │   │   ├── proc_net.rs         /proc/net/tcp, for the socket a session holds
│   │   │   └── bin/                the access service's commands, and the reaper's I/O
│   │   └── tests/keygen.rs     certificates and lists made by ssh-keygen, read back by it and by krl.rs
│   ├── boot/                   governor_boot: signed kernels and which one boots, without I/O (docs/signed-boot.md)
│   │   └── src/
│   │       ├── signature.rs        the detached signature: its format, the Ed25519 check and the signing
│   │       ├── choice.rs           the slots' order, each verdict, the security floor and its variable, and the trial
│   │       ├── secure_boot.rs      Secure Boot's variables: signed variable files, the enrollment order and its refusals
│   │       ├── tpm.rs              TPM 2.0 commands and replies for the measurement and the quote, and the quote's parts
│   │       └── bin/governor_sign.rs  makes the node release key, signs and checks a kernel
│   ├── enroll/                 governor_enroll (x86_64-unknown-uefi): writes our own Secure Boot keys in setup mode (docs/secure-boot.md)
│   ├── core/                   governor_core: the site controller's logic, without I/O
│   │   ├── src/
│   │   │   ├── lib.rs
│   │   │   ├── controller.rs       the front door: leases in, the battery's output out
│   │   │   ├── dispatch.rs         the battery's limits, and the ramp toward the target
│   │   │   ├── lease.rs            leases: permission to run at a setpoint, for a limited time
│   │   │   ├── link.rs             the link to the primary host as a state machine: when to connect, send and give up
│   │   │   ├── outbox.rs           store-and-forward: telemetry kept until acknowledged
│   │   │   ├── ring.rs             records in RAM, without an allocator
│   │   │   ├── thinning.rs         the store's policy when nearly full: keep one sample in n
│   │   │   ├── time.rs             Instant, from whatever monotonic clock the caller has
│   │   │   └── units.rs            Watts, Vars, and Soc for the state of charge
│   │   └── tests/
│   │       ├── link.rs             property tests for the link's timings
│   │       └── properties.rs       property tests for the core's two promises
│   ├── core-py/                governor_core_py: the core's limits and controller for Python, built by scripts/core-py.sh
│   ├── gateway/                governor_gateway: the Linux service at the site
│   │   └── src/
│   │       ├── main.rs             the service: leases relayed to the node, its telemetry read back, a sample every second
│   │       ├── attest.rs           the node's attestation checked: the quote, the pins, the nonces kept in the netboot root
│   │       ├── clock.rs            the clock the links and the node inside the gateway share, which counts through a suspend
│   │       ├── dnp3.rs             the DNP3 uplink: the store's records as events, over TCP or a serial port
│   │       ├── dnp3/
│   │       │   └── tests.rs        the uplink against a master in the test, over a pipe and real TCP
│   │       ├── health.rs           the site's health report: the lease, the backlog, replays and thinning
│   │       ├── link.rs             the JSON-lines link to the primary host: the I/O the core's link rules ask for
│   │       ├── node.rs             the node's link from the gateway's side: leases out, telemetry back, over TCP or a serial port
│   │       ├── node/
│   │       │   └── tests.rs        the link tested against the internal node, a node over TCP, and the framing
│   │       ├── serial.rs           a serial port for Modbus RTU: raw termios, without blocking
│   │       ├── service.rs          systemd's notify protocol and the health file the updater reads
│   │       ├── sparkplug.rs        the Sparkplug B uplink: the session's I/O over MQTT and TLS
│   │       ├── store.rs            the telemetry store: the outbox's records in SQLite
│   │       └── telemetry.rs        samples kept in the core's outbox until acknowledged
│   ├── input/                  governor_input: the decoder input's adapter, on the host's machine
│   │   ├── src/
│   │   │   ├── main.rs             the command line
│   │   │   ├── lib.rs              the run: lines in, the filter, commands out
│   │   │   ├── line.rs             the line format the decoder's front end writes
│   │   │   └── port.rs             sending a command to the host's command port
│   │   └── tests/
│   │       └── properties.rs       property tests: one bin a line, and bad lines never fire
│   ├── intent/                 governor_intent: the decoder input's filter, without I/O
│   │   ├── src/lib.rs              when the decoder's output counts as a step command
│   │   └── tests/
│   │       └── properties.rs       property tests for the filter's rules
│   ├── kernel/                 governor_kernel (x86_64-unknown-none), carried inside the loader
│   │   └── src/
│   │       ├── main.rs             the entry point: the Handoff, the interrupt controllers, the time base, the task
│   │       ├── nic.rs              the port check: the igb-family ports found, brought up with MSI, and their tasks
│   │       ├── executor.rs         raw Embassy executor: the __pender, and the loop that polls or halts
│   │       ├── interrupts.rs       both 8259s masked, the local APIC, and the I/O APIC routing the COM ports
│   │       ├── node.rs             the node's tasks and its serial lines, the control step's caller, and its status line
│   │       ├── node/net.rs         the field network: embassy-net on the second port and a Modbus TCP connection to each slave
│   │       ├── time.rs             embassy-time's driver: the clock, the timer queue and the APIC timer
│   │       ├── halt.rs             how the hardware image stops: cli; hlt
│   │       ├── panic.rs            panic handler: COM1 directly, then isa-debug-exit or a halt
│   │       ├── qemu.rs             isa-debug-exit, the time test options and the stall drill, in QEMU builds only
│   │       └── watchdog.rs         which watchdog the node arms, the Super I/O's or the firmware's, and its boot line
│   ├── loader/                 governor_loader (x86_64-unknown-uefi), EFI/BOOT/BOOTX64.EFI
│   │   └── src/
│   │       ├── main.rs
│   │       ├── boot_info.rs        the RSDP and the memory map summary, from the firmware
│   │       ├── kernel.rs           the kernel: chosen from the slots or its own image, checked, copied into loader code and relocated
│   │       ├── medium.rs           the boot medium it came from, a disk or a TFTP server, read for the slots
│   │       ├── floor.rs            the security floor's UEFI variable, read and raised
│   │       ├── watchdog.rs         the watchdog armed for a kernel on trial, the Super I/O's or the firmware's
│   │       ├── secure_boot.rs      whether the firmware checked this loader: SecureBoot and SetupMode
│   │       ├── tpm.rs              the kernel measured into PCR 12 through EFI_TCG2, and the quote over the gateway's nonce
│   │       ├── memory.rs           the pages it takes before ExitBootServices: tables, stack, the map
│   │       ├── firmware_serial.rs  SerialPort over the UEFI Serial I/O protocol
│   │       ├── halt.rs             how the hardware image stops: cli; hlt
│   │       ├── panic.rs            panic handler: COM1 directly, then isa-debug-exit or a halt
│   │       └── qemu.rs             isa-debug-exit and fault drills, in QEMU builds only (the `qemu` feature)
│   ├── dnp3/                   governor_dnp3: a DNP3 outstation, without I/O (docs/dnp3.md)
│   │   └── src/
│   │       ├── crc.rs              CRC-16/DNP
│   │       ├── link.rs             frames, their parser, and the secondary station's rules
│   │       ├── transport.rs        fragments split into segments and put back together
│   │       ├── app.rs              the application layer's octets: control, function codes, IIN, object headers
│   │       ├── points.rs           binary inputs, analog inputs and counters, and their objects on the wire
│   │       ├── events.rs           the event buffer: every event kept until a confirmation of its response
│   │       ├── outstation.rs       what each request gets, unsolicited responses, confirmations and timeouts
│   │       └── channel.rs          the layers put together over a stream of octets, for one connection
│   ├── modbus/                 governor_modbus: Modbus at the byte level, without I/O
│   │   ├── src/
│   │   │   ├── lib.rs              the errors, and the exception a server answers each with
│   │   │   ├── pdu.rs              requests and responses for function codes 03, 06 and 16, and exceptions
│   │   │   ├── rtu.rs              RTU's framing: the address and the CRC-16
│   │   │   ├── tcp.rs              Modbus TCP's framing: the MBAP header
│   │   │   └── tests.rs            the specification's examples, the limits, and property tests
│   │   └── tests/
│   │       ├── pymodbus.rs         the codec against the battery simulator and pymodbus's framers
│   │       └── pymodbus_frames.py  frames pymodbus builds, for that test
│   ├── mqtt/                   governor_mqtt: the MQTT 3.1.1 client Sparkplug needs
│   │   ├── src/
│   │   │   ├── lib.rs
│   │   │   ├── client.rs           the client's session: bytes and the time in, bytes and events out
│   │   │   ├── connection.rs       the task that runs a session over a stream (the `tokio` feature)
│   │   │   ├── packet.rs           the control packets, encoded and decoded
│   │   │   └── tls.rs              TLS 1.3 from our own authority, with a client certificate (the `tls` feature)
│   │   └── tests/
│   │       ├── broker.rs           the task against a mosquitto the test starts on a loopback port
│   │       ├── mosquitto.conf      that mosquitto's config, with the port filled in by the test
│   │       ├── properties.rs       property tests for the codec and the session
│   │       └── tls.rs              the TLS client against a server in the test, certificates from openssl
│   ├── nic/                    governor_nic: the igb-family network driver, QEMU's 82576 and the I210 (docs/nic.md)
│   │   └── src/
│   │       ├── device.rs           the port: bring-up, the rings, timestamps, LaunchTime and embassy-net-driver
│   │       ├── variant.rs          what differs between the 82576 and the I210: IDs, NVM, PHY, queues, the time
│   │       ├── steps.rs            register steps (write, set, clear, poll, pause), run against any registers
│   │       ├── regs.rs             the registers and bits the driver uses
│   │       ├── desc.rs             advanced descriptors, built and read
│   │       ├── ring.rs             the rings' indices, without I/O
│   │       ├── nvm.rs              the NVM through EERD, with the I210's semaphore, and its checksum
│   │       ├── mdio.rs             the PHY's registers through MDIC
│   │       ├── ptp.rs              PTP messages, the timestamp registers' steps, and LaunchTime's field and steps
│   │       ├── reflector.rs        the port check's protocol: echoes, Sync reports, Syncs and Follow_Ups
│   │       ├── waker.rs            the waker a task and the port's interrupt share
│   │       └── fake.rs             a simulated device, for the tests
│   ├── node/                   governor_node: the node's rules for its serial links, without I/O
│   │   └── src/
│   │       ├── lib.rs
│   │       ├── bin/node-config.rs  writes the node's configuration, refusing what the node would (the json feature)
│   │       ├── config.rs           how the node is wired: its serial lines, the field on COM2 or the network, and the battery, in a binary form
│   │       ├── field.rs            the node as master of the field, on COM2 or over Modbus TCP, inside its timing budget
│   │       ├── link.rs             the node as the slave the gateway writes leases to on COM3
│   │       ├── link/master.rs      the gateway's side of that link
│   │       ├── list.rs             a short list kept in place, without an allocator
│   │       ├── plc.rs              the PLC's heartbeat and state block, as the node reads them
│   │       ├── profile.rs          a device profile as register writes and readings, and its binary form
│   │       ├── profile/json.rs     the profile's JSON file, for the gateway (the json feature)
│   │       ├── runtime.rs          the node between its I/O: the controller, both links and the counts
│   │       ├── sim.rs              a simulated battery, for a bench with none
│   │       ├── site.rs             what comes with the build: the battery's limits, the host, the longest lease
│   │       └── watchdog.rs         when the control step feeds the watchdog, and when it stops
│   ├── platform/               governor_platform: hardware access, for the loader and the kernel
│   │   └── src/
│   │       ├── lib.rs
│   │       ├── acpi.rs             the ACPI tables: root pointer, checksums, MADT, HPET, MCFG, FADT and its reset register, TPM2, the DSDT
│   │       ├── apic.rs             the local APIC, in xAPIC or x2APIC mode, and its timer
│   │       ├── clock.rs            the time base's rules: which clock, which wake-ups, and the Time line
│   │       ├── comports.rs         COM1 to COM4 from the ACPI namespace: addresses, IRQs and the COM line
│   │       ├── cpuid.rs            what CPUID says: vendor, model, feature flags, TSC leaf
│   │       ├── devices.rs          where the node's devices are, from the ACPI tables and the PCI scan
│   │       ├── drill.rs            fault drills for QEMU images, asked for through fw_cfg, and the stall drill's words
│   │       ├── elf.rs              the kernel's ELF: its segments, loaded and relocated
│   │       ├── fault.rs            what a fault prints, and what happens after
│   │       ├── frames.rs           physical frames to hand out: free RAM only, never reserved or runtime memory
│   │       ├── fw_cfg.rs           QEMU's firmware configuration device
│   │       ├── gdt.rs              our own GDT and TSS, with an IST stack for double faults
│   │       ├── hpet.rs             the HPET's main counter
│   │       ├── idt.rs              our own IDT, every vector to a handler of ours
│   │       ├── inventory.rs        the hardware inventory printed at boot
│   │       ├── ioapic.rs           the I/O APIC's redirection table
│   │       ├── msr.rs              model-specific registers and the TSC
│   │       ├── paging.rs           our own page tables: RAM and the devices, devices uncached, only code executable
│   │       ├── pci.rs              the PCI scan through ECAM: IDs, classes and BAR sizes; capabilities and MSI
│   │       ├── phys.rs             physical memory access, refused past what the CPU addresses
│   │       ├── pic.rs              the two 8259s, remapped and masked
│   │       ├── port.rs             x86 I/O port access
│   │       ├── qemu.rs             isa-debug-exit's codes
│   │       ├── reset.rs            a reset of the machine: the FADT's reset register, then the chipset's and the keyboard controller's
│   │       ├── serial.rs           governor_uart's SerialPort and write!/writeln! adapter
│   │       ├── serial/
│   │       │   └── uart16550.rs    governor_uart's 16550 drivers at I/O ports, and the COM port probe
│   │       ├── superio.rs          the NCT6106D Super I/O's watchdog
│   │       └── wdat.rs             the firmware's WDAT: the table checked, and its watchdog's actions run
│   ├── proto/                  governor_proto: BootInfo and the Handoff, what the loader hands on
│   │   └── src/lib.rs
│   ├── sparkplug/              governor_sparkplug: the Sparkplug B rules, without I/O
│   │   ├── src/
│   │   │   ├── lib.rs
│   │   │   ├── adapter.rs          the decoder adapter's session: events in, actions out
│   │   │   ├── codec.rs            the parts of Sparkplug's protobuf payload the site uses
│   │   │   ├── input.rs            the decoder adapter's own edge node, and the host's check on its steps
│   │   │   ├── metrics.rs          the site's metrics, its NBIRTH, NDATA and NDEATH, and NCMD's commands
│   │   │   ├── session.rs          the session rules: events in, actions out
│   │   │   ├── state.rs            the primary host's STATE payload
│   │   │   └── topic.rs            the Sparkplug B namespace and the STATE topic
│   │   ├── tests/
│   │   │   ├── properties.rs       property tests for the codec, the sessions and the adapter's steps
│   │   │   └── vectors.rs          the codec against payloads from Google's protobuf runtime
│   │   └── vectors/
│   │       ├── make_vectors.py     makes those payloads, in Python, from Tahu's published schema
│   │       ├── payloads.txt        the payloads, in hex
│   │       └── requirements.txt    what make_vectors.py needs, pinned
│   ├── uart/                   governor_uart: a 16550's drivers with no register access of their own, for the x86 node and the PSE
│   │   └── src/
│   │       ├── lib.rs              SerialPort trait and the write!/writeln! adapter
│   │       ├── uart16550.rs        the console's polled driver and the RTU links' interrupt-driven one, over a Registers trait
│   │       └── uart16550/
│   │           └── tests.rs        the RTU port against a model of the chip
│   ├── updater/                governor_updater: the site's updater (docs/ota.md)
│   │   ├── src/
│   │   │   ├── main.rs             the command line, and the I/O the update's states ask for
│   │   │   ├── machine.rs          the update's states, without I/O: the state, the time and an input in, actions out
│   │   │   ├── node.rs             the node's kernel slots on the TFTP root, a node bundle's check, and the node's report
│   │   │   ├── check.rs            the TUF client: root, timestamp, snapshot, targets and rollout, checked in order
│   │   │   ├── metadata.rs         TUF's metadata, and what the site trusts
│   │   │   ├── canonical.rs        canonical JSON, what signatures are made over
│   │   │   ├── keys.rs             Ed25519 keys and signatures, SHA-256
│   │   │   ├── bundle.rs           bundle.json, and the rules for installing a bundle
│   │   │   ├── pack.rs             packing and unpacking bundles
│   │   │   ├── repo.rs             building metadata, for the update server's commands
│   │   │   ├── http.rs             HTTPS with range requests, and a site key held by a program (the TPM)
│   │   │   ├── service.rs          the gateway as a systemd unit or a child, and its health
│   │   │   ├── slots.rs            the two slots and the symlink between them
│   │   │   ├── store.rs            the updater's state on disk
│   │   │   ├── time.rs             metadata's timestamps
│   │   │   └── version.rs          release versions, compared
│   │   └── tests/
│   │       ├── machine.rs          the update's states, each row of the table
│   │       └── metadata.rs         the TUF checks against forged, stale and replayed metadata
│   └── uplink/                 governor_uplink: the messages between the site and the host
│       └── src/lib.rs
├── decoder/                    Python for the decoder input, run by hand and not by CI
│   ├── cv_probabilities.py     the decoder's held-out class probabilities, offline
│   ├── test_cv_probabilities.py    its tests, on synthetic data
│   ├── sweep.py                the filter's parameters over a grid, through governor_input
│   ├── test_sweep.py           its tests, on synthetic data
│   ├── front_end.py            the live front end: Argus frames in, governor_input's lines out
│   └── test_front_end.py       its tests, with small models made in the test and no ROS
├── deploy/                     the gateway, its updater, remote access and the KVM option under systemd, for a site (docs/deployment.md)
│   ├── governor-gateway.service        the gateway: notify, watchdog, loopback only unless a drop-in allows more
│   ├── governor-gateway.service.d/     an example drop-in with the site's addresses
│   ├── governor-updater.service        the updater, with the previous binary behind it
│   ├── governor-updater-previous.service
│   ├── governor-apt-snapshot@.service  one move of the host to an archive snapshot
│   ├── governor.sysusers.conf          the gateway's user, the operators' account, the tunnel's and the guest node's
│   ├── ssh/sshd_config                 the gateway's sshd for grants: loopback, certificates only, VERBOSE
│   ├── governor-sshd.service           that sshd, checked before it starts
│   ├── governor-sshd.service.d/        an example drop-in with the PLC's address
│   ├── governor-tunnel.service         autossh to the relay
│   ├── governor-tunnel.service.d/      an example drop-in with the relay's address
│   ├── governor-reaper.service         ends sessions past their grant or revoked
│   ├── apt-snapshot.sh                 sources for one snapshot date, then the upgrade to it
│   ├── apt/ubuntu-snapshot.sources.in  that sources file, in deb822
│   ├── host-os-update.sh               what the updater runs for a host OS bundle
│   ├── tpm-site-key.sh                 the site's TLS key in the TPM: ECC P-256, sealed to PCRs 0 and 7
│   ├── governor-node.service           the KVM option: the node as a guest, COM2 and COM3 passed through
│   ├── node-kvm.sh                     starts that guest, and prints its QEMU command line
│   └── netboot/                        the bench's netboot server, on the workstation (docs/netboot.md)
│       ├── dnsmasq.conf                    DHCP and TFTP on one dedicated adapter, no DNS
│       ├── governor-netboot@.service       dnsmasq for that adapter, while it's plugged in
│       └── netboot.sh                      installs them, and refuses an adapter on a real network
├── docs/
│   ├── argus-input.md          the decoder input: the commands, the filter, the sweep, the bench run
│   ├── attestation.md          the node's attestation: the measurement, the quote, the gateway's check and the lease gate
│   ├── deployment.md           the units, the network, the state disk, host OS updates and the TPM key
│   ├── delivery.md             where telemetry is kept until acknowledged and stored once, hop by hop, and where it isn't
│   ├── dnp3.md                 DNP3: the outstation, its points and classes, where the master is, and what's checked
│   ├── netboot.md              the node's image over PXE: the xtask command, QEMU, dnsmasq on the bench
│   ├── failure-modes.md        what can fail, how the gateway notices, what it does, what shows it
│   ├── ignition.md             Ignition as the primary host: the bring-up, step by step
│   ├── images/                 the rail's photo, for this README
│   ├── inventory/
│   │   ├── box-linux.txt       what Linux reported on the box, from a live session
│   │   ├── box.txt             the box's inventory, from its first boot
│   │   └── qemu-tcg.txt        the inventory under TCG, to compare the box's with
│   ├── leases.md               the lease contract as built, with the code and tests behind each rule
│   ├── opta.md                 the Opta's software beside the trip: RTU and its acceptance test
│   ├── ota.md                  over-the-air updates: the design, and the gateway's and host's as built
│   ├── references.md           public specifications and documents the code follows
│   ├── register-map.md         the register map: the battery's, simulated, and the PLC's trip
│   ├── remote-access.md        remote access and the threat model: the specification, and as built
│   ├── roadmap.md              milestones 5 to 7, the UEFI handoff and the RTU checklist
│   ├── secure-boot.md          Secure Boot with our own keys: making them, enrolling them, signing the loader
│   ├── signed-boot.md          signed kernels, the A/B choice, the security floor and the trial's watchdog
│   └── sparkplug.md            Sparkplug B: the topics, birth and death, the session rules, the metrics and site health
├── plc/                        the PLC's trip, for the Arduino Opta under OpenPLC v4
│   ├── governor_plc/           the OpenPLC Editor project: the program, its task, the board and the Modbus server
│   ├── hang_test/              a project of its own for the board: relay 1 closed, then a scan that never returns
│   ├── compile.mjs             checks the project's files and compiles it with STruC++ as the editor does
│   ├── comms-defines.expected  the comms block the editor's Opta build should write for the project
│   ├── edit_project.py         edits a copy of the project the way the editor saves it, and in ways it must refuse
│   ├── package.json            the npm packages the compile needs, pinned in package-lock.json
│   ├── udev/                   the workstation's udev rules for the Opta on USB, with test_udev.py
│   ├── harness.cpp             runs the compiled program a scan at a time, for the checks
│   ├── check_trip.py           its state table as scenarios, on the compiled program
│   ├── check_hang.py           the hang test's program, compiled: relay 1 closed, then a hung scan
│   ├── bench.py                the bench check: the Opta's register map, a heartbeat and the trip watched over Modbus TCP or RTU
│   ├── test_bench.py           bench.py against a simulated Opta
│   ├── standin.py              the PLC stand-in: the compiled program on the real clock behind Modbus TCP and RTU
│   ├── check_standin.py        the stand-in's checks, bench.py's map check among them
│   ├── soak.py                 the acceptance soak: Modbus TCP and RTU at once for 2.5 h, within one boot
│   └── check_soak.py           the soak's checks, against the stand-in and on fake clients
├── fleet/                      governor_fleet: the update server and the repository's commands
│   ├── rollout.json            the bench's rollout rings
│   ├── relay/sshd_config.example   the relay's sshd: the gateways' tunnels and the operators' jumps, no shells
│   ├── ssh_config.example      an operator's client config: the relay as a jump host, sites by host certificate
│   └── src/
│       ├── main.rs             the commands: keys, init, bundle, release, publish, stage, promote, revocations, serve
│       ├── cert.rs             the site a client's TLS certificate names, read from its DER
│       ├── repository.rs       the repository on disk, and signing its metadata
│       ├── rollout.rs          the rings, and when a release may move to the next
│       └── server.rs           HTTPS: the metadata, bundles with ranges, and the sites' reports, each from its own site
├── fuzz/                       fuzz targets for the decoders, a cargo-fuzz crate outside the workspace
│   ├── fuzz_targets/           Modbus TCP and RTU frames, the Sparkplug payload, the MQTT packet
│   └── seeds/                  a few good inputs per target to start from
├── scada/                      Ignition and its broker, for the bench, brought up by hand
│   ├── compose.yaml            Ignition Maker Edition and Mosquitto, on 127.0.0.1 only
│   ├── .env.example            the settings compose.yaml needs, as placeholders
│   ├── mosquitto/
│   │   ├── mosquitto.conf      the bench's broker: 127.0.0.1, TLS, client certificates required
│   │   ├── compose.conf        the broker's configuration inside compose
│   │   └── acl                 both brokers' access list: who may publish and receive what
│   ├── export/                 the project export, written by hand
│   │   ├── tags.json           the tags: the held setpoints, the site's telemetry and the alarms
│   │   ├── perspective/        the view: the site, the lease state, the PLC and the four step buttons
│   │   └── test_export.py      checks the export against the scripts and the metric table
│   └── scripts/                Jython for Ignition, and its tests on Python 3
│       ├── stepping.py         the four step commands, copied from the stand-in host
│       ├── steps.py            the step handler, for the buttons and the decoder adapter
│       ├── lease.py            the lease timer
│       ├── step-cases.txt      the step cases the stand-in host's rules and this copy agree on
│       └── test_scripts.py     tests for the parts that don't need Ignition
├── scripts/
│   ├── broker.sh               runs the bench's broker as your own process
│   ├── ci.sh                   the checks CI runs, to run here before pushing
│   ├── ci-local.sh             runs ci.sh, or any command, in the checks job's Ubuntu 22.04 container, built from ci-container/
│   ├── ci-container/           that container's Dockerfile: the job's packages, the pinned toolchain and cargo-deny
│   ├── docs-check.py           the Markdown: every relative link and heading it points at, no em dash, no AI tool named
│   ├── core-py.sh              builds the core's Python module and prints where it is
│   ├── fuzz.sh                 the fuzz targets, for a set time each, by hand or weekly in CI
│   ├── inventory.sh            takes the inventory out of a console log, for diff
│   ├── make-certs.sh           a local authority and the broker's and clients' certificates, outside the repository
│   ├── dnp3-check.sh           the gateway's DNP3 outstation against opendnp3's master: listening, dialing, on a serial line
│   ├── dnp3-master.py          that master, through the pinned yadnp3, and what it checks
│   ├── dnp3-requirements.txt   yadnp3, pinned by hash
│   ├── deploy-check.sh         the units in deploy/ through systemd-analyze verify, the snapshot script's refusals, and the netboot server
│   ├── tpm-check.sh            the site key in a TPM, against swtpm: its policy, a TLS handshake, a changed PCR
│   ├── update-drill.sh         an update server and two sites through every case docs/ota.md lists
│   ├── access-drill.sh         remote access on loopback: grants, refusals, the reaper, an outage, a revocation
│   ├── attest-check.sh         the node's attestation in QEMU with swtpm: the quote verified, refused and the lease withheld
│   ├── linux-report.sh         what Linux sees on the box, in the inventory's format
│   ├── mutants.sh              mutation testing of the library crates with cargo-mutants, by hand, not in CI
│   ├── nic-check.sh            the network driver on two of QEMU's igb ports: echoes and PTP timestamps (QEMU 8.0 or later)
│   ├── nic-check.py            its wire side, and with --interface the same check on the box's port over a cable
│   ├── field-net-check.sh      the node's field over Modbus TCP on QEMU's second igb port: both slaves, one stopped and back (QEMU 8.0 or later)
│   ├── field-net-plc.py        its simulated PLC: the heartbeat and the state block, nothing else
│   ├── node-kvm-check.sh       the KVM option's launch script without KVM: its refusals, its command line, VFIO's checks, and a boot under TCG
│   ├── node-restart-check.sh   the gateway's restart request in QEMU: a stale one dropped, the node's own taken and the node booted again
│   ├── node-update-drill.sh    the updater taking the node's kernel through five cases, with the node netbooted in QEMU
│   ├── plc-check.sh            compiles the PLC's trip with STruC++ as the editor does and checks it; with bench, the Opta over Modbus
│   ├── plc-defines.sh          compares the editor's comms block for the Opta with the one the project states
│   ├── outage-drill.sh         the host and the gateway through five failures, the last with the node in QEMU on a simulated field bus, then both promises, the node's timing and the battery's own timeout checked; with --sparkplug, the first four over the broker; with --netem, over a bad link; with --plc, drill 2, the PLC tripping on its own
│   ├── qemu-guard.sh           fails ci.sh when a step leaves QEMU running, sourced by ci.sh
│   ├── qemu-guard-test.sh      the guard against stand-ins: a QEMU left, one already running, one stopping, one not reaped
│   ├── qemu-run.sh             boots an ESP directory (or with --netboot a TFTP root) in QEMU and maps the exit code
│   ├── qemu-wdat.py            writes a WDAT for q35's TCO watchdog, for the checks that reset the node
│   ├── secure-boot-check.sh    our own keys enrolled into OVMF's Secure Boot build: a signed loader boots, the others don't
│   ├── secure-boot-keys.sh     makes the project's PK, KEK and db keys and their signed variable files, offline
│   ├── mpc-check.sh            the host's model predictive dispatch leasing the gateway from a profile, over JSON lines
│   ├── sparkplug-e2e.sh        the host and the gateway, both over Sparkplug, through the bench's broker
│   ├── signed-boot-check.sh    the loader's choice of signed kernel in QEMU: the slots, the fallbacks, the floor, over TFTP too
│   └── watchdog-check.sh       the node's watchdog in QEMU: fed while healthy, and a hung node reset by q35's TCO
├── profiles/                   device profiles: a battery's register map as data
│   ├── sunspec.json            SunSpec models 1, 701, 704, 713 and 802, and the project's vendor model
│   ├── make_sunspec.py         makes sunspec.json from SunSpec's model definitions
│   ├── check_sunspec.py        checks sunspec.json against those definitions, point by point
│   ├── test_check_sunspec.py   its tests, on made-up definitions
│   └── vendor-awkward.json     a made-up vendor map, awkward on purpose
├── sim/
│   ├── battery/                the battery simulator, in Python, simulated
│   │   ├── battery_sim.py      the command line and the Modbus TCP and RTU servers, on loopback or a serial port
│   │   ├── battery.py          the battery, without I/O: the ramp, the ratings, the heartbeat
│   │   ├── device.py           the battery's registers, through a profile
│   │   ├── node_site.py        a simulated node: the core's controller, through its bindings, in front of the battery
│   │   ├── regmap.py           profiles: loading, checking, encoding and scaling
│   │   ├── requirements.txt    pymodbus, pinned
│   │   └── test_*.py           the tests, on a fake clock
│   └── upstream/               governor_upstream: a stand-in for the primary host
│       └── src/
│           ├── main.rs         the command line, and the JSON-lines host
│           ├── mpc.rs          model predictive dispatch: the plan, held to the site's limits, and its leases
│           ├── qp.rs           the quadratic program's solver, ADMM, dense
│           └── pace.rs         when leases go out, and what they carry, fixed or planned
└── xtask/                      the build tool: builds both crates, lays out the ESPs, stages netboot, fills a stick, opens the console
    └── src/main.rs
```

`governor_platform` holds everything that drives hardware directly, and `governor_proto` the plain data one stage hands to the next, so the kernel can use both after the kernel split. Their unit tests run on the host.

## Setup (Ubuntu)

```bash
# gcc links the host binaries, and compiles the SQLite the gateway bundles
sudo apt install gcc qemu-system-x86 ovmf
# rustup itself, if it isn't installed yet: https://rustup.rs
rustup toolchain install 1.100.0 --profile minimal \
    --target x86_64-unknown-uefi,x86_64-unknown-none --component rustfmt,clippy
```

For the box's serial console, also install `picocom` or `tio`.

For `scripts/ci.sh` (see [Checks](#checks)), also `sqlite3`, which the outage drill reads the gateway's store with, and `python3-venv`, for the battery simulator's venv, `mosquitto`, which the MQTT client's test starts on a port of its own, `openssl`, which its TLS test makes certificates with, and what the PLC's check needs, `curl xz-utils g++` (`sudo apt install sqlite3 python3-venv mosquitto openssl curl xz-utils g++`, then `sudo systemctl disable --now mosquitto`, since nothing needs the system's broker), and cargo-deny: the version CI uses, checked against its published checksum. The drill's slow-disk run also needs `strace`, and its runs over a bad link `nftables` and `iproute2`, and root to run rather than skip. The deployment check needs `systemd`, for `systemd-analyze verify` (it runs without systemd running), and `openssh-client openssh-server autossh`, for `sshd -t` on the gateway's sshd_config, and `dnsmasq-base`, for the netboot server's configuration (its run on a veth pair also needs root, or says SKIP); the TPM check needs `swtpm swtpm-tools tpm2-tools`, and the access drill OpenSSH and root (`sudo scripts/access-drill.sh`): without them each says SKIP and passes.

```bash
v=0.22.2 && name="cargo-deny-$v-x86_64-unknown-linux-musl" && \
curl -sSfL -o "/tmp/$name.tar.gz" "https://github.com/EmbarkStudios/cargo-deny/releases/download/$v/$name.tar.gz" && \
echo "9f831cfb5d03a5093c0810091a7bd3b5e4724a1288cbe5718d8ce8cef2590adf  /tmp/$name.tar.gz" | sha256sum -c && \
tar -xzf "/tmp/$name.tar.gz" -C /tmp && \
install -m 755 "/tmp/$name/cargo-deny" ~/.cargo/bin/
```

Everything here is developed and tested on Ubuntu 22.04, the release the gateway targets too. Its standard support ends in May 2027, with security maintenance to 2032 through Ubuntu Pro; the gateway builds to one binary with SQLite bundled, so moving to 24.04 or 26.04 will be a rebuild and a test run.

## Build and run

```bash
cargo run                    # build the QEMU image and boot it in QEMU, under KVM when available
cargo xtask run --tcg        # the same under TCG: slower, but strict about instructions
cargo xtask run --release    # the same, optimized
cargo xtask build            # build both images, the QEMU one and the hardware one
cargo xtask usb DIR          # put the hardware image on the FAT32 stick mounted at DIR (On the box, below)
cargo xtask netboot          # stage the hardware image as a TFTP root for PXE (docs/netboot.md)
cargo xtask console          # the box's serial console, logged (On the box, below)
cargo xtask help             # the commands and options
```

Cargo on stable builds for one target per invocation, and this workspace has two. So `cargo xtask`, an alias for the build tool in `xtask/`, runs cargo once per crate: the kernel for `x86_64-unknown-none` first, then the loader for `x86_64-unknown-uefi`, whose build script embeds the kernel (the file `GOVERNOR_KERNEL_ELF` names) with `include_bytes!`. So the ESP directory holds one file, `EFI/BOOT/BOOTX64.EFI`, and the kernel it carries stays next to it as `kernel.elf`, for the instruction scan and objdump. A plain `cargo build` of the loader embeds no kernel, and that loader stops with a line saying so.

There are two images, each with its own ESP:

- `target/boot/qemu/<profile>/esp`: the loader's `qemu` feature is on, so a run ends by writing to QEMU's isa-debug-exit device. `run` builds this one and hands it to `scripts/qemu-run.sh`.
- `target/boot/hardware/<profile>/esp`: no `qemu` feature, so the loader ends in a `cli; hlt` loop. This is the image for the box, where nothing waits for an exit status and port 0xF4 isn't QEMU's device.

`scripts/qemu-run.sh` puts a fresh writable copy of the OVMF variable store next to the ESP, boots QEMU with the directory as a FAT drive and the serial port on your terminal, and turns the result into its exit status. With `--netboot`, it boots a TFTP root that `cargo xtask netboot --qemu` staged, over PXE from QEMU's own TFTP server, with no disk ([docs/netboot.md](docs/netboot.md)). Arguments after `--` go to QEMU, for example `cargo xtask run -- -d cpu_reset -D qemu.log`. `QEMU_CPU_FLAGS` adds features to the CPU model (`+feature` or `-feature`, comma-separated), never another model: `QEMU_CPU_FLAGS=+invtsc cargo xtask run` gives a KVM run the invariant TSC, for the [time base](#time-and-interrupts)'s TSC paths. `QEMU_VARS=FILE` keeps the variable store in FILE across runs instead, as the box's flash does, for the [security floor](docs/signed-boot.md#the-security-floor). `QEMU_REBOOT=1` lets a reset reboot the guest, as the box does, instead of ending the run.

Plain cargo commands only touch the build tool, and `cargo run` runs it with no command, which means `run`. There's no global target, so rust-analyzer checks every crate for the host, and the tests run there too: `cargo test -p governor_core -p governor_platform -p governor_proto`.

Expected output of `cargo xtask run --tcg` with Ubuntu 22.04's QEMU 6.2, without the firmware's terminal escape sequences (sizes and addresses vary):

```text
xtask: qemu ESP ready at target/boot/qemu/debug/esp
  EFI/BOOT/BOOTX64.EFI        5356032 bytes, with the kernel inside (4639952 bytes)
  the kernel signed as version 0.1.0, security version 1, by this checkout's development key (not for a site)
qemu-run: TCG by request: every instruction is checked against Denverton-v2.
BdsDxe: loading Boot0001 "UEFI QEMU HARDDISK QM00001 " from PciRoot(0x0)/Pci(0x1F,0x2)/Sata(0x0,0xFFFF,0x0)
BdsDxe: starting Boot0001 "UEFI QEMU HARDDISK QM00001 " from PciRoot(0x0)/Pci(0x1F,0x2)/Sata(0x0,0xFFFF,0x0)
Hello, Atom! (UEFI)
Hello, Atom! (UEFI)
Hello from bare metal: boot services exited
Our own GDT, TSS and IDT are loaded, with double faults on their own stack
Our own page tables are loaded: 17 ranges, 5 of them devices (uncached), in 20 tables at 0x7e0dd000; only code is executable
Secure Boot is off: the firmware is in setup mode, with no platform key
The security floor: 0, as no floor was ever set
Kernel slots: from the disk the loader came from; no try file, so only the built-in kernel
  the built-in kernel: boots: version 0.1.0, security version 1
The kernel's signature holds: the built-in kernel, version 0.1.0, security version 1, by the node release key
The kernel is loaded: 648 KiB at 0x7e026000, 2315 relocations applied, entry at 0x7e0487b0
No TPM 2.0 through the firmware: the kernel isn't measured
Running on our own stack: 64 KiB at 0x7e0cd000, with an unmapped guard page below it
inventory:
  cpu: GenuineIntel, family 6, model 0x5f, stepping 1: Intel Atom Processor (Denverton)
  hypervisor: TCGTCGTCGTCG
  has: sse4.2 popcnt movbe aes rdrand
  lacks: sha rdseed avx avx2 fma bmi1 bmi2 lzcnt x2apic tsc-deadline invariant-tsc
  tsc: CPUID 0x15: crystal 0 Hz, ratio 0/0, no frequency
  memory: 8191 MiB of RAM, 8177 MiB free (6138 MiB above 4 GiB), RAM ends at 0x280000000, 127 map entries
  acpi: RSDP at 0x7fb7d014
  acpi tables: APIC FACP HPET MCFG WAET, checksums good
  local apic: at 0xfee00000, APIC IDs 0 1 2 3
  ioapic: 0 at 0xfec00000 from GSI 0
  irq overrides: 0 to GSI 2, 5 to GSI 5 level high, 9 to GSI 9 level high, 10 to GSI 10 level high, 11 to GSI 11 level high
  hpet: at 0xfed00000
  ecam: at 0xb0000000, segment 0, buses 0 to 255
  pm timer: port 0x608, 24 bits
  tpm2: no table
  wdat: no table
  com ports: 0x3f8 yes, 0x2f8 no, 0x3e8 no, 0x2e8 no
  pci: 4 functions, no I210
  pci 00:00.0: 8086:29c0, class 06.00.00
  pci 00:1f.0: 8086:2918, class 06.01.00
  pci 00:1f.2: 8086:2922, class 01.06.01, BAR4 io 0x6040 32 bytes, BAR5 mem32 0xc0000000 4 KiB
  pci 00:1f.3: 8086:2930, class 0c.05.00, BAR4 io 0x6000 64 bytes
Handing over to the kernel at 0x7e0487b0
Hello from the kernel: 648 KiB at 0x7e026000, handed 127 memory regions, page tables at 0x7e0dd000 and a 64 KiB stack at 0x7e0cd000
This kernel is the built-in kernel: version 0.1.0, security version 1, security floor 0
Frames to hand out: 8177 MiB of free RAM; never handed out: 262656 KiB reserved, 2024 KiB ACPI NVS, 3608 KiB runtime services, 8036 KiB the loader's
COM ports: COM1 at 0x3f8 on IRQ 4 (ACPI's COM1), COM2 none, COM3 none, COM4 none
Interrupts: both 8259s masked, local APIC 0 (version 0x14) in xAPIC mode; the I/O APIC routes IRQ 4 (GSI 4) to 0x24, IRQ 3 (GSI 3) to 0x23 masked, IRQ 7 (GSI 7) to 0x27 masked, the rest masked
Time: CPUID leaf 0x15 gives no TSC frequency; the HPET (100.000 MHz, 64-bit) measures it at 2291.409 MHz; the TSC isn't invariant. The clock is the HPET at 100.000 MHz; wake-ups come from the local APIC timer in one-shot mode at 996.390 MHz, measured against the HPET
COM1's IRQ 4 arrived through the I/O APIC at vector 0x24
Hello from an Embassy task, after four 25 ms timers that took 102512 us by the kernel's clock, with the CPU halted 4 times while it waited
qemu-run: PASS
```

`cargo run` prints the same without the `TCG by request` line, except that under KVM the inventory's hypervisor, feature and TSC lines differ, as [Hardware inventory](#hardware-inventory) describes.

The first greeting goes to the UEFI console (ConOut), which the firmware routes to COM1 through its terminal driver. The second goes through the firmware's Serial I/O protocol. The third is written after ExitBootServices, straight to the 16550's registers. The next lines are the loader moving off everything the firmware left: its own descriptor tables and page tables, whether the firmware checked it ([Secure Boot](docs/secure-boot.md)), which kernel it chose and why ([docs/signed-boot.md](docs/signed-boot.md): the security floor, the medium's slots, each candidate's verdict and the signature that holds), that kernel copied and relocated, its measurement into the TPM ([docs/attestation.md](docs/attestation.md); QEMU has none unless swtpm is attached), and its own stack; then the inventory. From `Hello from the kernel` on, the kernel runs: it reports what it was handed and which kernel it is, which memory it will and won't hand out, where the COM ports are, how interrupts are routed and which clock it keeps time with, shows COM1's interrupt arriving, and runs an Embassy task that waits on four 25 ms timers in turn with the CPU halted. [How it boots](#how-it-boots) has each step. Under KVM the Time line differs (the TSC is measured at the host's rate, and on a host with an invariant TSC and `QEMU_CPU_FLAGS=+invtsc` it becomes the clock, with TSC-deadline wake-ups).

### Exit status

The QEMU image ends the run by writing to QEMU's isa-debug-exit device at port `0xf4`. Writing `v` makes QEMU exit with `(v << 1) | 1`, and the script maps that to its own status:

| The guest | QEMU exits with | `cargo run` exits with |
| --- | --- | --- |
| writes `0x10` (success) | 33 | 0 |
| panics, and the panic handler writes `0x11` | 35 | 1 |
| powers off, resets or triple-faults without writing | 0 | 2 |
| is still running after `QEMU_TIMEOUT` seconds (default 60) | stopped, 124 | 124 |

`QEMU_TIMEOUT=0 cargo run` waits forever, which is what you want when poking around the firmware by hand.

### Checks

`scripts/ci.sh` runs what CI runs, in the same order, and stops at the first failure:

1. formatting (`cargo fmt`), and the Markdown (`scripts/docs-check.py`): every relative link reaching its file and the heading it names, no em dash, and no AI tool named;
2. clippy with warnings as errors, for the host crates and their tests (with every feature, and the MQTT client without its I/O features too), the loader for UEFI with and without its `qemu` feature, and the kernel, the core, the decoder input's filter, the Modbus codec and the DNP3 outstation's rules for bare metal;
3. the tests, with every feature: the unit tests, the property tests for the core, the gateway's store, the stand-in host's setpoint stepping, the decoder input's filter and adapter, the Sparkplug rules and the MQTT client, the DNP3 outstation's rules, the Sparkplug codec against its payload vectors, the MQTT client against a mosquitto it starts itself, and its TLS against a server in the test, the bench's broker, the gateway's Sparkplug uplink and the stand-in host's Sparkplug mode against that broker;
4. the [battery simulator](#the-battery-simulator)'s tests, in the venv `.venv/` inside the clone, which it makes if it isn't there and gives the pinned pymodbus, with the core's controller in front of the simulator through its [Python bindings](#the-core-in-python), the [Modbus codec](#the-modbus-codec) against the simulator and pymodbus's framers, the tests of the SunSpec profile's check and of [Ignition's scripts and project export](#ignition), [the PLC's trip](#the-plcs-trip), compiled with STruC++ as OpenPLC Editor 4.4.0 does and driven through its state table, with the hang test's project, the PLC stand-in and the acceptance soak against it (`scripts/plc-check.sh`), the outage drill's checkers on canned lines (`scripts/drill-checks-test.sh`), and the guard against a QEMU left running, on stand-ins (`scripts/qemu-guard-test.sh`);
5. the [Sparkplug end-to-end run](#the-stand-in-hosts-sparkplug-mode) (`scripts/sparkplug-e2e.sh`), the [model predictive dispatch](#model-predictive-dispatch) leasing the gateway (`scripts/mpc-check.sh`), then the gateway's [DNP3 outstation](#dnp3) against opendnp3's master, pinned in `scripts/dnp3-requirements.txt` and installed in the same venv (`scripts/dnp3-check.sh`), listening on loopback, dialing out and on a serial line;
6. both images, debug and release;
7. a scan of those builds for instructions the box lacks: AVX and everything after it, BMI1, BMI2 and LZCNT;
8. both images booted under TCG: the QEMU image must report success, with its Embassy task's four 25 ms timers run out on the HPET clock and each woken by the APIC timer (the CPU halted at least four times, so every interrupt was ended), once more on the TSC clock through a test option, and must refuse an unknown test option; must find COM3 and COM4 where QEMU's DSDT puts them; must boot over PXE from QEMU's TFTP server, staged by `cargo xtask netboot`; must end each fault drill, in the loader and in the kernel (#UD, #GP, #BP, a page fault at page 0, a double fault off the end of the stack), with its line from our own IDT; and must boot again with a PCIe root port holding a virtio device and another holding an e1000e, where the inventory must show the ACPI tables' checksums good and both devices with their BARs and sizes. The hardware image must reach its Embassy task and halt;
9. the [KVM option](#the-kvm-option)'s launch script (`scripts/node-kvm-check.sh`): its refusals, the command line it prints, its `prepare` against a stand-in for sysfs (the serial ports' receive triggers, and the NIC's checks and hand-over to vfio-pci), and the hardware image with a node configuration booted through it under TCG, with a gateway hearing the node on COM3;
10. the node's [watchdog](#the-watchdog) in QEMU under TCG (`scripts/watchdog-check.sh`): a WDAT for q35's TCO handed to the firmware, the node fed while healthy, and reset by the TCO when a task never yields, when interrupts are masked, and in the hardware image built with GOVERNOR_STALL; then the loader's [choice of signed kernel](docs/signed-boot.md) (`scripts/signed-boot-check.sh`): the slots, the fallbacks, the security floor kept across boots, and the slots over TFTP; the gateway's [restart request](docs/register-map.md#the-link-between-the-gateway-and-the-node) (`scripts/node-restart-check.sh`): a stale one dropped, and the node's own taken, the node reset and booted again; [Secure Boot](docs/secure-boot.md) with test keys enrolled into OVMF's Secure Boot build (`scripts/secure-boot-check.sh`): the enrollment app's refusals, a signed loader booting and unsigned, altered and other-key loaders refused; and the node's [attestation](docs/attestation.md) with swtpm (`scripts/attest-check.sh`): the measurement, an unpinned quote, a wrong PCR 7, a verified start before and after a restart, a nonce replaced after the loader read it, the key's name against tpm2-tools', and a node with no TPM, with the leases withheld where they must be; the [network driver](docs/nic.md) on two of QEMU's `igb` ports (`scripts/nic-check.sh`); and the node's [field network](docs/nic.md#the-field-network) (`scripts/field-net-check.sh`): Modbus TCP from the core on the second `igb` port to the battery simulator and a simulated PLC, both read fresh, the battery stopped and read silent, then connected to again by itself. Both need QEMU 8.0 or later, and so say SKIP in Ubuntu 22.04 and run in CI's `ubuntu:24.04` job;
11. the dependency policy in `deny.toml` (`cargo deny`);
12. the [outage drill](#the-outage-drill) (`scripts/outage-drill.sh`);
13. the outage drill [over Sparkplug](#over-sparkplug) (`scripts/outage-drill.sh --sparkplug`);
14. drill 2, [the PLC tripping on its own](#drill-2-the-plc-trips-on-its-own) (`scripts/outage-drill.sh --plc`);
15. the outage drill on a slow disk (`scripts/outage-drill.sh --slow-disk`), which needs strace and ptrace, and says SKIP without them except in CI;
16. the outage drill [over a bad link](#over-a-bad-link), with each profile (`scripts/outage-drill.sh --netem flapping`, `slow` and `lossy`), which skip where they lack CAP_NET_ADMIN or netem, after checking their nftables ruleset with `nft -c` wherever nft can;
17. the [update drill](docs/ota.md#the-drill) (`scripts/update-drill.sh`), then the [node update drill](docs/ota.md#the-node-update-drill) (`scripts/node-update-drill.sh`), with the node netbooted in QEMU under TCG;
18. the deployment files (`scripts/deploy-check.sh`): every unit in `deploy/` through `systemd-analyze verify`, with nothing for it to warn about, the serial ports visible to the units that open them, the gateway's ready, watchdog and stopping messages, heard on a socket standing in for systemd's, and the [netboot server](docs/netboot.md#whats-checked-where): its refusals, and dnsmasq's DHCP offers and TFTP answers on a veth pair, which skips without CAP_NET_ADMIN except in CI;
19. the site key in a TPM (`scripts/tpm-check.sh`), against swtpm, which says SKIP without swtpm and tpm2-tools except in CI;
20. the [remote access drill](docs/remote-access.md#the-drill) (`scripts/access-drill.sh`), which needs root and OpenSSH, and says SKIP without them except in CI.

Between steps, and after the last, the script fails if a step left QEMU running, and names the step (`scripts/qemu-guard.sh`): a guest left behind can hold a port or a disk image a later check needs, or slow a later guest under TCG past its timeouts, so the later check fails for a reason that isn't its own. QEMUs already running when the script starts are left alone.

Run it before pushing. The scan is there because the xtask's guard only sees `target-cpu` in RUSTFLAGS. A flag set in a Cargo config file gets past the guard, but not past the scan: built for Haswell that way, the loader picks up `andn` and `mulx`, which fault on the box.

The policy allows five licenses (Apache-2.0, ISC, MIT, MPL-2.0 and Unicode-3.0), BSD-3-Clause for the `subtle` crate alone, Apache-2.0 with the LLVM exception for `target-lexicon` alone (PyO3's build script uses it, and it isn't in anything that runs), and 0BSD for `smoltcp` and `managed` alone (the node's TCP/IP stack under embassy-net; 0BSD asks less than MIT), bans the non-commercial `dnp3` and `rodbus` crates by name, fails on RustSec advisories, and accepts crates from crates.io only. A license joins the list deliberately, when a dependency needs it: ISC came with ring, the MQTT client's TLS crypto, `subtle` with rustls, `target-lexicon` with PyO3, and 0BSD with smoltcp.

CI, in `.github/workflows/ci.yml`, runs the script in an Ubuntu 22.04 container, started with `--cap-add=NET_ADMIN` for the drill over a bad link and `--cap-add=SYS_PTRACE` for the slow-disk run, on every push and pull request, and every Monday, so a new advisory against a dependency shows up even when nothing changed.

`scripts/ci-local.sh` runs the same job here: it builds that container from `scripts/ci-container/Dockerfile`, with the packages, the toolchain and the cargo-deny version the workflow names (it refuses to run when the Dockerfile's package list and the workflow's differ), and runs `scripts/ci.sh` in it with the same capabilities and the workflow's strict settings, or any command given as its argument, such as `scripts/ci-local.sh scripts/deploy-check.sh`. It needs Docker, and network access for the first build.

## State machines

Each is written out as a table beside the code it describes, and checked against it:

- [The lease](#the-leases-states): `NeverHeld`, `Valid` and `Lapsed`, in `governor_core::lease`.
- [The link to the primary host](#the-links-states): connecting, sending the birth, streaming and backing off, in `governor_core::link`, with no I/O, so the node can run it too. The gateway's JSON-lines link (`crates/gateway/src/link.rs`) runs it whole, and its Sparkplug uplink for when to connect, send and report health, with the Sparkplug session deciding the birth.
- [The Sparkplug session](#the-sparkplug-sessions-states): down, connecting, waiting for the host and born, in `crates/sparkplug/src/session.rs`. The gateway runs it unless `--uplink json` says otherwise.
- [The host's side of the session](#the-hosts-side-of-the-session): each node unknown, born, or not born with a rebirth asked for, in `crates/sparkplug/src/host.rs`.
- [The MQTT client's session](#the-mqtt-client): down, waiting for the CONNACK and connected, in `crates/mqtt/src/client.rs`, run over a stream by `crates/mqtt/src/connection.rs`. The gateway, the stand-in host and the decoder adapter use it for their Sparkplug links.
- [An update](docs/ota.md#the-updates-states): from idle through the download, the checks, the install and a trial in the inactive slot, to confirmed or rolled back, with what a power cut does in each state, in `crates/updater/src/machine.rs`, for the gateway, the host OS and the node's kernel, which has a trial of its own.
- [A grant](docs/remote-access.md#as-built): requested, active, ended or revoked, replayed from the record in `crates/access/src/ledger.rs`, which refuses an approval twice, after a revocation, or out of order.
- [The reaper's sessions](docs/remote-access.md#the-reaper): watched from the accepted line until the grant's end or its revocation, each ended once, in `crates/access/src/reaper.rs`, with no I/O; `governor_reaper` follows sshd's log and ends the processes.
- [The watchdog's feeding](#the-watchdog): feeding, waiting and starving, in `governor_node::watchdog`, with no I/O; the node's control step acts on it.
- [The PLC's trip](docs/register-map.md#its-states): tripped, starting, running and stopping, a CASE over an explicit state in `plc/governor_plc/pous/programs/trip.st`, checked row by row by `plc/check_trip.py`.
- [The DNP3 outstation's unsolicited responses](#the-outstations-unsolicited-responses): waiting for the start's null response, a response out waiting for its confirmation, and free to send, in `crates/dnp3/src/outstation.rs`, beside the event buffer's marks (free, or carried by a solicited or an unsolicited response) in `crates/dnp3/src/events.rs`, with no I/O.
- [A port's waker](docs/nic.md#interrupts): waiting, registering and waking, in `crates/nic/src/waker.rs`, so a task and the port's interrupt can share it without a lock; its tests take each interleaving of a registration and a wake.

## Leases and limits

The node only runs on a lease: permission to run at a setpoint, for a limited time. A lease carries two setpoints: real power in watts (positive discharges the battery) and reactive power in vars (positive injects). The primary host grants one and keeps renewing it while it wants the power. When the renewals stop, for whatever reason, the lease lapses and takes the setpoint with it. The rules, in `governor_core::lease`:

- A lease names its issuer, and only the primary host's leases count.
- It quotes the node's boot nonce, drawn fresh at every start, so a lease recorded before a restart can't be replayed after it. The nonce is a random number below 2^53 (`BootNonce::from_random`), so a host that holds it as a signed 64-bit integer, as Ignition does, or as a double, as a browser does, quotes back the same number. From a full 64 bits, about half of all starts would give Ignition a negative nonce, and every lease it sent would be refused.
- Its sequence number must be above the last accepted one, so a lease that arrives late or twice can't take effect.
- It carries a duration, not an expiry time. The node counts the duration from receipt on its own monotonic clock, so the machines' clocks never need to agree, and caps it, which bounds how long a delayed lease can keep the power on.

A rejected lease changes nothing: the lease in force, if any, stays as it was. [docs/leases.md](docs/leases.md) sets out the whole contract as built, from what a lease carries to what happens on a lapse, with the code and the tests behind each rule.

The setpoint then goes through the battery's limits, in `governor_core::dispatch`. It's held to the power ratings; there's no discharging at or below the state-of-charge floor and no charging at or above the ceiling; and without a lease, or without a known state of charge, the target is 0 W. The output moves toward the target no faster than the ramp limit, so a lapsed lease ramps the battery down to 0 W at the fastest rate allowed instead of dropping it at once. Each step moves the output by the ramp for the time since the last step, but a move away from 0 W counts that time only up to `max_step_interval`, two control periods (200 ms) on the node. So when a stalled loop runs again, its first step moves the output away from 0 W by 200 W at most, not by every second it missed, while a move toward 0 W gets all the time that passed. The limits come with the node's image, and nothing that arrives over a link changes them, so even a forged lease can't command more than they allow. `governor_core::controller` puts the two together: leases in, the battery's output out.

Reactive power is the inverter's other output. IEEE 1547-2018 requires a DER to be able to inject and absorb it, and SunSpec's DER controls model has a reactive setpoint beside the real one. Dispatch holds the reactive setpoint to the injection and absorption limits (2.2 kvar each way on the bench), and it shares the inverter's apparent-power rating (5 kVA on the bench) with real power: real power is set first, and reactive power gets what the rating leaves beside it, so every real-power promise holds as it did without vars. One ramp limit covers both, and the same cap after a stall, so a lapsed lease takes reactive power to 0 var at the full ramp rate too, and without a lease, or without a known state of charge, the reactive target is 0 var.

The core does no I/O and reads no clock. The caller passes the time in, so the same code runs on the node, in the gateway, and in unit tests on a made-up clock.

### The lease's states

`LeaseStatus`, in `governor_core::lease`:

| State | The output, real and reactive | Event | Next state |
| --- | --- | --- | --- |
| `NeverHeld`: no lease accepted since this start | 0 W and 0 var | a lease accepted | `Valid` |
| `Valid`: a lease in force | each moves toward its setpoint, held to the limits and the ramp, with reactive power within what the rating leaves | a lease accepted (a renewal) | `Valid`, with the new setpoints and expiry |
| | | the lease expires | `Lapsed` |
| `Lapsed`: the last lease ran out | each moves toward 0 at the full ramp rate, then stays there | a lease accepted | `Valid` |
| any | | a lease rejected | no change |
| any | | a restart | `NeverHeld`, under a new boot nonce |

A lease is accepted when it names the primary host, quotes this start's boot nonce, carries a sequence number above the last accepted one, and has a duration above zero. Otherwise it's rejected with the reason (`Rejected`), and nothing changes. An accepted lease expires its duration after it was received, by the node's own clock, with the duration capped first: at 10 s (`MAX_LEASE` in `crates/node/src/site.rs`, which the gateway and the node share). In the gateway, the link thread takes the receipt time as each lease comes off the wire, and the gateway relays the lease to the node with the time it held it taken off the duration, so a lease that waits to be relayed isn't stretched (`a_lease_is_relayed_with_the_time_it_was_held_taken_off`). The gateway's clock is the kernel's boot clock (CLOCK_BOOTTIME), not std's or tokio's `Instant`, which on Linux stop while the machine is suspended: a lease received before a suspend has run out after it, and the first step after the wake takes the output toward 0. A restart draws a new boot nonce, so no lease from before it can be accepted.

## Store-and-forward

Telemetry is kept until the primary host acknowledges it, in `governor_core::outbox`. Every record gets the next sequence number when it's recorded, and stays stored until the host acknowledges that sequence or a later one. Records go out oldest first. After a reconnect, everything unacknowledged goes out again, marked as a replay, and the host drops what it already has by sequence number. That's at-least-once delivery: a record can arrive twice, but no stored record is lost. Each record going out is also marked historical if it was stored before the connection came up: every replay, and also an outage's backlog, which never went out before but isn't current by the time it does. The Sparkplug uplink sends that as `is_historical`; the JSON-lines link sends only `replay`.

All of this holds from the moment a sample is in the gateway's store. [docs/delivery.md](docs/delivery.md) goes hop by hop from the battery to the host, and says where it doesn't hold: a sample the gateway never took because the node was silent, one still on its way to the store when the gateway dies, and the health reports. Over DNP3 a record is kept until the master confirms it, but the master has no sequence number to tell a repeat by.

Two guards keep a bad acknowledgment from losing data: an ack below one already taken changes nothing, and an ack above anything sent only reaches as far as what was sent. Sequence numbers never repeat, even after every record has been deleted, because the storage keeps the last one used. Where the records live is up to the storage: `governor_core::ring` keeps a fixed number in RAM without an allocator, and the gateway keeps them in SQLite. A full store refuses new records and counts them as dropped, rather than dropping any it already holds.

Before it gets there, the store thins new samples, in `governor_core::thinning`. Below four fifths full it keeps every sample. From there it keeps one in two, and the interval doubles each time the free space halves, so whatever room is left lasts for at least as many samples as the headroom at four fifths held at the full rate. A week's store reaches one in 65,536, about one sample every 18 hours. It thins new samples and never deletes stored ones, since deleting would leave gaps in the sequence numbers and the host refuses a record past a gap; a thinned sample never gets a number and goes into the loss count like any other lost sample. The property tests check the bound, that the interval never falls as the store fills, and that every sample is kept, thinned or refused, never two of these.

The site also reports how it stands, so the host doesn't have to work it out from the records: the lease's state (never held, valid or lapsed) and how long ago it was last renewed, how many records wait for an acknowledgment and how old the oldest is, how many went out again as replays per second, the thinning interval, and, with a PLC, where its trip stands. The gateway sends that report as each connection opens or each birth goes out, then every 10 s, as a `health` message over JSON lines and as the `Site Health/` metrics over Sparkplug ([docs/sparkplug.md](docs/sparkplug.md#site-health)). It describes the site as it is now, so it's never stored or replayed. 10 s keeps it cheap (about 15 bytes a second over JSON lines and 12 over Sparkplug, as the [bandwidth](#bandwidth) figures measure it), and a lapse shows within a second anyway in the records, whose lease setpoints go null. The stand-in host logs the latest report in its summary line, and the outage drill's check 7 holds the reports to the lease's timing: the outages run past a lease, so the host must hear it both valid and lapsed, never valid when it was last renewed longer ago than its duration, and never lapsed when it was renewed more recently.

## Property tests

Unit tests check the cases someone thought of. `crates/core/tests/properties.rs` checks the core's two promises on cases nobody picked: proptest generates 2,000 random sequences of up to 200 events for each promise, and runs the core beside a model that states the rules as plainly as possible, comparing the two after every event. Each run draws new sequences, so every CI run, the weekly one included, tries new cases.

- **Without a valid lease, the output only moves toward 0 W.** Leases arrive from the primary host and from another issuer, from this boot and an earlier one, late or twice, with no duration or more than the cap, at random times between control steps, which sometimes come late, as after a stall, and the state of charge is sometimes unknown. After every step, the output is within the battery's ratings and has moved no further than the ramp limit allows, and no further from 0 than the ramp for the capped step interval allows, real and reactive alike. With a lease, it has moved toward its target exactly as a plain model of the ramp says. Without a valid lease or a known state of charge, it has moved straight toward 0 W at the full ramp rate and never past it, so it reaches 0 W within the largest rating over the ramp rate (5 s at the gateway's limits), and it stays at 0 W until the first lease is accepted. The lease status the node reports agrees with the rules after every event.
- **Nothing is lost without an acknowledgment.** Records, sends, acks (stale ones, and ones that reach past what was sent), reconnects and restarts come in any order, into a store small enough to fill. After every event, every record not yet acknowledged is still stored, every refused record has been counted, no sequence number has been used twice, and nothing has been deleted that couldn't have reached the host. At the end, a reconnect sends exactly the unacknowledged records again, oldest first.

The link's session has one, in `crates/core/tests/link.rs`: 2,000 random sequences of up to 200 steps, each time passing or something the link's I/O reports (connected, unreachable, born, unborn, a record sent, an acknowledgment, behind or not, closed, failed), fitting the state or not, with the acknowledgment timeout on or off and the jitter's maximum anywhere from 0 to 2 s. The test plays I/O that wakes exactly at each deadline the session gives, beside a model of the states. After every step the session's state is the model's and events that don't fit change nothing; it connects at once at the start, and after each close no sooner than the retry time and no later than the retry time plus the jitter's maximum; an attempt with no answer closes at exactly 2 s; records and health reports are asked for only while streaming, the first send and the first report at the birth, then a send every 100 ms and a report every 10 s, never more than 50 records at a time; with the acknowledgment timeout on, a connection closes as silent at exactly the first send period by which records have waited 5 s for an acknowledgment that covers them or leaves fewer out, and never otherwise; a failed attempt is logged once per outage and every end of a connection that was up is logged; and with nothing left to do, the next deadline is in the future, or absent only while the birth is going out.

The stand-in host's setpoint stepping has one, in `sim/upstream/src/setpoints.rs`: 2,000 random starting setpoints anywhere in the ranges and the rating, each followed by up to 100 random commands, stepped beside a model that puts the rules plainly. After every command, both agree, the setpoints are within the ranges and the rating, the command has moved its own setpoint by exactly one step unless a limit stopped it, a reactive command hasn't moved real power, and the opposite command undoes a step no limit cut.

The stand-in host's [model predictive dispatch](#model-predictive-dispatch) has four, in `sim/upstream/src/mpc.rs`, 64 cases each, since each solves a quadratic program: whatever the state of charge, the output and the reference, every planned setpoint is one the core's own dispatch passes unchanged all through its step; whatever the solver hands over, even past every limit, the held plan is too; away from the window's edges the ramp always holds; and a reference held flat at the output is planned exactly. Its solver has two more, in `sim/upstream/src/qp.rs`: a separable problem in a box lands on each target clamped, and a coupled one beats every feasible point of a grid.

The gateway's store has one more, in `crates/gateway/src/store.rs`: 500 random sequences of records, sends, acks, reconnects and restarts go into an outbox over the store and into one over the core's ring, and the two must give the same answers throughout. Each restart reads the store's state back from the database, so the counts it keeps in memory are checked against what's in the file.

The [decoder input's filter](docs/argus-input.md#the-filter) has five, in `crates/intent/tests/properties.rs`: 1,000 random sets of parameters and priors, each with a stream of bins (runs of frames leaning toward one class, missed bins alone and in runs, frames that aren't valid, frames that tie two classes, and frames whose sum is a little off 1, either side of the tolerance). The filter must fire exactly what a model fires that looks back over the whole stream at each bin instead of keeping a window. Then, from the rules alone: never two commands within the waiting period; no command without one class the most probable in k of the last n bins, with its mean equal-prior probability at the threshold or above; no command within n bins of stale input, and none at all from a stream with no valid frames; and the same input always gives the same output, including from a copy of the filter taken part way through.

Its [adapter](docs/argus-input.md#the-adapter) has two, in `crates/input/tests/properties.rs`, run offline: 1,000 random sets of parameters and priors, each with an input of frame lines leaning toward one class (some with numbers the filter refuses, such as NaN or a negative), `missed` lines, and bad lines, most of them frame lines spoiled so they'd vote if they were taken. Every line after the priors must be one bin, a bad line counting as a missed one, and the adapter must print exactly what the filter fires on those bins, to the bit, and report each bad line once by its number. An input with no frame lines must never fire, however its bad lines lean.

The [Sparkplug rules](#sparkplug-b) have ten, in `crates/sparkplug/tests/properties.rs`, 1,000 cases each. For the codec: any payload reads back as itself; fields it doesn't use, mixed in anywhere at random, change nothing; and no input, random bytes or a good payload cut short and with bytes flipped, makes it panic. For the session: random sequences of up to 120 events (connections opening, coming up and dropping, the primary host's STATE going online and offline with timestamps that sometimes go backwards, rebirths, whole leases and parts of leases, acks, runs of up to 600 records, shutdowns, and payloads that aren't one), with and without a primary host, run beside a plain model of its phases. After every event the session must agree with the model on whether it's born, and: seq goes up by one, mod 256, across the NBIRTH and the NDATA after it; each connection's bdSeq is one up from the last, and the bdSeq in its will, in its NBIRTH and in any NDEATH it publishes is the same; nothing but an NBIRTH comes first on a connection, and a replay follows every NBIRTH; no NBIRTH while a configured primary host is offline; a born node that leaves on its own publishes its NDEATH first; every NBIRTH carries the boot nonce, the last lease the controller took, the store's stream and the last ack taken; an ack is taken when, and only when, a born node gets one in the store's stream; NBIRTH and NDATA go at QoS 0 and not retained, as Sparkplug 3.0 asks, and an NDEATH at QoS 1 and not retained, like the will; and a lease is applied when, and only when, a born node gets an NCMD that holds all of it. For the [decoder adapter's node](#the-decoder-adapter-as-an-edge-node): random sequences of up to 120 births, deaths and steps, from three runs with few bdSeqs and sequences, so repeats, late deaths and steps from another run come up often. The host's check must take exactly the steps a plain model takes, worked out from everything heard so far rather than from a running state; a step taken must come from a born node and the latest birth's run, above every step taken from that run; and the same NDATA again must change nothing. And the adapter's NBIRTH and each step read back through the wire as themselves. For the adapter node's session: random sequences of up to 120 events (connections opening, coming up and dropping, the host's STATE with timestamps that sometimes go backwards, rebirths, commands fired, now and then with an empty name, shutdowns, and payloads that aren't one), run beside the site's model of the phases, with everything it publishes, and the broker's will whenever a connection drops, handed to the host's check. The same Sparkplug rules must hold as for the site's session; a command fired must go out exactly when the node is born and its name is good, as the run's next sequence, and be dropped otherwise; each NBIRTH must say the last sequence sent; and the host's check must take every step sent, once, and agree with the node after every event on whether it's born. For [the host's side of the session](#the-hosts-side-of-the-session): random sequences of up to 240 births, deaths and NDATA from three nodes, the NDATA mostly in order and now and then losing a message or repeating one, run beside a plain model of what the host knows of each node. The host must agree with the model on every message, and: since each NBIRTH, the records it passes on have seqs one up from the NBIRTH's, mod 256, each the record sent; an NDEATH passes only with the bdSeq of the NBIRTH before it; and a node is asked for a rebirth at most once between births, as the model has no clock (`Nodes::heard`). And with the adapter's node named beside a site: random sequences of up to 240 messages from both, the adapter's from two runs with small sequences, and its NDATA now and then losing or repeating a message. The host must read the site exactly as a host without the adapter's name does, take from the adapter exactly the steps a plain model takes (born, in order, the latest birth's run, above the last taken), and, while births keep to one run, never take a step twice or out of rising order.

The [MQTT client](#the-mqtt-client) has five, in `crates/mqtt/tests/properties.rs`, 1,000 cases each. For the codec: any packet of the eleven kinds reads back as itself, with whatever follows it left alone, and every prefix of it reads as incomplete; and no input, random bytes or a good packet cut short and with bytes flipped, makes it panic. For the client: random bytes fed to it, before or after its CONNACK, never make it panic, and it either reads them as packets or ends the session. For the session: random sequences of up to 120 steps (connecting, with the test broker accepting, refusing or saying nothing; publishes at QoS 0 and 1; subscriptions; the broker acknowledging any packet waiting, sending messages at QoS 0 and 1, some marked as resends, and answering PINGREQs or not; time passing, with the timers run at each deadline on the way; lost connections and disconnects), beside a plain model of what the session should be holding. Packet identifiers are never 0 and never one still waiting; every QoS 1 publish ends exactly once, acknowledged or reported undelivered, and every one is reported before the session's end; every incoming QoS 1 message gets exactly one PUBACK, with its identifier; the in-flight limit refuses exactly when the model is full; while connected, the client is never quiet for longer than the keepalive, and never goes longer than the keepalive without hearing from the broker unless a PINGREQ is out; and an unanswered PINGREQ or a missing CONNACK ends the session exactly when its timeout says, and nothing else ends it but what the step asked for.

The [ACPI lines](#hardware-inventory) have three, in `crates/platform/src/acpi.rs`. Up to six tables of random bytes, under the signatures the inventory reads, always give its nine lines, without a panic or a read past a table's end, 256 cases a run; changing any one byte of a well-formed table makes its checksum come out wrong, 256 cases; and 32 sets of random tables, some well-formed and some not, written out as Linux names them in `/sys/firmware/acpi/tables`, give the same lines from `scripts/linux-report.sh --acpi-lines` as from the loader's code, byte for byte.

When a property fails, proptest shrinks the failing sequence to a short one, prints it, and saves its seed beside the test, in `crates/core/tests/properties.proptest-regressions`, `crates/core/tests/link.proptest-regressions`, `crates/gateway/src/store.proptest-regressions`, `sim/upstream/src/setpoints.proptest-regressions`, `sim/upstream/proptest-regressions/mpc.txt`, `sim/upstream/proptest-regressions/qp.txt`, `crates/intent/tests/properties.proptest-regressions`, `crates/input/tests/properties.proptest-regressions`, `crates/sparkplug/tests/properties.proptest-regressions`, `crates/mqtt/tests/properties.proptest-regressions`, `crates/access/proptest-regressions/reaper.txt` or `crates/platform/proptest-regressions/acpi.txt`. Commit that file: proptest runs saved cases first, so a bug it found once stays found.

## The PLC's trip

`plc/governor_plc` is the PLC's trip, an OpenPLC Editor 4.4.0 project for the Arduino Opta. Its program, `pous/programs/trip.st`, in IEC 61131-3 Structured Text, watches the node's heartbeat and the contactor's feedback, and on a stale heartbeat, one that jumps, or a contactor that doesn't do what it's told it drops the battery controller's enable, then opens the contactor once the current has fallen or after 2 s, and stays tripped until a local reset on the Opta's USER button. That's fail-safe behavior, not a certified safety function. [docs/register-map.md](docs/register-map.md#the-plcs-trip) is its specification: the state table, the timings and the registers, with the reasons for each.

The project's files are as the editor writes them, and the board, slot and I/O mapping entries are from a working Opta project. To build and upload it (last done on Dec 6, before the program held the unused outputs off and inverted the button, with no errors at the build or the upload), with OpenPLC Editor 4.4.0 and its Arduino Opta package, com.openplc.arduino-industrial 2.2.0, installed:

1. In the editor, **File > Open**, then the `plc/governor_plc` folder.
2. Build it, and read the build's output for errors. The editor writes its build into `plc/governor_plc/build/`, which git ignores.
3. With the Opta on USB, upload it. The Opta then answers Modbus TCP at 10.98.0.10, port 502, unit 1, and Modbus RTU on its RS-485 terminals at 19200 8N1, unit 1 ([docs/opta.md](docs/opta.md#modbus-rtu-on-the-rs-485-port), which also says what the editor's Opta target can't do for RTU).
4. `scripts/plc-check.sh defines` compares the comms block the editor wrote into its `defines.h` with the one the project states.

The editor may write the files back with their keys in another order when it saves, and it writes the debugger's watch list into `project.json` as `debugVariables` whenever a variable is watched; neither changes what the build reads. `scripts/plc-check.sh` compiles a copy of the project saved that way and checks the output is the same, byte for byte, and that a key the editor never writes is still refused.

How CI checks it: `scripts/plc-check.sh` checks the project's files against the shapes the editor's schemas accept and that every located variable is backed by an I/O channel or the Modbus server, compiles the program to C++ with STruC++ 0.8.1 the way the editor does (`plc/compile.mjs`), builds that C++ with `plc/harness.cpp` into a library, and runs `plc/check_trip.py`: 39 scenarios that walk every row of the state table, the heartbeat jumping among them, each timing just under and just over its limit, on the compiled program, a 10 ms scan at a time on a stepped clock, with the button and the feedback set through their input bits, one that turns each of the board's outputs on between scans and checks that the next scan puts it back, and one that holds relay 4 off for longer than the missing-pulse output's period. Then it builds a copy of the project with that output turned on and runs the same scenarios again, with the pulse's two: relay 4 changes every 10 s, to within two scans, tripped, running and tripped again, and a write to it lasts a scan ([docs/opta.md](docs/opta.md#the-missing-pulse-output)). And a copy with the jump trip off, through every scenario but the jump ones, and three of its own: jumps, two counters writing in turn, and a heartbeat alternating 65535 and 0 leave it running ([docs/opta.md](docs/opta.md#the-jump-trip)). It also compiles the hang test's project, `plc/hang_test`, and checks with `plc/check_hang.py` that relay 1 is closed from the first scan and that a scan stops returning after 5 s ([docs/opta.md](docs/opta.md#the-hang-test)). It fetches STruC++ from its release, checked against its SHA-256, and the npm packages `plc/package-lock.json` pins, into `target/plc/`, once; it needs Node.js 22 or later, and without it on PATH it fetches a pinned Node.js release, or says SKIP and why where it can't. `scripts/ci.sh`, and CI on every push, run it; it takes about 10 s the first time and a few seconds after.

It also runs `plc/test_bench.py`, the bench check's tests against a simulated Opta, one of which holds the bench's map to the project's Modbus server. And it checks the RTU server: `plc/compile.mjs` writes the comms block the editor's build should put in `defines.h` and refuses an RTU server the Opta's build can't honor (a parity it would drop, or no RS-485 pin), the block must match `plc/comms-defines.expected`, written by hand from the editor's rules, and `scripts/plc-defines.sh`, which compares it with the editor's, is checked on a changed, missing and absent block.

On the bench, with the Opta on the field network: `scripts/plc-check.sh bench` runs `plc/bench.py` against it, at 10.98.0.10, port 502, unit 1 unless told otherwise. It first checks the register map one address at a time: holding registers 0 to 19, coil 0 and discrete input 0 must answer, and holding register 20 and input register 0 must each answer exception 2, illegal data address; it reports a mismatch and goes on, and its exit status says whether the map matched. Then it writes the heartbeat to holding register 0 every 100 ms, the only thing it writes by default, and prints the state, both relays and the feedback with a timestamp whenever one changes. Press Enter to stop the heartbeat, and the trip should start 1 s later; press it again to start the heartbeat, then the USER button to reset the trip. Everything it prints also goes to a log in `target/plc-bench/`. Readings over Modbus show the order of events, not their timing: a change is stamped when the poll saw it, up to 100 ms and a round trip late, so the trip's timings are measured on an input or with a meter (milestone 5b). It ran against the Opta on Dec 6, with the build before the button's inversion: the map matched but for coil 0 and discrete input 0, which answered where it then expected exception 2, so it now expects them to answer, as the board's firmware sizes those blocks from the board's own I/O ([docs/register-map.md](docs/register-map.md#the-plcs-trip)).

`scripts/plc-check.sh bench --probe-coil-2` is a separate check, for a bench with the field fuse open, and skips the map check and the heartbeat. The board firmware may make every output writable as a coil, whatever the project asks of its server ([docs/register-map.md](docs/register-map.md#the-plcs-trip)), so it writes coil 2 on once (relay 3, the Opta's O3, which the program holds off) and reads it back at once, 100 ms later and 500 ms after the write. It reports one of three things: refused, if the write answers with an exception; cleared, if the coil reads off by the last read back, so the program put it back on a following scan (if it never read on, the readings can't tell that from a write that never reached the output, and it says so); or kept, if the coil still reads on, which fails the run and is left as it is, since the probe writes once. It exits 0 for refused or cleared, and 1 for kept or when an answer is missing.

```
scripts/plc-check.sh                  # the compiled program, as ci.sh runs it
scripts/plc-check.sh bench            # the Opta, over Modbus TCP
scripts/plc-check.sh bench --probe-coil-2   # with the field fuse open: is a write to O3 refused, kept or cleared?
scripts/plc-check.sh bench --rtu /dev/serial/by-id/...   # the Opta, over Modbus RTU through the RS-485 adapter
scripts/plc-check.sh defines          # after an editor build: did it take the RTU server as stated?
scripts/plc-check.sh soak --rtu /dev/serial/by-id/...    # the acceptance soak: TCP and RTU at once, 2.5 h, one boot
scripts/plc-check.sh bench --help
.venv/bin/python plc/check_trip.py --help
```

`scripts/plc-check.sh soak` runs `plc/soak.py`, the acceptance test's soak: Modbus TCP on the field network and Modbus RTU through the RS-485 adapter at once, for 2.5 hours by default. It checks the map over each, puts a token in holding register 1, a word that keeps what is written until the program restarts, and checks it on every reading, so a pass means one boot. It writes the heartbeat over TCP, logs each transport's requests, answers, exceptions and silences every minute, with the RTU server's own counters if it keeps them, and fails on a map mismatch, a lost token, either transport silent for 5 s, or the trip leaving RUNNING. CI runs `plc/check_soak.py`: short soaks against the stand-in serving TCP and RTU at once, one that passes, one power-cycled and one with the feedback stuck open, and the soak's checks on fake clients.

Each scenario prints `ok` or `FAIL` with what it expected and saw, and the last line counts them. These scenarios run on the compiled program; the Opta's own acceptance test, which measures the real timings on the board, is in [docs/opta.md](docs/opta.md#the-acceptance-test).

## Mutation testing

The tests are checked in turn by `scripts/mutants.sh`, which runs [cargo-mutants](https://mutants.rs/) 27.1.0 on `governor_core`, `governor_sparkplug`, `governor_mqtt` (with every feature), `governor_modbus` and `governor_intent`, each against its own tests. It changes the code one small way at a time (a comparison flipped, an operator swapped, a function's body replaced with a default value) and counts a change the tests still pass as missed. A missed mutant is either a test that's missing or a change that makes no difference, such as `|` for `^` on bits that never overlap. Each crate's results go in `target/mutants/CRATE/mutants.out`, one mutant per line in `caught.txt`, `missed.txt`, `timeout.txt` and `unviable.txt`, and the script ends with a line of counts per crate. It takes about 20 minutes on four cores, so `scripts/ci.sh` doesn't run it. It needs cargo-mutants installed as a tool, at that version, and for `governor_mqtt` mosquitto and openssl:

```
cargo install --locked --version 27.1.0 cargo-mutants
scripts/mutants.sh                    # every crate
scripts/mutants.sh governor_core      # one
```

## Fuzzing

`fuzz/` holds a [cargo-fuzz](https://rust-fuzz.github.io/book/cargo-fuzz.html) target for each decoder that takes bytes from the network: `modbus_tcp` and `modbus_rtu` (a whole frame, read as a request and as a response, and for RTU the length its first bytes give), `sparkplug_payload` (the payload codec) and `mqtt_packet` (the packet decoder, under the client's 1 MiB limit). Each feeds arbitrary bytes in and checks that nothing panics, and that what the decoder reads comes back: the Modbus frames to exactly their bytes, since those decoders take only whole frames, and the Sparkplug payload and the MQTT packet to the same message, read again from what they encode to. `fuzz/seeds/TARGET` has a few good inputs for each to start from (the Modbus specification's examples, the Sparkplug test vectors, one MQTT packet of each kind). It's a crate of its own, outside the workspace, with its own Cargo.lock, so the build, the dependency policy and `scripts/ci.sh` never see it or libfuzzer-sys, its one dependency.

Fuzzing needs nightly, so it's the one thing here that does: `nightly-2026-12-02`, pinned in `scripts/fuzz.sh` and the workflow and used for nothing else. What runs where:

- `scripts/ci.sh`, and CI on every push: none of it.
- `.github/workflows/fuzz.yml`, on GitHub every Wednesday and by hand from the Actions tab: each target for 300 s (the number of seconds is an input when run by hand), uploading any crashing input.
- By hand: `scripts/fuzz.sh [SECONDS] [TARGET...]`, each target or the ones named for 600 s by default. What it finds stays in `target/fuzz-corpus/TARGET` for the next run. A crash stops it, with the input in `fuzz/artifacts/TARGET/`: make that a unit test in the decoder's crate, then fix the decoder.

```
rustup toolchain install nightly-2026-12-02 --profile minimal
cargo install --locked --version 0.13.2 cargo-fuzz
scripts/fuzz.sh 60 mqtt_packet
```

## The gateway

`governor_gateway` is the Linux service at the site. It keeps the link to the primary host and the site's telemetry, and relays the host's leases to the node, which runs site control: the core's controller ten times a second, the battery and the PLC on its field bus, and the limits that hold whatever the gateway does. The gateway never issues a lease and can't change a limit ([below](#the-nodes-link)). With no node on the bench, `--node internal`, the default, runs the node's own runtime inside the gateway against a simulated battery, 10 kWh with no losses and starting half full, through the same rules of the link with no wire between them; `--node tcp:ADDRESS` reaches the node in QEMU, and `--node /dev/ttyS2` a node over a serial cable.

The gateway reaches the primary host over Sparkplug B by default ([below](#the-gateways-sparkplug-uplink)). Before that, from milestone 4, it had a link of the project's own, which `--uplink json` still asks for: one JSON object per line over TCP, defined in `governor_uplink`. The site speaks first, with a birth message that carries the boot nonce its leases must quote, the last lease sequence it accepted, so a host that restarted carries on above it, the ID of its telemetry stream, and how many samples the stream has lost (below). A lease on the link carries the issuer, the boot nonce, the sequence number, `setpoint_w`, `setpoint_var` and `duration_ms`; a lease without `setpoint_var`, from a host written before reactive power, means 0 var. `governor_upstream`, in `sim/`, stands in for the primary host. It offers every site the same lease, `--setpoint` watts (3000 unless told otherwise) and `--reactive` vars (0 unless told otherwise), and renews it three times per duration, so one lost renewal doesn't cost the site its power. With `--record PATH` it keeps each record it stores in a file, one JSON object per line, and syncs the file to disk before each acknowledgment, because the gateway deletes what an acknowledgment covers. When it starts again, it reads the file back and carries on. It logs each lease just before sending it, with the boot nonce the lease quotes, the time by the wall clock, which the outage drill holds the gateway's output against, and the setpoints. With `--commands ADDRESS` it also takes operator commands that step the setpoints it offers ([below](#commands-to-the-host)).

Once a second the gateway records a sample in the core's outbox: the time (`time_ms`), the output, real and reactive (`output_w` and `output_var`), the state of charge (`soc_permille`), and the lease's two setpoints (`lease_w` and `lease_var`, both null without a valid lease). A record from before reactive power, in the host's record file or from an older gateway, reads back with 0 var, and with a lease of 0 var if it had a lease, since every lease was 0 var then. Samples go up oldest first, at most 500 a second, and stay until the host acknowledges them. The host keeps each one once, by (site, stream, sequence), and acknowledges what it has kept once a second. A host that hangs keeps the connection open, so the gateway gives up on one that acknowledges nothing for 5 s, connects again, and sends everything unacknowledged once more, marked as replays.

The outbox keeps its records in SQLite, in `telemetry.db` unless `--store` names another file. Each sample is on disk before it's sent, an acknowledgment deletes everything it covers in one statement, and the file holds a week of samples, or as many as `--capacity` says. It also holds the stream's ID and the last sequence number, so after a crash or `kill -9` the gateway carries on where it stopped, under the same stream, and the host can tell what it already has. It's designed to do the same after a power cut, since every sample is synced to disk, but that hasn't been tested yet. The link and the store run on a thread of their own, so a slow disk never delays a control step, and on that thread the link serves the host before the store, so a slow disk delays telemetry, not leases.

A sample can still be lost: when the store is filling and thins it (above), when the store is full or failing, or when the link falls more than a minute behind and the channel to it fills up. A lost sample never gets a sequence number, so the host can't see a gap where it would have been. So the gateway counts every one, keeps the count in the store beside the records, and sends it in each birth and with each record.

The store's layout has a version, kept in the file. Layout 1 held the stream's ID and last sequence number, and each sample's time, output, state of charge and lease setpoint; layout 2 added the loss count; layout 3 adds each sample's reactive output and the lease's reactive setpoint. A store from an earlier layout is brought up to date in place when it's opened, in one transaction, keeping every record, the stream ID, the last sequence number and the loss count: a layout 1 store's count starts at 0, and its records and a layout 2 store's read back with 0 var, as above. A store from a later layout, or any other database, is refused rather than misread.

Logs go to stdout through tracing-appender's non-blocking writer: a thread of its own writes them out, and if stdout stops taking them (a paused terminal, a pipe nobody reads, a busy journald), lines are dropped rather than holding up a control step. Once a second the status line gives what the node last reported: the output, real and reactive, the state of charge, what the battery on its field bus reads (or that it isn't answering), where the PLC's trip stands (or that the PLC isn't answering), and the lease; then how many samples wait for an acknowledgment, how many were lost, and the widest gap between two of the node's control steps, about 100 ms when nothing holds the step up. A node that hasn't reported for over a second counts as silent: the gateway logs that once and records no samples until it answers again, since it has nothing true to record.

### The link's states

`governor_core::link` decides, and `Link::run` and `Link::session`, in `crates/gateway/src/link.rs`, do the I/O it asks for. The core's session takes events (connected, unreachable, born, a record sent, an acknowledgment, closed, failed) and the time, and answers with actions (connect, send the birth, send up to 50 records, send a health report, close and say why and whether to log it), with a deadline for when to ask again if nothing happens first. It has no I/O and no clock: the gateway passes in the boot clock's time and a seed for the jitter, and tests pass made-up ones.

| State | Samples | Leaves on | Next state |
| --- | --- | --- | --- |
| Connecting | wait in the channel | connected | Sending the birth |
| | | refused, or no connection within 2 s | Backing off |
| Sending the birth | wait in the channel | the birth written | Streaming |
| | | the write fails or takes over 2 s | Backing off |
| Streaming | go into the store, and every 100 ms up to 50 go up, oldest first | the host closes the link, a read or write fails, a write takes over 2 s, or 5 s pass with records out and no acknowledgment | Backing off |
| Backing off | go into the store | 1 s plus up to 1 s of jitter | Connecting |

While streaming, leases go on to the node's link with the time they arrived, and each acknowledgment deletes what it covers and starts the 5 s wait afresh for whatever is still out. The link takes what the host sends first, then its own sends, then new samples, and after each write to the store, which blocks its thread until the write is on disk, it lets the runtime catch up on the socket and the timers. So a slow disk costs telemetry, not leases: samples wait in the channel, and past 64 they're lost and counted. Without that, a disk slow enough that a sample was always waiting kept the link storing samples and never reading a lease, which the drill's slow-disk run found (`a_slow_store_doesnt_hold_up_leases` covers it). When a session ends, everything unacknowledged goes out again on the next one, marked as replays. The Sparkplug uplink runs the same rules without the 5 s acknowledgment timeout (below), with "born" meaning the Sparkplug session's NBIRTH has gone out. The channel holds 64 samples, about a minute's worth: samples wait there while the link connects and sends the birth, and one that doesn't fit is lost and counted. Each outage is logged once, not once per attempt.

### Watching it

Start the stand-in host in one terminal, keeping its records in a file:

```bash
cargo run -p governor_upstream -- --record target/records.jsonl
```

Then start the gateway in a second terminal, on the same link:

```bash
cargo run -p governor_gateway -- --uplink json
```

The gateway connects, accepts the first lease and ramps to 3000 W at 1 kW/s, logging its status line every second, and the host logs what it stored. Press Ctrl-C in the host's terminal to stop it: the link drops, the gateway tries again every second or two, samples pile up, and 6 s after the last renewal the lease lapses and the output ramps back to 0 W. Start the host again with the same command: it reads its record file back, the gateway reconnects, sends the backlog, takes leases numbered above the last one it accepted and ramps back up, and the host keeps each sample once. Ctrl-Z in the host's terminal suspends it instead, and `fg` resumes it, to see a host that hangs rather than goes away. While samples wait, kill the gateway from a third terminal with `pkill -KILL -f target/debug/governor_gateway`, then start it again in the second: it finds them still in the store and sends them under the same stream. Started with `--capacity 5`, the gateway shows the loss count at work: suspend the host, and once five samples wait, each new one is lost and counted, in the gateway's status line and in the host's log. Start the host with `--reactive 1500` to offer 1500 var beside the 3000 W: the gateway ramps the vars up with the watts, and a lapse takes both back to 0.

### The node's link

The gateway is the master of the link and the node its slave, Modbus RTU at unit 1 on the node's COM3 (19200 baud, 8E1 by default), through the project's own [codec](#the-modbus-codec). The rules are in `governor_node::link` (`crates/node/src/link.rs` and `link/master.rs`), with no I/O; `crates/gateway/src/node.rs` is the I/O around them, over a tokio TCP stream, a serial port (`crates/gateway/src/serial.rs`, raw termios on a nonblocking descriptor, with the silence RTU needs between frames kept by the line's timing), or the PSE's IPC mailbox through `vfio-pci` (`crates/gateway/src/node/vfio.rs` and `node/mailbox.rs`, one frame a message, as [the register map](docs/register-map.md#over-the-pses-ipc-mailbox) sets out). Four blocks of holding registers, apart so a write to one can't touch another ([the register map](docs/register-map.md#the-link-between-the-gateway-and-the-node)):

- **The lease**, holding 0 to 12, written whole with one function code 16 request. The node offers it to its controller only once the whole frame has arrived with a good CRC, so a lease is applied whole or not at all, and counts its duration from the frame's last byte. The gateway takes the time it held the lease off the duration before relaying it, so the relay never stretches a lease, and relays one lease at a time, each settled before the next: accepted when the node answers the write, refused with the reason when it answers exception 3, or, when the reply is lost, settled by the node's last accepted sequence in the telemetry, since the reply may have been lost rather than the request.
- **The telemetry**, holding 100 to 135, read once a control period: the boot nonce, where the lease stands, the output, the battery's and the PLC's last readings, and the node's own timings and counts. The gateway's birth carries the node's boot nonce, so leases quote the node's start, and a different nonce means the node started again and the host's session starts again with it.
- **The boot block**, holding 200 to 226, read once for each boot nonce: which kernel the loader started (built in, slot a or slot b), whether that was a fallback, its version and security version, and the floor. It carries the nonce too, so a record read across a restart is dropped, and the gateway puts it in its health file for the updater.
- **The restart request**, holding 300 to 304: the node's boot nonce and a fixed word, written whole. The node answers, then resets through the FADT's reset register or the chipset's reset ports. The gateway writes it when the updater leaves the nonce in the file `--node-restart` names, and only if it's still the node's nonce, so an old request can't restart the node twice.

A node over TCP that drops is connected again a second later; a serial port that fails or hangs up (a USB adapter pulled out) is opened again a second later, and each outage is logged once. The mailbox is opened once, at the start, and never again, since opening it resets the device: a read or write that fails is logged once and tried again at the next request. To try it with the node in QEMU, build the QEMU image with `cargo xtask build`, write the node's configuration with `node-config`, and start the battery simulator on RTU, the simulated field bus, the node, the host and the gateway, each in its own terminal:

```bash
cargo run -p governor_node --features json --bin node-config -- --out target/node.bin --field 19200,8E1 --plc 1 --battery 2:profiles/sunspec.json
.venv/bin/python sim/battery/battery_sim.py --profile profiles/sunspec.json --rtu-tcp 127.0.0.1:1503 --unit 2
python3 sim/bus/rtu_bus.py --listen 127.0.0.1:1510 --slave 127.0.0.1:1503 --slave 127.0.0.1:1505
scripts/qemu-run.sh --tcg target/boot/qemu/debug/esp -fw_cfg name=opt/governor/node,file=target/node.bin \
    -chardev socket,id=com2,host=127.0.0.1,port=1510,reconnect=1 -device isa-serial,chardev=com2,index=1,iobase=0x2f8,irq=3 \
    -chardev socket,id=com3,host=127.0.0.1,port=1511,server=on,wait=off -device isa-serial,chardev=com3,index=2,iobase=0x3e8,irq=7
cargo run -p governor_upstream -- --reactive 1500
cargo run -p governor_gateway -- --uplink json --node tcp:127.0.0.1:1511
```

`node-config` refuses what the node would refuse at its start, and prints the field bus's worst cycle and the shortest lease it fits. The PLC is configured at unit 1 and not there, so it times out every cycle, which the node's status line on COM1 counts. Nothing about the line's timing is checked this way: the bus moves bytes, and only real RS-485 has the line's timing.

The field can be on the network instead, Modbus TCP on the node's second port ([docs/nic.md](docs/nic.md#the-field-network)): `node-config --field-net ADDRESS/PREFIX` with `--plc-at` and `--battery-at` for each slave's address and port. In QEMU the second port is an `igb` device on QEMU's user network, which carries the guest's connections to 10.0.2.2 to this machine's loopback, so the battery simulator listens on Modbus TCP there (QEMU 8.0 or later):

```bash
cargo run -p governor_node --features json --bin node-config -- --out target/node-net.bin --field-net 10.0.2.15/24 \
    --plc 1 --plc-at 10.0.2.2:1505 --battery 2:profiles/sunspec.json --battery-at 10.0.2.2:1503
.venv/bin/python sim/battery/battery_sim.py --profile profiles/sunspec.json --listen 127.0.0.1:1503 --unit 2
python3 scripts/field-net-plc.py --listen 127.0.0.1:1505
scripts/qemu-run.sh --tcg target/boot/qemu/debug/esp -fw_cfg name=opt/governor/node,file=target/node-net.bin \
    -chardev socket,id=com3,host=127.0.0.1,port=1511,server=on,wait=off -device isa-serial,chardev=com3,index=2,iobase=0x3e8,irq=7 \
    -netdev stream,id=n0,server=on,addr.type=inet,addr.host=127.0.0.1,addr.port=0 \
    -device pcie-root-port,id=rp0,chassis=1,slot=1 -device igb,netdev=n0,bus=rp0,romfile= \
    -netdev user,id=field,net=10.0.2.0/24,host=10.0.2.2,ipv6=off \
    -device pcie-root-port,id=rp1,chassis=2,slot=2 -device igb,netdev=field,bus=rp1,romfile=
```

QEMU's user network answers DHCP inside QEMU only, for its own guest, and the node, with a static address, doesn't ask. The gateway joins on COM3 as above.

### Commands to the host

An operator can move the setpoints the host offers with four step commands. They go to the host, never to the site: the host steps the setpoints it holds and sends every site a fresh lease at once, so the gateway sees nothing but leases, and every protective limit stays in force. The host holds its setpoints until the next command, and a host that stops still takes the site to 0 W and 0 var when its last lease lapses. Each command is one step, and the opposite command undoes it, so a stray command costs one step:

| Command | What it does | Step | Range |
| --- | --- | --- | --- |
| `real-up` | discharge more | +500 W | to 5000 W discharging |
| `real-down` | discharge less, then charge | -500 W | to 5000 W charging |
| `reactive-up` | inject more reactive power, or absorb less | +550 var | to 2200 var injecting |
| `reactive-down` | absorb more reactive power, or inject less | -550 var | to 2200 var absorbing |

The two setpoints also share the bench inverter's 5 kVA rating, with real power first, the same rule as dispatch: a real step cuts the reactive setpoint back to what the rating leaves beside the new real one (2179 var beside 4500 W, and none beside 5000 W), and a reactive step stops at what it leaves. A step a limit cuts short goes as far as the limit, and a command a limit stops entirely is refused and changes nothing, so no fresh lease goes out. The rules are a pure function in `sim/upstream/src/setpoints.rs`, checked by a property test (below) as well as unit tests.

The command port is off unless `--commands` names an address, and the host refuses any address that isn't loopback, so only programs on its own machine can send commands. It takes one command per line and answers each line with one line: `held 3500 W, 1500 var` when the command changed the setpoints, or `refused: <why>; held 5000 W, 0 var` when it didn't. With `--commands`, `--setpoint` and `--reactive` are where the stepping starts, and they have to be within the ranges and the rating. To try it, start the host with a command port, and the gateway as before:

```bash
cargo run -p governor_upstream -- --commands 127.0.0.1:7422 --reactive 1500
```

Then send a command from a third terminal:

```bash
cargo run -p governor_upstream -- send real-up --to 127.0.0.1:7422
```

It prints the host's reply, and exits 0 if the command was carried out and 1 if it was refused or the host couldn't be reached. The host logs the command and sends each connected site a fresh lease with the new setpoints, under a new sequence number, then renews it a third of the duration later as usual. `a_command_changes_the_next_lease_at_once` (upstream) checks that on a paused clock, and `a_command_sent_by_hand_reaches_the_sites_next_lease` over loopback sockets with the same code `send` runs. A command port that takes more than a line (64 bytes) without a newline gets a refusal and is closed.

Over Sparkplug, the commands can also come from the decoder adapter's own edge node, with `--input-node` ([the stand-in host's Sparkplug mode](#the-stand-in-hosts-sparkplug-mode)): each step it sends is one command, stepped by the same rules on the same setpoints as the command port's.

### Model predictive dispatch

With `--dispatch mpc` the stand-in host plans each site's real power instead of leasing the held setpoint. It's simulated, like the rest of the host. Each plan covers a horizon of fixed steps (`--horizon`, 30 by default, of `--step` milliseconds, 2000 by default), and each lease carries the first step's setpoint for that step alone:

- The reference is the held setpoint, or with `--profile PATH` a file of one setpoint in watts per line, one line per step, followed in a loop from the host's start.
- The plan tracks the reference with a small cost on each change, so it starts toward a step in the reference a little before the step, and spreads what the battery has left evenly over the horizon instead of running into the floor.
- Its constraints are the site's own protective limits, `governor_node::site::LIMITS`, the constants the site's dispatch clamps to: the power box within the rating, the ramp from the site's latest output, and the state-of-charge window drawn in by `--soc-margin` (10 permille), the state of charge predicted from each step's energy and `--capacity-wh` (10000, the simulated node's). So the plan works inside the clamp instead of running into it.
- At each step's start the host plans again from the site's latest live record (a receding horizon), and leases the first setpoint with a duration that runs to the step's end plus `--lease-margin` (1000 ms). It renews the lease at a third and two thirds of the step, each time with the duration left. A host that stops leaves the site its step's setpoint until the margin runs out, then the lease lapses as any lease does.
- Without a live record from the last 5 s there is nothing to plan from, and the lease offers 0 W and 0 var. A replayed record over JSON lines, or a historical one over Sparkplug, is stored but never planned from.
- Reactive power isn't planned: each lease carries the held reactive setpoint, cut to what the rating leaves beside the step's real power.

The plan is a quadratic program, solved by ADMM in the manner of the OSQP paper (`sim/upstream/src/qp.rs`, cited in [docs/references.md](docs/references.md)), dense and small: a horizon of 30 steps is 30 variables and 90 constraints. The solver is never trusted for feasibility. Its answer is held to the constraints step by step, in whole watts (`sim/upstream/src/mpc.rs`): every setpoint inside the box, no discharging below the window's floor or charging above its ceiling, and the ramp kept unless keeping it would break one of those, since the site's own ramp limit still governs how fast its output moves. So a plan short of the solver's tolerance is still one the site passes unchanged, and the host logs each plan with whether the solver converged and how often the ramp gave way. A site whose first record says 0 permille, as the gateway reports a state of charge it doesn't know yet, is planned no discharge at all.

To try it, start the host with a profile, and the gateway as before:

```bash
printf '0\n0\n3000\n3000\n3000\n3000\n-2000\n-2000\n-2000\n-2000\n' > /tmp/profile.txt
cargo run -p governor_upstream -- --dispatch mpc --horizon 5 --profile /tmp/profile.txt
```

Each plan's line names the step, the site's state, the reference, the setpoint leased and the whole plan.

How it's checked: unit tests for the solver and the planner, property tests that every planned setpoint passes the core's own dispatch unchanged, whatever the state, the reference or the solver's answer, and that the ramp holds away from the window's edges, and a closed loop against the core's leases and dispatch, a 300 Wh site draining toward its floor for 60 s and never cut. `scripts/mpc-check.sh`, which `scripts/ci.sh` runs, has the host follow a profile and lease the gateway over JSON lines for 42 s: every step planned and the solver converged each time, every lease one step's and accepted, the leases chained with no gap, the plan moving ahead of a step in the profile, and the gateway reaching every lease it holds uncut. The Sparkplug mode is tested with the test playing a site. Neither has run against the node in QEMU or on the box.

### The outage drill

`scripts/outage-drill.sh` does all of that by itself, and checks the outcome. The host offers 3000 W and 1500 var with every lease. The drill runs the host and the gateway through five failures, each starting at full output, real and reactive, and the first four ending there too, with nothing left waiting:

1. **Host stopped.** The host stops, the gateway's lease lapses and its output ramps to 0 W, then the host starts again on its record file and takes the backlog.
2. **Host frozen.** The host is stopped with SIGSTOP, which keeps its connections open. The gateway gives up on it after 5 s without an acknowledgment, the lease lapses, and the host resumes.
3. **Gateway restarted while the host is down.** The gateway restarts inside the last lease's duration, and the host comes back only after that lease would have run out.
4. **Gateway killed.** With the host frozen and at least 8 samples waiting, the gateway gets `kill -9`, then starts again on the same store and sends them under the same stream.
5. **Node killed, with the battery as a process of its own.** Once for each device profile, SunSpec and then the awkward one: the node in QEMU under TCG, as it runs on the box, the master of a simulated field bus (`sim/bus/rtu_bus.py`) with the [battery simulator](#the-battery-simulator) on it at unit 2, its status line ten times a second, and the PLC configured at unit 1 and not there, so that slave times out every cycle; and a gateway driving the node with `--node tcp:`, under a host of its own (its log and records beside the others, so the first two checks see only phases 1 to 4). Once the gateway reports full output, three checks on the node (below); then the node gets `kill -9`, and nothing is left to write the battery's heartbeat.

Then it checks both promises, and what the host heard of the site's health, from the host's side, so the gateway doesn't grade itself:

- **Without a valid lease, the output only moves toward 0 W and 0 var.** The output comes from the host's record file, where samples taken during an outage arrive as replays with their original times. The leases come from the host's log: when each was sent, and the boot nonce it quoted. A gateway run that hasn't been sent a lease quoting its boot nonce must be at 0 W and 0 var, which covers the restart, while the old lease would still have held. After a lease's duration passes without a renewal, neither output's magnitude ever rises, and each is 0 from that duration plus its setpoint over the ramp rate plus one sample period on: 10 s after the host's last lease for the 3000 W, and 8.5 s for the 1500 var. The drill prints how far inside each bound the closest lapse came. Samples are a second apart, so a rise between two of them is left to the [property test](#property-tests).
- **Every sample stored exactly once.** The host's records from sequence 1 on, with what still waits in the gateway's store, cover every sequence number the gateway gave out, each kept by the host once, and the stream's loss count is still 0. The store is read only after the gateway stops, since the gateway holds its lock exclusively.
- **The host hears the site's health.** Each of the host's summary lines carries the latest health report it heard ([store-and-forward](#store-and-forward)). The outages run past a lease, so across the drill the reports must say the lease was valid and, after an outage, lapsed; never valid when it was last renewed a lease's duration and the grace ago or more, and never lapsed when it was renewed less than a lease's duration ago. A report from before the first lease of a gateway run says the lease was never held.

And phase 5's outcome, from the node's own status lines on COM1 and from the battery's side, so the node that died isn't the witness:

- **The field bus's timing fits the lease (check 10).** The worst cycle `node-config` works out, a cycle with every slave answering plus the timeout times the tries times the slaves, is a quarter of the lease or less, and no cycle the node reports, with the PLC timing out in each, is longer than that worst.
- **Polling never delays the control step (check 11).** Over 5 s with the PLC timing out every cycle, no two control steps are more than 150 ms apart, by the node's own count: the step runs from the local APIC timer's interrupt, and polling is a task the interrupt preempts. Under TCG a step may be late by a tick or two of the emulated timer, which the 150 ms allows.
- **A lapsed lease ramps the battery to 0 W through the node (check 12).** The host is frozen with SIGSTOP. From the battery's own lines, with the node still beating its heartbeat, so the battery's own timeout plays no part, neither output's magnitude ever rises after the lease lapses, and each reaches 0 within check 1's bounds. Then the host resumes, and the site comes back to full output.

- **Once the heartbeat stops, the battery only moves toward 0 W and 0 var by itself.** Each of the simulator's status lines carries the time since the heartbeat last changed and, once it's lost, the time after the last beat at which each output reached 0, which the simulator works out from its ramp to the millisecond rather than from when a line was printed. From just before the kill on, neither output's magnitude ever rises, and each reached 0 within the battery's heartbeat timeout plus its output over the battery's ramp rate, counted from the last beat: 3.5 s for the 3000 W and 2.75 s for the 1500 var, with the simulator's 2 s timeout and 2 kW a second. Every line has to agree with those times: above 0 before, 0 after, and the times never moving. The drill prints each time against its bound. A battery that ramps straight from full output reaches 0 right at the bound, so the check passes with nothing to spare: it shows the simulator keeps to its own ramp, not that it beats it.

```bash
scripts/outage-drill.sh
```

It takes two and a half minutes or so (this run, 146 s), most of it the node booting under TCG, and ends like this, with your own numbers:

```text
outage-drill: check 1, without a valid lease the output only moves toward 0 W and 0 var: 2 lapses lasted past the 10.0 s bound for W, each last above 0 W at least 1.0 s before it; 3 lapses lasted past the 8.5 s bound for var, each last above 0 var at least 1.1 s before it; after the restarts, 8 samples were 0 W and 0 var until a lease quoted the new boot nonce, 5 of them while the last lease before would still have held: PASS
outage-drill: check 2, every sample stored exactly once: the host kept 1 to 79, the store still holds 79, the gateway numbered up to 79, and none was lost: PASS
outage-drill: check 7, the host hears the site's health: of the host's summary lines, 14 said the lease was valid, 8 lapsed and 19 not yet held, and 0 said something the lease's timing rules out: PASS
outage-drill: check 3, sunspec, once the heartbeat stops the battery only moves toward 0 W and 0 var by itself: over 46 status lines, the simulator says it reached 0 W at 3500 ms (right at the 3.50 s bound) and 0 var at 2750 ms (right at the 2.75 s bound), counted from the last beat: PASS
outage-drill: check 3, vendor-awkward, once the heartbeat stops the battery only moves toward 0 W and 0 var by itself: over 45 status lines, the simulator says it reached 0 W at 3500 ms (right at the 3.50 s bound) and 0 var at 2750 ms (right at the 2.75 s bound), counted from the last beat: PASS
outage-drill: check 10, sunspec, the field bus's timing fits the lease: node-config's worst cycle is 407 ms, against a quarter of the 6000 ms lease, 1500 ms; over 5 status lines with the PLC silent in 5, the longest cycle was 304 ms: PASS
outage-drill: check 11, sunspec, polling never delays the control step: over 5 status lines, with the PLC timing out every cycle, control steps were at most 101 ms apart (bound 150 ms): PASS
outage-drill: check 12, sunspec, a lapsed lease ramps the battery to 0 W through the node: over 102 status lines from the freeze, the battery reached 0 W at 9190 ms (810 ms inside the 10.00 s bound) and 0 var at 7577 ms (923 ms inside the 8.50 s bound), with 0 rises from the lapse, 5873 ms after the freeze, and 0 lines without a fresh heartbeat: PASS
outage-drill: check 10, vendor-awkward, the field bus's timing fits the lease: node-config's worst cycle is 407 ms, against a quarter of the 6000 ms lease, 1500 ms; over 5 status lines with the PLC silent in 5, the longest cycle was 300 ms: PASS
outage-drill: check 11, vendor-awkward, polling never delays the control step: over 5 status lines, with the PLC timing out every cycle, control steps were at most 101 ms apart (bound 150 ms): PASS
outage-drill: check 12, vendor-awkward, a lapsed lease ramps the battery to 0 W through the node: over 93 status lines from the freeze, the battery reached 0 W at 8184 ms (1816 ms inside the 10.00 s bound) and 0 var at 6567 ms (1933 ms inside the 8.50 s bound), with 0 rises from the lapse, 4899 ms after the freeze, and 0 lines without a fresh heartbeat: PASS
outage-drill: bandwidth, JSON lines, payload bytes counted by the host at its socket: steady over 19.0 s, 19 records of 208 bytes each and 2 health reports of 158 bytes each up, and 9 leases of 128 bytes each and 19 acknowledgments of 57 bytes each down: 224 bytes a second up and 118 down, so 19.4 MB a day up and 10.2 MB down; 24 replayed records, 207 bytes each, so a day of samples replays as 17.8 MB
outage-drill: PASS, in 146 s; the logs are in target/drill
```

Phase 5 needs the venv `.venv/` with pymodbus, which `scripts/ci.sh` makes, and the QEMU image, which the drill builds, and `scripts/outage-drill.sh --battery` runs it, and its checks, alone, in about 75 s, most of it the node booting under TCG twice. Its logs, the node's among them, the host's record file and the gateway's store stay in `target/drill`. `scripts/outage-drill.sh --slow-disk` runs the gateway under strace instead, with every fsync and fdatasync held up 2 s, and checks that the node inside the gateway keeps its 10 Hz and leases keep getting through: for 30 s at full output, every status line carries the widest gap between two control steps, no gap is over 150 ms, and the output is held at 3000 W and 1500 var, never below either and never above. `scripts/ci.sh` runs it after the drill over Sparkplug; strace needs ptrace, which CI's container gets with `--cap-add=SYS_PTRACE`, and without strace or ptrace the step says SKIP and passes, unless `DRILL_SLOW_DISK_STRICT` is 1, as in CI.

The checks' arithmetic is in `scripts/drill-checks.sh`, which the drill sources: each checker reads what the drill collected and prints its figures, and the drill words the verdicts. `scripts/drill-checks-test.sh` runs each checker on canned lines: ones it must pass, with every figure it prints checked, and ones with a single fault it must catch (a sample at 3001 W past the bound, a magnitude rising, a zero age that moves, data from a node that isn't born, two records with no gap between them, a summary line missing a field). `scripts/ci.sh` runs it before the drills, and it takes well under a second.

#### Over Sparkplug

`scripts/outage-drill.sh --sparkplug` runs phases 1 to 4 and checks 1, 2 and 7 again with the host and the gateway in their Sparkplug modes, through the bench's broker: `scripts/broker.sh` on 127.0.0.1:18884 (`DRILL_BROKER_PORT` to change it), with certificates from `scripts/make-certs.sh` in a temporary directory, removed at the end. `scripts/ci.sh` runs it after the JSON-lines drill. Two phases go differently. In phase 1 the host dies without a word, so the broker publishes its will, its STATE offline, and the gateway publishes its NDEATH and leaves. In phase 2 there's no acknowledgment timeout to give up on the frozen host: the broker does, once the host has been quiet for one and a half keepalives (7.5 s), publishes the same will, and the gateway leaves the same way. In phase 4 the gateway is killed with at least 5 samples waiting rather than 8, while the frozen host is still online, so that it dies born. Phase 5 and check 3 don't depend on the uplink and stay with the JSON-lines run. The [bandwidth](#bandwidth) is measured the same way as over JSON lines, from the host's byte counts, which over Sparkplug are each message's topic and payload. Then two more checks, from the host's log and record file:

- **The host hears each birth before any data, and a killed gateway's will.** The host heard an NBIRTH for every time the gateway logged a birth (5 in the drill), and never asked for a rebirth, which it does when data comes from a site it hasn't heard born. After the `kill -9` in phase 4, the host heard an NDEATH carrying the bdSeq of the birth before it. The gateway died at once, so that NDEATH can only be its will, published by the broker. The host is stopped, frozen and restarted in the drill, so it can't vouch for what the site sent while it was away. A watcher does: `governor_upstream watch`, a client of its own with a certificate of its own, connects before phase 1 and stays subscribed to the site's group (`spBv1.0/bench/+/+`) to the end, printing a line for each NBIRTH, NDATA and NDEATH with its bdSeq or seq. It saw an NBIRTH for each of the gateway's births, never an NDATA from a node between an NDEATH carrying its birth's bdSeq and its next NBIRTH, or before its first, and never a message it couldn't read or a birth or death without its bdSeq, and its one connection lasted the whole drill, since a watcher that connected again could have missed messages.
- **History comes back flagged, with its original times.** A record is history if it was stored before the birth it goes out under: a replay, which went out before and wasn't acknowledged, or a sample taken while the site wasn't born. The host counted historical records, each one an NDATA flagged `is_historical`, and kept some of its records from history and some live. Each record it kept carries the time its sample was taken: in sequence order, within each gateway run, every one is at least a quarter of a sample period after the one before. Replays go out at up to 500 a second, so a replay stamped when it was sent would come milliseconds after the one before it. And two things never happened: a record the host already held arriving without the flag (it can only have been sent again, and the host counts each one as `unflagged` in its summary lines), and an NDATA whose eight metrics disagree on the time or the flag, which the host can't read as one record and skips.

It takes a minute and a quarter (this run, 75 s) and ends like this:

```text
outage-drill: check 1, without a valid lease the output only moves toward 0 W and 0 var: 2 lapses lasted past the 10.0 s bound for W, each last above 0 W at least 1.8 s before it; 2 lapses lasted past the 8.5 s bound for var, each last above 0 var at least 1.3 s before it; after the restarts, 8 samples were 0 W and 0 var until a lease quoted the new boot nonce, 5 of them while the last lease before would still have held: PASS
outage-drill: check 2, every sample stored exactly once: the host kept 1 to 76, the store still holds 76, the gateway numbered up to 76, and none was lost: PASS
outage-drill: check 4, the host hears each birth before any data, and a killed gateway's will: the gateway was born 5 times and the host heard 5 NBIRTHs, and asked for 0 rebirths for data from a site that wasn't born; a watcher of the site's topics saw 5 NBIRTHs, 5 NDEATHs and 99 NDATA, 0 of them while the site wasn't born and 0 unreadable, and it stayed connected throughout; after the gateway's kill -9, the host heard the NDEATH with bdSeq 0: PASS
outage-drill: check 5, history comes back flagged, with its original times: the host heard 41 records flagged is_historical, 0 it already held without the flag, and 0 it couldn't read as one record, and of the 76 records it kept, 33 from history and 43 live, the closest came 998 ms after the one before, by the times they carry (250 ms at least): PASS
outage-drill: check 7, the host hears the site's health: of the host's summary lines, 30 said the lease was valid, 4 lapsed and 5 not yet held, and 0 said something the lease's timing rules out: PASS
outage-drill: bandwidth, Sparkplug B, each message's topic and payload counted by the host: steady over 19.0 s, 19 records of 153 bytes each and 2 health reports of 115 bytes each up, and 9 leases of 172 bytes each and 19 acknowledgments of 86 bytes each down: 165 bytes a second up and 167 down, so 14.3 MB a day up and 14.5 MB down; 41 historical records, 167 bytes each, so a day of samples replays as 14.4 MB
outage-drill: PASS, in 75 s; the logs are in target/drill-sparkplug
```

The bdSeq is 0 because the killed gateway had connected once: it started in phase 3, and bdSeq starts at 0 with each start. Its files, the broker's log among them, stay in `target/drill-sparkplug`.

#### Drill 2: the PLC trips on its own

`scripts/outage-drill.sh --plc` runs drill 2: site control dies, and the PLC trips by itself. It runs the PLC stand-in (`plc/standin.py`, simulated: the trip program compiled from `plc/` behind Modbus RTU at unit 1, with a simulated panel), the battery simulator at unit 2 linked to it with `--plc` (relay 2 is its enable, and it writes the DC current into the PLC's registers, over Modbus TCP, standing in for wires), both on the node's simulated field bus, the node in QEMU writing both heartbeats, the stand-in host, and a gateway relaying its leases to the node. A press of the PLC's reset, through the stand-in's control port, takes the trip to RUNNING and the battery to full output. Then the node gets `kill -9`, and nothing writes either heartbeat. Two checks, from the PLC's and the battery's own lines, so the node doesn't grade itself:

- **The PLC trips on its own (check 8).** STOPPING, with the enable open and the contactor still closed, within 1 s plus two scans of the last beat; then TRIPPED, with both open, on a fresh current reading under 0.5 A or after 2 s, and nothing leaves TRIPPED.
- **The battery stops because the PLC dropped its enable (check 9).** The enable drops before the battery's own heartbeat timeout, the output is already falling by that timeout and reaches 0, and the contactor opens only after the enable has dropped.

Then the latch: the node and the gateway start again, and for 3 s the PLC stays TRIPPED and the battery at 0 W though leases arrive; only a press brings it back. The whole drill runs over JSON lines and then over Sparkplug, through the bench's broker, and each time the host must hear the PLC's state in the site's health. `scripts/ci.sh` runs it after the drill over Sparkplug. It ends like this:

```text
outage-drill: check 8, over JSON lines, the PLC trips on its own: STOPPING 1015 ms after the last beat (bound 1020 ms), TRIPPED 1600 ms later on the current: PASS
outage-drill: check 9, over JSON lines, the battery stops on the PLC's enable: the enable dropped 1293 ms after the last beat, 1388 W at the battery's own 2000 ms, 0 W at 2802 ms, the contactor open at 2904 ms: PASS
outage-drill: latch, over JSON lines: with the node and the gateway back and leases arriving, the PLC stayed TRIPPED and the battery at 0 W until a press, and a press brought it back: PASS
outage-drill: check 8, over Sparkplug, the PLC trips on its own: STOPPING 1017 ms after the last beat (bound 1020 ms), TRIPPED 1510 ms later on the current: PASS
outage-drill: check 9, over Sparkplug, the battery stops on the PLC's enable: the enable dropped 941 ms after the last beat, 732 W at the battery's own 2000 ms, 0 W at 2457 ms, the contactor open at 2457 ms: PASS
outage-drill: latch, over Sparkplug: with the node and the gateway back and leases arriving, the PLC stayed TRIPPED and the battery at 0 W until a press, and a press brought it back: PASS
outage-drill: PASS, in 82 s; the logs are in target/drill-plc
```

The trip's timings here are the stand-in's, on the workstation's clock; on the Opta they're measured on the board ([docs/opta.md](docs/opta.md#the-acceptance-test)).

### Over a bad link

`scripts/outage-drill.sh --netem PROFILE` runs the Sparkplug setup over a bad link: the gateway dials the broker at 127.0.0.1:18885 (`DRILL_NETEM_PORT` to change it), and an nftables table, `inet governor_drill`, forwards that port to the broker's. So the broker and its certificate stay on 127.0.0.1, the host and the watcher keep a clean link, and only the gateway's connection is shaped, both ways. Each profile cuts that connection twice for 13 s, the 10 s bound for the watts plus three samples, by dropping every packet on it at the input hook, packets already on their way included, so the gateway sees silent loss rather than a closed connection:

| Profile | The link | Where it runs |
| --- | --- | --- |
| `flapping` | no shaping, but before each cut the link drops out three times, for 3 s each, 4 s apart | here and in CI |
| `slow` | 300 ms of delay, give or take 200 ms, which also reorders packets | in CI, on a kernel with netem; here it skips |
| `lossy` | 20 ms of delay, 10% of packets reordered, 2% lost and 1% duplicated | the same |

`slow` and `lossy` steer the connection's packets into an htb class on `lo` whose leaf is a netem qdisc: nftables sets each packet's priority to the class, which htb takes without a filter, and everything else on `lo` goes straight through. A lease can arrive late over such a link, and the gateway counts a lease from when it arrives, so the host's send times no longer say when one ran out. The cuts do: nothing reaches the gateway from a cut's start, so check 1 is judged from the cuts. From a cut's start plus the lease's duration and the grace, neither output's magnitude rises, and from its start plus each bound to the cut's end, each output is 0, with at least two samples there for each cut. Check 2 is as above. And one more:

- **The gateway notices a silent link within the cut.** It logs its connection to the broker ending before each cut is over: nothing reaches it, so its [MQTT client](#the-mqtt-client) pings once it has heard nothing for the 5 s keepalive, and gives up when no PINGRESP comes within 2 s.


It needs `nft` (`sudo apt install nftables`) and CAP_NET_ADMIN, so root, or a container started with `--cap-add=NET_ADMIN`, as CI's is; `slow` and `lossy` also need `tc` (`iproute2`) and a kernel with the htb and netem qdiscs. Without them a profile prints `SKIP:` and why, and exits 0, so `scripts/ci.sh` passes as an ordinary user and on a kernel without netem. CI sets `DRILL_NETEM_STRICT=1`, which turns a missing `nft` or CAP_NET_ADMIN into a failure, so a lost capability can't quietly skip the run there; a kernel without netem still skips. The workstation's kernel has htb but not netem, so `slow` and `lossy` haven't run anywhere yet: the next run on GitHub's runner is their first real test, and of CAP_NET_ADMIN in CI's container. Every profile, skipped or not, first writes its ruleset to `netem-rules.nft` and checks it with `nft -c`, which asks the kernel without changing anything: as root where it can, and otherwise in a new user and network namespace (`unshare -rn`), so an ordinary user's run checks it too. It prints the nft version that accepted the ruleset and fails on a rule nft rejects. Each rule that matches `ct original proto-dst` names the protocol first with `meta l4proto tcp`: nftables 1.0.2, Ubuntu 22.04's and so CI's, can't give the port a type without it, though 1.0.9 can, so the drill also fails on such a rule without it, and `scripts/ci.sh` fails when nft could have checked the ruleset and the drill doesn't say it did. Only 1.0.9 has checked the ruleset so far; the next run on GitHub is the test with 1.0.2. The drill refuses to start if its table or a root qdisc on `lo` is already there, and removes both when it ends, however it ends. Its files go in `target/drill-netem-PROFILE`.

```
scripts/outage-drill.sh --netem flapping
```

```
outage-drill: the gateway reaches the broker through 127.0.0.1:18885: dropping out for 3 s three times before each cut
outage-drill: round 1: three drops of 3 s, 4 s apart
outage-drill: round 1: cutting the link for 13.0 s
outage-drill:   the gateway logged the connection ending 6.9 s into the cut, and was at 3000 W again within 4.9 s of the link's return
outage-drill: round 2: three drops of 3 s, 4 s apart
outage-drill: round 2: cutting the link for 13.0 s
outage-drill:   the gateway logged the connection ending 6.7 s into the cut, and was at 3000 W again within 4.9 s of the link's return
outage-drill: check 1, over a bad link, after each cut the output only moves toward 0 W and 0 var: 2 cuts had samples past the 10.0 s bound for W, each last above 0 W at least 2.1 s before it; 2 cuts had samples past the 8.5 s bound for var, each last above 0 var at least 1.6 s before it: PASS
outage-drill: check 2, every sample stored exactly once: the host kept 1 to 84, the store still holds 85, the gateway numbered up to 85, and none was lost: PASS
outage-drill: check 6, the gateway notices a silent link within the cut: it logged the connection ending inside both cuts, at most 6.9 s in: PASS
outage-drill: PASS, in 88 s; the logs are in target/drill-netem-flapping
```

After each cut the drill prints when the gateway logged its connection ending, from the gateway's log, and how soon after the link came back it was at full output again, which takes in the 3 s ramp. The gateway hears from the broker at least every 2 s, the leases, so with nothing heard for its 5 s keepalive it pings, and with no PINGRESP 2 s later it ends the session: about 7 s into a cut. It then connects again every second or two, and is connected within about 1.5 s of the link's return. Before the [MQTT client](#the-mqtt-client) pinged for silence, only TCP's retransmissions told it, as late as 54 s into a 13 s cut, depending on where their backoff fell ([failure modes](docs/failure-modes.md#the-sparkplug-uplink)). The flapping profile's 3 s drops are shorter than the keepalive, so the connection rides them out.

### Bandwidth

The drill also measures how many bytes the link carries, so a site's data plan can be sized, over both links. Over JSON lines, the stand-in host counts every line it reads from a site and every message it writes to one, newline included, as it goes through the socket. Over Sparkplug, it counts each message's topic and payload, as its MQTT client receives or publishes it: the same bytes the gateway's own connection carries for that message, since the broker passes topic and payload on unchanged. Either way it counts them by kind: the site's live records, its replays (over Sparkplug, every record flagged `is_historical`, an outage's backlog among them) and everything else (the birth, records of another stream, and lines that aren't messages), and the host's leases and acknowledgments. Once a second its summary line gives the messages and bytes of each kind since the line before, and the time since the site's birth, so the drill counts leases and acknowledgments as the host sent them rather than the lines that had some. The drill takes the steady figures from 20 s at full output before phase 1, and the replay figure from every replay in the drill. A measurement that's missing a field it needs, in any of the host's lines, fails rather than guessing. What it measured on the workstation, with a sample a second, a lease every 2 s and an acknowledgment a second, from the two runs shown above:

| | JSON lines: bytes | Per site per day | Sparkplug B: bytes | Per site per day |
| --- | --- | --- | --- | --- |
| Up, steady: one record a second | 208 a second | 18.0 MB | 154 a second | 13.3 MB |
| Down, steady: a lease every 2 s and an acknowledgment a second | 128 / 2 + 57 = 121 a second | 10.5 MB | 172 / 2 + 87 = 173 a second | 14.9 MB |
| Up, steady: a health report every 10 s | 146 / 10 = 15 a second | 1.3 MB | 115 / 10 = 12 a second | 1.0 MB |
| Steady, both ways | 344 a second | 29.7 MB | 339 a second | 29.3 MB |
| A replay: each record sent again after an outage (over Sparkplug, each historical record) | 206 per record | 17.8 MB for a day of samples | 168 per record, on average | 14.5 MB for a day of samples |

The table gives what the parts add up to. The drill's own figure for the down rate is over its window, 19 s of the host's summary lines, which holds 9 or 10 leases depending on where the window falls, so over JSON lines it reads about 117 to 124 bytes a second (124 in the run above, with 10; a lease's length moves by a byte with its numbers), and over Sparkplug 167 or 176 (167 in the run above, with 9). The drill's up rate takes in the health reports, two in its window: 223 bytes a second over JSON lines and 165 over Sparkplug in the runs above. Over JSON lines the replayed records are a byte or two shorter than the live ones because they're different samples: many were taken during the outages, at lower outputs and without a lease, and `"replay":true` is a byte shorter than `false`.

Over Sparkplug a record costs about a quarter less, since its eight metrics go by alias, as numbers, with no names. A historical record costs about 15 bytes more than a live record: each of its eight metrics carries `is_historical`, two bytes each, which a live record leaves out, less a byte or so for the smaller numbers of samples taken during an outage. The commands go the other way: a lease is 44 bytes longer than over JSON lines and an acknowledgment 29, because the host names each metric (`Lease/setpoint_w`, `Telemetry/ack_stream` and so on), the acknowledgment carries its stream ID as well as its sequence, and each command carries the time it was sent, which Sparkplug asks for. So Sparkplug is cheaper up and dearer down, and about the same both ways.

These are a floor. The window is in the first half minute after the birth, when sequence numbers have one or two digits. Over a day the record's sequence, the acknowledgment's and the lease's reach five digits, which adds about 3 bytes to each: about 3 bytes a second up and 4.5 down, or 0.26 MB a day up and 0.39 MB down. A stream keeps its sequence across restarts, so at one a second the record's and the acknowledgment's sequences reach six digits after about a day, seven after about 12 days and eight after about four months. The lease's sequence starts over at each start of the gateway, with its new boot nonce, so its digits depend on how long the gateway has run since it last started: at one lease every 2 s, six digits after about 2.3 days and seven after about 23. Each further digit adds a byte to each message that has it, about another third of that. Over Sparkplug the numbers are varints, a byte for each 7 bits: the record's and the acknowledgment's sequence pass 16,384 after about four and a half hours and the lease's after about nine, which adds 2 bytes to each, and the NDATA's own seq takes a second byte from 128 to 255, half the time. That's about 2.5 bytes a second up and 3 down, or 0.22 MB a day up and 0.26 MB down, by the same arithmetic.

So a site that was cut off sends its backlog at about the steady rate's cost per sample: an hour's outage is about 0.75 MB more to send when the link comes back over JSON lines, and about 0.6 MB over Sparkplug, on top of the steady traffic. Either link sends at most 500 records a second, so by that arithmetic (not measured) a day's backlog takes about 3 minutes, at about 100 kB a second over JSON lines and 85 kB a second over Sparkplug. The stream ID is random, up to 20 digits over JSON lines and up to 10 bytes over Sparkplug, and the boot nonce a lease quotes is random too, so a record's, an acknowledgment's and a lease's size, and these figures, move by a byte or so from one drill to the next.

The figures are the payload only. TCP and IP headers and the link's acknowledgments come on top, and how much they add depends on how the kernel groups the writes into segments, which the drill doesn't measure. The JSON-lines link has no TLS. Over Sparkplug, the MQTT framing comes on top too, and here it can be worked out from the MQTT 3.1.1 standard rather than measured: a PUBLISH adds a byte of fixed header, one or two bytes of remaining length and two for the topic's length, plus a two-byte packet identifier at QoS 1, and each QoS 1 message is answered with a four-byte PUBACK. The site publishes its records at QoS 0, and the stand-in host its commands, as Sparkplug says ([docs/sparkplug.md](docs/sparkplug.md#topics)). The figures that follow are the stand-in host's, worked out, not measured: a record carries 5 bytes more, a lease 5 and an acknowledgment 4, with no PUBACKs, so about 5 bytes a second up and 6.5 down, 0.43 MB and 0.56 MB a day. TLS 1.3 adds 22 bytes to each record it sends (a 5-byte header, the inner content type and a 16-byte tag, RFC 8446 section 5.2); how many messages go in one TLS record isn't measured, so at one each it would add about 22 bytes a second up and 33 down, which is more than the framing and the varints together.

In phases 1 to 4 the drill can't see the output while the gateway is down, because the battery is simulated inside the gateway. Phase 5 can, since there the battery is the [battery simulator](#the-battery-simulator), a process of its own. [docs/failure-modes.md](docs/failure-modes.md) lists the failures the gateway handles, how it notices each, what it does and what shows it, and what isn't handled yet.

## The Modbus codec

`governor_modbus` (`crates/modbus`) is Modbus at the byte level, hand-written from the Modbus Application Protocol Specification V1.1b3 and the Modbus over Serial Line Specification V1.02, with no I/O, `no_std` and no allocator, so the node can use it as it is at milestone 5. It has requests and responses for function codes 03 (read holding registers), 06 (write single register) and 16 (write multiple registers), exception responses, Modbus TCP's MBAP header and RTU's framing with CRC-16/MODBUS, and for a reader that counts bytes rather than timing silences, an RTU frame's length from its first bytes. A decoded message borrows its registers from the bytes it came in; encoding writes into a buffer the caller gives.

Malformed input is an error, never a panic: a frame that ends early or runs on, a byte count that disagrees with its quantity or with the bytes after it, a quantity over the specification's limits (125 registers to read, 123 to write), registers past 65535, an MBAP header whose protocol isn't 0 or whose length is wrong, a bad CRC, an unknown function code. Encoding refuses what decoding would. A server answers a request it can't decode with the exception the specification's checks give (illegal function, data address or data value), which `Error::exception` says; a frame too broken to answer gets none. A client checks that a response answers its request.

Its tests encode and decode the specification's examples byte for byte (the read of registers 108 to 110, the writes to registers 2 and 3, an exception), check each limit, and by property tests, that every request and response comes back the same through each framing, that a decoded message encodes to the bytes it came from, that arbitrary bytes never make any decoder panic, and that any one bit flipped in an RTU frame is caught by its CRC. `tests/pymodbus.rs` runs it against pymodbus: the [battery simulator](#the-battery-simulator) answers its reads with every constant of the SunSpec profile and the awkward profile's registers at its own unit, takes its writes by function codes 06 and 16, and answers out-of-range requests with exceptions it decodes, among them a read of 126 registers built by hand, since the codec won't encode one; and pymodbus's framers build the same TCP and RTU frames as the codec for 300 messages of every kind. Those tests need the venv, so `scripts/ci.sh` runs them after it sets the venv up:

```bash
cargo test -p governor_modbus --test pymodbus -- --ignored
```

The node uses it on both its serial links, as the field bus's master and the gateway's slave, and the gateway as the link's master ([above](#the-nodes-link)), over RTU's framing with the line's timing in `governor_modbus::rtu::line`.

## The battery simulator

`sim/battery/battery_sim.py` is a simulated battery that serves its registers over Modbus TCP on a loopback address, or over Modbus RTU, so the gateway or the node can drive a battery that isn't inside itself, and the battery's own protective limit can be tested. It's simulated: an energy store with no losses behind an inverter, with a charge and discharge rating (5 kW), a reactive rating (2.2 kvar either way), a ramp rate (2 kW a second, and the same in var) and a capacity (10 kWh, starting half full), each a command-line option. It runs on Python 3.10 with pymodbus, pinned in `sim/battery/requirements.txt`, in a venv inside the clone:

```bash
python3 -m venv .venv
.venv/bin/pip install -r sim/battery/requirements.txt
.venv/bin/python sim/battery/battery_sim.py --profile profiles/sunspec.json      # on 127.0.0.1:1502
.venv/bin/python sim/battery/battery_sim.py --profile profiles/sunspec.json --rtu-serial /dev/ttyUSB0 --unit 2
.venv/bin/python sim/battery/battery_sim.py --help
```

- **Profiles.** The registers come from a device profile, a JSON file in `profiles/`, so one simulator serves more than one map and the gateway can read the same files. `profiles/sunspec.json` is SunSpec's IEEE 1547-2018 profile: models 1, 701, 704, 713 and 802 from address 40000, with a vendor model of the project's own for the heartbeat and the enable. Every point SunSpec marks mandatory is served or has a fixed value (802's DC voltage, current, charge rating, events and state among them), and its three writable ones (`AlmRst`, `SetOp`, `SetInvState`) take what SunSpec lists and change nothing in the simulation. `profiles/make_sunspec.py` makes it from SunSpec's own model definitions, so every offset, type and scale-factor register is theirs, and `profiles/check_sunspec.py` checks it against the same definitions a second way, written apart from the generator: each point's address, type, size, scale-factor register, access and units, the meaning of each gate value, every mandatory point served or given a value, the models' chain from "SunS" to the end marker, and the older SMDX files' offsets for models 1 and 802 (the 700-series models have none). Its tests run in `scripts/ci.sh` on made-up definitions; the real check needs SunSpec's files, which aren't in this repository, so it's run by hand after a change to the profile or the generator. `profiles/vendor-awkward.json` is a made-up vendor map that's awkward on purpose: 32-bit values low word first, fixed scale factors that differ from SunSpec's, a gap between its two blocks, and setpoint writes refused until a write-enable register holds 0x55AA. [docs/register-map.md](docs/register-map.md#the-battery) has both maps. A profile's types and scale factors bound what it can show, so the simulator refuses to start (exit 2) with a capacity, rating or heartbeat timeout that one of its points can't carry, rather than serve it held at the type's limit: SunSpec's `HbTms` and `WHRtg` stop at 65534 and `W` at 32767.
- **Serving it.** Modbus TCP on 127.0.0.1:1502 is the default, and `--listen` moves it (to a loopback address only). `--rtu-serial PATH` serves Modbus RTU on a serial port, at `--baud` (19200), `--parity` (E) and `--stop-bits` (1), eight data bits, which is the serial line specification's default; `--rtu-tcp ADDRESS` serves the same RTU frames on a loopback TCP port, the way the node's field bus reaches it in QEMU. Either replaces Modbus TCP unless `--listen` is given too, and each can be given more than once. `--unit` sets the unit ID it answers (1 to 247) in place of the profile's. Over RTU it answers its own unit only and stays silent for any other, as a slave on a shared line must, where pymodbus's own server would answer every unit or send an exception.
- **The heartbeat.** The master must change the heartbeat register at least once every timeout (2 s by default). From the moment it hasn't, the battery takes its setpoints as 0, ramps to 0 W and 0 var by itself at its own ramp rate, and clears both setpoints once, at that moment, so a master that comes back starts from 0 W rather than from the setpoint it left. A setpoint written while the heartbeat is lost is kept, and acted on only once a beat revives the battery. Until the first beat, and while the enable register holds 0, the output stays at 0. That's fail-safe behavior, simulated, and it needs nothing from the gateway once the beats stop.
- **Writes** are checked whole before any part is applied: a register that isn't writable is an illegal address, and a 32-bit value written in half, a value the point doesn't take, or a guarded setpoint without the write enable is an illegal value. Each refusal changes nothing.
- **Watching it.** Once a second it prints a status line: the time since it started, the output in W and var, the state of charge, the state (stopped, running or heartbeat_lost), how long after the last beat each output reached 0 once the heartbeat was lost (worked out from the ramp, to the millisecond), and the heartbeat's age.

The battery's logic has no I/O: every call takes the time, so the tests run on a fake clock and nothing in them waits. They cover the ramp, the ratings, the state of charge, each gate, the heartbeat timeout (with random runs that check the output only falls once the beats stop, and reaches 0 in time), both profiles' encodings and their checks, and the server over loopback with pymodbus's client. `scripts/ci.sh` sets up the venv and runs them. The node in QEMU drives it on its simulated field bus ([above](#the-nodes-link)), and the outage drill's [fifth phase](#the-outage-drill) kills the node and watches the simulator's output reach 0 W and 0 var by its own heartbeat timeout, with each profile.

### The core in Python

`crates/core-py` builds `governor_core`, a Python module with the core's `Limits` and `Controller` in it, through PyO3. The bindings hold no logic of their own: every lease check, clamp and ramp is `governor_core`'s, the same code the node runs, and the site's limits and constants (`site_limits()`, `SITE_ISSUER`, `MAX_LEASE_MS`, `PERIOD_MS`) come from `governor_node::site`, which the node is built with. A refused lease raises `governor_core.LeaseRejected` with the core's reason (`wrong_issuer`, `wrong_boot_nonce`, `stale_sequence` or `zero_duration`), and limits that make no sense raise ValueError when they're made. It's built with the stable ABI for CPython 3.10 and later, so one library serves Ubuntu 22.04's Python and newer ones.

```bash
scripts/core-py.sh                       # builds it, and prints target/python
GOVERNOR_CORE_PY=$(scripts/core-py.sh) .venv/bin/python sim/battery/node_site.py --setpoint 3000 --duration 6000
```

`sim/battery/node_site.py` puts that controller in front of the simulated battery, as the node does: it enables the battery once, then every control period (100 ms) runs the battery up to that time, gives the controller its state of charge, writes the output to the setpoint registers and beats the heartbeat. Its command line takes one lease and prints the controller's output and the battery's every 500 ms, so the ramp up, the lapse and the ramp down to 0 W can be watched. It's simulated: a node in Python on a fake clock, with no link and no Modbus between it and the battery.

Its tests run in `scripts/ci.sh` with the battery's, with `GOVERNOR_CORE_PY` set, so a module that won't load fails them; run by hand without the module built, they skip. They check that the site's limits cross the bindings intact, each refusal and its reason, a lease held to the longest the site takes, the battery following a lease at the core's ramp and reaching 0 W after a lapse while its own heartbeat is still alive, the site's limits over a battery rated higher, reactive power giving way to real within the rating, discharging stopped at the floor and charging at the ceiling, the battery's own timeout when the node stops, and, over 200 random runs of leases from the host and from others, late, repeated and from another boot, that without a valid lease the output only moves toward 0. The floor and ceiling tests also show how far past the bound the state of charge goes while the core ramps the output down, on a 300 Wh battery where that's visible: the core moves toward 0 W at its ramp, not at once.

## Sparkplug B

Milestone 4b makes the gateway a Sparkplug B edge node: it publishes its birth, its telemetry and its death to an MQTT broker, and the primary host sends it leases and acknowledgments as commands. `governor_sparkplug` holds the rules that need no socket, the way the core holds the lease rules, so they can be tested on their own; the gateway drives it ([below](#the-gateways-sparkplug-uplink)), and the stand-in host can be its primary host ([below](#the-stand-in-hosts-sparkplug-mode)). Sparkplug became the gateway's default uplink once the outage drill passed over it. The rules come from the Eclipse Sparkplug 3.0.0 specification, and [docs/sparkplug.md](docs/sparkplug.md) sets them out in one place: the topics, birth and death, the session rules, and the lease and acknowledgment metrics, with the specification's conformance points where each rule has one.

- Topics: the site's messages go under `spBv1.0/<group>/<type>/<edge node>`, for NBIRTH, NDATA, NDEATH and NCMD, and the primary host announces itself on `spBv1.0/STATE/<host id>` with a JSON payload, `{"online": true, "timestamp": 1764500000000}`.
- The payload: a protobuf encoder and decoder, written by hand, for the parts of Sparkplug's `Payload` message the site uses: the payload's timestamp, metrics and seq, and each metric's name, alias, timestamp, datatype, `is_historical` and `is_null` flags, and an integer, boolean or string value. Fields it doesn't use are skipped, and input that isn't protobuf is an error, never a panic. `crates/sparkplug/vectors/payloads.txt` holds eleven payloads serialized by Google's protobuf runtime for Python, made by `make_vectors.py` beside it from the published schema, Eclipse Tahu's `sparkplug_b.proto`, compiled with grpcio-tools; a test decodes each one and checks that the crate encodes the same bytes. The schema isn't in this repository: `make_vectors.py --help` says where to get it, and `requirements.txt` beside it pins what it needs, for the venv inside the clone. The tests need neither, only the committed payloads.
- The metrics: the NBIRTH declares each one with its name, alias and datatype, and NDATA sends telemetry by alias. `bdSeq` (Int64); `Node Control/Rebirth` (Boolean), which the host writes true to ask for a new NBIRTH; `Telemetry/Ack` (UInt64), which the host writes with the highest sequence it has stored, and beside it, in the same NCMD, `Telemetry/ack_stream` (UInt64), the stream that sequence counts in, so an ack for another stream deletes nothing; `Site/boot_nonce` (UInt64, always below 2^53, so Ignition's signed 64-bit tags hold it unchanged) and `Site/last_lease_sequence` (UInt32, null before the first lease), which only the NBIRTH carries, and which tell the host what the JSON-lines birth does: the nonce this run's leases must quote, and where to number its leases from; the lease, as six writable metrics with the JSON-lines lease's fields (`Lease/issuer`, `Lease/boot_nonce`, `Lease/sequence`, `Lease/setpoint_w`, `Lease/setpoint_var` and `Lease/duration_ms`); and each telemetry record as eight (`Telemetry/output_w`, `output_var`, `soc_permille`, `lease_w` and `lease_var`, null without a lease, `lost`, `stream` and `sequence`), stamped with the time the sample was taken. The aliases are in `crates/sparkplug/src/metrics.rs`. Everything that reads a payload, the site's NCMDs and the hosts' NBIRTH and NDATA readers alike, finds a metric by one rule (`Metric::refers_to`): by its name if it gives one, and then any alias it gives as well must be that name's; by its alias only if it gives no name. A metric whose name and alias disagree is neither metric, so no reader can take it for one while another takes it for the other. The one exception is the hosts' `bdSeq` reader (`metrics::read_bd_seq`), which goes by the name alone and takes it whatever alias it gives, since a host reads an NDEATH without the NBIRTH's aliases in mind.
- A lease is applied only when all six of its metrics come in one NCMD, each once and each with a good value. Part of a lease is refused whole, never applied in part.

### The Sparkplug session's states

`Session`, in `crates/sparkplug/src/session.rs`, takes events in and hands actions out:

| Phase | Event | Actions | Next phase |
| --- | --- | --- | --- |
| any | about to connect | connect with the will: an NDEATH with the next bdSeq, which then goes up by one | Connecting |
| Connecting | connected, no primary host | subscribe to NCMD, publish the NBIRTH, send everything unacknowledged again | Born |
| Connecting | connected, with a primary host | subscribe to NCMD and the host's STATE | Waiting for the host |
| Waiting for the host | the host's STATE says online | publish the NBIRTH, send everything unacknowledged again | Born |
| Born | a record to send | publish it as NDATA, seq one up | Born |
| Born | an NCMD | apply a whole lease, take an ack, or rebirth: a new NBIRTH with seq 0 | Born |
| Born | the host's STATE says offline | publish the NDEATH, disconnect | Down |
| Born | a shutdown | publish the NDEATH, disconnect | Down |
| Connecting, or waiting | a shutdown | disconnect | Down |
| any | the connection drops | none: the broker publishes the will | Down |

bdSeq and seq both run 0 to 255. The will and the NBIRTH on one connection carry the same bdSeq, so the host can tell which birth a death ends, and a rebirth keeps it. The NBIRTH has seq 0, each NDATA one more, and the NDEATH none. A STATE with an older timestamp than one already seen is ignored. Commands count only while the node is born. Records go up only while it's born, so while the host is offline they stay in the store, and after every NBIRTH everything unacknowledged goes out again, oldest first, flagged `is_historical`, with the timestamps it was taken at.

### The host's side of the session

`Nodes`, in `crates/sparkplug/src/host.rs`, is what a primary host makes of each NBIRTH, NDATA and NDEATH it hears from the nodes in its group:

| The node | Heard | Says | Then |
| --- | --- | --- | --- |
| any | an NBIRTH with a bdSeq, a seq and a boot nonce | born | born, the next seq one above the NBIRTH's |
| born | an NDATA with the next seq | a record, if it holds one | born, the next seq one up |
| born | an NDATA with another seq | ask for a rebirth: out of order | not born, a rebirth asked for |
| not born, nothing asked | an NDATA | ask for a rebirth: not born | not born, a rebirth asked for |
| not born, a rebirth asked for under 5 s ago | an NDATA | nothing | unchanged |
| not born, a rebirth asked for 5 s ago or more | an NDATA | ask for a rebirth again: not born | not born, a rebirth asked for |
| born | an NDEATH with the NBIRTH's bdSeq | dead | not born |
| any | an NDEATH with another bdSeq, or none | nothing | unchanged |

An NBIRTH's seq may be anything from 0 to 255. Sparkplug 3.0 says both that it is 0 (tck-id-topics-nbirth-seq-num) and that it is anything from 0 to 255 (tck-id-payloads-nbirth-seq, tck-id-message-flow-edge-node-birth-publish-nbirth-payload-seq): the host takes the wider reading, and the site always sends 0. Each NDATA after it must be one more, wrapping after 255. The conformance points these rules match are in [docs/sparkplug.md](docs/sparkplug.md#the-session-rules). A message out of that order means something went missing, so the host drops it and writes `Node Control/Rebirth`; the node's unacknowledged records come again after its new NBIRTH, so nothing is lost. After a rebirth request, no other is asked for 5 s, so a node that keeps sending isn't answered once per message; then the next NDATA that still comes unborn asks again, since the stand-in host sends its NCMDs at QoS 0, as Sparkplug says (tck-id-payloads-ncmd-qos), and a request can be lost. The time is the caller's (`Nodes::heard_at`). An NDEATH ends only the birth with its bdSeq, so the will of an older connection, published late, leaves a newer birth alone.

Given the [decoder adapter's node](#the-decoder-adapter-as-an-edge-node) by name (`Nodes::with_input`), the host follows its births, seqs, deaths and rebirth requests by the same table, but reads its NBIRTH as the adapter's (a run nonce and the last step sent, not a boot nonce) and hands each NDATA in order to the step check, `input::Steps`:

| The adapter's node | Heard | Says | Then |
| --- | --- | --- | --- |
| any | an NBIRTH with a bdSeq, a seq and a run nonce | the adapter is born | born, the step check told of the run |
| born | an NDATA with the next seq, holding a step the check takes | a step | born, the step's sequence the last taken |
| born | an NDATA with the next seq, holding a step the check refuses | nothing | born, the next seq one up |
| born | an NDATA with another seq | ask for a rebirth: out of order | not born, a rebirth asked for, the step dropped |

The step after a gap would still be new, but it's dropped with the rest of the message: a step that arrives late is worse than one that never arrives, and the adapter's next NBIRTH says how far it got. The stand-in host starts each new connection to the broker afresh, with a new `Nodes` that knows no node until its next NBIRTH. A step from before still can't be taken twice: the adapter's NBIRTH says the last step it sent, which is at or above every step the host took from that run, and only steps above it are taken.

### The gateway's Sparkplug uplink

`governor_gateway --certs DIR` runs the gateway as an edge node: Sparkplug is its default uplink, and `--uplink json` asks for the JSON-lines link instead. Without either it won't start, and says what to add, so a command line written when JSON lines were the default fails at once rather than waiting on a broker it never meant to use. It connects to the broker (`--broker`, 127.0.0.1:8883 by default) over TLS with `governor_mqtt`, trusting `DIR/ca.crt` and presenting `DIR/<site>.crt` and `DIR/<site>.key`, the files `scripts/make-certs.sh` makes ([below](#the-mqtt-client)). The site's name is its edge node ID, `--group` is its group (`bench` by default), and `--primary-host` names the host whose STATE must say online before the site is born (`host` by default, the stand-in host's certificate name). `crates/gateway/src/sparkplug.rs` does the I/O the session asks for, in order: it registers the NDEATH as the will, subscribes, publishes, hands a whole lease on to the node's link stamped with when it came off the wire, deletes what the host's `Telemetry/Ack` covers, sends everything unacknowledged again after each NBIRTH, and disconnects when the host goes offline. While the site is born it sends the store's records as NDATA, at most 500 a second as on the JSON-lines link; while it isn't, they stay in the store. It connects again 1 to 2 s after a connection ends, and takes the next bdSeq only once the TLS connection is up, since Sparkplug counts bdSeq by MQTT CONNECTs: an attempt that never reaches the broker takes none. The MQTT keepalive is 5 s, so the broker publishes the will of a gateway that died without a word within about 8 s. On Ctrl-C the gateway publishes its NDEATH and disconnects before it exits, for at most 2 s.

There's no acknowledgment timeout as on the JSON-lines link: the host's STATE says whether it's there, and its will says so for it if it dies. A host that hangs with its connection up stops renewing, and the lease lapses.

Its tests run against the bench's broker, started by `scripts/broker.sh` with certificates from `scripts/make-certs.sh` in a temporary directory, with the test playing the primary host: the site is born once the host's STATE says online, its NBIRTH carries the boot nonce, the bdSeq and the last lease the controller took, the store's records follow as NDATA, a lease NCMD reaches the gateway with its watts and vars, the host's ack empties the store, and a stop publishes the NDEATH; an ack for another stream deletes nothing, and the NBIRTH names the store's stream; and when the host goes offline, the site publishes its NDEATH, waits, and is born again under the next bdSeq once the host is back, sending the record nobody acknowledged again as history; a site gone without a word leaves the broker its will, the NDEATH with the birth's bdSeq, which reaches the host at QoS 1 and isn't retained for a host that subscribes later; the site's CONNECT carries the 5 s keepalive, as the broker logs it; a lease is stamped when its NCMD comes off the wire, before a slow delete for an ack ahead of it in the same NCMD; and after attempts the broker turned away before any CONNECT, the first NBIRTH still carries bdSeq 0. The outage drill runs [over Sparkplug](#over-sparkplug) too, with both programs in their Sparkplug modes.

### The stand-in host's Sparkplug mode

`governor_upstream --uplink sparkplug --certs DIR` makes the stand-in host the sites' primary host over the broker, in place of its JSON-lines port. It connects to the broker (`--broker`, 127.0.0.1:8883 by default) over TLS, trusting `DIR/ca.crt` and presenting the certificate named for its ID (`--host-id`, `host` by default), and listens to its group's (`--group`, `bench` by default) NBIRTH, NDATA and NDEATH, and to its own STATE. Its will is its STATE, offline and retained; once subscribed, it publishes its STATE online and retained, with the same timestamp, so a site never takes the will for stale, and publishes it online again whenever it hears an offline STATE in its own name. Its NCMDs go at QoS 0, each with the time it was sent as the payload's timestamp and no datatypes, as Sparkplug says. `crates/sparkplug/src/host.rs` ([above](#the-hosts-side-of-the-session)) says what each site's messages mean, and `sim/upstream/src/sparkplug.rs` acts on it:

- For each site born, it sends leases as NCMD, numbered from just above the NBIRTH's `Site/last_lease_sequence`, on the same schedule as over JSON lines: three times per duration, and at once when a command on its command port changes the setpoints (`--commands` works in both modes). The site's NDEATH, a new NBIRTH, or the host asking the site for one, stops them.
- It keeps each record from NDATA once, by (site, stream, sequence), in the record file if there is one, exactly as over JSON lines, and writes `Telemetry/Ack` once a second with the highest sequence kept, and `Telemetry/ack_stream` with the stream of the site's latest NBIRTH, after syncing the file: while the sync fails, no acknowledgment goes out.
- An NDATA out of order, or from a site it hasn't seen born, gets a `Node Control/Rebirth` request, and a site that stays unborn is asked again every 5 s while its NDATA keep coming.
- With `--input-node ID` (`argus-input`, `governor_input --sparkplug`'s default), it takes the decoder adapter's steps from that node: each step the host's side passes on ([above](#the-hosts-side-of-the-session)) is one command, stepped exactly as a line on the command port is, and every site gets a fresh lease at once. That node is asked for a rebirth by the same rules as a site. Without the option the host takes no steps over the broker, and a node by that name is read as a site whose NBIRTH it can't use. As with `--commands`, the option needs `--setpoint` and `--reactive` within the commands' ranges and the rating, and the two can be given together, stepping the same setpoints.
- On Ctrl-C it publishes its STATE offline and leaves the broker, for at most 2 s, so the sites hear at once. If it dies instead, the broker publishes its will within about 8 s (a 5 s keepalive).

It logs each lease and the once-a-second summary the same way as over JSON lines. Over Sparkplug, the summary's byte counts are each message's topic and payload, without the MQTT and TLS framing around them.

To run the host and a gateway through the bench's broker, each in its own terminal, with certificates in a directory outside the repository:

```
scripts/make-certs.sh /tmp/governor-certs
scripts/broker.sh /tmp/governor-certs
cargo run -p governor_upstream -- --uplink sparkplug --certs /tmp/governor-certs --reactive 1500
cargo run -p governor_gateway -- --certs /tmp/governor-certs
```

Its tests run against the bench's broker with the test playing a site through `governor_sparkplug`'s own session, the way the gateway does: a born site is leased from just above its last lease, with the offer's watts and vars, renewed under the next number, and its records, one of them sent twice, are kept once and acknowledged; a record of another stream within the same birth is neither kept nor acknowledged; a command sends a fresh lease at once; an NDATA that skips a seq brings a rebirth request, the site is born again and leased afresh, and nothing from that NDATA is kept; after the rebirth request, and until the new NBIRTH, the site gets no lease; the host's first packets after the CONNACK, read off an in-memory stream, are its SUBSCRIBE, to the group's nodes and its own STATE, and then its online STATE; its leases and acknowledgments, heard by a listener subscribed at QoS 1, come at QoS 0, each with the time it was sent and no datatypes, and each acknowledgment in the site's stream; an offline STATE published in the host's name brings the host's online STATE again, with its will's timestamp, retained; a stopped host publishes its STATE offline, retained, with its online timestamp, and its site dies; and a host that dies without a word is declared offline by its will, retained at QoS 1, which the site takes and dies. With `--input-node`, the test plays the adapter too, through its own session: each step it fires changes the next lease at once (`real-down` to 2500 W, then `reactive-up` to 550 var); a step whose sequence was taken already, sent again under the next seq, changes nothing while the step after it is taken; the same NDATA delivered twice brings a rebirth request, the adapter's new NBIRTH says step 1 was sent, and the next step is taken once; and a step from an adapter the host never saw born brings a rebirth request, at QoS 0 with the time it was sent, and changes nothing.

`scripts/sparkplug-e2e.sh`, which `scripts/ci.sh` runs, puts the real host and the real gateway through the bench's broker together, each in its Sparkplug mode, with certificates in a temporary directory and the broker on 127.0.0.1:18883, and ends in PASS or FAIL. It checks, from both sides: the site is born, the host hearing an NBIRTH with the boot nonce the gateway drew; a lease arrives, and the gateway reaches 3000 W and 1500 var; telemetry is acknowledged, the host keeping records and the gateway's store draining; `real-down` on the host's command port reaches the site, which follows to 2500 W; the gateway stopped with Ctrl-C exits 0, the host hears its NDEATH and sends no more leases in the next 3 s, and the broker logs a clean disconnect, so the NDEATH was the gateway's own and not its will; the host stopped with Ctrl-C leaves cleanly and exits 0; and the host's record file holds the stream from 1 on, each sequence once. Its logs and the record file stay in `target/sparkplug-e2e`. It takes about 10 s once both programs are built.

### The MQTT client

Sparkplug B 3.0 runs over MQTT 3.1.1, at QoS 0 and 1, with clean sessions. `governor_mqtt` is a client for exactly that, written from the MQTT Version 3.1.1 OASIS Standard the way the Sparkplug codec was written from its schema, rather than taken from a crate: no QoS 2 and no MQTT 5. The packets and the session have no I/O; two features add it, so the gateway and the stand-in host can share it.

- The packets, in `crates/mqtt/src/packet.rs`: CONNECT (a clean session, a will with its topic, message, QoS and retain flag, a user name and password, the keepalive), CONNACK and its return codes, PUBLISH at QoS 0 and 1 with its retain and DUP flags, PUBACK, SUBSCRIBE and SUBACK (with 0x80 for a refused filter), UNSUBSCRIBE and UNSUBACK, PINGREQ, PINGRESP and DISCONNECT, each encoded and decoded. Malformed input is an error, never a panic: a remaining length over four bytes or over the reader's limit (checked before the packet's bytes arrive), a packet shorter or longer than its fields, reserved flag bits set wrongly, a string that isn't UTF-8 or holds U+0000, a wildcard in a PUBLISH's topic or a misplaced one in a filter, QoS 3, and a packet identifier of 0 or missing. QoS 2, in a PUBLISH, a will or a SUBACK, and its three handshake packets, are errors too, since the client never asks for it.
- The session, in `crates/mqtt/src/client.rs`, built the way the core is: the caller hands it the broker's bytes and the time, and writes out the bytes it hands back. It holds each QoS 1 publish until its PUBACK and reports any still waiting when the session ends, acknowledges each incoming QoS 1 message, gives out packet identifiers from 1 to 65,535 skipping those in use, limits how many packets wait at once, sends a PINGREQ when it has sent nothing for the keepalive or heard nothing from the broker for it, and ends the session when a PINGRESP or the CONNACK doesn't come in time. Pinging for silence from the broker goes beyond what 3.1.2.10 asks: the gateway publishes every second, so with only the first rule it never pinged, and a link that drops packets without closing went unnoticed until TCP gave up, which the drill [over a bad link](#over-a-bad-link) showed taking up to 54 s. It won't connect with a PINGRESP timeout that isn't under the keepalive, since waiting that long would leave it quiet for longer than the keepalive (3.1.2.10). A broker that breaks the protocol (anything before the CONNACK, a session present on a clean session, an acknowledgment for nothing waiting, a SUBACK without one result per filter, or a packet only clients send) ends the session too, with the reason.
- The task, in `crates/mqtt/src/connection.rs` (the `tokio` feature): given a stream the caller has opened, it sends the CONNECT and then owns the stream and the session. It writes out what the session queues at once (a write the stream hasn't taken within the PINGRESP timeout ends the session as a lost connection, since meanwhile the task can't read or run its timers), hands on the session's events through a channel, reads the broker's bytes, and runs the session's timers at its next deadline, on the caller's clock, the same one the core gets. Publishing, subscribing and disconnecting go through a handle. One task is one connection: when the session ends, the task shuts the stream down and its last event is the reason, and reconnecting is the caller's. `disconnect` sends a DISCONNECT, so the broker drops the will; dropping every handle closes the connection without one, so the broker publishes the will, as it would if the process had died.
- TLS, in `crates/mqtt/src/tls.rs` (the `tls` feature): rustls with its ring provider, TLS 1.3 only, trusting only the certificate authority in the file it's given, never the system's roots or a bundled list, and presenting the client's certificate and key, all read as PEM. The broker's certificate must come from that authority and name the host the client asked for (a DNS name, or an IP address in its subject alternative names).

The task is tested on a paused clock against a broker played by hand (the keepalive, the CONNACK and PINGRESP timeouts, a dropped stream, a broker that stops reading, a clean disconnect, one whose stream won't shut down, dropped handles), and against a real mosquitto that `crates/mqtt/tests/broker.rs` starts on a free loopback port with `crates/mqtt/tests/mosquitto.conf` (plain MQTT, for the test only): a subscription, publishing and receiving at QoS 0 and 1, a PINGREQ answered, a clean disconnect, and the will published after a dropped connection but not after a DISCONNECT. TLS is tested in `crates/mqtt/tests/tls.rs` against a TLS server in the test that requires a client certificate, with certificates openssl makes in a temporary directory: the handshake works and is TLS 1.3, and a broker certificate from another authority, or for another name, is refused. So is a broker that speaks only TLS 1.2: `openssl s_server -tls1_2` on a free loopback port, which the same test first shows the client takes when it's allowed TLS 1.3.

The bench's broker is mosquitto as your own process, never the system service, with `scada/mosquitto/mosquitto.conf`: on 127.0.0.1 only, TLS 1.3 and up, a client certificate from the project's own authority required, the certificate's common name taken as the user name, and nothing anonymous. The user name decides what a client may publish and receive, through the access list `scada/mosquitto/acl`: every client may publish only its own node's birth, data and death (its user name as the edge node ID, in any group) and receive only the commands sent to that node and the hosts' STATE; `host` and `ignition`, the two primary hosts, may also publish their own STATE and commands to any node, and receive every node's birth, data, death and commands; `watcher`, the drill's, may receive every node's birth, data and death. So no client can command a site or speak as a host unless its certificate is a host's. Mosquitto still lets any client subscribe to anything, but delivers only what the list allows, and drops what a client may not publish (with a PUBACK at QoS 1, as MQTT 3.1.1 has no way to refuse one). `scripts/make-certs.sh DIR [CLIENT...]` makes the authority, the broker's certificate (for 127.0.0.1 and localhost) and one certificate per client (by default `bench-1`, the gateway's default site, and `host`, the stand-in host) in a directory outside the repository: it refuses one inside it, or one that already holds an authority, and makes nothing when it refuses. Keys are EC P-256 and readable only by you. The authority's key is made in a directory of its own, signs the certificates and is deleted, so it's never where the broker, or compose's, can read it, and a set can't grow: a new client means a new set, with every client named. `scripts/broker.sh` refuses a directory that still holds a `ca.key` from an older set. `scripts/broker.sh DIR [PORT]` fills in the config, copies the access list beside it, and runs mosquitto on it, on 8883 by default. It refuses a DIR whose path holds `&`, `|`, `\` or a newline, which the filled-in config can't carry (a space is fine). Started as root, as everything is in CI's container, mosquitto would switch to its own mosquitto user, who can't read the broker's key, so the config has it run as the owner of DIR instead (root, if root made the certificates); started as anyone else, it runs as you:

```
scripts/make-certs.sh ~/governor-certs
scripts/broker.sh ~/governor-certs
```

`crates/mqtt/tests/bench_broker.rs` runs both scripts, with certificates in a temporary directory and the broker on a free loopback port: a client with a certificate from the authority connects, its messages go through, and the broker logs the certificate's name as the user; eleven messages the access list must refuse never reach a subscriber (among them the decoder adapter's NCMD to a site and its STATE as `host`, Ignition's STATE as `host`, a site's data and death in another node's name, a site's or the watcher's commands, and a site reading another node's commands or data), each shown by a message that may pass reaching the subscriber first, and a refused retained STATE isn't kept for a later one; a client with a certificate from another authority, one with none, and plain MQTT without TLS are all refused, and after each refusal the broker is still running and takes a client with a good certificate, so a broker that died can't pass for one that refused. It also checks the scripts' refusals, the keys' permissions, that the authority's key is left nowhere (neither in DIR nor in TMPDIR), that each certificate is the authority's and carries its name, that only the authority's may sign certificates (CA:TRUE) while the broker's and every client's are CA:FALSE, with the key usage and extended key usage of a server and of a client, and that the broker runs as the owner of the certificates, and, when the tests run as root, as their owner when that's another user. The gateway's Sparkplug uplink and the stand-in host's Sparkplug mode use it in their tests ([above](#the-gateways-sparkplug-uplink)).

| Phase | What happens | What the client does | Next phase |
| --- | --- | --- | --- |
| Down | connect | send a CONNECT, clean session, with the will | Waiting for the CONNACK |
| Waiting for the CONNACK | the CONNACK accepts, with no session present | report it connected | Connected |
| Waiting for the CONNACK | the CONNACK refuses | report the return code | Down |
| Waiting for the CONNACK | another packet, a session present, or nothing within the timeout | report why | Down |
| Connected | a publish at QoS 1 | send it with a packet identifier, and hold it until its PUBACK | Connected |
| Connected | a PUBACK, SUBACK or UNSUBACK | report it | Connected |
| Connected | a message | hand it on, after a PUBACK if it's QoS 1 | Connected |
| Connected | nothing sent, or nothing heard, for the keepalive | send a PINGREQ | Connected |
| Connected | no PINGRESP within its timeout | report it | Down |
| Connected | disconnect | send a DISCONNECT | Down |
| any but Down | the connection drops, or bytes come that aren't a packet | report why | Down |

Whenever the session goes down, each QoS 1 publish still waiting for its PUBACK is reported undelivered before the end is. With clean sessions the broker keeps nothing for the next connection, so the client resends nothing and subscribes to nothing by itself: what to do with an undelivered message, and subscribing again after each connection, are the caller's. For the site, the outbox already keeps every record until the host acknowledges it, and the Sparkplug session subscribes on every connection.

### The decoder adapter as an edge node

With a Sparkplug host as the primary host, the decoder adapter's commands can't go to the stand-in host's command port: they have to reach the host the way the site does. So the adapter becomes an edge node of its own, `argus-input`, and each command it fires is one NDATA, which the host turns into a step of the setpoints it holds. The site still sees nothing but leases. `crates/sparkplug/src/input.rs` has this node's metrics and payloads, and the host's check; `crates/sparkplug/src/adapter.rs` has the node's session, and `governor_input --sparkplug` runs it (`crates/input/src/sparkplug.rs`). The stand-in host takes the node's steps in its Sparkplug mode with `--input-node argus-input` ([its host's side](#the-hosts-side-of-the-session), and [the option](#the-stand-in-hosts-sparkplug-mode)); [docs/argus-input.md](docs/argus-input.md#over-sparkplug) has the bench run that way.

- The metrics: `bdSeq` and `Node Control/Rebirth`, as the site has them; `Input/run_nonce` (UInt64), drawn fresh each time the adapter starts; `Input/command` (String), the command's name, null in the NBIRTH; and `Input/sequence` (UInt64), the command's number in this run, which the NBIRTH holds as the last one sent (null before the first). Each NDATA carries the three `Input/` metrics by alias. Its NDEATH is the same as the site's, `bdSeq` alone.
- The host takes a step only from a born node, only from the run its latest NBIRTH announced, and only with a sequence above the last one it took from that run. A repeated or older sequence, a step from another run, and a step from a node that isn't born all change nothing. An NDEATH ends the birth only if it carries the birth's `bdSeq`, so a will from an older connection, published late, doesn't. A rebirth of the same run keeps the last sequence taken; a new run starts from what its birth says. The birth's last sequence covers a host that restarted: anything sent before the birth counts as taken, since a step that arrives late is worse than one that never arrives.
- The command's name is the stand-in host's (`real-up`, `real-down`, `reactive-up`, `reactive-down`). The check only asks that it be there and at most 32 bytes; the host refuses a name it doesn't know, as its command port does.
- The node's session follows the site's rules for bdSeq, seq, the will, waiting for the primary host's STATE, rebirth and a clean shutdown, with each command fired in place of a record, and nothing kept for later. A command fired while the node isn't born is dropped and reported, never queued, since a late step is worse than a missed one. The run's sequence counts only the steps sent, from 1, so the next NBIRTH's last sequence is the last step that went out. The host may write only `Node Control/Rebirth`; anything else in an NCMD is refused.

The node's session ([`adapter.rs`](crates/sparkplug/src/adapter.rs)):

| Phase | Event | What the node does | Next phase |
| --- | --- | --- | --- |
| any | about to connect | registers its NDEATH, with the next bdSeq, as the will | Connecting |
| Connecting | connected, no primary host | subscribes to its NCMD, publishes its NBIRTH (seq 0) | Born |
| Connecting | connected, a primary host | subscribes to its NCMD and the host's STATE | Waiting for the host |
| Waiting for the host | the host's STATE says online | publishes its NBIRTH | Born |
| Born | the filter fires a command | publishes it as NDATA, seq one up, with the run's next sequence | Born |
| not born | the filter fires a command | drops it, and the sequence doesn't move | unchanged |
| Born | an NCMD asking for a rebirth | publishes a new NBIRTH, seq 0, the same bdSeq | Born |
| Born | the host's STATE says offline, or the adapter stops | publishes its NDEATH, disconnects | Down |
| Connecting or Waiting | the adapter stops | disconnects | Down |
| any | the connection drops | nothing: the broker publishes the will | Down |

`governor_input --sparkplug` is the adapter as this node. It reads stdin and runs the filter as in its other modes, and hands each command fired to the node's session, which publishes it if the node is born and drops it otherwise. Either way the outcome goes to stderr (`bin 19: real-up: sent as step 1`, or `bin 49: real-up not sent while the node isn't born ...`), and the summary counts the dropped ones as not sent. Connecting, the pause before connecting again, and the connection itself all answer a command at once, so none waits on the network and turns into a late step. The run nonce is drawn from the OS at each start, kept to 53 bits like the gateway's boot nonce. The end of stdin or Ctrl-C publishes the NDEATH and disconnects. Its options read like the gateway's: `--broker` (default 127.0.0.1:8883), `--certs DIR` (required: `ca.crt` and the node's `NODE.crt` and `NODE.key`, which `scripts/make-certs.sh DIR argus-input` makes), `--group` (default bench), `--node` (default argus-input) and `--primary-host` (default host). Tests against the bench's broker, with the test playing the host, show the birth, each command as the next step, commands dropped before the host is online, after it goes offline (with the next birth saying the last step sent) and once the connection drops while the node is born, a rebirth, the NDEATH at the end of the input and on an interrupt, a command answered within half a second while the broker leaves the node's TLS handshake hanging, and bdSeq 0 on the first NBIRTH after attempts that never sent a CONNECT.

### Ignition

`scada/` has Ignition Maker Edition, with Cirrus Link's MQTT Engine, as the primary host in the stand-in host's place, brought up by hand: a compose file for Ignition and the broker, both on 127.0.0.1 only, with the license key, the activation token and the admin password kept in files git ignores; the Jython for the lease timer and the step handler; and a project export, written by hand, with the tags, a Perspective view with the four step buttons and the lease state, and alarms for state of charge, a lapsed lease and the PLC's trip. The step handler copies the stand-in host's [stepping rules](#commands-to-the-host), and `scada/scripts/step-cases.txt` is the table of cases it's checked against: a test in `governor_upstream` holds the stand-in host's rules and their property test's model to every case, and the copy can run against the same table from Ignition's Script Console. `scripts/ci.sh` runs the Jython's own tests on Python 3, so the copy can't drift from the table unnoticed. [docs/ignition.md](docs/ignition.md) has the bring-up, step by step.

## DNP3

`governor_gateway --uplink dnp3` makes the site a DNP3 outstation to a SCADA master, in place of Sparkplug, for telemetry only. The protocol is `governor_dnp3` (`crates/dnp3`), written by hand from public descriptions of IEEE 1815, since the dependency policy bans the `dnp3` crate: the link layer and its CRC, the transport function, the application layer, and the outstation's behavior, `no_std`, with no allocator and no I/O, so the node could run it too. `crates/gateway/src/dnp3.rs` is the thin layer around it: octets in from a TCP connection or a serial port, frames out, the store's records in as events, and records deleted from the store once the master has confirmed every event they made. [docs/dnp3.md](docs/dnp3.md) has the points, the classes, the options and what's checked.

- Each record is five class 2 events, one per analog input, with the record's time, and goes out in one response or not at all, so a confirmation releases whole records. The lease's state is a class 1 binary input and the store's loss count a class 3 counter, with IIN2.3 set when it grows.
- `--dnp3 dial:ADDRESS` connects out to the master, as the site opens every other connection; `listen:ADDRESS` waits on loopback only, for a tunnel; a device path runs it on a serial port of the gateway's host, 8N1 at 19200 baud by default.
- No lease comes over DNP3, so with this uplink the node holds the battery at 0 W.

### The outstation's unsolicited responses

`Outstation`, in `crates/dnp3/src/outstation.rs`, with the time passed in:

| State | Event | Does | Next |
| --- | --- | --- | --- |
| Starting | the outstation's first poll | sends the null response with the restart indication, asking for a confirmation | Waiting |
| Waiting | the master confirms, with the response's sequence number | deletes the events the response carried, and clears IIN2.3 if it reported the latest overflow | Free |
| Waiting | a confirmation with another sequence number | nothing | Waiting |
| Waiting | 5 s with no confirmation | sends the same response again, same sequence number | Waiting |
| Free | enough events, or one old enough, in a class the master has enabled, with no solicited response waiting for its confirmation | sends a response with them, each marked as carried by it | Waiting |
| Free | nothing triggers | nothing | Free |

Each event in the buffer (`crates/dnp3/src/events.rs`) is free, or carried by the solicited or the unsolicited response waiting for its confirmation. A confirmation deletes what its response carried; a timeout, or a new request before a solicited response's confirmation, frees them again for a later response. Within a class nothing passes an event still carried, so records arrive in order. The outstation outlives connections: a new one gets a new link layer (`Channel`), and the buffer and these states go on.

## The decoder input

The Argus decoder's four reach directions, decoded from replayed neural recordings, become the four [step commands](#commands-to-the-host) to the primary host: up and down are `real-up` and `real-down`, and right and left are `reactive-up` and `reactive-down`. A front end, `decoder/front_end.py`, runs the decoder's saved model on the Argus receiver's frames and writes one line per 50 ms bin. The adapter, `governor_input`, feeds those lines to the filter, `governor_intent`, and sends each command the filter fires to the host's command port. The filter fires only when one class is the most probable in 15 of the last 20 bins, its mean probability over them, with the decoder's priors divided out, is 0.5 or more, 100 bins (5 s) have passed since the last command, and the input isn't stale. Bad input never fires a command. Those defaults come from a sweep of the filter, through the adapter, over the decoder's cross-validated output on the recorded session (`decoder/cv_probabilities.py` and `decoder/sweep.py`). Nothing reaches the gateway but leases, so every protective limit stays in force.

It's a bench demonstration on replayed macaque data, not a medical or assistive device. [docs/argus-input.md](docs/argus-input.md) has the rest: the commands and where they come from, the filter and its parameters, the adapter's line format, the front end, the sweep's table and the rule that picked the defaults, what it isn't, and the bench run, terminal by terminal.

## Hardware inventory

After the bare-metal greeting, the loader prints what the machine says about itself, one subject per line, so the box's first boot can be compared line by line with a run in QEMU. The code is in `governor_platform::inventory`, where the kernel can use it too.

| Line | Comes from | In QEMU | On the box |
| --- | --- | --- | --- |
| `cpu` | CPUID leaves 0, 1 and 0x80000002 to 0x80000004 | `GenuineIntel, family 6, model 0x5f, stepping 1: Intel Atom Processor (Denverton)` | `GenuineIntel, family 6, model 0x5c, stepping 9: Intel(R) Atom(TM) Processor E3940 @ 1.60GHz` |
| `hypervisor` | CPUID leaf 0x40000000, when leaf 1 says there is one | `KVMKVMKVM` under KVM, `TCGTCGTCGTCG` under TCG | `none` |
| `has`, `lacks` | CPUID leaves 1, 7, 0x80000001 and 0x80000007 | the model's flags, minus what the accelerator can't provide | `sse4.2 popcnt movbe aes sha rdrand rdseed x2apic tsc-deadline invariant-tsc`; it lacks `avx avx2 fma bmi1 bmi2 lzcnt` |
| `tsc` | CPUID leaf 0x15 | all zeros under TCG | `CPUID 0x15: crystal 19200000 Hz, ratio 249/3, so 1593600000 Hz`, the 1593.6 MHz Linux detects too |
| `memory` | the memory map ExitBootServices returns | 8191 MiB of RAM, ending at 0x280000000 | `8018 MiB of RAM, 8014 MiB free (6143 MiB above 4 GiB), RAM ends at 0x280000000, 38 map entries`: the same top of RAM as QEMU's |
| `acpi` | the UEFI configuration table | the RSDP's address | `RSDP at 0x79cb6000`, which depends on the boot (below) |
| `com ports` | the scratch register test at 0x3F8, 0x2F8, 0x3E8 and 0x2E8 | `0x3f8` only | all four: `0x3f8 yes, 0x2f8 yes, 0x3e8 yes, 0x2e8 yes` |

Under TCG, QEMU drops the model's tsc-deadline and x2apic flags, and QEMU 6.2 also sha and rdseed. Under KVM, a flag is missing only if KVM can't provide it on your CPU, and QEMU warns about that at startup. With this model, neither accelerator reports an invariant TSC.

On the box, Linux reads the same values as the loader on every line they share ([docs/inventory/box-linux.txt](docs/inventory/box-linux.txt), from an Ubuntu 22.04 live session), except the RSDP's address, which depends on the boot. The live session, started with both sticks plugged in, found the RSDP at 0x79cb8000. Ubuntu on the box's SSD, started with the same devices as the loader's run, found it at 0x79cb6000, where the loader did. Linux sorts memory its own way, 8010 MiB of System RAM and 4 MiB of ACPI memory, but RAM ends at 0x280000000 for it too.

The ACPI and PCI lines, as they print in QEMU:

| Line | Comes from | In QEMU |
| --- | --- | --- |
| `acpi tables` | the XSDT (or the RSDT, on ACPI 1.0) and each table it lists, with every checksum | `APIC FACP HPET MCFG WAET, checksums good` |
| `local apic`, `ioapic`, `irq overrides` | the MADT: the local APIC's address, each enabled CPU's APIC ID, each IOAPIC's address and first GSI, and the interrupt source overrides with their trigger and polarity | APIC IDs 0 to 3, the IOAPIC at 0xfec00000, IRQ 0 to GSI 2, and 5, 9, 10 and 11 level-triggered |
| `hpet` | the HPET table's base address | `at 0xfed00000` |
| `ecam` | the MCFG's regions: where PCI configuration space is memory-mapped | `at 0xb0000000, segment 0, buses 0 to 255` |
| `pm timer` | the FADT's PM timer block and its width | `port 0x608, 24 bits` |
| `tpm2` | the TPM2 table's start method | `no table` |
| `wdat` | whether there is a WDAT, the firmware's watchdog description | `no table` |
| `pci` | a scan of every bus the MCFG gives, through ECAM: each function's IDs, class and BARs, with each BAR's size found by writing ones to it with decoding off, then putting it back | 4 functions, `no I210` |

The ACPI lines read the tables through a small accessor for physical memory, which the loader can use because the firmware's page tables map memory one to one; it refuses addresses beyond what CPUID says the CPU can address. Each table's length is checked against its header before anything in it is read, and an entry that runs past its table ends the list with a note, so a broken table prints a line rather than stopping the loader.

The PCI scan writes to configuration space only to size BARs: it turns off the function's memory and I/O decoding (not a host bridge's, which would cut off the CPU), writes all ones to each BAR, reads back the size, and puts the BAR and the command register back as they were. It reads functions 1 to 7 only when function 0 says it has them. CI checks it behind two PCIe root ports, with a virtio device's 64-bit BAR on one and an e1000e on the other, as the box's I210s sit behind root ports.

Free memory includes what boot services used, the firmware's stack among it, which the loader still runs on. The scratch register test reads and writes only register 7 of each UART, which no driver uses, so COM1 keeps working while the loader prints through it.

`scripts/inventory.sh` takes the inventory out of a console log, without the firmware's terminal escape sequences, so two runs compare with diff. `docs/inventory/qemu-tcg.txt` is the inventory under TCG with Ubuntu 22.04's QEMU 6.2, to compare the box's with, and `docs/inventory/box.txt` is the box's own, from its first boot. `scripts/linux-report.sh` prints what Linux sees on the same machine; its closing block has every inventory line but `memory` in the inventory's format, so the loader and Linux can be checked against each other line by line. Its ACPI lines decode the tables Linux copies to `/sys/firmware/acpi/tables` with the same layouts as the loader, and tests hold the two to the same output on built tables and on random bytes; above them it prints Linux's own view (the CPUs' APIC IDs, the IOAPIC, HPET and ECAM in `/proc/iomem`, the PM timer in `/proc/ioports`, and the overrides in the kernel log) to compare by eye. Its `pci` lines come from Linux's own scan in sysfs, so they are an independent check of the loader's. Linux never checks the RSDP's checksum, so that one is the loader's alone. `docs/inventory/box-linux.txt` is its report from the box, from before the ACPI and PCI lines existed, like `docs/inventory/box.txt`.

## On the box

Firmware keys: DEL opens setup, F11 the boot menu, F12 a PXE boot.

1. In setup, confirm the CPU is an Atom x5-E3940 and 8 GB is detected, and write down the BIOS version and what setup reports about the TPM.
2. Set: boot mode UEFI; Secure Boot off, for development; console redirection on COM1, the connector labeled COM4, at 115200 8N1; COM1 in RS-232 mode at 3F8h/IRQ4; the watchdog off.
3. Plug in a USB stick that is already FAT32-formatted, let the desktop mount it, and copy the hardware image onto it, with `scripts/linux-report.sh` beside it for step 6:

   ```bash
   cargo xtask usb /media/$USER/<stick>
   ```

   It builds the release image, then copies `EFI/BOOT/BOOTX64.EFI`, with the kernel inside it, and `linux-report.sh` onto the stick and flushes them. It refuses a path that isn't a mount point, a filesystem that isn't vfat, a read-only mount, and this machine's own ESP (`/boot/efi`, `/efi`, `/boot`, or the same partition mounted elsewhere). Nothing in this repo formats a stick or writes to a block device. Unmount the stick from the file manager before you pull it.

4. With the null-modem cable in the connector labeled COM4, open the console on the dev box: `cargo xtask console`. It finds the adapter in `/dev/serial/by-id/`, never by a ttyUSB number, which changes from boot to boot, and opens it at 115200 8N1 with picocom, or tio if there is no picocom, logging to a new `console-<date>-<time>.log` here (`--log FILE` names it, and it refuses one that exists). With more than one adapter, give `--adapter` part of the right one's name. picocom doesn't echo what you type, and Ctrl-A then Ctrl-X quits it; in tio it's Ctrl-T then Q. If the port is permission-denied, it says to run `sudo usermod -aG dialout "$USER"` and log in again.
5. Boot the stick from the F11 menu. With console redirection on, the firmware sends its console output to HDMI and to the serial terminal, so the first greeting shows on both. The second goes to the first serial port the firmware lists, normally COM1; if it's missing, it went out another COM port. Everything after ExitBootServices shows on serial only. At the end the loader halts, and the box sits with the output on the terminal until you power it off. Then compare its inventory with QEMU's: `scripts/inventory.sh console-<date>-<time>.log | diff docs/inventory/qemu-tcg.txt -`, or with the first boot's: `scripts/inventory.sh console-<date>-<time>.log | diff docs/inventory/box.txt -`, where the memory line and the RSDP's address may differ, with what's plugged in, and the ACPI and PCI lines are new since the first boot.
6. For Linux's view of the same machine, boot an Ubuntu 22.04 live session from another stick, with the hardware image's stick plugged in too, and run the script step 3 put on it: `sudo bash /media/ubuntu/<stick>/linux-report.sh | tee /media/ubuntu/<stick>/linux-report.txt`.
7. Plug a cable into each I210 port and check for link. Linux calls the left jack eno1 and the right one eno2.

### The node's image

The hardware image runs the node when it's built with the node's configuration: `node-config` writes the file, and `GOVERNOR_NODE_CONFIG` names it to the build, which embeds it (the QEMU image takes its configuration from fw_cfg instead, so a drill can change it without a build). Without one, the image boots, says hello and halts, as in the steps above.

```bash
cargo run -p governor_node --features json --bin node-config -- --out target/node.bin --field 19200,8E1 --plc 1 --battery 2:profiles/sunspec.json
GOVERNOR_NODE_CONFIG=target/node.bin cargo xtask build --release      # or: cargo xtask usb /media/$USER/<stick>
```

### The watchdog

**Built, checked in QEMU under TCG.** A node that hangs is reset by a hardware watchdog, so it starts again instead of sitting with its heartbeats stopped until someone notices. Its outputs don't wait for that: the PLC and the battery go to 0 by themselves within their own timeouts (drill 2), and the watchdog brings the node back.

The node arms one once it runs, the first it finds of:

- **The Super I/O's**, an NCT6106D at 0x2E or 0x4E, by its chip ID: watchdog 1, in seconds, with the keyboard and mouse kept from resetting it. The board's JWD1 jumper connects it to the reset line (`crates/platform/src/superio.rs`).
- **The firmware's**, described in a WDAT, Microsoft's Watchdog Action Table: the table's instructions for setting the countdown, starting, reloading and reading the status, run as written, with the table checked first (`crates/platform/src/wdat.rs`).

With neither, the node runs unwatched, and its boot line says so: `No watchdog, so nothing resets a node that hangs: ...`. A KVM guest is one of those, since the host keeps the Super I/O.

The countdown is 8 s. Only the control step, in the local APIC timer's interrupt, feeds it, once a second, and only while the node's tasks have run within the last 3 s, which the status task marks each second. So a task that never yields stops the feeding as surely as a loop with interrupts masked, where the step doesn't run at all. The rules are in `governor_node::watchdog`, with no I/O:

| The control step finds | It |
| --- | --- |
| the tasks silent for more than 3 s, counted from arming until they first run | stops feeding: the watchdog runs out and resets the machine |
| less than 1 s since it last fed | waits |
| otherwise | feeds |

The boot line says which watchdog, its countdown and whether it fired before the last reset, and the status line carries `watchdog_fed_ms` (how long ago it was fed, or -1 unwatched), `watchdog_failed` (feeds that failed) and `nmis`. A watchdog may raise an NMI at its first timeout and reset at its second, as the chipset's TCO does, so the node takes NMIs once a watchdog is armed and counts them.

`scripts/watchdog-check.sh`, run by `scripts/ci.sh`, checks it on QEMU's q35, whose ICH9 has a TCO watchdog and no table for it: the script hands the firmware a WDAT for the TCO and boots the QEMU image under TCG. Healthy, the node is fed within a second for 20 s, the TCO never times out, and an NMI sent from QEMU's monitor is counted while the node carries on. With the stall drill (`opt/governor/stall` in fw_cfg, `tasks:5` or `masked:5`), the node hangs 5 s after its tasks start, the TCO times out twice, and the second timeout resets the machine, which QEMU's trace of the TCO and `-no-reboot` show. The hardware image built for the bench check below goes through the same reset.

The box's own watchdog is in its NCT6106D, whose datasheet isn't public, with JWD1 setting what it does when it fires. Its check is a bench build that hangs its node on purpose, which says so on COM1 at boot, and is never one to leave on the box:

```bash
cargo run -p governor_node --features json --bin node-config -- --out target/node.bin --field 19200,8E1 --plc 1 --battery 2:profiles/sunspec.json
GOVERNOR_NODE_CONFIG=target/node.bin GOVERNOR_STALL=tasks:60 cargo xtask usb /media/$USER/<stick>
```

With the board's own watchdog off in setup (step 2 above) and JWD1 on its reset setting, the boot line should name the Super I/O's watchdog, the status line should show `watchdog_fed_ms` under 1500 for the first minute, and the box should reset 9 to 11 s after `Stall drill: hanging the node now` (the 3 s grace, counted from the status task's last mark up to a second before the hang, then the 8 s countdown from the last feed), then boot and hang again. `masked:60` is the other hang, where the feeding stops at once and the reset comes 7 to 8 s after the line. Build the stick again without GOVERNOR_STALL afterwards.

### The KVM option

**Built, checked in QEMU under TCG.** The box can also run the node as a KVM guest on its own Ubuntu, on the M.2 SSD, beside the gateway. The bare metal stays the main configuration; the guest is a fallback if the node misbehaves there, and a way to run the node's image on the box with Linux's tools around it. It costs what the main configuration avoids: Ubuntu under the node, and RTU's timing at one remove (below).

`deploy/node-kvm.sh` starts the guest and `deploy/governor-node.service` runs it under systemd as the user `governor-node`, with nothing but `/dev/kvm`, the serial ports and VFIO's devices, and loopback only. The guest is the hardware image built as [above](#the-nodes-image), its ESP read-only behind a throwaway overlay, and it gets:

- the CPU model `Denverton-v2` with the invariant TSC added (`NODE_CPU_FLAGS`, `+feature` or `-feature` words only), never `host` or `max`;
- one vCPU and 1 GiB: the node runs on the boot CPU alone;
- COM1 on the script's output, so the node's status line goes to the journal;
- COM2, the field bus, and COM3, the gateway's link, at the box's own addresses and IRQs (0x2F8 on IRQ 3, 0x3E8 on IRQ 7), each passed through from one of the host's serial ports (`NODE_COM2`, `/dev/ttyS1` by default, and `NODE_COM3`, `/dev/ttyS2`), so the guest's line settings (19200 8E1) reach the real UART. With the gateway on the same box, COM3 can be a loopback socket instead (`NODE_COM3=listen:127.0.0.1:1511`, and the gateway's `--node tcp:127.0.0.1:1511`), with no cable;
- with `NODE_NIC` set to its PCI address, the box's second I210, the field network, passed through with VFIO once `prepare` has checked its IOMMU group ([docs/nic.md](docs/nic.md#the-kvm-option)). Nothing in the node uses it until Modbus TCP is built.

```bash
sudo install -d /opt/governor/node /opt/governor/deploy /etc/governor
sudo cp -r target/boot/hardware/release/esp /opt/governor/node/
sudo install -m 755 deploy/node-kvm.sh /opt/governor/deploy/
sudo install -m 644 deploy/governor.sysusers.conf /etc/sysusers.d/governor.conf && sudo systemd-sysusers
printf 'NODE_COM2=/dev/ttyS1\nNODE_COM3=listen:127.0.0.1:1511\n' | sudo tee /etc/governor/node.env
sudo install -m 644 deploy/governor-node.service /etc/systemd/system/ && sudo systemctl enable --now governor-node
NODE_ESP=/opt/governor/node/esp deploy/node-kvm.sh print      # the QEMU command line, without starting it
```

Which `/dev/ttyS` is which port is Linux's to say: `sudo dmesg | grep ttyS` lists each with its address, and COM2 is the one at 0x2f8 and COM3 the one at 0x3e8. Nothing else on the host may hold them (no getty), and COM2's RS-485 mode is still set in the firmware. A reset or power-off of the guest ends QEMU and systemd starts it again. A panic halts the guest, which systemd doesn't see: the node's heartbeats stop, the PLC trips and the battery ramps to 0 W by itself, as in [drill 2](#drill-2-the-plc-trips-on-its-own), until the unit is restarted. The Super I/O's watchdog belongs to the host here, not the guest.

What passthrough does to RTU's timing, worked out from how QEMU and Linux's serial driver behave:

- **Sending.** QEMU's emulated 16550 hands each byte to the host's port as the guest writes it, and the host's UART sends them back to back, so frames still leave whole. But the transmitter-empty bit the guest reads says QEMU took the byte, not that it left the wire. The node's reply timeout on the field bus starts up to a request's wire time early (about 10 ms for a 17-byte write at 19200 baud, out of 50), and RTS direction control can't work: released at transmitter-empty, it would cut off what's still in the host's buffer. Use the port's automatic direction, the default (`--field 19200,8E1`, without `,rts`).
- **Receiving.** The node times RTU's silences from when bytes reach the guest, which is when the host's UART interrupts and QEMU passes them on. A 16550 interrupts at 8 or 14 bytes by default, so a long frame would arrive in pieces with false silences between them, and a silence over 1.5 characters inside a frame drops it. `node-kvm.sh prepare`, which the unit runs as root first, sets each passed-through port's receive FIFO to interrupt at every byte (`/sys/class/tty/ttySN/rx_trig_bytes`). What's left is the host's interrupt and scheduling latency, which has to stay under 1.5 characters (860 us at 19200 baud). A dropped frame costs a retry on the field bus, or a relayed lease the gateway settles from the telemetry; the CRC still guards every frame, so it never costs a wrong value.
- **The control step.** It runs from the guest's local APIC timer, which KVM emulates; a host that deschedules the vCPU delays it. A drop-in can pin the guest to a core with `CPUAffinity=`.

To measure it on the box: an hour at the field bus's settings, comparing the status line's `link_dropped`, `field_dropped` and `widest_step_ms` with the bare-metal node's. `scripts/node-kvm-check.sh`, which `scripts/ci.sh` runs, checks the script without KVM: what it refuses, the command line it prints, `prepare` against a stand-in for sysfs, the NIC's checks and its hand-over to vfio-pci there, and a boot under TCG of the hardware image with a node configuration, through `node-kvm.sh run --tcg`, with a gateway hearing the node on COM3.

## How it boots

1. QEMU starts OVMF from the read-only code flash. OVMF keeps its settings in the separate, writable variable flash. On the box, the AMI firmware does the same from its own flash.
2. With a fresh variable store, OVMF's boot manager creates an entry for each device. For a disk with no boot entry of its own, it loads the fallback path `\EFI\BOOT\BOOTX64.EFI`. QEMU presents the `esp` directory as that disk; with `--netboot` there is no disk, and the PXE entry fetches the same file over TFTP ([docs/netboot.md](docs/netboot.md)). The loader carries the kernel inside its own image, so that one file is the whole image.
3. The firmware loads the PE image and calls its entry point with the image handle and the system table. The uefi crate's `#[entry]` stores both, and `main` runs with boot services (console, protocols, memory allocation) available.
4. `main` greets through the firmware: once on the console, once through the Serial I/O protocol, which it closes again.
5. While boot services still run, `main` notes where the ACPI tables start, from the UEFI configuration table, and takes the pages it keeps after the firmware is gone, as loader data: a pool for page tables, a 64 KiB stack with a guard page below it, and room for a copy of the memory map. It copies the kernel out of its own image into pages allocated as loader code and applies the kernel's relocations for where it landed (step 4.2). It never runs the kernel from its own data section, which firmware may map non-executable.
6. `main` calls ExitBootServices, which returns the memory map. The firmware stops its drivers and timer, boot-services memory becomes free, and only runtime services (time, variables, reset) remain. The loader masks interrupts and at once loads its own GDT, TSS and IDT: every vector goes to a handler of ours that prints the vector, the error code, RIP and CR2 on COM1, and a double fault runs on a stack of its own (IST1), so even a stack overflow is reported. From here only code in this repo drives the hardware. The loader programs COM1's 16550 from scratch and greets.
7. The loader builds its own page tables in the pool, from the memory map and the devices the ACPI tables and the PCI scan name (the local APIC, the I/O APIC, the HPET, the PCI configuration space, the I210s' BARs, the TPM): RAM and those devices mapped one to one, the devices uncached, and only code (the loader's and the kernel's) executable where the CPU has NX. Page 0 is left out, so a null pointer faults. It switches CR3 to them, then RSP to its own stack, and prints the inventory through them.
8. The loader hands over to the kernel (step 4.3): it jumps to the kernel's relocated entry point with a pointer to a `Handoff` (`governor_proto`), which carries a magic number and a version, the boot information, the memory map's copy, and where the page tables and the stack are. The kernel copies it before anything else and checks the magic number and the version.
9. The kernel loads its own GDT, TSS and IDT, so it needs nothing from the loader's image, and reports what it was handed and which memory its frame allocator may hand out: free RAM, once off the firmware's stack and tables, including what boot services used. Reserved memory, ACPI NVS, runtime services' code and data, and the loader's own pages are never handed out: EDK II based firmware parks the other cores in reserved memory, and runtime services need theirs mapped.
10. The kernel masks both 8259s, enables the boot CPU's local APIC (in x2APIC mode where the CPU has it, xAPIC otherwise), finds COM1 to COM4 in the ACPI namespace, and programs the I/O APIC to route their IRQs. It asks COM1 for one interrupt, to show the line reaches it. Then it picks its [time base](#time-and-interrupts) and arms the APIC timer.
11. The kernel spawns its Embassy task on a raw executor and runs it (step 4.4). The task waits on four 25 ms embassy-time timers, one after another, and the executor halts the CPU until each timer's interrupt, then prints how long they took and how many times it halted. One timer would pass even if the timer's interrupt were never ended; the second can't, because the local APIC holds back an interrupt until the one before it ends.
12. The QEMU image writes the success code to isa-debug-exit. The hardware image halts with interrupts off.

## Embassy without a platform

`embassy-executor` 0.10 is built with no `platform-*` feature (the older releases' `arch-*`), so it brings no run loop of its own. The kernel's `src/executor.rs` supplies the two pieces it needs: a function exported as `__pender`, which the executor calls whenever a task is spawned or woken, and a loop that calls `poll` after that. The pender only raises a flag, because `poll` must never run inside it. The loop masks interrupts, looks at the flags, and with nothing to do runs `sti; hlt`: `sti` lets interrupts in only after the next instruction, so no interrupt can land between the check and the `hlt` and leave the CPU asleep with work waiting. Task storage is static on stable Rust, so nothing here needs nightly or an allocator. The `&'static` executor comes from a `StaticCell`.

`embassy-time` gets its driver from `src/time.rs`: `now()` in microseconds from the clock, and `schedule_wake`, which queues the task (embassy-time-queue-utils' queue) and arms the APIC timer when it is now the earliest. The timer's interrupt only raises a flag; the loop sees it and wakes the due tasks, so the queue is never touched from an interrupt and needs no lock.

## Time and interrupts

The rules are in `crates/platform/src/clock.rs`, with no I/O, so every path is tested on the host whatever its CPU has:

- **The clock** is the TSC when it is invariant (one rate in every power state) and its frequency is known: from CPUID leaf 0x15, the core crystal times a ratio, or measured against the HPET where the leaf gives nothing. Otherwise it is the HPET's main counter, if it is 64 bits wide. Otherwise the kernel refuses to run rather than keep time badly. Both frequencies are logged when both exist. On the box, leaf 0x15 should give 19.2 MHz times 249/3, so 1,593.6 MHz.
- **Wake-ups** come from the local APIC timer: in TSC-deadline mode where the CPU has it and the clock is the TSC, since a deadline is a TSC value, and in one-shot mode otherwise, at the frequency measured against the HPET (or the TSC, with no HPET).
- **The interrupt controllers**: both 8259s remapped to vectors 0xE0 to 0xEF and masked, so a spurious interrupt from them lands on a vector of ours; the local APIC in x2APIC mode where the CPU has it, xAPIC otherwise; and the I/O APIC routing the COM ports' IRQs, ISA IRQ n to vector 0x20 + n, with the MADT's overrides applied. COM1 is IRQ 4, COM2 IRQ 3, and COM3 and COM4 share IRQ 7 on the box, routed once. The APIC timer is vector 0x40.
- **COM3 and COM4** come from the ACPI namespace: the kernel scans the DSDT and every SSDT for 16550s (`_HID` PNP0501) and reads each one's `_UID` and its I/O and IRQ resources from `_CRS`. A port ACPI doesn't describe falls back to its legacy address only if a UART answers there. A `_CRS` that is a method rather than a fixed buffer would need an AML interpreter, so it is counted on the COM line, not guessed at.

QEMU can't show every path. Under TCG it reports leaf 0x15 as zeros, its Denverton-v2 model has no invariant TSC, and it can't emulate TSC-deadline mode or x2APIC, so a plain TCG run takes the HPET clock and one-shot wake-ups in xAPIC mode. The QEMU image reads test options from fw_cfg's `opt/governor/time`, words separated by spaces (or commas, doubled inside QEMU's `string=`): `tsc-clock` treats the TSC as invariant, `hpet-clock` keeps the HPET as the clock, `one-shot` refuses TSC-deadline mode and `xapic` refuses x2APIC. An unknown word stops the run, so a typo can't pass a check by testing nothing. CI boots plain and with `tsc-clock` under TCG. TSC-deadline wake-ups and x2APIC need KVM, on a host whose CPU has them, with `QEMU_CPU_FLAGS=+invtsc`; those runs are for the workstation, not CI. The hardware image has no test options.

## QEMU settings

- `-machine q35`: a PCIe chipset with memory-mapped PCI configuration space.
- OVMF from Ubuntu's `ovmf` package: `OVMF_CODE_4M.fd` (the build without Secure Boot), read-only, plus a writable copy of `OVMF_VARS_4M.fd`. If the 4M pair is missing, the script uses the 2 MB `OVMF_CODE.fd` and `OVMF_VARS.fd`. Check your names with `dpkg -L ovmf | grep -E 'OVMF_(CODE|VARS)'` and override with `OVMF_CODE=... OVMF_VARS=... cargo run`.
- `-accel kvm` when `/dev/kvm` is readable and writable, TCG otherwise, and TCG regardless with `--tcg`.
- `-cpu Denverton-v2`: QEMU's Goldmont model, below.
- `-smp 4 -m 8G`: the box's four cores and 8 GB. QEMU puts 2 GiB of it below 4 GiB and 6 GiB above, so the guest has memory above 4 GiB, as the box does. The RAM is mapped with `reserve=off`, so QEMU starts even on a host with less free memory than that; the guest only touches what it uses. Only the first core runs our code so far.
- `-nodefaults`: no default VGA, NIC, CD-ROM or monitor, so the VM has only the devices the script lists. The firmware never tries a PXE or DVD boot first, and the boot log is the same on QEMU 6.2 and 8.2.
- `-display none -serial stdio -no-reboot`: COM1 on the terminal, and any reset, including a triple fault, ends QEMU instead of looping.
- `-device isa-debug-exit,iobase=0xf4,iosize=0x04`: lets the QEMU image end QEMU with a status it picks, as in the table above.

### CPU model: `Denverton-v2`

QEMU has no Apollo Lake model, but `Denverton`, its model of the Atom C3000, uses the same Goldmont core as the x5-E3940. Expanded with QEMU's own `query-cpu-model-expansion`, `Denverton-v2` is family 6, model 0x5F, with SSE4.2, AES-NI, SHA-NI, RDRAND, RDSEED, MOVBE and POPCNT, and without AVX, AVX2, FMA, BMI1, BMI2 or LZCNT, the same in QEMU 6.2 and 8.2. The real E3940 reports model 0x5C. The model also doesn't advertise an invariant TSC, which the real chip has.

Version 2 turns off MPX and MONITOR, which KVM hosts rarely provide, so KVM runs don't warn about them. The versioned name pins the model; the bare `Denverton` alias can change with the machine type. `-cpu host` and `-cpu max` would hand the guest the dev box's AVX2 and BMI, so they're never used.

KVM and TCG check different things:

- **KVM**, the default, runs guest code on the host CPU. The guest sees the model's CPUID, but an instruction the model lacks still runs if the host has it. A stray BMI or AVX instruction passes under KVM on a modern host, then faults with #UD on the box. With the box itself as the host, it faults under KVM too, since the Atom has neither.
- **TCG**, with `--tcg`, decodes every instruction itself and raises #UD for extensions the model lacks. It's slower, but it's the run that says whether code will run on Goldmont, so use it before trusting a change on the box.

TCG also can't emulate a few of the model's features and drops them: TSC-deadline mode, x2APIC, XSAVEC and some speculation-control bits in both versions, plus SHA-NI and RDSEED in 22.04's QEMU 6.2. The script adds `check=off` under TCG, so QEMU doesn't print one warning per feature per core.

### Code generation

Both targets compile for baseline x86-64 with soft float: `x86_64-unknown-uefi` without SSE, `x86_64-unknown-none` without any SIMD. Nothing in the repo sets a target CPU, and nothing should set `-C target-cpu=native`. SIMD would stay off because of the targets' soft-float settings, but the compiler could still use the dev box's scalar extensions, such as BMI1, BMI2 and LZCNT, which fault on the E3940. If a target CPU is ever needed, `goldmont` is the highest allowed. The xtask refuses `RUSTFLAGS` or `CARGO_ENCODED_RUSTFLAGS` that ask for anything newer. It can't see Cargo config files, so keep `rustflags` with a `target-cpu` out of `~/.cargo/config.toml`. If one gets in anyway, the scan in [Checks](#checks) finds what it produced.

## Rules for bare-metal code

- Build for baseline x86-64, or Goldmont at most, and run `cargo xtask run --tcg` before trusting a change on the box.
- After ExitBootServices, program every device in use from scratch. Don't rely on the state the firmware left, its serial console redirection included. The 16550 driver, the 8259s, the local APIC and the I/O APIC already work this way.
- Nothing runs on the firmware's GDT, IDT, page tables or stack after ExitBootServices longer than it takes to load ours: they sit in memory the map now calls free.
- Never hand out reserved, ACPI NVS or runtime-services memory, or the loader's own pages. Boot-services memory is free only once nothing runs on the firmware's stack or tables.
- Run code only from pages allocated as loader code, never from a data section, which firmware may map non-executable. Map only code executable, and devices uncached.
- Before the loader waits for anything inside boot services, a key press for example, call `SetWatchdogTimer(0)`. UEFI arms a five-minute watchdog before it starts a boot option, and resets the machine when it fires. The loader doesn't wait anywhere yet.
- Take the addresses of COM3 and COM4 from the firmware (ACPI). Only COM1 at 0x3F8 and COM2 at 0x2F8 are fixed. On the box COM3 and COM4 share IRQ 7, so an interrupt handler there has to check both.
- Once interrupts work, idle with `sti; hlt`, never a spin: the box is fanless, and under KVM a spinning guest takes a core the gateway needs.
- Time comes from the kernel's clock, never from a loop count, and the kernel refuses to run without a clock it trusts.

## Troubleshooting

**`qemu-run: OVMF firmware not found.`**
Run `sudo apt install ovmf`. If it's installed under other names, find them with `dpkg -L ovmf | grep -E 'OVMF_(CODE|VARS)'` and set `OVMF_CODE` and `OVMF_VARS`.

**`Could not open '/usr/share/OVMF/OVMF_VARS_4M.fd': Permission denied`**
QEMU was given the packaged variable store, which is read-only for users. It needs a writable copy, which the script makes for you.

**`error[E0463]: can't find crate for 'core'` with `the 'x86_64-unknown-uefi' target may not be installed`, or the same for `x86_64-unknown-none`**
Run `rustup target add x86_64-unknown-uefi x86_64-unknown-none --toolchain 1.100.0`, or rerun the toolchain install above.

**`error: unwinding panics are not supported without std`, from rust-analyzer or a plain `cargo check`**
Those check every crate for the host, where panics unwind by default. Keep the two `[profile]` sections in `Cargo.toml`, which set `panic = "abort"`.

**`xtask: RUSTFLAGS asks for target-cpu=...`**
Your environment sets a target CPU newer than Goldmont, often exported for other projects. Unset it for this repo, for example `env -u RUSTFLAGS cargo run`, or set it to `goldmont`.

**`cargo run --release` still boots the unoptimized build**
A `--release` before the `--` belongs to cargo, so it optimizes the build tool, not the firmware. Use `cargo xtask run --release`.

**`xtask: unexpected argument -d`, from something like `cargo run -- -d cpu_reset`**
After `cargo run --`, the arguments go to the build tool, which only passes on what follows a second `--`. Use `cargo xtask run -- -d cpu_reset`.

**`qemu-run: ... has no EFI/BOOT/BOOTX64.EFI`**
`scripts/qemu-run.sh` was given a directory that isn't a built ESP. Run it through `cargo run`, or run `cargo xtask build` first.

**`opt/governor/time has an unknown word: ...`**
A QEMU run's time test option has a word the kernel doesn't know, so it stopped rather than test nothing. The words are `hpet-clock`, `tsc-clock`, `one-shot` and `xapic`, separated by spaces; inside QEMU's `string=`, a comma ends the option unless it's doubled.

**A netboot that never gets past the firmware**
`scripts/qemu-run.sh --netboot` needs a root that `cargo xtask netboot --qemu` staged, with `EFI/BOOT/BOOTX64.EFI` in it. On the bench, [docs/netboot.md](docs/netboot.md) has the server's checks; `journalctl -u governor-netboot@<adapter>` shows dnsmasq's DHCP and TFTP lines.

**`!!!! X64 Exception Type - 06(#UD - Invalid Opcode)` under `--tcg`, then a timeout**
The code used an instruction the Goldmont model lacks, and the firmware's exception handler printed the registers. The line starting `!!!! Find image based on IP` names the image; RIP minus its ImageBase is the offset into it. Under KVM the same code can pass, because the host CPU runs the instruction.

**The hardware image in QEMU ends with `no result after 60 s`**
That's expected: it halts instead of writing to isa-debug-exit. Use `cargo run` for the QEMU image, or watch the hardware image with `QEMU_TIMEOUT=0 scripts/qemu-run.sh target/boot/hardware/debug/esp`.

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
Secure Boot is on, so the firmware refuses the unsigned loader. A `secboot` code file or the `.ms` or `snakeoil` variable store was used. Use `OVMF_CODE_4M.fd` with `OVMF_VARS_4M.fd`. On the box, turn Secure Boot off in setup.

**`qemu-run: /dev/kvm is not usable`**
If `/dev/kvm` exists, run `sudo usermod -aG kvm "$USER"`, log out and back in, and check with `groups`. If it doesn't exist, enable VT-x in the PC's firmware setup. `kvm-ok` from the `cpu-checker` package tells you which. TCG works in the meantime.

**`warning: host doesn't support requested feature: ...` under KVM**
The host CPU lacks one of the model's features, SHA-NI on older Intel CPUs for example, and QEMU drops it under KVM. That's harmless here: the code uses none of them, and `--tcg` is the strict test anyway.

**On the box: nothing on the serial terminal**
Check that the cable is in the connector labeled COM4, which is COM1 ([the labels](#the-com-ports-labels)), that it's a null-modem cable, that picocom is on the adapter's `/dev/serial/by-id/` name, that the terminal is at 115200 8N1, and that setup has console redirection on COM1 and COM1 in RS-232 mode. picocom doesn't echo what you type, so a quiet terminal may still be working.

**On the box: picocom won't open the port**
Another picocom still has it open, often one in another terminal. Quit that one with Ctrl-A then Ctrl-X, or run `pkill picocom`, and start again.

**On the box: the boot ends at a `Shell>` prompt**
The firmware started its built-in UEFI shell instead of the stick. Type `map -r` to list the drives, then the stick's name, such as `fs0:`, and then `\EFI\BOOT\BOOTX64.EFI` to start its loader.

## Provenance

Everything here is written from public specifications, listed in [docs/references.md](docs/references.md), and from public hardware documentation. No code, register maps or designs from any employer are used.

## Background

The project began as the edge node of Argus Cybernetics, the author's neural signal acquisition project, and grew into a site controller of its own. Nothing here depends on Argus.

## License

Apache-2.0
