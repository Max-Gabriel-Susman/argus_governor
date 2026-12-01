# Remote access, and the threat model

**Planned. Nothing in this document is built.** It's the specification remote access (milestone 4d) will be built to, and the threat model the site's design answers to, written first so they can be reviewed first. The choices in it are decided (Nov 30), with the alternatives that were considered under "Considered, and why not". Two of them depart from a first reading of the tools: the certificate's key ID carries the grant's end time, so the reaper needs nothing but sshd's log, and the shell role is `restrict,pty`, since `restrict` alone gives no terminal. Durations marked "to start" are starting points.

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
6. **The record.** At `LogLevel VERBOSE`, sshd logs each certificate it accepts, with its key ID and serial, and each forward it opens. The relay logs each connection to a site's port.
7. **The end.** The operator logs out, or the reaper ends the session when its grant runs out.

## Roles

Each line of the `AuthorizedPrincipalsFile` names a principal, with the options that limit what it may do, as in `sshd(8)`'s authorized_keys format:

| Principal | Options | What it allows |
| --- | --- | --- |
| `<site>.shell` | `restrict,pty` | a shell on the gateway, and nothing else: no forwarding of any kind (`restrict` turns off the terminal too, so `pty` gives it back) |
| `<site>.plc` | `restrict,port-forwarding,permitopen="<plc address>:502",command="/bin/false"` | a forward to the PLC's Modbus TCP port, and nowhere else; no shell, and no command |

`restrict` turns off forwarding, the terminal, the agent and X11, but not running a command: without a forced command, a `plc` certificate could still run `ssh <site> <any command>` on the gateway. So the `plc` role forces `/bin/false`. The operator opens the forward with `ssh -N -L`, which asks for no session, so the forced command never runs; any session the client does ask for runs `/bin/false` and ends. `ForceCommand` in a `Match` block in `sshd_config` would do the same; the option in the principals file keeps everything a role allows on its one line.

A forward to anything not named is refused by sshd. A grant for one site carries that site's principal, so it opens no other site.

## The reaper

Ubuntu 22.04's OpenSSH 8.9p1 checks a certificate's validity when a session starts, and never again: a session started a minute before its certificate expires runs on for as long as the operator stays. `ChannelTimeout` arrived in OpenSSH 9.2, and it ends idle channels, not expired ones. So the gateway runs a reaper, a small service that follows sshd's log in the journal. For each accepted certificate it notes the session's sshd process and the end time from the key ID. When that time comes, or when the certificate's serial shows up in the revocation list, it ends the process, and logs that it did.

## Revocation

Certificates are short, so most of the time expiry is revocation. For an emergency (a lost laptop, an operator who left), the access service adds the key or the serial to a key revocation list (`ssh-keygen -k`). The list reaches sites as a signed target through the update channel ([docs/ota.md](ota.md)), so it's authenticated and its freshness is checked, and the reaper ends any session it names.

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
| Site control (Level 2): the node | it runs only the kernel its loader verified; its limits ship with its image | the PLC's watchdog, and the battery controller's own limits |
| Basic control (Level 1): the PLC and the battery controller, on the field network | **physical isolation only** | the E-stop in the contactor's coil circuit |

The Level 1 field network is trusted only because it's physically isolated: a direct cable, static addresses on a subnet of its own, no default route and no DHCP. Modbus has no authentication, so anything on that network can write the PLC's register table, the trip's reset input included. That includes the debugger function codes that OpenPLC's board firmware always builds in, which can force values, stop the program and reboot the board into its bootloader. Its editor is kept disconnected during drills. A remote `plc` grant puts an operator on that network through the gateway, which is why it's its own role.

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
| A compromised gateway (Level 3) | forge leases, drop telemetry, write the field network | from milestone 5, the node's clamps, which nothing over the link changes, and the lease rules; the PLC's watchdog and the battery controller's own limits below that. Until milestone 5 the gateway is also the site controller, and only Level 1 bounds it |
| Someone on the node's direct cable | serve their own loader over PXE, which can lower the node's security floor | physical access only, for now; Secure Boot on our own keys is the intended answer, and it's open ([docs/ota.md](ota.md#how-the-loader-is-authenticated)) |
| Someone on the field network | write any register, use OpenPLC's debugger function codes | physical isolation, and the E-stop |

### Out of scope

- Recording keystrokes or screens.
- The fleet's own security: its people, its machines, its identity provider.
- Ubuntu's archive and its signing keys, beyond checking them as apt does.
- Keeping the site running through an attack on its uplink: the design chooses to give up the output instead.
- Whether a lease should carry a MAC from the primary host, so a compromised gateway can't forge one. That's an open question; until it's settled, the node's clamps bound what a forged lease can do.

## The drill

Planned with milestone 4d, PASS or FAIL: an expired certificate is refused; a grant that runs out mid-session ends the session; a forward to anything but the named PLC is refused; the tunnel comes back after an uplink outage; and nothing reaches the gateway's sshd except through the tunnel.
