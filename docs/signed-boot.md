# Signed kernels and the A/B choice

**Built: the loader reads the slots from its boot medium, checks each kernel's signature, keeps the floor and arms the watchdog for a kernel on trial, checked in QEMU under TCG from a disk and over TFTP, and not run on the box.** Milestone 6's loader checks an Ed25519 signature over the kernel before it jumps, and chooses between two slots of kernels with a fallback. This page says what a signed kernel is, which kernel boots, and how the security floor rises. The rules are in `crates/boot`, with no I/O, so the loader, the build machine's signing command and the updater share them.

## A signed kernel

A kernel comes with a detached signature, `kernel.sig`, 152 bytes: the magic `GOVKSIG1`, the format (1), the security version, the kernel's length, its version as up to 32 bytes of text, the public key that signed it, and the signature. The signature is Ed25519 (RFC 8032) by the node release key, over the first 88 bytes of the file followed by the whole kernel, so it covers the claim and every byte of the kernel: a signature can't be moved to another kernel, another version or another security version. The public key in the file only names the signer, so a refusal can say "another key" rather than "a bad signature"; the key that counts is the one built into the loader.

`cargo xtask build` signs the kernel before it builds the loader around it, and the loader carries the signature and the key's public half with it. With `GOVERNOR_NODE_KEY=DIR` it signs with the key in DIR; without it, with a development key of the checkout's own, made the first time under the target directory, which is fine for QEMU and never for a site. `cargo xtask sign-kernel` signs a kernel into a slot directory. The node release key is separate from the update metadata's keys ([docs/ota.md](ota.md#keys)), because the loader runs before any network or clock and can't check TUF metadata. Its secret half stays on the build machine. `cargo xtask node-key DIR` (`governor_sign key DIR`) makes a pair: `node-release.key`, the secret key's 32-byte seed as hex, mode 600, and `node-release.pub`, the public key as hex. It never overwrites a key. Tests make their own keys in temporary directories, and no key is in the repository.

The signing is deterministic (RFC 8032's nonce comes from the key and the message), so signing one kernel twice gives the same file, and no two kernels share a nonce.

## Which kernel boots

A boot medium, the bench's TFTP root or a stick, can carry two slots:

```text
governor/try             "a" or "b": the slot to try first
governor/a/kernel.elf    slot a's kernel
governor/a/kernel.sig    its signature
governor/a/confirmed     there once the updater has confirmed slot a
governor/b/...           the same for slot b
```

The loader tries the slot `try` names, then the other slot, then the kernel built into the loader, and boots the first one that is signed by the node release key and at or above the security floor. A `try` file that holds anything but `a` or `b` (with or without a line ending) still leaves both slots to try, a first. A medium with no `try` boots the built-in kernel, under the same two checks, which is how QEMU's runs and a bring-up stick boot. If nothing passes, nothing boots: the loader ends with each candidate's reason on COM1.

The medium is wherever the loader itself came from. Booted from a disk (a stick, or QEMU's FAT drive), it reads the files through the firmware's Simple File System protocol on that disk. Netbooted, it reads them over TFTP through the PXE Base Code protocol, from the server that answered its DHCP request with the boot file: the server address in the DHCP acknowledgement, or in a proxy DHCP offer, which dnsmasq and QEMU's user network both fill in. Either way it's the same tree, so the bench's TFTP root holds the slots next to `EFI/BOOT/BOOTX64.EFI`. A medium of neither kind (no file system and no PXE on the loader's device) has no slots, and the built-in kernel boots.

The loader prints what it read and decided once it has left the firmware, and hands the same record to the kernel, which prints it again:

```text
The security floor: 3
Kernel slots: from the TFTP server at 10.0.2.2, which the loader came from; the try file names slot b
  slot b: refused: security version 2 is below the floor, 3
  slot a: boots: version 0.9.3-a, security version 3 (confirmed)
The kernel's signature holds: slot a, version 0.9.3-a, security version 3, by the node release key
...
This kernel is slot a, a fallback: version 0.9.3-a, security version 3, security floor 3
```

## The security floor

The floor is the lowest security version the node boots. It lives in a UEFI variable, `GovernorSecurityFloor` under this project's vendor GUID `2996c15f-c67d-4495-ab64-7606d0930020`, a 32-bit little-endian number, non-volatile and with boot-services access only: nothing that runs after the loader's handoff, the kernel or an OS booted another day, can read or change it.

It only rises. When the loader boots a slot with `confirmed` beside it, it raises the floor to that kernel's security version, so nothing below a confirmed release boots again. The built-in kernel never raises it. A `confirmed` file can only raise the floor to a real release's security version, which can block a fallback but runs nothing unsigned.

Two odd states:

- **The variable has runtime access.** Something after a handoff made it: an OS on the box, before this loader ever ran there, since once the loader has made the variable nothing at runtime can make another of that name. The floor was 0 then, so the loader deletes it and starts again from 0.
- **The variable holds something that isn't a floor** (another length, other attributes). Only code running before a handoff can write it, so this is a bug or a loader that isn't ours. Nothing boots until it's cleared by hand, because any floor the loader picked could be a downgrade.

The loader reads the floor before it chooses and raises it, if the chosen kernel raises it, before it leaves the firmware: after that, with boot-services access only, the variable is out of its reach too.

## A kernel on trial

A slot without `confirmed` beside it boots on trial: the updater has switched to it and is waiting to hear from it. A new kernel that hangs before its node starts, or never starts it, never arms the node's watchdog, and the updater can't restart a node that doesn't answer, so its rollback would wait for a power cycle. So before the loader jumps to a kernel on trial it arms the watchdog the kernel would have taken, for 60 s: the box's NCT6106D when it answers, the firmware's WDAT otherwise, as the kernel chooses. A kernel that starts its node arms the same watchdog for its own timeout, which takes over. One that doesn't is reset, and the loader then boots what `try` names by then: the same slot while the trial lasts, the confirmed one once the updater has rolled it back. A confirmed slot and the built-in kernel boot without it, as a bench build that only boots and halts must. With no watchdog to arm, the loader says so and boots the kernel anyway, unwatched:

```text
The kernel is on trial: the watchdog is armed for it, the firmware's (WDAT), 100 counts (60000 ms)
```

The chipset's TCO, behind the WDAT under QEMU, resets at its second timeout, so there the reset comes twice the timeout after. The node update drill ([docs/ota.md](ota.md#the-node-update-drill)) shows both a kernel that never starts its node and one that hangs being reset this way and rolled back.

## How it's checked

`scripts/signed-boot-check.sh`, run by `scripts/ci.sh`, boots the QEMU image under TCG with slots that hold its own kernel, each signed under a version of its own, and a bad slot that is the same kernel with one byte changed after signing: no slots (the built-in kernel); `try` naming b with both slots good (slot b); b altered (slot a, as a fallback); both altered (the built-in kernel, as a fallback); in one variable store kept across runs (`QEMU_VARS`), a confirmed slot at security version 3 raising the floor from 0, the next boot finding 3, and a slot at 2 refused as below it; then everything below the floor or refused, where nothing boots and the loader ends with the reasons; and the slots over TFTP from QEMU's own server. The floor variable's two odd states are only in the unit tests, because nothing outside the firmware can make a boot-services variable. The box's flash keeping the floor through a power cut, and the bench's dnsmasq serving the slots, are on the checkoff list.

`cargo test -p governor_boot`: the signature against RFC 8032's first test vector, every refusal, a changed byte anywhere in the file or the kernel (a property test), the incremental check against a check of the whole message, the order of the candidates, the fallback, the floor's rise and the variable's odd states, and a property test that what boots is signed, at or above the floor and the first such, and that the floor never falls and rises only to a confirmed slot's version.
