# Deploying the gateway

**Built and checked in CI's container, not installed on a real host yet.** The files in `deploy/` are how a site runs the gateway and its updater under systemd on Ubuntu 22.04: the units, their users, the host OS's archive snapshot, the site's key in the TPM, remote access (the gateway's own sshd, the tunnel and the reaper), and the KVM option's guest node. `scripts/deploy-check.sh` checks every unit with `systemd-analyze verify` and that the units that open serial ports can see them, and listens on a socket standing in for systemd's to check that the gateway says it's ready, pings the watchdog every second and says when it's stopping; and `scripts/tpm-check.sh` checks the TPM key against swtpm, a software TPM. Neither the workstation nor the box has run them under systemd yet.

## The files

| File | What it is |
| --- | --- |
| `deploy/governor-gateway.service` | The gateway, as user `governor`, from `/opt/governor/current`. It tells systemd when it's ready and feeds a 10 s watchdog from its main task; its store is in `/var/lib/governor` and its health file in `/run/governor` |
| `deploy/governor-gateway.service.d/site.conf.example` | A drop-in naming the addresses the gateway may reach: the broker, and the node when it's reached over TCP on another machine |
| `deploy/governor-updater.service` | The updater, as root: it switches the gateway's symlink, restarts the gateway's unit and starts the host OS update |
| `deploy/governor-updater-previous.service` | The previous updater binary, which systemd starts if the new one fails to start three times in two minutes |
| `deploy/governor-apt-snapshot@.service` | One move of the host to an archive snapshot, the snapshot's date as the instance name |
| `deploy/apt-snapshot.sh` | What that unit runs: sources for one snapshot date, then an upgrade to it |
| `deploy/apt/ubuntu-snapshot.sources.in` | The sources file it fills in, in apt's deb822 format |
| `deploy/host-os-update.sh` | What the updater runs for a host OS bundle: it starts the snapshot unit for the bundle's date |
| `deploy/governor.sysusers.conf` | The users, for systemd-sysusers: `governor` for the gateway, `governor-operator`, the account every operator's certificate logs in to, `governor-tunnel`, which holds the tunnel's key, and `governor-node`, for the KVM option's guest |
| `deploy/ssh/sshd_config` | The gateway's second sshd, for remote access only ([docs/remote-access.md](remote-access.md)): `127.0.0.1:2222`, certificates from the access service's CA and nothing else, the revocation list the updater installs, and `LogLevel VERBOSE` for the record |
| `deploy/governor-sshd.service` | That sshd, checked with `sshd -t` before it starts and before a reload, reaching nothing but loopback |
| `deploy/governor-sshd.service.d/plc.conf.example` | A drop-in naming the PLC's address, for a site with a `plc` role: the forward to it is a connection sshd opens |
| `deploy/governor-tunnel.service` | The outbound tunnel to the relay, autossh as `governor-tunnel`, settings in `/etc/governor/tunnel.env` |
| `deploy/governor-tunnel.service.d/relay.conf.example` | A drop-in naming the relay's address, the one place the tunnel may reach |
| `deploy/governor-reaper.service` | The reaper, bound to the gateway's sshd: it ends sessions past their grant or revoked, with only the capabilities to see and end sshd's processes |
| `deploy/tpm-site-key.sh` | The site's TLS key in the TPM: makes it, prints its public half, signs with it |
| `deploy/governor-node.service` | The KVM option ([the README](../README.md#the-kvm-option)): the node as a KVM guest, QEMU as `governor-node` with only `/dev/kvm`, the serial ports and VFIO's devices, and loopback only, settings in `/etc/governor/node.env`. Not used in the main configuration, where the node runs on the bare metal |
| `deploy/node-kvm.sh` | What that unit runs: `prepare` as root, which sets the passed-through ports' receive FIFOs to interrupt at every byte and, with `NODE_NIC`, checks the second I210's IOMMU group and hands it to vfio-pci ([docs/nic.md](nic.md#the-kvm-option)), then `run`, the guest; `print` shows its QEMU command line |

## Installing (not run yet)

On the Level 3 host, as root, with the gateway and updater built (`cargo build --release -p governor_gateway -p governor_updater`):

```bash
install -D -m 644 deploy/governor.sysusers.conf /etc/sysusers.d/governor.conf
systemd-sysusers
install -d /opt/governor/a /opt/governor/updater /opt/governor/deploy/apt /etc/governor
install -m 755 target/release/governor_gateway /opt/governor/a/
ln -sfn a /opt/governor/current
install -m 755 target/release/governor_updater /opt/governor/updater/
cp /opt/governor/updater/governor_updater /opt/governor/updater/governor_updater.previous
install -m 755 deploy/apt-snapshot.sh deploy/host-os-update.sh deploy/tpm-site-key.sh /opt/governor/deploy/
install -m 644 deploy/apt/ubuntu-snapshot.sources.in /opt/governor/deploy/apt/
install -m 644 deploy/*.service /etc/systemd/system/
```

The updater's unit passes `--revocations /var/lib/governor-updater/revoked.krl`, where it installs the revocation list from the rollout; `governor-updater-previous.service` doesn't, since an older binary may not know the option.

Then the site's settings, which aren't in the repository: `/etc/governor/gateway.env` with `GOVERNOR_GATEWAY_ARGS`, `/etc/governor/updater.env` with `GOVERNOR_UPDATER_ARGS`, and a drop-in for each unit with the addresses it may reach. Then `systemctl daemon-reload` and `systemctl enable --now governor-gateway governor-updater`. The checkoff list outside the repository has the same steps, with what to look for at each.

## Remote access (not run yet)

On the access service's machine, once: `governor_access init /srv/access`, which makes its two CAs. Then for each site, with the gateway installed as above and `openssh-server` and `autossh` from Ubuntu's archive (installing `openssh-server` starts Ubuntu's own sshd on port 22, and the first line below turns it off: nothing at the site listens on its uplink, and the way in is the relay or the console. The gateway's sshd is separate):

```bash
systemctl disable --now ssh
install -d -m 755 /etc/governor/ssh /etc/governor/tunnel
install -m 644 deploy/ssh/sshd_config /etc/governor/ssh/
ssh-keygen -t ed25519 -N '' -f /etc/governor/ssh/ssh_host_ed25519_key
# on the access service: sign it, and copy the certificate and user_ca.pub back
governor_access host-cert /srv/access --site bench-1 --key ssh_host_ed25519_key.pub \
    --out ssh_host_ed25519_key-cert.pub
install -m 644 user_ca.pub ssh_host_ed25519_key-cert.pub /etc/governor/ssh/
governor_access principals --site bench-1 --plc 10.98.0.10:502 >/etc/governor/ssh/principals
# an empty revocation list, until the first rollout brings one: sshd refuses
# every key if the file it names can't be read
install -d -m 700 /var/lib/governor-updater
ssh-keygen -k -f /var/lib/governor-updater/revoked.krl
# the tunnel's key, and the relay's host CA pinned
ssh-keygen -t ed25519 -N '' -f /etc/governor/tunnel/id_ed25519
chown governor-tunnel: /etc/governor/tunnel/id_ed25519
printf '@cert-authority * %s\n' "$(cat host_ca.pub)" >/etc/governor/tunnel/known_hosts
printf 'RELAY_HOST=relay.example.net\nRELAY_PORT=22\nSITE_PORT=10001\n' >/etc/governor/tunnel.env
install -D -m 644 deploy/governor-tunnel.service.d/relay.conf.example \
    /etc/systemd/system/governor-tunnel.service.d/relay.conf   # then set the relay's address
install -D -m 644 deploy/governor-sshd.service.d/plc.conf.example \
    /etc/systemd/system/governor-sshd.service.d/plc.conf       # then set the PLC's address
systemctl daemon-reload
systemctl enable --now governor-sshd governor-reaper governor-tunnel
```

On the relay, the tunnel's key goes in with its port (`governor_access tunnel-key --site bench-1 --port 10001 --key id_ed25519.pub`), and the site joins the relay's principals file (`governor_access relay-principals --sites FILE`). `fleet/relay/sshd_config.example` is the relay's sshd_config, and `fleet/ssh_config.example` the operator's client config. On the bench the relay runs on the workstation, with no port forwarded to it; [docs/remote-access.md](remote-access.md#the-benchs-relay) says how, and what that costs.

The site's TLS certificate for the update server must name the site (`/CN=bench-1`, as `scripts/make-certs.sh` writes it): the server takes a report only from the site its certificate names.

## The network

Every unit starts with `IPAddressDeny=any` and `IPAddressAllow=localhost`, so a unit reaches nothing but loopback until a drop-in names more. The addresses allowed are the peers of the connections each unit opens or takes: for the gateway, the broker and the battery and PLC on the site's LAN; for the updater, the update server; for the tunnel, the relay. The gateway's sshd takes connections only from the tunnel, on loopback, and opens one kind: a `plc` grant's forward, so a site with that role allows the PLC's address in its drop-in and nothing else. systemd enforces this with a BPF program on the unit's cgroup, so it holds whatever the binary does.

The host OS update runs in its own unit, `governor-apt-snapshot@.service`, which reaches the archive mirror. That keeps the updater's own list to the update server.

## The state disk

On the bench, the Level 3 host's disk isn't encrypted. What's on it: the telemetry store, the updater's state and download, and the site's TLS key, unless that key is in the TPM. Someone who takes the disk can read the store and use a file key to connect as the site.

A real site encrypts the partition that holds `/var/lib` with LUKS2, unlocked at boot by the TPM, so the disk alone is useless and the host boots unattended. On Ubuntu 22.04 that's clevis (`clevis-luks`, `clevis-tpm2`, `clevis-initramfs`), binding a LUKS key slot to PCRs 0 and 7 with an ECC key: `clevis luks bind -d DEVICE tpm2 '{"pcr_ids":"0,7","key":"ecc"}'`. ECC because this box's TPM, an Infineon SLB9665 at firmware 5.51, has the ROCA flaw (CVE-2017-15361): RSA keys it generates can be factored from their public half, so nothing here asks it for one. systemd-cryptenroll would also work on a newer systemd; on 22.04's systemd 249, which key type it asks the TPM for hasn't been checked, so it isn't the choice. A passphrase slot stays as the fallback for when the PCRs change (a firmware update, a change to Secure Boot's keys), and the binding is redone after such a change. None of this has run on the box.

## Host OS updates

The host's Ubuntu packages come from one dated snapshot of the archive (docs/ota.md, decision 3). `deploy/apt-snapshot.sh STAMP` writes `/etc/apt/sources.list.d/ubuntu-snapshot.sources` for that date at snapshot.ubuntu.com, refreshes the package lists, and upgrades to what the archive held then, keeping every configuration file. If the lists can't be refreshed, it puts the previous date's sources back. It refuses to run while `/etc/apt/sources.list` still has deb lines, so apt sees only the snapshot. It never reboots: when an upgrade needs one, it says so.

A new snapshot date reaches the fleet as a host OS bundle holding one file, `snapshot.txt`, through the same rollout as the gateway. The updater checks the bundle against the signed metadata, then runs `deploy/host-os-update.sh` with the date, which starts `governor-apt-snapshot@DATE.service`.

The check runs `apt-snapshot.sh` for real in CI's container only as `--print` and with dates it must refuse. A full move, an upgrade to one date and back to the one before after a bad date, was run by hand in an Ubuntu 22.04 container; not on a real host.

## The site's key in the TPM

The site's TLS identity, which the update server can require, can be a key the TPM holds and never releases. `deploy/tpm-site-key.sh create DIR` makes an ECC P-256 signing key under an ECC primary key, with a policy that lets it sign only while PCRs 0 and 7 (the firmware, and Secure Boot's state and keys) hold what they held when it was made. It has no password route around the policy. The TPM keeps nothing: `DIR` holds the key's blobs, which only this TPM can load, and its public half as `key.pem`, which `scripts/make-certs.sh` certifies (`make-certs.sh DIR site=key.pem`). The updater signs its TLS handshakes through it with `--key-command "/opt/governor/deploy/tpm-site-key.sh sign DIR"`, and turns off TLS session resumption for such a key, so every connection is signed by the TPM and a changed PCR stops the site at its next connection.

Make the key after the box's firmware update and Secure Boot enrollment, since both change PCRs 0 and 7, and make it again after any later change to either.

`scripts/tpm-check.sh` runs this against swtpm: the key's type and policy, its signature checked by openssl, the updater fetching metadata through a TLS handshake the TPM signed, and with PCR 7 extended, the TPM refusing to sign and the server serving nothing more. On the box's real TPM it hasn't run.

The MQTT uplink still takes its key from a file; moving it to the TPM the same way is still to do.
