# Remote access, and the threat model

**Built, checked in CI's container by the access drill, not run on the box or a real relay.** This is the specification remote access (milestone 4d) was built to, and the threat model the site's design answers to, written first so they could be reviewed first. The choices in it were decided on Nov 30, with the alternatives that were considered under "Considered, and why not". Where the build differs from the first draft, the text says so, and [As built](#as-built) lists the files and the differences. Two of them depart from a first reading of the tools: the certificate's key ID carries the grant's end time, so the reaper needs nothing but sshd's log, and the shell role is `restrict,pty`, since `restrict` alone gives no terminal. Durations marked "to start" are starting points.

## What it promises

- **Nothing dials in.** The gateway holds an outbound tunnel to a relay run by fleet operations. Every session comes back through it, to the gateway only.
- **Access expires like a lease.** An operator gets a short-lived SSH certificate for one site and one role, and an expired one is refused. A session that outlives its grant is ended.
- **The PLC only through a grant that names it.** The gateway is a jump host to the field network, and only for a grant that names the PLC's address and port.
- **Every session is on the record.** Who, when, which grant, and which forwards: connection metadata, on the gateway and on the relay. Keystrokes are not recorded.
- **On site, the console.** When the uplink is down, the way in is the gateway's local console, by someone standing at it.

## How a session goes

1. **The tunnel.** The gateway runs `ssh -N -R` to the relay, kept up by autossh, with `ExitOnForwardFailure=yes` and `ServerAliveInterval` set, so a dead link is noticed and the tunnel is built again. The remote end is a port on the relay's loopback, one per site; the near end is the gateway's own sshd instance, which listens on the gateway's loopback only. The gateway's systemd egress rules allow this connection and the others the site makes, nothing more.
2. **The request.** An operator asks the access service for a grant: a site, a role (`shell` or `plc`) and a length, 1 hour to start, 8 at most. The access service records the request and who approved it.
3. **The certificate.** The access service signs the operator's public key with `ssh-keygen -s`: the principal `<site>.<role>`, validity from now to the grant's end (`-V`), a serial number (`-z`), and a key ID (`-I`) that names the grant and its end time. The key ID is signed with the rest of the certificate, so the gateway can trust what it says.
4. **The connection.** The operator connects through the relay as a jump host to the site's port. The gateway's sshd presents a host certificate signed by the fleet's host CA, which the operator's client trusts with an `@cert-authority` line, so there's no host key to accept by hand.
5. **The checks.** The gateway's sshd trusts user certificates from the access service's CA only (`TrustedUserCAKeys`), refuses passwords and plain keys (`AuthenticationMethods publickey`, and `AuthorizedKeysFile none`, since sshd's default reads `.ssh/authorized_keys` and `.ssh/authorized_keys2`, so leaving the option out would still let a plain key in), refuses certificates in its revocation list (`RevokedKeys`), and maps the certificate's principal to what the session may do through `AuthorizedPrincipalsFile`.
6. **The record.** At `LogLevel VERBOSE`, sshd logs each certificate it accepts, with its key ID and serial, and each forward it refuses. OpenSSH 8.9 doesn't log a forward it allows, at any level, so for a `plc` grant the accepted line is the record that the forward was possible: the role allows one destination and nothing else. The relay logs each login, with the same key ID and serial, since the operator's certificate is what it checks too.
7. **The end.** The operator logs out, or the reaper ends the session when its grant runs out.

## Roles

Each line of the `AuthorizedPrincipalsFile` names a principal, with the options that limit what it may do, as in `sshd(8)`'s authorized_keys format:

| Principal | Options | What it allows |
| --- | --- | --- |
| `<site>.shell` | `restrict,pty` | a shell on the gateway, and nothing else: no forwarding of any kind at the gateway (`restrict` turns off the terminal too, so `pty` gives it back) |
| `<site>.plc` | `restrict,port-forwarding,permitopen="<plc address>:502",command="/bin/false"` | a forward to the PLC's Modbus TCP port, and nowhere else; no shell, and no command |

`restrict` turns off forwarding, the terminal, the agent and X11, but not running a command: without a forced command, a `plc` certificate could still run `ssh <site> <any command>` on the gateway. So the `plc` role forces `/bin/false`. The operator opens the forward with `ssh -N -L`, which asks for no session, so the forced command never runs; any session the client does ask for runs `/bin/false` and ends. `ForceCommand` in a `Match` block in `sshd_config` would do the same; the option in the principals file keeps everything a role allows on its one line.

A forward to anything not named is refused by sshd. A grant for one site carries that site's principal, so it opens no other site.

The certificate itself carries `permit-port-forwarding` for both roles, and `permit-pty` for `shell`, with every other permission cleared. That's for the relay: a jump through it is a forward there (to the site's port), and sshd checks the certificate's permissions before the principals line's. At the gateway the principals line is narrower and wins, so a `shell` grant still opens no forward there. The relay's principals file lets each site's principals open that site's port on its loopback and nothing else, so at the relay too, one site's grant opens no other.

## The reaper

Ubuntu 22.04's OpenSSH 8.9p1 checks a certificate's validity when a session starts, and never again: a session started a minute before its certificate expires runs on for as long as the operator stays. `ChannelTimeout` arrived in OpenSSH 9.2, and it ends idle channels, not expired ones. So the gateway runs a reaper, a small service that follows sshd's log in the journal. For each accepted certificate it notes the session's connection and the end time from the key ID. When that time comes, or when the certificate's serial or key shows up in the revocation list, it finds the sshd processes holding that connection's socket (through `/proc/net/tcp` and each process's open files), sends them SIGTERM, then SIGKILL if the socket is still there after 2 s, and logs that it did. A login with a plain key, or a key ID it can't read, can't happen with the gateway's sshd_config; if one did, the reaper ends it at once rather than let it run with no end.

## Revocation

Certificates are short, so most of the time expiry is revocation. For an emergency (a lost laptop, an operator who left), the access service adds the key or the serial to a key revocation list (`ssh-keygen -k`). The list reaches sites through the update channel ([docs/ota.md](ota.md)), so it's authenticated and its freshness is checked, and the reaper ends any session it names.

The first draft had the list as a signed target. As built, it rides in the rollout instead: `governor_fleet revocations` puts its length and SHA-256 in the next rollout, signed by the rollout key, and the list itself beside the metadata. A target would need the targets key, which lives on the build machine, offline; an emergency can't wait for someone to fetch it. The rollout key is online on the update server, and the rollout's expiry and version make the list fresh: a site that sees an old rollout refuses it as it would for an update. The updater checks the list's length and hash, then installs it where the gateway's sshd reads it (`RevokedKeys`), and sshd reads that file at every login. The length and hash matter: a list cut at a section boundary still parses, as a shorter list.

## Considered, and why not

- **WireGuard** instead of an SSH tunnel. Lighter, and in the kernel since 5.6. But it gives the relay's network a route to the gateway at the IP level, where the tunnel gives it one port, and every session still needs sshd for the certificates, the roles and the record. It runs over UDP, which some site networks block outbound, where an SSH connection on 443 or 22 usually gets out.
- **A commercial overlay network or remote access product.** A third party's coordination servers in the path of every session to critical equipment, and access rules that live outside this repository.
- **Long-lived keys in `authorized_keys`.** Nothing expires, so every departure means touching every site.

## The threat model

### What's worth attacking

- The setpoint path: anything that can make the battery charge or discharge, or stop it.
- The protective limits, and the PLC's fail-safe behavior.
- The telemetry, and the promise that none is lost without being counted.
- The keys: the update keys, the access service's CA, the sites' TLS identities.

### The zones

The site follows the Purdue model, with ISA/IEC 62443 zones and conduits, and each zone holds when the ones above it fail:

| Zone | Trusted because | Bounded by |
| --- | --- | --- |
| Fleet operations (Levels 4 and 5): the primary host, the update server, the relay, the access service | operated by the fleet's own people, behind their own controls | the site's own checks: signatures on every update, certificates on every session, and leases that expire |
| The site boundary (Level 3.5): the gateway's egress rules | | a host filter standing in for a site firewall, not a DMZ |
| Site operations (Level 3): the gateway | it runs only signed releases, and only certificate holders reach it | the node's clamps, from milestone 5 |
| Site control (Level 2): the node | the x86 node, on its own box: it runs only the kernel its loader verified, and its limits ship with its image. A PSE node: only that it's separate from the gateway's software while the host's root is uncompromised ([one box](#one-box-the-pse-node)) | the PLC's watchdog, and the battery controller's own limits |
| Basic control (Level 1): the PLC and the battery controller, on the field network | **physical isolation only** | the E-stop in the contactor's coil circuit |

The Level 1 field network is trusted only because it's physically isolated: a direct cable, static addresses on a subnet of its own, no default route and no DHCP. Modbus has no authentication, so anything on that network can write the PLC's holding registers, the heartbeat included. That includes the debugger function codes that OpenPLC's board firmware always builds in, which can force values, stop the program and reboot the board into its bootloader. Its editor is kept disconnected during drills. A remote `plc` grant puts an operator on that network through the gateway, which is why it's its own role.

### Who, and what bounds them

| Actor | What they can do | What bounds it |
| --- | --- | --- |
| Someone on the internet | reach the update server, the relay and the broker; nothing at the site, which accepts no connections | TLS, certificates, and no listening ports at the site |
| Someone who controls the uplink | cut it, delay it, replay it | a cut stops the leases, and the output goes to 0 W within the lease's duration plus the ramp: availability is lost, never control. Replayed leases fail on their sequence number and boot nonce; replayed updates fail TUF's expiry and version checks |
| A compromised update server | serve old metadata, withhold updates, pick among real releases | it holds only the online keys: it can't sign a release, and nothing below a site's security floor installs |
| A stolen release key | sign a release that every site will accept | the root key rotates it out; the node's clamps and Level 1 still bound what the release can command |
| A compromised relay | see which sites are connected, drop sessions, try each site's port | it has no CA key, so it can't log in anywhere |
| A compromised access service | sign itself a certificate for any site and role | its CA key is separate from the update keys and the TLS identities; every certificate it signs is logged by the gateway; with a `plc` grant it reaches the field network, as an operator could |
| A stolen operator laptop | use a certificate until it expires | grants are short, and the revocation list and the reaper end it sooner |
| An operator acting in bad faith | whatever their grant allows | the grant's scope, the record, and below the gateway the node's clamps and Level 1 |
| A compromised gateway (Level 3) | forge leases, drop telemetry, write the field network | from milestone 5, with the x86 node on its own box, the node's clamps, which nothing over the link changes, and the lease rules; the PLC's watchdog and the battery controller's own limits below that. Until milestone 5 the gateway is also the site controller, and only Level 1 bounds it. With a PSE node, root on the gateway's host can replace the node's limits at its next start ([one box](#one-box-the-pse-node)), so Level 1 is the bound |
| Someone on the node's direct cable | serve their own loader over PXE, which can lower the node's security floor | physical access only, for now; Secure Boot on our own keys is the intended answer, and it's open ([docs/ota.md](ota.md#how-the-loader-is-authenticated)) |
| Someone on the field network | write any register, use OpenPLC's debugger function codes | physical isolation, and the E-stop |

### One box: the PSE node

On the UP Squared 6000 Edge, the node runs on the PSE, a Cortex-M7 inside the same chip as the gateway's host, and the rows above that rest on the node's own loader don't hold for it:

- **Nothing checks the PSE image's signer.** The board's firmware loads it from the SPI flash with the key policy at 0, so any image in the flash runs.
- **Root on the gateway's host can likely write the SPI flash.** The board vendor's flash tool checks its images with EDK II's public test keys, by its own release notes, so a signed-capsule check is no barrier; whether the flash is write-protected from the host at all is one of the board's checks, not yet run.
- **So root on the gateway's host can replace the node's limits at its next start**, as it can a KVM guest's. The node's clamps then bound a compromised gateway process, not a compromised host. Level 1, the PLC's trip and the battery controller's own limits, is the bound, as it is for any actor above it.
- **Nothing measures the PSE's start**, so the gateway can't tell a replaced image from ours ([docs/attestation.md](attestation.md#a-pse-node)).

The x86 node on its own box keeps the rows above as written.

### Out of scope

- Recording keystrokes or screens.
- The fleet's own security: its people, its machines, its identity provider.
- Ubuntu's archive and its signing keys, beyond checking them as apt does.
- Keeping the site running through an attack on its uplink: the design chooses to give up the output instead.
- Whether a lease should carry a MAC from the primary host, so a compromised gateway can't forge one. That's an open question; until it's settled, the node's clamps bound what a forged lease can do.

## As built

| Piece | Where | What it is |
| --- | --- | --- |
| The access service | `crates/access`, the `governor_access` binary | the record of grants, signing with `ssh-keygen`, the revocation list, and the files the gateway and the relay read |
| The record | `grants.jsonl` in the service's directory | one JSON line per event (request, approve, revoke, revoke-key), appended under a lock and synced; read back by replaying it, which refuses anything out of order |
| The reaper | `crates/access`, the `governor_reaper` binary, shipped in the gateway's bundle | follows the gateway's sshd log, ends sessions past their grant or revoked |
| The gateway's sshd | `deploy/ssh/sshd_config`, `deploy/governor-sshd.service` | a second sshd on `127.0.0.1:2222`, for grants only; the host's own sshd, if any, is left alone |
| The tunnel | `deploy/governor-tunnel.service`, settings in `/etc/governor/tunnel.env` | autossh to the relay, as the `governor-tunnel` user |
| The reaper's unit | `deploy/governor-reaper.service` | bound to the gateway's sshd, with only the capabilities it needs to see and end sshd's processes |
| The relay | `fleet/relay/sshd_config.example` | an example: `tunnel` for the gateways' keys, `operator` for grants, no shell for either |
| The operator's client | `fleet/ssh_config.example` | the relay as a jump host, the site by its host certificate |

A grant, from request to certificate:

```bash
governor_access request /srv/access --site bench-1 --role plc --length 1h \
    --key ~/.ssh/governor.pub --requester gabe --reason "check the heartbeat"
governor_access approve /srv/access 1 --approver ops --out ~/.ssh/governor-cert.pub
ssh -N -L 1502:10.98.0.10:502 bench-1
```

Decisions the build made:

- **The key ID** is `grant=SERIAL;site=SITE;role=ROLE;end=YYYYMMDDTHHMMSSZ`, and the reaper refuses one whose serial doesn't match the certificate's. The end is exact; the start is a minute early, for clocks that are a little behind.
- **Lengths** are 1 s to 8 h, 1 h by default. A second is short, but the drill needs grants that end in seconds.
- **Operators' keys** are Ed25519 or ECDSA, on disk or on a security key. RSA is refused, so an RSA key made by a chip with the ROCA flaw (as the box's TPM has) can't be used, and there's one less key type to reason about.
- **Approval** is recorded with the approver's name. An approver who is also the requester is noted on the terminal, not refused: the bench has one person.
- **The list's version** is the number of revocations recorded, so a site can tell an older list from a newer one.
- **Host certificates** name the site as their principal (and `relay` for the relay), last 365 days by default, and operators trust them with one `@cert-authority *` line; the client config's `HostKeyAlias` makes each site's name the one checked, whatever address the jump reaches it at.
- **`ssh-keygen` runs with `TZ=UTC`**, since `-V` reads times in the local zone.

Where the build differs from the first draft: both roles' certificates carry port forwarding (see [Roles](#roles)); allowed forwards aren't logged (see the record above); and the revocation list rides in the rollout, not as a target (see [Revocation](#revocation)).

## The bench's relay

On the bench the relay runs on the workstation, which already stands in for the rest of fleet operations: the primary host, the broker, the update server, the build machine and the access service's machine. The box's uplink is the home LAN: one of its two LAN ports is on it, and the other is the gateway's port on the field network, with a static address and no default route, as that network's rules say. The box's tunnel, the operator and the gateway's broker and update server connections all reach the workstation over the home LAN. The home router forwards no port to the workstation, so nothing on the internet can reach the relay or, through it, the site.

It runs as a second sshd, beside the workstation's own if it runs one, from `fleet/relay/sshd_config.example` with these lines changed:

```
Port 2022
ListenAddress 192.0.2.10
PidFile /run/governor-relay.pid
HostKey /etc/governor-relay/ssh_host_ed25519_key
HostCertificate /etc/governor-relay/ssh_host_ed25519_key-cert.pub
```

`192.0.2.10` stands for the workstation's address on the home LAN, which is `192.0.2.0/24` in these docs. It's never `0.0.0.0`: the workstation is also on the field network (10.98.0.0/24) and on the netboot cable (10.99.0.1/24), and the relay has no business on either. The address has to stay fixed, a reservation on the home router, since the tunnel's drop-in pins it too. The relay's host key is its own, under `/etc/governor-relay/`, and it's the one the access service's host CA certifies as `relay` (`governor_access host-cert /srv/access --site relay --key /etc/governor-relay/ssh_host_ed25519_key.pub --out /etc/governor-relay/ssh_host_ed25519_key-cert.pub`); the workstation's own host key is never certified, so an operator's client trusts the relay and not the machine it happens to run on, and the relay can move to a host of its own later by certifying one new key. The workstation's own sshd, if it runs one, stays as it is: the relay's config allows only its `tunnel` and `operator` accounts, which is right for the relay and would lock the owner out if it replaced the machine's own.

The site's and the operator's settings follow from that address: the tunnel's `tunnel.env` has `RELAY_HOST=192.0.2.10` and `RELAY_PORT=2022`, the tunnel's drop-in has `IPAddressAllow=192.0.2.10`, and the operator's client config has `HostName 192.0.2.10` and `Port 2022` for `governor-relay`.

That's a tradeoff, and on the bench it's a large one. In a fleet the relay holds no CA key, so a relay taken over can refuse, drop or delay sessions and see who connects when, but can't let anyone into a site or read a session (the compromised relay's row in [the threat model](#who-and-what-bounds-them)). The bench gives that bound up. The workstation holds the access service's CAs (`/srv/access`) and all five update keys, root included: it's the bench's build machine, and `governor_fleet keys` writes the five into one directory ([docs/ota.md](ota.md#as-built)). It's also on the field network. So a flaw that reaches the relay's sshd reaches all of them: certificates for any site and role, a new root that every site would follow and so new keys for every role, a signed release, and the PLC's registers. The TLS authority's key isn't kept (`scripts/make-certs.sh` makes it in a directory of its own, signs the set and deletes it); the broker's and the clients' keys in the set are on the workstation, but they belong to services that already run there. What limits it on the bench is exposure. The home LAN plays the internet's part in the threat model: every device on it can reach the relay's port 2022, the broker and the update server, and nothing at the site, which listens on no home LAN address. The relay's sshd takes public keys only (the operators' certificates and the sites' registered tunnel keys), refuses passwords, and runs no command for either account. A fleet gives the relay a host of its own, and the threat model's row holds there.

No port is forwarded to the relay while it's on the workstation, not even for a demonstration: a forward would put the machine that holds the CA keys and every update key behind an internet-facing sshd. A demonstration from outside waits until the relay has a host of its own.

## The drill

`scripts/access-drill.sh`, run by `scripts/ci.sh`, PASS or FAIL, as root, all on loopback. The access service, the relay's sshd from the example, the gateway's sshd from `deploy/ssh/sshd_config`, the tunnel with the unit's own command line, the reaper, and stand-ins for the PLC and for something else on the field network (simulated: each answers with its name). Operators connect as `fleet/ssh_config.example` says, through the relay. In order:

1. Only loopback listens: the gateway's sshd, and the relay's port for the site.
2. A `plc` grant reaches the PLC, and the gateway's log has its key ID and serial.
3. The same grant's forward to anything else is refused, and logged.
4. A `plc` grant runs no command.
5. A `shell` grant gets a shell, and no forward to the PLC.
6. Another site's grant, a certificate from another CA and a plain key are refused.
7. An expired certificate is refused.
8. A grant that runs out mid-session: the reaper ends the session.
9. An uplink outage (simulated: the relay's sshd is stopped, then started again): the tunnel comes back, and the PLC is reached through it.
10. A revocation, with `governor_access revoke` and `governor_fleet revocations`: the updater installs the list from the rollout, the gateway's sshd refuses the certificate, the reaper ends its open session, and a new grant still works.

Two settings differ from the repository's configs: `UsePAM no`, since PAM's session modules want a login system a container doesn't have, and `StrictModes no`, since the drill's files live under a temporary directory. The drill adds its users to `/etc/passwd` and its kin inside a mount namespace of its own; CI's container can't make one, so there `ACCESS_DRILL_THROWAWAY=1` lets it change the files in place and put them back.

Not run yet: the gateway's sshd, tunnel and reaper under systemd on the box, and a relay on a real host across the internet.
