# Netboot

**Built and checked in QEMU and in CI; not yet run on the workstation or the box.** The box can boot the node's image from the workstation over the network instead of from a USB stick: its firmware's PXE client asks for an address and a boot file over DHCP, fetches `EFI/BOOT/BOOTX64.EFI` over TFTP and starts it, as it would start the same file from the stick. The loader carries a kernel inside itself, so that one file is a whole image. The node's updates take this path ([docs/ota.md](ota.md), decision 2): the same TFTP root can hold two slots of signed kernels beside the loader, in its `governor` directory, and the loader reads them over TFTP from the server it came from and boots the one it chooses ([docs/signed-boot.md](signed-boot.md#which-kernel-boots)). The updater writes the slots, and the gateway leaves the attestation's nonce there too ([docs/attestation.md](attestation.md)).

The server is dnsmasq, on a USB Ethernet adapter of its own, cabled straight to the box's I210 (or through a switch that carries nothing else). It never runs on the home LAN, and never on the Arty's adapter, `enx00e04c685e7e`: a second DHCP server on a network breaks every machine on it that asks for an address.

## The pieces

| Piece | What it does |
| --- | --- |
| `cargo xtask netboot` | builds an image and stages it in a TFTP root: the hardware image, optimized, or with `--qemu` the QEMU image. It writes `EFI/BOOT/BOOTX64.EFI` under the root and nothing else, to a temporary name first and then renamed over the old file, so a box booting meanwhile gets the old file or the new one, never half of one |
| `scripts/qemu-run.sh --netboot <root>` | boots a staged root in QEMU with no disk: a virtio NIC on QEMU's user network, whose own DHCP and TFTP server hand OVMF's PXE client the boot file, as dnsmasq does for the box. CI's "Netboot under TCG" step does this with the QEMU image and checks that the firmware fetched the file and the kernel ran its Embassy task |
| [deploy/netboot/dnsmasq.conf](../deploy/netboot/dnsmasq.conf) | the server's configuration, for one adapter: DHCP on 10.99.0.50 to 10.99.0.60, a boot file only for UEFI x86-64 clients, TFTP from `/srv/governor/esp`, and no DNS |
| [deploy/netboot/governor-netboot@.service](../deploy/netboot/governor-netboot@.service) | runs dnsmasq for the adapter named after the `@`, while that adapter is plugged in |
| [deploy/netboot/netboot.sh](../deploy/netboot/netboot.sh) | installs the two above for one adapter, checks the adapter is safe to serve on, and takes them away again |

## The rules

- **One adapter, bound to it.** `interface=` names the dedicated adapter and `bind-interfaces` binds dnsmasq's sockets to it, so it answers nowhere else even if another interface comes up while it runs. `port=0` turns DNS off: dnsmasq is only a DHCP and TFTP server here.
- **The adapter is left to the unit.** NetworkManager must leave it unmanaged, or it would try DHCP on the bench's cable and fight the unit over the address. `netboot.sh install` writes a NetworkManager configuration file with `unmanaged-devices=interface-name:<adapter>` (NetworkManager.conf(5)), and the unit gives the adapter the static address 10.99.0.1/24 when it starts and takes it away when it stops.
- **It runs only while the adapter is there.** The unit has `BindsTo=` and `After=` on the adapter's device unit, `sys-subsystem-net-devices-<adapter>.device`, and is wanted by it, so plugging the adapter in starts dnsmasq and unplugging it stops dnsmasq.
- **Every start checks the adapter first.** `netboot.sh check`, which the unit runs before dnsmasq, refuses the Arty's adapter, an interface that isn't Ethernet (loopback, wireless), one that carries a default route, one with any IPv4 address but 10.99.0.1/24 (such as one the home LAN handed out), and one NetworkManager manages. Each of those is a sign the adapter is on a network that isn't the bench's cable.
- **Only UEFI x86-64 clients get a boot file.** The `dhcp-match` lines tag clients by RFC 4578's client architecture option (93): 7 is EFI byte code and 9 is EFI x86-64, the two values x86-64 UEFI PXE clients send. Anything else on the cable gets an address and no file.

## Setting it up on the workstation

On prometheus@argus-workstation-iii, once. dnsmasq-base is dnsmasq without the system service that the `dnsmasq` package starts on every interface; the unit is the only thing that runs it.

```bash
sudo apt install dnsmasq-base
ip -br link                                # find the dedicated adapter: enx<its MAC>
deploy/netboot/netboot.sh print enx<MAC>   # what install would write, to read first
deploy/netboot/netboot.sh check enx<MAC>   # whether it's safe: it must pass
sudo deploy/netboot/netboot.sh install enx<MAC>
```

`install` refuses to go on if another NetworkManager file already sets `unmanaged-devices=`, because NetworkManager takes the last such line it reads rather than adding them up: add `interface-name:enx<MAC>` to that file's list by hand (entries separated by `;`) and run it again. It makes `/srv/governor/esp` owned by you, so staging needs no sudo:

```bash
cargo xtask netboot --root /srv/governor/esp
```

Then boot the box with F11 and pick its network boot entry (UEFI PXE on the I210's port), if its firmware lists one: whether it does is the first thing to look at on the box. `remove` stops the server on that adapter and takes its files away.

## In QEMU

```bash
cargo xtask netboot --qemu                       # stages target/netboot/qemu
scripts/qemu-run.sh --netboot target/netboot/qemu
```

QEMU's user network keeps the VM off the host's network (`restrict=on`) and serves DHCP and TFTP itself, so this needs no dnsmasq and no root. The NIC is QEMU's virtio-net with its option ROM left out, so OVMF's own network stack and PXE client do the boot, as the box's firmware does with its own NIC.

## What's checked where

- **CI, "Netboot under TCG":** the QEMU image staged with `cargo xtask netboot --qemu` and booted with `qemu-run.sh --netboot`; the firmware's log must show the file downloaded and the PXE entry started, and the kernel must run its Embassy task.
- **CI, "Deployment files" (scripts/deploy-check.sh):** the unit passes `systemd-analyze verify`; `netboot.sh print` fills the adapter into the config and nothing else; `dnsmasq --test` takes the config; `netboot.sh check` refuses the Arty's adapter, bad names, a missing interface, loopback and the interface with the default route. Then, on a veth pair the check makes: check passes the bare adapter, refuses it with a home-LAN address, and passes it with 10.99.0.1/24; dnsmasq run with the config listens for DHCP and TFTP but not DNS, offers clients with architecture 7 and 9 an address in the range with the boot file, offers other clients an address and no file, and serves the file over TFTP as its own user.
- **CI, the slots over TFTP:** `scripts/signed-boot-check.sh` boots slots from QEMU's TFTP server, and the node update drill and the attestation check netboot the node from a TFTP root the updater and the gateway write.
- **Not run yet:** the unit under systemd on the workstation, NetworkManager leaving the adapter alone, the box's firmware booting from it, and dnsmasq serving the slots.
