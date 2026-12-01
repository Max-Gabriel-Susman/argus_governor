# References

The public specifications and documents this repository is written from. Nothing here comes from an employer's code, register maps or designs.

## Used so far

- UEFI Specification (UEFI Forum): boot services, `ExitBootServices` and the memory map it returns, the configuration table, the Serial I/O protocol, and the removable-media fallback path `\EFI\BOOT\BOOTX64.EFI`.
- ACPI Specification (UEFI Forum): the RSDP, found through the UEFI configuration table.
- Intel 64 and IA-32 Architectures Software Developer's Manual: CPUID, port I/O and the TSC.
- Texas Instruments PC16550D UART datasheet: the 16550's registers, its FIFOs and the scratch register.
- Intel Atom processor E3900 series (Apollo Lake) datasheets.
- Supermicro A2SAN-E motherboard and SYS-E100-9AP-IA system manuals.
- Linux `arch/x86/kernel/tsc.c`: CPUID leaf 0x15 on Goldmont.
- QEMU documentation (the q35 machine, CPU models, `isa-debug-exit`) and TianoCore EDK II's OVMF.
- SQLite documentation: write-ahead logging, `PRAGMA synchronous`, `PRAGMA locking_mode`, `PRAGMA user_version`, STRICT tables and `ALTER TABLE ... ADD COLUMN`, for the gateway's telemetry store.
- RFC 8259, the JSON data interchange format, for the uplink's messages and the stand-in host's record file.
- Linux man pages: `fsync(2)` and `fdatasync(2)`, for the stand-in host's record file.
- J. E. O'Doherty, M. M. B. Cardoso, J. G. Makin and P. N. Sabes, "Nonhuman Primate Reaching with Multichannel Sensorimotor Cortex Electrophysiology", Zenodo, doi:10.5281/zenodo.583331 (CC-BY-4.0): session indy_20161005_06, whose cursor and target positions give the decoder input's labels. Its broadband recording, from which the features are computed, is in the companion record doi:10.5281/zenodo.1419774. The data isn't in this repository.
- scikit-learn's documentation: `LinearDiscriminantAnalysis` (its `priors_` and `predict_proba`), `StandardScaler` and pipelines, for the decoder's cross-validated probabilities.
- Eclipse Sparkplug 3.0.0 specification (also ISO/IEC 20237:2023), for `governor_sparkplug`: the topic namespace and the STATE topic with its JSON payload, the datatype numbers, how signed integers travel in `int_value` and `long_value`, aliases, bdSeq and seq, the NBIRTH, NDATA, NDEATH (as the MQTT will) and NCMD messages, `Node Control/Rebirth`, `is_historical`, and the edge node's behavior around the primary host's STATE. The conformance points the session is checked against: bdSeq an Int64 metric counting 0 to 255 and wrapping; an NBIRTH's seq any value from 0 to 255 (tck-id-payloads-nbirth-seq); no seq in an NDEATH (tck-id-payloads-ndeath-seq); datatypes not required in NDATA and NCMD metrics (tck-id-payloads-metric-datatype-not-req); the NDEATH and a disconnect when the primary host's STATE says offline (tck-id-message-flow-edge-node-birth-publish-phid-offline); and an offline STATE older than the last online one ignored (tck-id-operational-behavior-edge-node-termination-host-offline-timestamp).
- Eclipse Tahu's `sparkplug_b.proto` (https://github.com/eclipse-tahu/tahu, EPL-2.0), the published Sparkplug B protobuf schema: the field numbers and types of `Payload`, `Metric`, `MetaData`, `PropertyValue`, `PropertySet`, `PropertySetList`, `DataSet` and `Template`, and the `DataType` enum's values, which the codec's field numbers and datatypes were checked against, and from which `crates/sparkplug/vectors/make_vectors.py` generates the test vectors. The file isn't in this repository.
- Protocol Buffers documentation (Google): the wire format (varints, the four wire types, field keys, length-delimited fields, unknown fields, groups, last-one-wins for repeated scalars and oneofs) and proto2's optional fields, for the hand-written codec; its runtime for Python (the `protobuf` package), which serialized the codec's test vectors; and grpcio-tools' bundled `protoc`, which compiles Tahu's schema for it.
- MQTT Version 3.1.1 (OASIS Standard, 29 October 2014), for `governor_mqtt`, and the will message, clean sessions and QoS levels, which the Sparkplug session's actions assume: the fixed header and its remaining length (2.2), packet identifiers (2.3), UTF-8 strings (1.5.3), each control packet's variable header and payload (3.1 to 3.14: CONNECT's protocol name, level, flags and keepalive, CONNACK's return codes, PUBLISH's DUP, QoS and retain flags, SUBACK's return codes with 0x80 for failure, and the reserved flag bits of SUBSCRIBE and UNSUBSCRIBE), QoS 0 and 1 delivery (4.3.1, 4.3.2), and topic names and filters with their wildcards (4.7). Also the keepalive's one and a half intervals and the client's wait for a PINGRESP (3.1.2.10), and a DISCONNECT discarding the will (3.14.4), which the connection task's tests check against mosquitto.
- RFC 8446 (TLS 1.3), the only version `governor_mqtt`'s TLS speaks, and RFC 5280 (X.509 certificates): the subject alternative name a broker's certificate must carry for the name the client asks for, the basic constraints and key usage of the authority, and the extended key usages `serverAuth` and `clientAuth`, which the TLS test's certificates carry.
- Modbus Application Protocol Specification V1.1b3 (Modbus Organization): holding registers, function codes 03, 06 and 16, and the exception codes 01 to 03, which the battery simulator answers with; and the MBAP header of Modbus TCP, which the stand-in device in the gateway's tests reads and answers in.
- SunSpec information models: the model definitions in the sunspec/models repository (https://github.com/sunspec/models, Apache-2.0), `json/model_1.json`, `model_701.json`, `model_704.json`, `model_713.json` and `model_802.json`, from which `profiles/make_sunspec.py` makes the SunSpec profile: each point's offset, size, type, scale-factor point and units, the symbols of 704's `WSetEna`, `WSetMod`, `VarSetEna` and `VarSetMod`, and 701's sign convention for `W`; and `smdx/smdx_00001.xml` and `smdx_00802.xml` in the same repository, the older SMDX form, which gives each point's offset outright. `profiles/check_sunspec.py` checks the profile against both. The definitions aren't in this repository.
- SunSpec Information Model Specification: the device layout (the "SunS" marker at 40000, each model's ID and length, the 0xFFFF end marker), the "not implemented" value of each type, and the vendor range of model IDs (64000 to 64999), which the simulator follows, and the gateway too where it reads a register back or reads a scale factor.
- pymodbus's documentation (3.16): its TCP server, the `SimDevice` and `SimData` datastore and its action hook, and its asyncio client, for the battery simulator and its tests.
- The documentation of the `uefi`, `embassy-executor`, `tokio`, `tokio-modbus` (its TCP client), `rusqlite`, `serde_json`, `tracing`, `tracing-appender` and `proptest` crates.

## For the planned work

- Modbus over Serial Line Specification and Implementation Guide V1.02 (Modbus Organization), and the rest of the application protocol, for the hand-written codec.
- SunSpec's IEEE 1547-2018 Modbus profile, beyond the models the simulator serves.
- IEEE 1547-2018, interconnection and interoperability of distributed energy resources.
- IEC 61131-3, for the PLC's Structured Text.
- OpenPLC v4's editor and runtime (Autonomy Logic), for the PLC's program and its debugger function codes.
- Arduino Opta datasheet (AFX00001 to AFX00003) and the Opta user manual, and Mean Well's GST60A specification, for the panel in `docs/register-map.md`.
- ISA/IEC 62443 zones and conduits, and the Purdue Enterprise Reference Architecture.
- The Update Framework (TUF) specification: its four roles, delegations, metadata expiry and versions, for `docs/ota.md`.
- The Uptane Standard for Design and Implementation: TUF adapted for vehicle fleets, and its split between an image repository and a director.
- RFC 8032 (Ed25519), FIPS 180-4 (SHA-256), RFC 9110 (HTTP range requests), RFC 1952 (gzip) and the POSIX tar format, for the update bundles.
- RAUC's and Mender's documentation, the off-the-shelf A/B updaters weighed in `docs/ota.md`.
- The UEFI Specification's variable services and their attributes, the PXE Base Code protocol, and `BootNext`, for the node's image path; its Secure Boot chapter (the platform key, the key exchange key and the signature database, and image verification in `LoadImage`), for how the loader is authenticated; RFC 1350 (TFTP) and `dnsmasq(8)`.
- Binarly's PKfail disclosure (2024): firmware shipped with test platform keys whose private keys are public, for why the box's platform key is checked before Secure Boot on our own keys.
- systemd manual pages: `systemd.service(5)` (`WatchdogSec=`, `Restart=`), `sd_notify(3)`, `systemd.exec(5)` (`StateDirectory=`), `systemd.resource-control(5)` (`IPAddressAllow=`, `IPAddressDeny=`) and `systemd-timesyncd.service(8)`.
- `apt-secure(8)` and `sources.list(5)`, and Ubuntu's archive snapshot service, for host OS updates.
- TCG TPM 2.0 Library Specification: sealing to PCR values and quotes, for the per-site key later.
- OpenSSH manual pages: `sshd_config(5)` (`TrustedUserCAKeys`, `AuthorizedPrincipalsFile`, `AuthorizedKeysFile` and its default, `RevokedKeys`, `LogLevel`, `AuthenticationMethods`, `ForceCommand`, `Match`), `sshd(8)` (the authorized_keys options `restrict`, `pty`, `port-forwarding`, `permitopen` and `command`, and `@cert-authority` in known_hosts), `ssh(1)` and `ssh_config(5)` (`-N`, `-L`, `-R`, `ProxyJump`, `ExitOnForwardFailure`, `ServerAliveInterval`) and `ssh-keygen(1)` (certificates, and key revocation lists); the OpenSSH 9.2 release notes (`ChannelTimeout`).
- autossh's documentation, and WireGuard's, the alternative weighed in `docs/remote-access.md`.
- Inductive Automation's Ignition 8.3 documentation: the official Docker image (`inductiveautomation/ignition`) and its environment variables, Maker Edition and its license terms, the project library, gateway event scripts, tag change scripts, `system.tag.readBlocking`, `system.tag.writeBlocking`, `system.file.readFileAsString` and `system.util.getLogger`, and Perspective's component events, for `scada/` and `docs/ignition.md`.
- Cirrus Link's MQTT Engine documentation: its server and TLS settings, the Primary Host ID and the STATE it publishes, and the tags it makes for Sparkplug edge nodes.
- Docker's Compose file reference: services, `network_mode: service:`, published ports bound to an address, named volumes and secrets; and the Eclipse Mosquitto image (`eclipse-mosquitto`) with `mosquitto.conf(5)`.
