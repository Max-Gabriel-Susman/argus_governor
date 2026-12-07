# The node's network driver

**Built, checked in QEMU under TCG, not run on the box.** Milestone 7 gives
the node the box's two Intel I210s. This page covers what is built of it:
`governor_nic`, a driver for the igb family that runs QEMU's `igb` device (an
emulated Intel 82576) and the I210 behind one trait; the kernel's port check,
which shows the driver working on two ports in QEMU; IEEE 1588 timestamps and
the I210's LaunchTime; the KVM option's passthrough of the second I210;
and the field network, Modbus TCP from the core on the second port through
embassy-net. The gateway's link stays on COM3 for now (the last section).

## The driver

`crates/nic` (`governor_nic`) is `no_std`, with no allocator, and sans-IO in
the way the core is: the bring-up is a list of register steps (`steps.rs`)
that a `Registers` implementation carries out and a `Clock` times, the
descriptor rings are index arithmetic (`ring.rs`), descriptors are built and
read by plain functions (`desc.rs`), and the PTP and reflector messages are
byte layouts (`ptp.rs`, `reflector.rs`). The kernel supplies the I/O: memory
mapped registers on BAR 0, a clock over embassy-time and an MSI vector. The
tests supply a simulated device instead (`fake.rs`, labeled simulated), which
answers the registers the way the datasheets and QEMU's model do, DMAs frames
into the receive descriptors and records what is sent.

### What differs between the parts

The I210 and the 82576 share the igb family's registers, its advanced
descriptors and its timestamp registers. What differs sits behind the
`Variant` trait (`variant.rs`), with one implementation for each:

| | QEMU's 82576 (0x10C9) | The box's I210-IT (0x1533) |
| --- | --- | --- |
| After a reset | the reset bit clears | also the NVM's auto-read, the reset-done bit in STATUS, and the PHY's configuration (EEMNGCTL's CFG_DONE0) |
| The NVM | EERD, read directly | EERD, under the software-firmware semaphore (SWSM, then SW_FW_SYNC), since the I210's firmware shares the flash |
| The PHY | IGP03 at MDIO address 1, left as the reset leaves it | its internal PHY at address 1, reset through CTRL.PHY_RST and configured again |
| Queues | 16 | 4 |
| The time | one 64-bit count, set to count nanoseconds through TIMINCA | seconds and nanoseconds, counting by itself |
| LaunchTime | no | on queue 0 |

`Model::from_ids` picks the variant from the PCI IDs at run time, and names
the family members it won't drive: the 82576's fiber and SerDes parts, the
I210's fiber, SerDes and SGMII parts, and the I210 without flash (0x157B),
whose NVM is its one-time-programmable iNVM. The box's I210-ITs are the
flash part: Linux's report from the box (`docs/inventory/box-linux.txt`)
lists both as 8086:1533, at 02:00.0 and 03:00.0.

### Bring-up

`Nic::new` brings a port up in this order, each step bounded by a timeout,
and returns a `Problem` naming the step that failed:

1. interrupts masked, a software reset (CTRL.RST), the variant's waits after
   it, interrupts masked again and any cause read away;
2. the station address from NVM words 0 to 2, after checking that words 0 to
   0x3F sum to 0xBABA, written to receive address 0 with its valid bit (QEMU
   doesn't load it there itself); the multicast table cleared but for PTP's
   address, 01:1B:19:00:00:00;
3. the link: the variant's steps, the PHY's identifier checked, and the PHY
   told to negotiate unless it already has (a real PHY keeps its link
   through the MAC's reset; QEMU's loses it);
4. receive: 32 descriptors with 2 KiB buffers, advanced one-buffer
   descriptors, frames dropped rather than held when no descriptor is free,
   broadcasts accepted and the CRC stripped;
5. transmit: 32 descriptors, LaunchTime set up first where the variant has
   it, then the queue, with short frames padded;
6. the time, then 1588 timestamps both ways;
7. the receive, transmit-done and link-change interrupts unmasked.

The frames' buffers and both rings live in one `Memory`, 128-byte aligned,
that the kernel hands over once and never touches again. The driver gives
the device bus addresses through a function the kernel supplies (the kernel
maps memory one to one, so it's the identity there).

### Frames and embassy-net-driver

`receive_with` and `transmit_with` lend a frame to a closure and handle the
rings around it: a receive gives its descriptor back to the device, one
with an error bit is dropped and counted, and a transmit claims one
descriptor, or two when a LaunchTime context goes first, and retires them
together when the device is done. The `embassy_net_driver::Driver`
implementation wraps the same calls in tokens, with an MTU of 1514 and a
burst of 31, so embassy-net can run over it (`embassy-net-driver` is MIT or
Apache-2.0 and pulls in nothing else).

### Interrupts

Each port has an MSI vector (0x50 for the first, 0x51 for the second),
programmed through the function's MSI capability, found by walking the
capability list (`governor_platform::pci`). The handler only wakes the port's
task through a `WakerSlot`, a waker cell with three states (waiting,
registering, waking) that a task and an interrupt can use at once without a
lock, and sends the local APIC its end of interrupt. The task then reads
ICR, which in MSI mode clears it, and acts on what came in. An MSI fires only
for a cause newly raised, so the driver reads ICR on every poll, never only
after an interrupt.

## The port check

The kernel runs the driver against its own small protocol when it's told to:
in QEMU, by the fw_cfg file `opt/governor/nic` holding `reflect`; on the box,
by an image built with `GOVERNOR_NIC=reflect`. It finds every igb-family
function on PCI, brings up the first two, prints a line for each on COM1,
and runs a task per port that answers (`reflector.rs`):

- a frame of ethertype 0x88B5 (IEEE 802's first local experimental
  ethertype) to the port's address: the same frame back, addresses swapped;
- one whose payload starts `stop`: the port's counts on COM1, and the end of
  its task;
- a PTP Sync (IEEE 1588, version 2, over Ethernet) to PTP's address, which
  the port timestamps as it arrives: a report to the sender with the Sync's
  sequence number and arrival time, then a two-step Sync of the port's own,
  timestamped as it leaves, then that Sync's Follow_Up carrying the time;
- one whose payload starts `lnch`, with a count and an interval: that many
  frames launched that far apart by LaunchTime, each carrying the SYSTIM
  time it was set to leave at (below), or, from a part without LaunchTime
  or for a request outside the limits, a refusal saying why.

The node doesn't run while the check does. Once both ports have stopped, the
run ends with the loader's success code.

`scripts/nic-check.sh` runs it in QEMU under TCG, with two `igb` devices,
each behind a PCI Express root port of its own and on a network that is a
TCP stream to `scripts/nic-check.py`. For each port the script checks:

- the port's line on COM1 (the part, its address on PCI, its station
  address) and its link coming up at 1000 Mb/s;
- 100 frames from 60 to 1514 bytes, up to 8 outstanding, each echoed once,
  in order, with its payload as sent;
- 5 Syncs 200 ms apart, each answered by a report, a two-step Sync and a
  Follow_Up; arrival and departure times both rising, each departure later
  than its arrival, the Syncs' sequence numbers counting up, and the port's
  clock running between half and twice as fast as the host's;
- a request for 10 frames launched 20 ms apart, which QEMU's `igb`, having
  no LaunchTime, must refuse, saying so;
- after the stop frame, COM1's count of 100 frames echoed, 5 Syncs answered
  with both timestamps, none dropped and none launched, and the run's
  success.

QEMU has had `igb` since 8.0. Ubuntu 22.04's QEMU is 6.2, so in the main CI
job the check says SKIP, and the workflow runs it in a job of its own, in an
`ubuntu:24.04` container (QEMU 8.2), with `NIC_CHECK_STRICT=1`.

What QEMU's `igb` can't show: the I210's own reset, NVM semaphore and PHY,
which it doesn't model; LaunchTime, which it doesn't have; and real timing,
since its clock is QEMU's virtual clock. The simulated device's tests cover
the I210's steps as the datasheet gives them, and the box has to confirm
them (the hardware checks below).

## IEEE 1588 timestamps

Both parts timestamp PTP frames in hardware: ethertype filter 0 marks
ethertype 0x88F7 for timestamping, TSYNCRXCTL takes layer 2 version 2
frames, and TSYNCRXCFG picks Syncs. The receive timestamp waits in
RXSTMPL/H until it's read, and the port takes no other until then; a frame
sent with the timestamp bit in its descriptor leaves its time in
TXSTMPL/H. The driver reads both and turns them into nanoseconds the
variant's way: the 82576's count, set to nanoseconds, or the I210's seconds
and nanoseconds.

One difference in QEMU's model, worked around: QEMU frees its receive
timestamp when RXSATRH is read, the I210 when RXSTMPH is. The driver reads
all four registers for each timestamp, so either frees it.

## LaunchTime

The I210 can hold a frame on queue 0 until SYSTIM reaches a time given in a
context descriptor before it: the nanoseconds within the current second, in
32 ns units. The driver sets queue 0 up for it the way the datasheet's Qav
mode asks: the transmit packet buffers split four ways, queue 0 as a stream
reservation queue at the link's full rate (Qav mode doesn't allow queue 0 in
strict priority), its descriptors fetched first, and launch times on with the
largest fetch delta, about 2.1 ms. `transmit_at` refuses a launch closer
than the fetch delta, which the I210 couldn't fetch in time, and one further
than half a second, which the field could take for one in the past; both
rules are ours, with property tests on the field. The 82576 refuses every
launch.

The port check asks for launches with its `lnch` frame: up to 10, from 1 to
40 ms apart. The first is set 10 ms ahead of SYSTIM, rounded up to a whole
millisecond, and the rest an interval apart, so the last is at most 370 ms
ahead, inside the half second; a property test holds every plan the limits
allow to the driver's rules. All of them go into the ring at once, two
descriptors each, and each launched frame carries its launch time. Over a
cable, `scripts/nic-check.py --interface` checks that the frames come back
in order with launch times exactly the interval apart, and that they arrive
the interval apart within this machine's own timing (1 ms either way).
Frames sent as soon as they were queued would arrive microseconds apart, so
that tells a launch from a send; how close to the nanosecond the I210 is
takes a second timestamping port or a scope (hardware check 4).

QEMU's `igb` has no LaunchTime, so in QEMU the check sees only the refusal,
and the launches have run only against the simulated device. This is the
start of a TSN-style demo (a frame leaving at a set time, measured on the
wire), which waits for the box.

## The KVM option

With `NODE_NIC` set to its PCI address, `deploy/node-kvm.sh` passes the box's
second I210 through to the guest with VFIO, behind a PCI Express root port of
its own, so the guest drives it with this driver as the bare-metal node
would. The first I210 stays the host's, for the gateway. `prepare`, which the
unit runs as root first, checks before it touches anything:

- the function is an I210 (0x8086:0x1533), or QEMU's `igb` for checks;
- it is in an IOMMU group, which means the IOMMU is on;
- every other device in the group is a PCI bridge: VFIO gives a guest the
  whole group, and the gateway's I210 must never go with it;
- the host hasn't brought its interface up, so a wrong address can't cut the
  gateway's network.

It then sets the function's `driver_override` to `vfio-pci`, unbinds `igb`,
has the kernel probe the function, and gives the group's device to the unit's
user. The unit allows VFIO's devices and enough locked memory for VFIO to pin
the guest's 1 GiB. `scripts/node-kvm-check.sh` checks all of this against a
stand-in for sysfs.

The IOMMU group check, by hand, on the box:

```bash
# VT-d on in the firmware's setup, and Linux booted with intel_iommu=on
# (on Ubuntu, add it to GRUB_CMDLINE_LINUX_DEFAULT in /etc/default/grub,
# then sudo update-grub and reboot).
sudo dmesg | grep -E 'DMAR|IOMMU' | head            # "DMAR: IOMMU enabled"
lspci -nn -d 8086:1533                               # both I210s, at 02:00.0 and 03:00.0 in H2's report
for g in /sys/kernel/iommu_groups/*; do
    echo "group ${g##*/}: $(ls "$g/devices" | tr '\n' ' ')"
done
```

The second I210 should be alone in its group, or with its root port only. If
it shares a group with the first I210 or anything else that isn't a bridge,
VFIO can't pass it through without taking the rest, and the box's firmware
or slot layout decides that; the KVM option then keeps the node off the
network. Which address is the right jack (eno2) is Linux's to say:
`ls -l /sys/class/net/eno2/device` names it. Then `NODE_NIC=0000:03:00.0`
(or whichever it is) goes in `/etc/governor/node.env`. Leave that I210
unconfigured in netplan, so the host never brings it up.

## The field network

With its field on the network (`node-config --field-net`), the node polls
the PLC and the battery's controller over Modbus TCP on the second port
instead of over RS-485 on COM2, which it then leaves closed
(`crates/kernel/src/node/net.rs`):

- **The stack.** embassy-net, over smoltcp, runs on the port with the
  node's static IPv4 address and prefix from its configuration: no router,
  no DHCP, no DNS and no IPv6. Each slave's address must be on that link
  and not the node's own, which `node-config` and the node at its start
  both check. RDRAND seeds the stack, for its port numbers and sequence
  numbers; a CPU without it stops the node at its start.
- **One connection to each slave**, kept by a task of its own: made within
  1 s, with Nagle's delay off, and made again 250 ms after it breaks. The
  Modbus TCP implementation guide asks a client to keep its connection
  open rather than open one for each request, and that is what it does.
- **The same master.** The field master in `governor_node::field` is the
  one that drives the serial bus, with the same cycle, retries, timeouts
  and timing budget. A task hands each request to its slave's connection
  and each reply back with its MBAP header. A request for a slave whose
  connection is down is dropped and counted, so it times out as a silent
  slave's would, and the master's rules for a silent slave hold unchanged.
- **What TCP changes.** Bytes on the wire cost nothing in the budget, so a
  cycle's wire figure is only the turnaround allowance for each exchange
  (80 ms for SunSpec's battery and the PLC, against 207 ms at 19200 baud).
  TCP delivers a late reply that RS-485 would have lost, so each request
  carries a transaction number of its own and a reply is counted only if
  its number and its connection match the request waited for; anything
  else is a stray. The bytes on a connection are put back into frames by
  `governor_modbus::tcp::Stream`, whatever pieces they arrive in; a header
  that can't be Modbus TCP (a protocol identifier that isn't 0, a length
  out of range) spoils that connection's stream, which is then dropped and
  made again rather than read in a guessed place.

The status line on COM1 has a second line for the network:

```
node field_net links_up=2 connects=2 dropped=4 strays=0
```

the connections up now, the connections made since the start, the
requests dropped while their slave's connection was down (a few at the
start, before both are made), and the replies that answered nothing.

`scripts/field-net-check.sh` boots the node in QEMU under TCG with two
`igb` devices, the second on QEMU's user network, whose host side carries
the guest's connections to 10.0.2.2 to the same ports on loopback. The
battery simulator listens there, with a simulated PLC
(`scripts/field-net-plc.py`, which answers the heartbeat and the state
block and nothing else). QEMU's user network has a DHCP server of its own,
inside QEMU and for its guest only; the node doesn't ask it, and nothing
reaches a real network. The check sees both slaves read fresh and their
heartbeats change, the battery read silent within 2 s of its simulator
being stopped with the PLC still fresh, and a new connection made by
itself, the battery fresh again, within 5 s of the simulator starting
again. CI runs it in the `ubuntu:24.04` job, beside the port check.

What QEMU can't show: the I210 itself, a switch and real cables, and the
Opta's own Modbus TCP server on the other end. Those are hardware check 6.

## Hardware checks

These need the box, and are in the checkoff list with commands:

1. Bring-up on the box: a hardware image built with `GOVERNOR_NIC=reflect`,
   booted from USB, prints both I210s' lines on COM1 (the part, its address
   on PCI, its station address and LaunchTime on queue 0) and each link's
   speed once a cable is in. The I210's reset waits, its NVM semaphore and
   its PHY's reset run here for the first time.
2. The same check over a cable: `sudo scripts/nic-check.py --interface
   IFACE` on the workstation sends the frames through a raw socket on
   IFACE, cabled to one of the box's ports, learns the port's station
   address from its first report, and checks the Syncs, the echoes and the
   launches; after the stop frame it checks nothing more, since COM1 is the
   box's, read on the console. This mode has run here against QEMU's `igb`
   on a tap device, with `--no-launch-time`, not over a cable.
3. Timestamps against a second clock: check 2's Syncs and the port's
   Follow_Ups captured by the workstation's own port with hardware
   timestamps (`ethtool -T` lists them), so the box's arrival and departure
   times can be set against the workstation's clock, and the two clocks'
   rate read from them rather than from the host's software clock.
4. LaunchTime on the wire: check 2's launches, with their arrivals
   timestamped by the workstation's own port if it can (`ethtool -T`
   lists hardware receive), or seen on a scope, against the launch times
   the frames carry.
5. VFIO in the KVM option: the group check above, then the guest finding the
   I210 behind its root port.
6. The field network on the box: a hardware image built with a
   configuration from `node-config --field-net`, the box's right jack
   (eno2, the second I210) on the field network's switch with the Opta and
   the battery's controller, or the battery simulator on the workstation.
   The node's COM1 shows `links_up=2`, `plc=fresh` and `battery=fresh`;
   pulling the Opta's cable reads it silent and trips it, and plugging it
   back connects again by itself.

## What comes next

- The gateway's link to the node can move from COM3 to the first I210.
  It stays on COM3 for now: the link's rules, its drills and the gateway's
  `--node` options are all built on RS-485 framing, and the box has both.
- IEEE 1588 on the field network, and LaunchTime for the requests it
  sends, which the driver already offers and the field doesn't use yet.
