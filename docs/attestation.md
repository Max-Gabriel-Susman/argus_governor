# Attestation: the TPM's word for what the node booted

**Built: the loader's measurement and quote, the node's attestation block on the link, and the gateway's check, with the lease withheld from a start that fails it; checked in QEMU under TCG with swtpm as the TPM, and not run on the box.** The box's TPM waits for its BIOS 2.0 update and for our Secure Boot keys ([secure-boot.md](secure-boot.md)), and the checkoff list has that session.

The loader checks the kernel's signature before it jumps ([signed-boot.md](signed-boot.md)), and Secure Boot checks the loader ([secure-boot.md](secure-boot.md)). Both are checks the node makes of itself. Attestation lets the gateway, on the Level 3 host, check it from outside: the TPM signs what was booted, over a nonce the gateway chose, with a key that never leaves the TPM. A node that booted something else can't produce that signature, whatever its software says.

## What the loader does

Once it has chosen and checked a kernel, and before it jumps, the loader:

1. finds EFI_TCG2_PROTOCOL. Without it (no TPM, or a firmware that doesn't offer one) it says so on COM1 and carries on: the start isn't attested;
2. measures the kernel's bytes, exactly as signed, into PCR 12 with `HashLogExtendEvent`: event type EV_IPL, event data `governor kernel`, so the firmware's event log has the entry too;
3. reads PCRs 7 and 12 from the SHA-256 bank;
4. reads 64 hex digits from `governor/nonce` on the medium it booted from: over TFTP, the Level 3 host's netboot root. Without one it stops there: measured, not quoted;
5. makes the attestation key (below), has the TPM quote PCRs 7 and 12 with the nonce as the quote's qualifying data, and flushes the key, whether the quote worked or not;
6. hands all of it to the kernel in the handoff (`crates/proto`, version 3), and prints it:

```text
The TPM measured the kernel into PCR 12 and quoted PCRs 7 and 12 over the gateway's nonce
PCR 7 is 65caf8dd..., PCR 12 is c25602c8...
```

The TPM commands are built and their replies read in `crates/boot/src/tpm.rs`, with no I/O, from the TPM 2.0 Library specification's Part 3 layouts; the unit tests hold their bytes to the ones a real exchange with swtpm produced. The loader only carries them through `SubmitCommand` (`crates/loader/src/tpm.rs`), and asks again, up to 10 times, when the TPM answers TPM_RC_RETRY, TPM_RC_YIELDED or TPM_RC_TESTING, as swtpm does for the first quote after a key is made.

### Why PCR 12

The TCG PC Client Platform Firmware Profile leaves PCRs 8 to 15 to the operating system's loader. Nothing else on the node's path extends 12: the firmware uses 0 to 7, and the loaders that use 8 to 14 (shim, GRUB, systemd-boot's stub) aren't on it. So PCR 12 holds exactly one extend from zero, and the gateway can work out what it must be from the kernel files alone: SHA-256 of 32 zero bytes followed by the SHA-256 of the kernel.

### Why PCR 7

PCR 7 is the firmware's record of the Secure Boot state: whether it's on, and the PK, KEK, db and dbx it holds. Pinned, it says the box booted with Secure Boot on and our own keys enrolled. It changes when the keys do, so it's pinned after enrollment, not before.

A firmware update can change it too, as can turning Secure Boot off or enrolling other keys, and with `--attest-require` every start after that is refused. To pin it again: start the gateway with `--attest` and `--attest-key` but without `--attest-pcr7` or `--attest-require`, read `pcr7` from the health file's unpinned verdict at the next start, check that the change is one you made, and pass the new value back with `--attest-require`.

### The attestation key

A primary key under the endorsement hierarchy: ECC P-256, a restricted signing key, ECDSA with SHA-256, the attributes fixedTPM, fixedParent, sensitiveDataOrigin, userWithAuth, restricted and sign. A primary key is derived from the hierarchy's seed and its template, so the same TPM makes the same key at every start, and the loader keeps nothing: no key file, no NV index. Restricted means the TPM signs with it only what it produced itself, so it can't be made to sign a forged quote.

ECC, not RSA, because the box's TPM, an Infineon SLB 9665 at firmware 5.51, has the ROCA flaw: RSA keys it makes can be factored from their public half. Nothing in this project asks it for an RSA key.

The key isn't certified. Proving that it lives in a genuine TPM would take the endorsement key's certificate and the credential activation exchange (TPM2_MakeCredential on the gateway, TPM2_ActivateCredential on the node), which a loader that runs once at the start has no way to complete. Instead the gateway pins the key: read once on the bench, from the box itself, and checked at every start after. For one box on one bench that is the same assurance with far less machinery.

## The link

The node serves what the loader handed it in a fourth block on the link, holding 400 to 607, read by the gateway after the boot block ([register-map.md](register-map.md#the-link-between-the-gateway-and-the-node)). The gateway reads it once for each start, as it does the boot record.

## What the gateway checks

With `--attest DIR`, DIR being the netboot root's `governor` directory, the gateway leaves a fresh nonce in `DIR/nonce` for the node's next start, reads the attestation for each start, and checks, in this order (`crates/gateway/src/attest.rs`):

1. the loader quoted at all;
2. the key is the pinned one (`--attest-key FILE`, 128 hex digits, x then y);
3. the quote's signer is that key's qualified name: SHA-256's ID and the SHA-256 of the endorsement hierarchy's handle and the key's name, the name being SHA-256's ID and the SHA-256 of its public area (TPM 2.0 Library Part 1, Names);
4. the signature holds under the key;
5. the signed bytes are a quote the TPM produced (TPM_GENERATED_VALUE, TPM_ST_ATTEST_QUOTE), of PCRs 7 and 12 in the SHA-256 bank, with nothing after them;
6. the quote's digest is the SHA-256 of the two PCR values the node reported;
7. its nonce is the one left for this start;
8. PCR 12 is slot a's or slot b's kernel measured, from `DIR/a/kernel.elf` and `DIR/b/kernel.elf`;
9. PCR 7 is the pinned value (`--attest-pcr7`, 64 hex digits).

A start that passes all of them is **verified**. One that passes all but the pins it lacks is **unpinned**: the health file shows the key and PCR 7 it saw, which is how they're pinned in the first place. Anything else is **refused**, with the reason. The verdict goes in the gateway's log and in the health file's `node.attestation`:

```json
"attestation": {"boot_nonce": "001b4644d1a76610", "verdict": "verified", "slots": "a",
                "key": "6e4c...", "pcr7": "65ca...", "pcr12": "c256..."}
```

Then the gateway writes a fresh nonce, and keeps the one the start used in `DIR/nonce.used`, with the start's boot nonce. A gateway started again during the same start (a crash, an update) can still verify it from there. Both files are written whole, through a file beside them renamed into place, so the loader's TFTP read never sees half of one.

### The lease gate

With `--attest-require`, which needs both pins, the gateway relays no lease to a start of the node that isn't verified. That is the fail-safe behavior: the node's own limits hold whatever runs on it, and without a lease its output goes to 0 W and 0 var. A lease that arrives before the quote has been read is withheld too. The gateway logs a withheld lease every few seconds, not one line a lease. Requiring a verified start without both pins would admit a quote that any TPM signed, of any Secure Boot state, so the gateway refuses that command line.

### A PSE node

The PSE has no TPM of its own and nothing measures its start: Slim Bootloader loads its image with the key policy at 0, so the signer isn't checked. An attestation is also too long for the mailbox's messages, so `--attest` is refused with `--node vfio:`.

## When it fails

The loader's outcome and, on failure, the step and the code, are in the handoff and the attestation block:

| Outcome | What |
| --- | --- |
| 0 quoted | measured and quoted |
| 1 no TPM | no EFI_TCG2_PROTOCOL, or it says no TPM is present |
| 2 no nonce | measured, but no `governor/nonce` on the medium |
| 3 failed | a step failed: 1 measuring, 2 making the key, 3 reading the PCRs, 4 quoting, 5 flushing the key |

The code is the TPM's response code as it came; a firmware status as 0x80000000 with the status's low bits; a reply the loader couldn't read as 0x40000000 with the byte offset where it went wrong (0x4000FFFF a size that disagrees with the reply's length, 0x4000FFFE a reply cut short). An endorsement hierarchy with a password set, for instance, fails step 2 with the TPM's authorization error, since the loader authorizes with an empty one.

## What it doesn't cover

- **The quote is taken once, at the start.** A node that starts again into something else and repeats the old boot nonce and the old attestation isn't seen as a new start. Quoting while the node runs needs a TPM driver in the kernel.
- **The built-in kernel.** The kernel built into the loader, its last resort, isn't in a slot, so a start from it is refused (PCR 12 matches no slot). That is on purpose: it's the kernel for a node that has lost its slots, not one to run the site.
- **A start from a stick** reads no nonce from the host, so it's measured but not quoted.
- **The gateway trusts the netboot root.** It compares PCR 12 with the kernels there, which the updater put there after checking their signatures ([ota.md](ota.md)). Someone who can write the root can change the slots anyway.
- **The key's pin is trust on first use.** It's read on the bench, from the box, before the box goes to a site.

## Sealing, weighed

The other way to use the measurement is to seal a key to the expected PCR values, so the TPM releases it only to a start that measured right. The node has nothing to use such a key for: it holds no TLS session and stores no secrets; the gateway does both, on the Level 3 host. A quote the gateway checks gives a verdict it can log and act on, and a gate it holds itself. The site key in `deploy/tpm-site-key.sh` is the sealing approach, on the gateway's own TPM, where it does have a use.

## Checked in QEMU

`scripts/attest-check.sh`, in ci.sh, netboots the node in QEMU under TCG with swtpm as its TPM and a stand-in host offering leases: the start quoted and checked unpinned, refused for another PCR 7, verified with both pins and its leases relayed, verified again at the next start over the fresh nonce, refused for a quote over a nonce the gateway didn't leave, and refused with no TPM, with every lease withheld from every start that wasn't verified. It works out the attestation key again apart from the loader, with tpm2-tools on the same swtpm state, and checks the qualified name the gateway expects against tpm2_readpublic's. The TPM in all of it is simulated.
