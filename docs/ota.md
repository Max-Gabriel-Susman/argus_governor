# Over-the-air updates

**The gateway's and the host OS's updates are built, and checked by the update drill in CI; the node's (milestone 6) are built, and checked by the node update drill in QEMU under TCG, not run on the box.** This was the specification the updater (milestone 4c) was built to, written first so it could be reviewed first, and it's kept as the design. [As built](#as-built) says what runs, in what formats, and where the build differs. Three decisions are made (Nov 30), each written below with the alternatives that were considered and why they weren't taken: the bundle format and signature scheme, the node's image path, and how the host OS is updated. The question the second left open, how the loader itself is authenticated before it checks the kernel, is answered by Secure Boot with our own keys ([below](#how-the-loader-is-authenticated)). The numbers marked "to start" are the updater's defaults; the drill runs with shorter ones. Nothing here has run on the workstation or the box under systemd ([docs/deployment.md](deployment.md)).

## What it promises

- **The site asks; nothing is pushed.** The updater polls the update server over HTTPS, on a connection the site opens, like every other connection the site has. A Sparkplug command may say an update is waiting, but the artifact always comes over HTTPS.
- **Nothing unsigned runs.** Every artifact is checked against signed metadata before it's installed, and metadata that has expired is refused, so a server that's been frozen or rolled back can't keep a site on an old release.
- **A bad release undoes itself.** Each part has two slots. A new release goes into the inactive one and runs on trial, and unless it passes its health check before a deadline, the updater switches back to the slot that worked.
- **No going back to a known hole.** Each bundle carries a security version, and a device refuses a bundle below the lowest it has confirmed. The one exception is the automatic fallback to the previous slot during a trial.
- **A canary goes first.** Sites are in rollout rings, and a release reaches the next ring only after the one before it has run it.
- **A bad link costs time, not a restart.** Downloads resume where they stopped.
- **The protective limits never wait on an update.** The lease timeout and the local limits work the same during an update as at any other time. An update can cost the site its output for a while, never its limits.

## The parts

| Part | Where | Its two slots |
| --- | --- | --- |
| The gateway, `governor_gateway` | the Level 3 host | two application directories, switched by renaming a symlink |
| The node's kernel | served by the Level 3 host, run on the box | two kernel images on the Level 3 host, one served at a time (decision 2) |
| The updater, `governor_updater` | the Level 3 host | the host OS channel, keeping the previous version |
| The host OS (Ubuntu 22.04) | the Level 3 host | none: a tested snapshot of the archive (decision 3) |

The updater is a separate process from the gateway, under its own systemd unit, so a broken gateway can't stop its own rollback. It keeps its state in its own state directory, written the way the gateway's store promises are written: to a temporary file, synced, renamed over the old one, and the directory synced.

## Decision 1: the bundle format and the signature scheme

**Decided: TUF metadata signed with Ed25519, over plain bundles.**

A bundle is a gzip-compressed tar archive with a `bundle.json` at its head: the part it's for, its version, its security version, the store layouts it reads and the one it writes (for the gateway), and each file with its length and SHA-256. The bundle carries no signature of its own. Its authenticity comes from The Update Framework's metadata, which lists every bundle by length and SHA-256 hash, with the security version again as a custom field.

TUF's four roles, each with its own keys:

- **root** signs the keys of the other three. Its key is offline and used only to rotate keys. Devices ship with the root metadata and follow its versions forward, one at a time.
- **targets** signs the list of bundles: the release key. It's kept off the update server and used once per release, on the build machine (`cargo xtask` gains the command that builds and signs a bundle).
- **snapshot** signs the versions of every targets file, so a server can't mix an old list with a new one.
- **timestamp** signs the current snapshot and expires within a day, so a frozen server is noticed within a day.

The rollout rings go in a role delegated by targets, `rollout`, with an online key on the update server. It says which version each ring should run, and it can name only bundles the targets role has signed. That's Uptane's split between the image repository and the director, reduced to one repository: losing the online keys lets an attacker hold sites back for as long as the metadata they hold stays fresh, or pick among real releases at or above each site's security version, but never install anything the release key didn't sign.

Signatures are Ed25519 (RFC 8032), hashes SHA-256 (FIPS 180-4). The node's kernel also carries a detached Ed25519 signature of its own, made with a separate node release key, because the node's loader runs before any network or clock and can't check TUF metadata (decision 2).

Checking metadata needs the wall clock, which the leases never do. The Level 3 host keeps it with systemd-timesyncd. A clock far enough off makes the updater refuse fresh metadata, or accept metadata that should have expired; the first fails closed (no updates until the clock is right), and the second is bounded by the snapshot and targets versions, which never go backwards.

Considered, and why not:

- **A detached signature per bundle, and nothing else** (signify or minisign style, Ed25519). The least code. But nothing expires, so a server or a mirror can replay an old, validly signed manifest forever, and a stolen signing key can't be rotated without reinstalling every device.
- **RAUC bundles**: a squashfs image with a CMS signature over X.509 certificates, with slot handling and boot loader integration built in. Mature, but built around whole-filesystem slots. The gateway's slots are two directories, and CMS and X.509 bring an OpenSSL dependency and a certificate hierarchy that TUF's key list doesn't need. RAUC has no server or freshness of its own: it would still need something like TUF in front of it.
- **Mender**: a client, a server and signed artifacts, with A/B root filesystems. It brings its own server and device management, which overlap with the Sparkplug host this project already plans, and the same whole-filesystem slots.
- **Uptane in full**: TUF adapted for vehicle fleets, with a director repository that tells each vehicle what to install. The rollout role above borrows its split. A second repository with its own root is more than one fleet of gateways needs.

## Decision 2: the node's image path and its A/B

**Decided: netboot from the Level 3 host, with the two slots kept there.** Built, checked in QEMU under TCG, not run on the box: [as built](#the-nodes-kernel) says where the build differs from this design.

The box has no disk in the main configuration. Its firmware boots over PXE from the Level 3 host, on a direct cable to its first I210 with DHCP and TFTP served on that one adapter only. What it fetches is a small loader, which changes rarely. From milestone 6, when the kernel is split from the loader again, the loader fetches the kernel and its detached signature over the same TFTP server, through the firmware's network stack while boot services are still up, checks the signature against the node release key built into the loader, checks the kernel's security version against the lowest it has confirmed, and only then exits boot services and jumps.

The two slots are two kernels on the Level 3 host's TFTP root, and a `try` file beside them, switched by rename, names the one to boot first. The updater runs the trial: it points `try` at the new slot, asks the node to restart over the serial link (a register the node serves), and waits for the node to report the new kernel's version and good health over the same link. If that doesn't come within the deadline, it points `try` back and asks again. A kernel that hangs before it can serve the link is reset by the watchdog the loader arms before it jumps to a kernel on trial, and boots whatever `try` names by then.

The lowest confirmed security version lives in a UEFI variable the loader keeps, with boot-services access only, so nothing running after the handoff can lower it. The updater marks a kernel confirmed by writing a file beside it in the slot. On its next boot the loader raises the variable to that kernel's security version. Faking that file can only raise the floor to a real release's version, which blocks a fallback but runs nothing unsigned.

### While the Level 3 host is down

The node can't boot while the Level 3 host is down: nothing answers its PXE requests. A node that's already running keeps running, but its leases come through the gateway on that host, so they stop, and the node's own lease timeout takes its output to 0 W within the lease's duration plus the ramp. A node that restarts while the host is down doesn't come up at all, so nothing on the box commands the battery or writes its heartbeat. Then the battery's own heartbeat timeout holds it at 0 W: its controller ramps to 0 W by itself once the heartbeat stops changing, with the PLC's watchdog behind it. That's the fail-safe behavior, and it's the same outcome as a lapsed lease: the site loses its output, never its limits. The outage drill shows the heartbeat timeout on the simulated battery, with the node killed in QEMU; nothing has shown a node that can't boot because the host is down.

Whether the box's firmware keeps retrying the network boot by itself once the host is back, or stops at its boot menu, is to be checked on the box. Until it is, assume the node needs a power cycle after a host outage that outlasted its PXE attempts.

A site that needs the node to boot on its own, without the host, takes local boot media instead: the first alternative below, a loader on a USB stick or the M.2 slot choosing between two kernels. That costs storage on the box and a way to get kernels onto it, and it changes nothing about how the loader itself is trusted.

### How the loader is authenticated

The loader checks the kernel, and UEFI Secure Boot with the project's own keys checks the loader: **built and checked in QEMU, not yet enrolled on the box** ([docs/secure-boot.md](secure-boot.md)). The project's own platform key (PK), key exchange key (KEK) and signature database (db) entry replace the vendor's, and the loader is signed with the db key. The firmware then checks the loader's signature before it runs it, whether it came over PXE or from local media, and refuses one that isn't signed by a key in db. That also protects the security floor: a variable with boot-services access only can be written by anything that runs before the handoff, so without Secure Boot a loader of an attacker's own could lower it.

The keys are made offline and the enrollment app writes them from setup mode; `scripts/secure-boot-check.sh` enrolls test keys into OVMF's Secure Boot build and shows a signed loader booting and unsigned, altered and other-key loaders refused. The box's platform key was checked first, as the PKfail issue requires: the box is in setup mode, and its factory default platform key is Supermicro's own, not AMI's test key. Enrolling on the box waits for its BIOS 2.0 update. Until then, anyone who can plug into the direct cable can serve a loader of their own, and the loader's checks, the floor included, are only as strong as that cable's isolation. The threat model ([docs/remote-access.md](remote-access.md#who-and-what-bounds-them)) counts this.

### Considered, and why not

- **A loader on local media choosing between two kernels by a boot counter.** The loader keeps the counter in a UEFI variable while boot services are up, tries the new kernel a set number of times, and falls back. It works without the Level 3 host, but the box needs storage (a USB stick, or the M.2 slot), which the main configuration does without, and the kernels still have to get there: over TFTP, which is decision 2 with extra steps, or written by something on the box. It stays the choice for a site that needs the node to boot without the host.
- **UEFI `BootNext`** with two boot entries. The firmware does the fallback, but the kernel has to confirm a boot by calling `SetVariable` as a runtime service, which needs runtime services mapped after the handoff and trusts two firmware implementations (OVMF and the box's AMI) to agree.
- **The KVM option**: the node as a guest, with two disk images on the host. The simplest A/B, but it puts Ubuntu under the node, which the main configuration avoids.

## Decision 3: how the host OS is updated

**Decided: apt, pinned to a tested snapshot of the Ubuntu archive, as its own channel.**

The Level 3 host's sources point at a dated snapshot of the Ubuntu archive. A new snapshot date is tested on the bench (the CI checks and the outage drill on a host running it), then published as a TUF target, so the fleet moves to it ring by ring, through the same rollout as the gateway. apt checks the archive's own signatures as it always does. Host OS updates never ride in a gateway bundle and never happen during a gateway trial. The updater itself is a package in this channel, and its unit falls back to the previous version's binary, kept beside it, if the new one fails to start.

What it costs: apt has no rollback. A package update that breaks the host is undone by publishing the previous snapshot, which apt may not be able to downgrade to cleanly. That's acceptable while the fleet is the bench and a handful of sites, and the reason to move to an image-based OS later.

Considered, and why not:

- **An image-based OS**: two root filesystems, switched by RAUC or Mender, or Ubuntu Core's transactional snap updates. Real rollback for the whole host, at the price of a different way to build and run the host, and of partitioning every site's disk for two roots.
- **unattended-upgrades from the live archive.** Security fixes arrive within a day, untested, on every site at once: no canary.

## The update's states

The same lifecycle for the gateway and the node's kernel; where they differ, the row says. The "Power is lost" column is about the Level 3 host, where the updater runs, and says where the update is when the host comes back. The node losing power only restarts the node: it boots whatever the TFTP symlink serves at that moment, and a trial goes on counting toward its deadline.

| State | Event | Next state | Power is lost |
| --- | --- | --- | --- |
| Idle: the active slot confirmed, polling every 15 minutes to start | fresh metadata assigns this site's ring a version above the active one | Downloading | comes back Idle on the active slot |
| | metadata expired, or signed by the wrong keys | Idle, logged and reported | |
| Downloading: HTTP range requests into a partial file in the updater's state directory | the length in the metadata reached | Verifying | comes back Downloading, and resumes from the partial file's length |
| | the server or the link fails | Downloading, after a backoff with jitter | |
| Verifying: the length and SHA-256 against the targets metadata, the security version against the floor; for the node, the kernel's own Ed25519 signature too | all match | Installing | comes back Verifying, from the start |
| | anything doesn't match | Idle; the file is deleted, and the version is marked bad | |
| Installing: unpacking into the inactive slot, syncing, then recording the slot as installed | the slot recorded | Switching, when the ring's maintenance window opens | comes back Installing, and starts over: the inactive slot is never in use |
| Switching. Gateway: stop the gateway, rename the symlink to the new slot, start it. Node: rename the TFTP symlink, ask the node to restart | the switch done | Trial, the deadline starting | the symlink names the old slot or the new one, never neither: comes back RollingBack, which is safe from either |
| Trial. Gateway: within 10 minutes (to start), it must tell systemd it's ready, keep its watchdog fed, reach the link's streaming state and have records acknowledged, and then hold all of that for 2 minutes. Node: within 3 minutes, it must report the new kernel's version and good health over the serial link, then hold it for 2 minutes | the health check passes | Confirmed | comes back RollingBack: a trial that was cut short can't be judged |
| | the deadline passes, or the gateway is restarted by systemd more than twice | RollingBack | |
| Confirmed: the floor raised to the new security version (for the node, on its next boot), the new slot recorded as active | recorded | Idle | comes back Idle on the new slot |
| RollingBack: the symlink back to the old slot; the gateway restarted, or the node asked to restart | the old slot runs and is healthy | Idle on the old slot, and the failure is reported upward. The new version is marked bad and never tried again, unless a power cut caused the rollback: then it's tried again in the next window | comes back RollingBack, which is safe to repeat |

## What an update costs the site

Until milestone 5 the gateway is also the site's controller, so switching the gateway is a restart: a new boot nonce, no lease, and the output from 0 W again until the host sends a lease quoting it. That's why the switch waits for a maintenance window. From milestone 5 the node holds the lease, and a gateway restart costs nothing as long as the host's renewals reach the node within the lease's duration (10 s at most). Switching the node's kernel is a restart of the node, which starts at 0 W under a new boot nonce.

## The gateway's store across a rollback

The gateway's telemetry store has a layout version, and a gateway refuses a store from a later layout rather than misread it. A trial that upgraded the store would leave the old slot unable to open it. Restoring a copy of the store from before the trial is no answer: it would bring back sequence numbers the trial had already used for other samples, which the host would drop as duplicates, and lose the trial's unacknowledged samples.

So a release that changes the layout goes out in two steps: first a release that can read the new layout but still writes the old one, then, once that one is confirmed everywhere, the release that writes the new layout. Rollback only ever goes to the previous slot, and the previous slot can read what the trial wrote. `bundle.json` lists the layouts each release reads and writes, and the updater refuses a bundle whose written layout the active slot can't read.

## Keys

- An offline root key, kept off every networked machine. The Secure Boot platform key and key exchange key, once they're enrolled, are kept the same way.
- Under it, separately: the release keys (TUF's targets role, and the node release key) on the build machine, the online keys (snapshot, timestamp and rollout) on the update server, and the certificate authority for the sites' TLS identities (milestone 4b), so losing one never costs the others.
- Devices pin the root metadata, and through it the release keys. The node's loader pins the node release key, and the box's firmware will pin the key the loader is signed with, through db, once Secure Boot runs on our own keys.
- Each site's own key is a file in the updater's state directory, or a key the TPM holds, usable only while PCRs 0 and 7 hold their expected values ([docs/deployment.md](deployment.md#the-sites-key-in-the-tpm); ECC P-256, because this box's TPM has the ROCA flaw). A measurement counts only when something checks it: a key like that one, or a remote attestation quote.

## As built

Two programs, each a crate with its rules apart from its I/O:

- **`governor_updater`** (`crates/updater`), the site's updater. `check.rs` is the TUF client: it follows the root forward one version at a time, then checks the timestamp, the snapshot, targets and the delegated rollout role, with signature thresholds, versions that never go back and expiry. `machine.rs` is the update's states as a function with no I/O (`step`: the state, the time and one input in, actions out), unit-tested by `tests/machine.rs`, and `tests/metadata.rs` holds the checks to the specification's cases. `main.rs` carries out the actions: HTTPS downloads with range requests, the slots, the gateway's unit, the health file.
- **`governor_fleet`** (`fleet/`), the update server and the commands that make and sign the repository. Which machine runs which command is the point: `keys`, `init`, `bundle` and `release` on the build machine, which holds the root and targets keys; `publish`, `stage`, `promote` and `serve` on the update server, which holds only the snapshot, timestamp and rollout keys. `cargo xtask bundle` builds the gateway and packs it, with the store layouts read from the build itself, and `cargo xtask release` signs a targets list naming it.

The formats:

- **The repository** is TUF's, with consistent snapshots: `metadata/N.root.json`, `metadata/timestamp.json`, `metadata/N.snapshot.json`, `metadata/N.targets.json`, `metadata/N.rollout.json`, and the bundles under `targets/`. Every signature is Ed25519 over the canonical JSON of the signed part (sorted keys, no spaces), the subset of OLPC canonical JSON that TUF uses. Default lives: a year for the root, 90 days for a targets list, a week for the snapshot and rollout, a day for the timestamp. `serve --keys` re-signs the online roles before they expire.
- **A bundle** is a gzip-compressed tar with `bundle.json` first: the part (`gateway` or `host-os`), the version, the security version, the store layouts it reads and the one it writes, and each file's path, length, SHA-256 and mode. The updater checks the archive's length and hash against targets before it opens it, then each file against `bundle.json` as it unpacks, and refuses a path that leaves the slot.
- **The rollout** names, per part, the version each ring should run. `stage` gives a release to the first ring; `promote` gives it to the next only once every site of the ring before has reported it confirmed. `fleet/rollout.json` is the bench's: `canary` (bench-1) and `fleet` (bench-2). The rollout can also name an SSH key revocation list for remote access, by name, length and SHA-256, which `governor_fleet revocations` publishes and the updater installs with `--revocations FILE` ([docs/remote-access.md](remote-access.md#revocation)); every later rollout keeps it until a new list replaces it.
- **Reports**: each site POSTs a JSON line to `/v1/sites/SITE/report` when an update ends (confirmed, rolled back, bad, refused), and the server appends it to `reports.jsonl` in the repository. A report is taken only from the site it's for: the one common name in the client's certificate (`/CN=bench-1`, as `scripts/make-certs.sh` writes it) must be the site the path names, or the server answers 403 and logs why. Without `--client-ca` nothing names the client, so the server takes no reports. `fleet/src/cert.rs` reads the name from the certificate's DER; rustls has already checked the certificate against the client authority by then.
- **The updater's state**: `state.json` in its state directory, the update's state and the metadata it trusts, written to a temporary file, synced, renamed and the directory synced; and `partial`, the download in progress.
- **The gateway's slots**: `/opt/governor/a`, `/opt/governor/b` and the symlink `/opt/governor/current`, switched by making a new symlink beside it and renaming it over.
- **The health file** the gateway writes with `--health`, from its main task: its pid, the time, whether it's ready, whether its link is streaming, and when a record was last acknowledged. A trial counts the gateway healthy when the file is under 3 s old, from the process systemd runs, ready, streaming, with a record acknowledged since the switch. Its `node` part says what the node reported: its boot nonce, which kernel it booted (built in, slot a or slot b, a fallback or not, its version, security version and floor), how old its last telemetry is, and what became of the last restart asked of it (sent, taken, refused, unanswered, or stale when the request named a start that had already ended). With `--node-restart PATH`, the gateway takes a file holding the node's boot nonce from PATH and asks the node to start again ([the register map](register-map.md#the-link-between-the-gateway-and-the-node)).

### The node's kernel

Given `--node-root DIR` (the `governor` directory in the Level 3 host's TFTP root), `--node-key FILE` (the node release key's public half) and `--node-restart FILE` (the file the gateway takes restart requests from, its own `--node-restart`), the updater offers the node part at each check and takes the node's kernel through the same states as the gateway's, with a trial of its own (`Phase::NodeTrial` in `machine.rs`, the slots in `node.rs`):

- **The bundle** holds `kernel.elf` and `kernel.sig`. Beyond TUF's checks, the updater checks the signature against the node release key and requires its version and security version to be the targets list's, so the loader's check and the updater's agree before anything reaches a slot.
- **The install** goes in the slot `try` doesn't name, its `confirmed` mark taken away first, so a kernel is never confirmed before its trial.
- **The switch** points `try` at the new slot and leaves the gateway a restart request naming the boot nonce the node reports now, so a request can't restart a later start.
- **The trial** passes once the node reports a new start, from the new slot at the new version, with fresh telemetry, for the whole hold. Then the slot gets its `confirmed` mark, and the loader raises its floor when it next boots it. A new start of any other kernel rolls back at once, and so does the deadline passing with no new start. While the node is still on the start the switch was made under, the request is made again when the gateway says it went unanswered, and every `--node-reask` seconds otherwise.
- **A rollback** points `try` back at the confirmed slot, or takes it away when there is none (then the loader boots its built-in kernel), and asks for a restart again.

The node's report comes through the gateway's health file: its `node` part above.

All of this is the x86 node's, whose loader boots its kernel from slots. A node on the PSE has no slots and no trial: its image is in the board's SPI flash, written by hand with the board's flash tool, and a bad image is put right the same way, so the updater's node part isn't given to a gateway whose node is the PSE, and the node update drill doesn't run against one.

### Where attestation fits

The gateway can also check the node's start with the TPM ([docs/attestation.md](attestation.md)): its `--attest DIR` is the TFTP root's `governor` directory, where it reads both slots' kernels to know what PCR 12 should hold and leaves the nonce for the next start. An update changes a slot's kernel, so the next start's PCR 12 matches the new kernel, which the gateway then reads from the slot; a start of a kernel in neither slot is refused.

Where the build differs from the design above, or leaves something out:

- **The node's slots are switched by a `try` file**, not a symlink, so the same tree works on a stick with no symlinks, and the loader reads one small file instead of following a link over TFTP ([docs/signed-boot.md](signed-boot.md#which-kernel-boots)).
- **The trial's watchdog is the one the kernel would take**: the Super I/O's when it answers, the firmware's WDAT otherwise, and none on a machine with neither, where a kernel that hangs waits for a power cycle ([docs/signed-boot.md](signed-boot.md#a-kernel-on-trial)).
- **The maintenance window is in UTC** (`--window HH:MM-HH:MM`), a time of day with no weekdays.
- **TLS session resumption is off for a key in the TPM**, so every connection costs a TPM signature. With resumption on, a site whose PCRs had changed kept its sessions.
- **The host OS has no trial.** A snapshot bundle is confirmed once `apt-snapshot.sh` succeeds; apt has no rollback (decision 3).

## The drill

`scripts/update-drill.sh`, run by `scripts/ci.sh`, PASS or FAIL. An update server, two sites (each an updater supervising a gateway) and the stand-in host, as plain processes on loopback, with keys and certificates made for the run in a temporary directory. In order:

1. A targets list signed by a key the root doesn't name: both sites refuse it ("targets: 0 valid signatures, 1 needed").
2. A timestamp that has expired: both refuse it.
3. A bundle changed after it was signed: the canary refuses it as not matching the targets list, and marks it bad.
4. A download killed part way, the updater and its gateway with it: the restarted updater resumes from the bytes it had, with a range request in the server's log. A promote before the canary confirms is refused; the fleet ring starts only after.
5. A release that never becomes healthy: rolled back to the slot before, marked bad and not fetched again, with the fleet ring left alone.
6. A release below the security floor: refused, never downloaded.

Before the first case, a report for bench-1 posted with bench-2's certificate gets 403 and isn't recorded, and one with no certificate doesn't get past TLS.

Each case is judged from the sites' reports in `reports.jsonl`, the server's log and the slots.

### The node update drill

`scripts/node-update-drill.sh`, run by `scripts/ci.sh`, PASS or FAIL. One site, bench-1, the canary ring: an update server, and an updater supervising a gateway that talks to the node over COM3. The node is the QEMU image under TCG, netbooted from a TFTP root whose `governor` directory is the updater's `--node-root`, so what the updater writes is what the loader reads at the node's next start. QEMU gets a WDAT for q35's TCO watchdog and lets a reset reboot the guest. The node starts on 0.9.0 (security version 1) in slot a, confirmed. Five cases:

1. **Good**: 0.10.0 (security version 2) goes into slot b, `try` names b, and the node is asked to restart. It boots b on trial, with the watchdog armed for it, reports the new start for the whole hold, and b is confirmed.
2. **Another key**: 0.11.0, signed by another key, is refused before it reaches a slot and reported bad; `try` still names b and no restart is asked for.
3. **Below the floor**: 0.12.0 at security version 1, after 0.10.0 raised the floor to 2, is refused and never downloaded.
4. **Never starts its node**: 0.13.0, built without a node configuration, boots and never reports. At the deadline the updater points `try` back at b and reports it rolled back; the watchdog armed for the trial resets the node, and the loader boots b again, now raising its floor to 2.
5. **Hangs**: 0.14.0 starts its node and hangs it 5 s later. Its own watchdog resets it, it boots again while `try` still names it and hangs again, and at the deadline it's rolled back and the next reset boots b.

Each case is judged from the server's reports, the updater's log, the slots and `try`, the gateway's health file and the node's console. The watchdog in cases 4 and 5 is QEMU's emulation of the chipset's TCO, not the box's Super I/O.
