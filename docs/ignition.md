# Ignition as the primary host

Planned. Nothing on this page has been run. The files are in `scada/`, written to be brought up by hand. Until someone has, every step here is a plan and every claim about how Ignition or MQTT Engine behaves is unchecked.

Ignition Maker Edition takes the stand-in host's place as the primary host: it leases the site its setpoints as Sparkplug B NCMDs, takes the four step commands from buttons on a Perspective view and from the decoder adapter, and shows the site's telemetry with alarms. The site doesn't change: it still takes nothing but leases, and every protective limit stays in force at the site whatever Ignition sends.

The gateway's Sparkplug uplink, its default, is in, with `scripts/make-certs.sh` and the plain broker's config, and the stand-in host's Sparkplug mode, which plays the same part as Ignition in the tests and the drill. The decoder adapter's Sparkplug mode isn't in yet (the Status table in the README says where it stands). The steps below say where it's needed.

## What runs where

| What | Where | Address |
| --- | --- | --- |
| Ignition Maker Edition 8.3, with Cirrus Link's MQTT Engine module | Docker, `scada/compose.yaml`, service `ignition` | `http://127.0.0.1:8088` |
| Mosquitto 2, the MQTT broker | Docker, the same file, service `mosquitto`, in Ignition's network | `127.0.0.1:8883`, TLS, a client certificate required |
| `governor_gateway`, the site, as a Sparkplug edge node | the workstation, as a plain process | connects to `127.0.0.1:8883` |
| `governor_input`, the decoder adapter, as the edge node `argus-input` | the workstation, as a plain process | connects to `127.0.0.1:8883` |

Both ports are published on 127.0.0.1 only, so nothing outside the workstation reaches either.

### Why the broker runs in Docker beside Ignition

The broker has to be reachable from Ignition inside its container and from the gateway on the workstation, and its certificate names 127.0.0.1 and localhost. A broker run as a plain process, listening on the workstation's 127.0.0.1, can't be reached from a container on Docker's usual network, and running Ignition in the workstation's own network instead would put its web interface on every address the workstation has. So compose runs Mosquitto as a second service in Ignition's network namespace: 127.0.0.1 is then the same address to Ignition as it is to the gateway, the one certificate is good for both, and the broker's port is published on the workstation's 127.0.0.1 beside Ignition's. Its configuration, `scada/mosquitto/compose.conf`, has the same settings as the plain broker the tests run, `scada/mosquitto/mosquitto.conf` (a certificate from our own authority required, the certificate's name as the user name, nothing anonymous), except that it listens on every address inside that namespace, since Docker forwards a published port to the container's own address rather than to its 127.0.0.1, and that it takes TLS 1.2 and up where the plain broker takes 1.3 and up: whether MQTT Engine speaks 1.3 hasn't been checked.

The cost: the broker shares Ignition's network, so recreating the `ignition` container takes the broker's network with it, and `docker compose up -d` brings both back. The broker the tests and the drills run is still a plain process of their own, on a free port.

## Bringing it up

### 1. What you need first

- Docker, with the compose plugin.
- A Maker Edition license key and an activation token, from your Inductive Automation account. The license is leased, so the gateway needs an internet connection to activate and to keep it.
- The MQTT Engine module file (`.modl`) for Ignition 8.3, downloaded from Cirrus Link.
- Certificates: an authority, the broker's certificate, and one for each client. `scripts/make-certs.sh` makes them, in a directory outside the repository (it refuses one inside):

  ```bash
  scripts/make-certs.sh ~/governor-certs bench-1 ignition argus-input
  ```

  `bench-1` is the site, `ignition` is Ignition's MQTT Engine and `argus-input` the decoder adapter. Name every client now: the authority's key is deleted once it has signed these, so adding one later means a new set. Each certificate's name is its user name at the broker, and the broker's access list, `scada/mosquitto/acl`, which compose mounts beside its config, decides by it what each client may publish and receive: each its own node's messages, and `ignition` a primary host's too.

### 2. The settings

From `scada/`:

```bash
cp .env.example .env
mkdir -m 700 secrets
read -rs -p "admin password: " pw && printf '%s' "$pw" > secrets/gateway-admin-password && unset pw
chmod 644 secrets/gateway-admin-password
```

Then fill in `.env`: the admin user name, the license key, the activation token, the path to the `.modl` file, the certificate directory, and your user and group IDs (`id -u` and `id -g`), which the broker runs as so it can read its key, which only you can (started as root, the image's mosquitto would switch to its own user, who can't: inferred from mosquitto's behavior as a plain process, not yet seen in the container). Of the certificate directory, compose mounts only `ca.crt`, `broker.crt` and `broker.key` into the broker, never the clients' keys. The password file has to be readable by the user inside Ignition's container, hence the 644; the `secrets` directory itself is 700, so nobody else on the workstation can reach it. `.gitignore` keeps `.env` and `secrets/` out of the repository.

### 3. Up

```bash
docker compose up -d
docker compose logs -f
```

The first start takes a few minutes while the gateway activates its license and installs MQTT Engine. Then open `http://127.0.0.1:8088` and log in as the admin user.

### 4. MQTT Engine

In the gateway's web interface, under MQTT Engine's settings:

- Add a server: `ssl://127.0.0.1:8883`, with `ca.crt` as the authority, and `ignition.crt` and `ignition.key` as the client certificate and key.
- Set the Primary Host ID to `ignition`, the name on its certificate: the broker's access list (`scada/mosquitto/acl`) lets only the `ignition` certificate publish `spBv1.0/STATE/ignition`, and only it and `host` send a node commands, so another ID would need its own lines there. MQTT Engine then publishes Sparkplug 3.0's STATE for it on `spBv1.0/STATE/ignition`, online and retained, with an offline will. Start the gateway with the same ID as its primary host, so it publishes its NBIRTH only while Ignition is online.
- Make sure MQTT Engine lets tag writes through as NCMDs (it has settings to block node and device commands).

### 5. The site

In a terminal on the workstation, start the gateway as a Sparkplug edge node against the broker, with `bench` as its group, `bench-1` as its edge node and `ignition` as its primary host. The group and the edge node are its defaults, so only the primary host needs saying:

```bash
cargo run -p governor_gateway -- --certs ~/governor-certs --primary-host ignition
```

Once it's born, MQTT Engine shows its metrics under `[MQTT Engine]Edge Nodes/bench/bench-1`: the `Site/` metrics from the NBIRTH, the `Lease/` metrics Ignition writes, and the `Telemetry/` metrics from each NDATA.

### 6. The tags

`scada/export/tags.json` is a tag export for the `default` provider, written by hand, not exported from a gateway. In the Designer's Tag Browser, with the `default` provider selected, use the import button, pick JSON, and import the file at the top of the provider. Do it after step 5, once the site is born, so the reference tags find their sources. It makes two folders:

- `Governor/Held`, three memory tags: the setpoints Ignition holds, as the stand-in host holds its own.

  | Tag | Type | Starting value |
  | --- | --- | --- |
  | `Governor/Held/setpoint_w` | Integer (Int4) | 0 |
  | `Governor/Held/setpoint_var` | Integer (Int4) | 0 |
  | `Governor/Held/changes` | Long (Int8) | 0 |

  `changes` counts every change to them, which tells the lease timer to send a fresh lease at once. Only the step handler should write them.
- `Governor/Site`, reference tags to the site's MQTT Engine tags under `[MQTT Engine]Edge Nodes/bench/bench-1`: `online` (`Node Info/Online`), `soc_permille`, `output_w`, `output_var`, `lease_w` and `lease_var` from `Telemetry/`, and `lease_state` and `plc_state` from `Site Health/`. The view binds to these and the alarms sit on them, so neither depends on how MQTT Engine keeps its own tags.

### 7. The scripts

`scada/scripts/` has three Jython modules. Make a project library folder `governor` and paste each into a script of the same name:

| File | Project library script | What it does |
| --- | --- | --- |
| `stepping.py` | `governor.stepping` | the stand-in host's four step commands, copied from `sim/upstream/src/setpoints.rs` |
| `steps.py` | `governor.steps` | the step handler: every step goes through here, from the buttons and from the decoder adapter |
| `lease.py` | `governor.lease` | the lease timer |

Check the stepping first. In the Script Console:

```python
print governor.stepping.check_cases(system.file.readFileAsString("/governor/scripts/step-cases.txt"))
```

It prints `[]` when Ignition's copy of the rules agrees with every case in `step-cases.txt`, and the cases it disagrees with otherwise. compose mounts `scada/scripts/` read only at `/governor/scripts` for this. The same table is checked against the stand-in host's rules and against the model in their property test by a test in `governor_upstream`, so the three agree case for case. `scada/scripts/test_scripts.py` checks the plain-Python parts of all three modules on Python 3 (`python3 -m unittest discover -s scada/scripts -v`), and `scripts/ci.sh` runs them on every push; Ignition runs them on Jython 2.7, which those tests don't reach, so this console check is the one that counts.

Then the gateway events:

- A timer script, fixed delay, every 500 ms: `governor.lease.tick()`. It leases the site the held setpoints whenever the site is online: the boot nonce from the site's NBIRTH (always below 2^53, so Ignition's signed 64-bit integers hold it unchanged), a sequence above the last lease the site accepted, a duration of 6 s, renewed every 2 s, and sent at once when the held setpoints change. With the held setpoints outside the ranges or the rating it sends nothing. If the timer stops, or Ignition does, the last lease runs out and the site ramps its output to 0 W and 0 var: that's the site's fail-safe behavior, and it doesn't need Ignition.
- For the decoder adapter, tag change scripts on its edge node, `[MQTT Engine]Edge Nodes/bench/argus-input`: when it comes online (an NBIRTH), `governor.steps.on_input_birth()`; when it goes offline (an NDEATH), `governor.steps.on_input_death(bdSeq)` with the NDEATH's bdSeq; and when `Input/sequence` changes (an NDATA), `governor.steps.on_input_step(run_nonce, sequence, command)` with the NDATA's three `Input/` metrics. The step handler takes a step only from a born node, only from the run its latest NBIRTH announced, and only with a sequence above the last one taken from that run, the same check as `Steps` in `crates/sparkplug/src/input.rs`. Then it steps the held setpoints by the stand-in host's rules. Ignition can run these scripts and the buttons' actions on more than one thread at once, so the step handler takes a lock for its check and another for each read, step and write of the held setpoints: two steps at once are applied one after the other, never both from the same starting point. (The adapter's Sparkplug mode isn't built yet. Until it is, the adapter sends to the stand-in host's command port only.)

### 8. The Perspective view

`scada/export/perspective/views/Governor/Site` is the view, written by hand: `view.json` and its `resource.json`. Make a Perspective project named `governor` if there isn't one, then copy the view into it, from `scada/` on the workstation:

```
docker compose cp export/perspective/views/Governor \
  ignition:/usr/local/bin/ignition/data/projects/governor/com.inductiveautomation.perspective/views/
```

and in the Designer, **File > Update Project**, so the view `Governor/Site` shows under Views. It shows, from the `Governor/Site` and `Governor/Held` tags:

- Whether the site is online.
- State of charge: `soc_permille` as a percentage (divided by 10), or "unknown".
- Real and reactive output.
- The lease state, from the site's own word: never held, valid or lapsed.
- The leased setpoints, or "no lease" when `lease_w` is null; beside them, the held setpoints.
- The PLC's trip: TRIPPED, STARTING, RUNNING or STOPPING, or "unknown" when `plc_state` is null.
- The four step buttons, each with an action script that calls the step handler and shows its answer under the buttons:

  ```python
  def runAction(self, event):
      self.view.custom.reply = governor.steps.on_button("real-up")
  ```

  with `real-down`, `reactive-up` and `reactive-down` on the other three. The answer reads like the stand-in host's command port: `held 3500 W, 1500 var`, or `refused: real power is at its limit, 5000 W; held 5000 W, 0 var`. One answer is Ignition's own: if writing the held setpoints fails, it answers `failed: the held setpoints weren't all written; check them`, since some of the three tags may have changed. Held setpoints left outside the rating that way send no lease, and the last one runs out.

Alarms, on the `Governor/Site` tags, from the same import:

- State of charge: low below 100 permille, high above 900, medium priority. Placeholders, to set to the battery's real window.
- The lease: `lease_state` equal to 2, lapsed, high priority. That's the site's own word on its lease, so the alarm doesn't have to guess a lapse from a null `lease_w` and a timer.
- The PLC's trip: `plc_state` equal to 0, TRIPPED, critical priority. It clears when the trip is reset on site and the site's next report shows it. A null `plc_state` (the gateway run without `--plc`, or no reading in the last 500 ms) raises nothing: the view shows it as unknown.

`scada/export/test_export.py` checks the files against the rest of the repository on every push (`scripts/ci.sh`): every tag the view binds is in the tag export, every reference tag points at the site's node and a metric in [the metric table](sparkplug.md), the held setpoints are the tags the scripts write, with their types, the buttons send the four step commands, and the alarms are the three above. Whether Ignition takes the files is for the first bring-up.

## The step commands

The buttons and the decoder adapter step the same held setpoints, by the stand-in host's rules:

| Command | What it does | Step | Range |
| --- | --- | --- | --- |
| `real-up` | discharge more | +500 W | to 5000 W discharging |
| `real-down` | discharge less, then charge | -500 W | to 5000 W charging |
| `reactive-up` | inject more reactive power, or absorb less | +550 var | to 2200 var injecting |
| `reactive-down` | absorb more reactive power, or inject less | -550 var | to 2200 var absorbing |

Within the inverter's 5000 VA rating, real power first: a real step cuts the held reactive setpoint back to what the rating leaves beside the new real one, and a reactive step stops at what it leaves. A step a limit cuts short goes as far as the limit; a command a limit stops entirely is refused and changes nothing. `scada/scripts/step-cases.txt` lists the cases, among them every kind of limit.

## To check on the first bring-up

These are the points the files depend on that couldn't be checked without Ignition. Each says what goes wrong if it doesn't hold.

- The lease as one NCMD. The lease timer writes the six `Lease/` tags in one `system.tag.writeBlocking` call, and the site applies a lease only when all six arrive in one NCMD. If MQTT Engine sends one NCMD per tag instead, the site refuses each part, no lease is ever applied, and the output stays at 0 W and 0 var: safe, but nothing works. The gateway's log shows the refusals. The fix would then be a different way to publish the NCMD, or a change to how the site takes a lease, and that's a decision to make before changing either.
- The name of MQTT Engine's tag for whether an edge node is online. `lease.py` reads `Node Info/Online` under the site's node. If it's called something else, `SITE_ONLINE` at the top of the script changes, and until it does no lease is sent.
- The order of the adapter's tags. An NDATA updates its three `Input/` tags, and the tag change script on `Input/sequence` reads the other two. If MQTT Engine can fire it before it has updated `Input/command` and `Input/run_nonce`, a step could go out with the previous command. Watch the step handler's log (`governor.steps`) against the adapter's output on the first run.
- The adapter's birth and the step just after it. `on_input_birth` reads `Input/sequence` after the NBIRTH has arrived, so an NDATA that came straight after it may already have changed the tag. Tags can't tell the two apart, so this can't be closed from a tag change script. Within a run the sequence only rises, so the worst it does is skip the steps in that gap as already taken; it never takes one twice. If the logs show steps skipped right after a birth, that's why.
- How MQTT Engine shows a birth and a death, and the bdSeq of each, as tags. The step handler needs both, with the bdSeq, for the check above.
- The export's format. `tags.json` follows Ignition's JSON tag export (`tagType`, `valueSource`, `dataType` as `Int4`, `Int8` and `Boolean`, `sourceTagPath`, and alarms with `mode` as `BelowValue`, `AboveValue` and `Equality`), and `view.json` and `resource.json` follow Perspective's resource files, as the plan read the 8.3 documentation; none of it came from a running gateway. If the import refuses a key, or the view doesn't show after the copy, fix the file, then export the working version from the gateway and replace it, so the repository holds what Ignition wrote.
- A reference tag to an MQTT Engine tag whose metric is null. The site sends `lease_w`, `lease_var` and `plc_state` as null when it has no lease or no PLC reading; the view and the alarms assume the reference tag reads null too, with good quality. If it reads bad quality instead, the view shows the last value or an error, and the trip alarm may hold its last state.
- The copied view's ownership. `docker compose cp` may leave the files owned by root in the container; if the Designer can't save the view after editing it, change their owner to the user the gateway runs as.
- The image tags in `compose.yaml` (`inductiveautomation/ignition:8.3.0` and `eclipse-mosquitto:2.0.18`), and the environment variables, which follow Ignition 8.3's Docker documentation as the plan read it.

## Not done yet

- `Telemetry/Ack`. Ignition doesn't acknowledge the site's telemetry, so the gateway keeps every record in its store and, once that's full, refuses new ones and counts them as dropped. The stand-in host acknowledges the highest sequence it has stored in order, once a second. Doing the same from Ignition depends on how MQTT Engine hands over the records the site sends with `is_historical`, its replays and an outage's backlog (to the historian, or as tag changes), which needs checking on the bench first. When it does acknowledge, it writes `Telemetry/ack_stream` in the same NCMD as `Telemetry/Ack`, with the stream from the site's latest NBIRTH: the site refuses an acknowledgment without it, and deletes nothing for one that names another stream.

## What it isn't

Maker Edition is licensed for personal, non-commercial use by an individual, so this runs on our own hardware under our own account. It's a bench host for a simulated battery, not a certified control system, and the lease timeout and the site's local limits are protective limits, not a safety function. If a demonstration for an employer ever looks like more than personal use, Ignition's standard edition in trial mode is the fallback.
