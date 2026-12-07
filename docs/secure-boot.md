# Secure Boot with our own keys

**Built: the keys made offline, the enrollment app and `cargo xtask sign-loader`, checked in QEMU against OVMF's Secure Boot build under TCG, and not run on the box.** Enrolling on the box waits for its BIOS 2.0 update. The loader checks the kernel ([docs/signed-boot.md](signed-boot.md)); this is what checks the loader. Once the project's own platform key (PK), key exchange key (KEK) and signature database (db) are enrolled, the firmware checks the loader's signature against db before it runs it, whether it came over PXE or from a stick, and refuses one that isn't signed by the db key. That is the open item in [docs/ota.md](ota.md#how-the-loader-is-authenticated), closed in QEMU.

It also protects the security floor. The floor's variable has boot-services access only, so anything that runs before the handoff can write it. With Secure Boot on, only our signed loader runs then.

## The keys

`scripts/secure-boot-keys.sh DIR`, on the offline machine that keeps them, makes three RSA-2048 keys with openssl and a self-signed certificate for each, then each certificate as an EFI signature list, signed for its variable with efitools: PK by PK itself, KEK by PK, db by KEK. The signed lists (`PK.auth`, `KEK.auth`, `db.auth`) are what the firmware takes. DIR has to be new and outside the repository, and the private keys are mode 600 in it.

RSA-2048 because that's what the UEFI specification asks of a KEK and what every firmware's Authenticode check takes; a key the firmware can't check is no key at all. These keys are made by openssl on the offline machine, never by the box's TPM, so the TPM's RSA flaw (ROCA: keys the SLB 9665 makes at firmware 5.51 can be factored) doesn't touch them. Everything the TPM holds stays ECC P-256.

The private keys stay offline. Signing a loader needs `db.key`, so it happens on that machine: copy the unsigned loader over, sign it, copy the signed one back.

```sh
cargo xtask sign-loader --key DIR/db.key --cert DIR/db.crt \
    --in target/boot/hardware/release/esp/EFI/BOOT/BOOTX64.EFI --out BOOTX64.EFI
```

It signs with sbsign, checks the result with sbverify against the certificate, and writes OUT under a temporary name before renaming it into place, so OUT can be the bench's TFTP root loader (`/srv/governor/esp/EFI/BOOT/BOOTX64.EFI`) without a box ever reading half of it.

## Enrolling

`cargo xtask build` builds the enrollment app, `governor_enroll`, next to each image's ESP, at `enroll/EFI/BOOT/BOOTX64.EFI`. A stick for it holds:

```text
EFI/BOOT/BOOTX64.EFI             the enrollment app
governor/secure-boot/db.auth
governor/secure-boot/KEK.auth
governor/secure-boot/PK.auth
```

Booted from it, the app reads the firmware's `SecureBoot` and `SetupMode`, reads the three files, and checks all of it before it writes anything (`crates/boot/src/secure_boot.rs`, with no I/O):

- the firmware is in setup mode, with no platform key. Otherwise keys are already enrolled, ours or the vendor's, and clearing them is done in the firmware's own setup screens, by hand;
- each file is an authenticated variable as the time-based write takes it: an EFI_TIME with its padding, nanosecond, time zone and daylight fields zero, a revision 2.0 UEFI certificate header of type PKCS #7, a DER signature, then signature lists of X.509 certificates whose sizes add up;
- each holds at least one certificate, since an empty value deletes the variable instead of setting it, and PK holds exactly one.

Then it writes db, KEK and PK, in that order, with non-volatile, boot-services, runtime and time-based authenticated access; the firmware checks each signature. PK goes last because writing it ends setup mode: if db or KEK fails, the firmware is still in setup mode, nothing is half-enrolled that can't be redone, and the app can run again. Its last line says the firmware has left setup mode. From the next start Secure Boot is on, and the loader's first line after leaving the firmware says so:

```text
Secure Boot is on: the firmware checked this image's signature against db
```

or, without it, that the firmware is in setup mode, that a key is enrolled but not enforced, or that the firmware has no Secure Boot.

## On the box

The box's firmware is in setup mode, and its default platform key (`PKDefault`) is Supermicro's own, not AMI's test key, so the PKfail issue doesn't apply to it. Enrolling waits for the BIOS 2.0 update, which also fixes LogoFAIL; the update may reset the variables, so the order is update, then enroll, then make the TPM-held site key. The steps are in the checkoff list. Three things to know:

- once enrolled, every loader the box boots has to be signed with the db key, the netbooted one included, and the enrollment app itself won't run again unless it's signed too;
- enrolling changes PCR 7, so the TPM-held site key ([docs/deployment.md](deployment.md#the-sites-key-in-the-tpm)) is made after it, and made again after any later change to the keys;
- the firmware runs a PCIe option ROM only if db allows it. The box's I210s are on the board, and their network boot driver should be in the firmware itself, which Secure Boot trusts; if netboot stops after enrolling, the driver came from an option ROM, and its hash goes into db before Secure Boot can stay on.

What it doesn't cover yet: revoking a leaked db key (a new db, signed by KEK, and the old key's certificate in dbx), and someone at the box's own keyboard, who can turn Secure Boot off or clear the keys in the firmware's setup screens unless those are behind an administrator password.

## How it's checked

`scripts/secure-boot-check.sh`, in CI, makes test keys at test time in a temporary directory outside the repository, and a second set the firmware never sees. Then, against OVMF's Secure Boot build (`QEMU_SECURE_BOOT=1` in `scripts/qemu-run.sh`: SMM on and the variable store writable only from SMM), on one variable store kept across the runs:

1. the enrollment app enrolls the test keys into the empty store, which starts in setup mode;
2. the QEMU image's loader, signed with the db key, boots, says Secure Boot is on and runs the kernel to success;
3. the same loader unsigned is refused (the firmware's "Access Denied"), and nothing of it runs;
4. the signed loader with one byte changed is refused;
5. the loader signed by the other set's db key is refused;
6. the enrollment app, signed so the firmware runs it, writes nothing now that setup mode is over, and the signed loader still boots.

The box's own firmware is AMI's, not OVMF; only the bench check shows that it takes the same files.
