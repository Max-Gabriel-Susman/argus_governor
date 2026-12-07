#!/usr/bin/env python3
"""Make the Sparkplug B payload vectors that governor_sparkplug's codec is
checked against.

The schema is the published one: Eclipse Tahu's sparkplug_b.proto, the
Sparkplug B protobuf schema the Sparkplug 3.0.0 specification refers to. It
isn't in this repository (it's under the EPL-2.0), so download it and give
its path with --proto. It is the file sparkplug_b/sparkplug_b.proto in the
Eclipse Tahu repository, https://github.com/eclipse-tahu/tahu.

This script compiles it with grpcio-tools' protoc into a temporary
directory, imports the generated module from there, and has Google's
protobuf runtime for Python build and serialize each payload. Nothing
generated is kept. The packages are pinned in requirements.txt beside this
script; install them into the venv inside the clone first:

    .venv/bin/pip install -r crates/sparkplug/vectors/requirements.txt

Each output line is a name and the payload's bytes in hex. The Rust test
(crates/sparkplug/tests/vectors.rs) decodes every vector and compares it with
what it expects, and encodes what it expects and compares the bytes.

Run it from the clone, and commit what it writes:

    .venv/bin/python -I crates/sparkplug/vectors/make_vectors.py \\
        --proto PATH/TO/sparkplug_b.proto \\
        --out crates/sparkplug/vectors/payloads.txt
"""

import argparse
import hashlib
import importlib.util
import os
import sys
import tempfile

# Sparkplug datatypes, by their numbers in the specification.
INT32, INT64, UINT16, UINT32, UINT64, BOOLEAN, STRING = 3, 4, 6, 7, 8, 11, 12
DATASET, TEMPLATE = 16, 19

NOW = 1764500000000
SAMPLE_MS = NOW - 1000


def compile_schema(proto, out_dir):
    """Compiles the .proto at `proto` into `out_dir` with grpcio-tools'
    protoc, and returns the generated module."""
    from grpc_tools import protoc

    proto = os.path.abspath(proto)
    include, name = os.path.split(proto)
    status = protoc.main(["protoc", f"--proto_path={include}",
                          f"--python_out={out_dir}", proto])
    if status != 0:
        raise SystemExit(f"protoc couldn't compile {proto} (status {status})")
    module_name = os.path.splitext(name)[0] + "_pb2"
    path = os.path.join(out_dir, module_name + ".py")
    spec = importlib.util.spec_from_file_location(module_name, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def bits32(value):
    """An Int32 in int_value: its two's complement bits, as Sparkplug says."""
    return value & 0xFFFFFFFF


# The site's metrics, as in crates/sparkplug/src/metrics.rs: name, alias
# (None for bdSeq) and datatype, in the NBIRTH's order.
METRICS = [
    ("bdSeq", None, INT64),
    ("Node Control/Rebirth", 1, BOOLEAN),
    ("Telemetry/Ack", 2, UINT64),
    ("Telemetry/ack_stream", 5, UINT64),
    ("Site/boot_nonce", 3, UINT64),
    ("Site/last_lease_sequence", 4, UINT32),
    ("Lease/issuer", 10, UINT16),
    ("Lease/boot_nonce", 11, UINT64),
    ("Lease/sequence", 12, UINT32),
    ("Lease/setpoint_w", 13, INT32),
    ("Lease/setpoint_var", 14, INT32),
    ("Lease/duration_ms", 15, UINT32),
    ("Telemetry/output_w", 20, INT32),
    ("Telemetry/output_var", 21, INT32),
    ("Telemetry/soc_permille", 22, UINT16),
    ("Telemetry/lease_w", 23, INT32),
    ("Telemetry/lease_var", 24, INT32),
    ("Telemetry/lost", 25, UINT64),
    ("Telemetry/stream", 26, UINT64),
    ("Telemetry/sequence", 27, UINT64),
    ("Site Health/lease_state", 30, UINT16),
    ("Site Health/since_renewal_ms", 31, UINT64),
    ("Site Health/backlog", 32, UINT64),
    ("Site Health/oldest_unacked_ms", 33, UINT64),
    ("Site Health/replay_per_s", 34, UINT32),
    ("Site Health/thinning", 35, UINT32),
    ("Site Health/plc_state", 36, UINT16),
]


def vectors(Payload):
    out = []

    out.append(("empty", Payload()))

    # metrics::death(200)
    p = Payload()
    m = p.metrics.add(name="bdSeq", datatype=INT64, long_value=200)
    out.append(("death_bdseq_200", p))

    # metrics::birth(NOW, 4, 0, &Birth { boot_nonce: 0xFEED_FACE_CAFE_0042,
    #     last_lease_sequence: Some(41), acked: Some(77), stream: 9 })
    p = Payload(timestamp=NOW, seq=0)
    for name, alias, datatype in METRICS:
        m = p.metrics.add(name=name, timestamp=NOW, datatype=datatype)
        if alias is not None:
            m.alias = alias
        if name == "bdSeq":
            m.long_value = 4
        elif name == "Node Control/Rebirth":
            m.boolean_value = False
        elif name == "Telemetry/Ack":
            m.long_value = 77
        elif name == "Telemetry/ack_stream":
            m.long_value = 9
        elif name == "Site/boot_nonce":
            m.long_value = 0xFEEDFACECAFE0042
        elif name == "Site/last_lease_sequence":
            m.int_value = 41
        else:
            m.is_null = True
    out.append(("birth_bdseq_4_acked_77_lease_41", p))

    # metrics::data(NOW, 17, record), a live record with a lease.
    p = Payload(timestamp=NOW, seq=17)
    values = [("int", bits32(-2500)), ("int", 700), ("int", 512),
              ("int", bits32(-3000)), ("int", 1500),
              ("long", 3), ("long", 9), ("long", 1234)]
    for alias, (kind, value) in zip(range(20, 28), values):
        m = p.metrics.add(alias=alias, timestamp=SAMPLE_MS)
        setattr(m, kind + "_value", value)
    out.append(("data_seq_17_leased", p))

    # metrics::data(NOW, 255, record), a replay without a lease.
    p = Payload(timestamp=NOW, seq=255)
    values = [("int", 0), ("int", bits32(-1)), ("int", 1000), None, None,
              ("long", 0), ("long", 2**64 - 1), ("long", 1)]
    for alias, value in zip(range(20, 28), values):
        m = p.metrics.add(alias=alias, timestamp=SAMPLE_MS, is_historical=True)
        if value is None:
            m.is_null = True
        else:
            setattr(m, value[0] + "_value", value[1])
    out.append(("data_seq_255_replay_unleased", p))

    # metrics::health(NOW, 1, health): the lease lapsed, renewed 12.5 s
    # before, 40 records waiting with nothing old enough to say (null), 3
    # replays a second, one sample kept in 4, and the PLC's trip TRIPPED (0).
    p = Payload(timestamp=NOW, seq=1)
    values = [("int", 2), ("long", 12500), ("long", 40), None,
              ("int", 3), ("int", 4), ("int", 0)]
    for alias, value in zip(range(30, 37), values):
        m = p.metrics.add(alias=alias, timestamp=SAMPLE_MS)
        if value is None:
            m.is_null = True
        else:
            setattr(m, value[0] + "_value", value[1])
    out.append(("health_seq_1_lapsed", p))

    # A lease the way a host may send it, by name with each metric's datatype
    # and no timestamp (metrics::lease_command adds a timestamp and leaves the
    # datatypes out).
    p = Payload()
    lease = [UINT16, 65535], [UINT64, 2**64 - 2], [UINT32, 42], \
        [INT32, bits32(-5000)], [INT32, bits32(-2200)], [UINT32, 6000]
    lease_names = [name for name, _, _ in METRICS if name.startswith("Lease/")]
    for name, (datatype, value) in zip(lease_names, lease):
        m = p.metrics.add(name=name, datatype=datatype)
        if datatype == UINT64:
            m.long_value = value
        else:
            m.int_value = value
    out.append(("lease_command", p))

    # A rebirth and an ack, the way a host might send them: the rebirth by
    # name with its datatype, the ack by alias without one.
    p = Payload(timestamp=NOW, seq=3)
    p.metrics.add(name="Node Control/Rebirth", datatype=BOOLEAN, boolean_value=True)
    p.metrics.add(alias=2, long_value=12345)
    out.append(("rebirth_and_ack_command", p))

    # Fields the Rust codec doesn't use, which it must skip: the payload's
    # uuid and body, a metric's is_transient, metadata and properties, and
    # values in fields it doesn't read (float, double, bytes).
    p = Payload(timestamp=1, seq=2, uuid="a uuid", body=b"\x00\xff body")
    m = p.metrics.add(name="kept", alias=5, datatype=INT32, is_transient=True,
                      int_value=bits32(-7))
    m.metadata.content_type = "text/plain"
    m.metadata.size = 2**40
    m.properties.keys.append("engUnit")
    m.properties.values.add(type=12, string_value="W")
    m.properties.keys.append("scale")
    m.properties.values.add(type=10, double_value=0.5)
    p.metrics.add(name="a float", datatype=9, float_value=1.5)
    p.metrics.add(name="a double", datatype=10, double_value=-2.25)
    p.metrics.add(name="some bytes", datatype=17, bytes_value=b"\x01\x02")
    p.metrics.add(name="Größe µ", string_value="ünïcode ✓")
    out.append(("unused_fields_skipped", p))

    # The widest values each field carries.
    p = Payload(timestamp=2**64 - 1, seq=2**64 - 1)
    p.metrics.add(alias=2**64 - 1, timestamp=2**64 - 1, datatype=2**32 - 1,
                  int_value=2**32 - 1)
    p.metrics.add(long_value=2**64 - 1)
    out.append(("widest_values", p))

    # The value types in the schema that the Rust codec never reads, which it
    # must skip, whole and nested: a dataset, a template with a metric and a
    # parameter inside it, an empty extension value, and properties holding
    # a property set and a list of them. A metric the codec does read comes
    # after them, so a skip that loses its place shows.
    p = Payload(seq=9)
    m = p.metrics.add(name="a dataset", datatype=DATASET)
    m.dataset_value.num_of_columns = 2
    m.dataset_value.columns.extend(["n", "s"])
    m.dataset_value.types.extend([INT32, STRING])
    row = m.dataset_value.rows.add()
    row.elements.add(int_value=bits32(-5))
    row.elements.add(string_value="row")
    m = p.metrics.add(name="a template", datatype=TEMPLATE)
    m.template_value.version = "1"
    m.template_value.is_definition = True
    m.template_value.metrics.add(name="inner", datatype=INT32, int_value=1)
    m.template_value.parameters.add(name="p", type=STRING, string_value="v")
    m = p.metrics.add(name="an extension")
    m.extension_value.SetInParent()
    m = p.metrics.add(alias=6, datatype=BOOLEAN, boolean_value=True)
    m.properties.keys.append("nested")
    value = m.properties.values.add(type=20)
    value.propertyset_value.keys.append("k")
    value.propertyset_value.values.add(type=UINT32, int_value=3)
    m.properties.keys.append("list")
    value = m.properties.values.add(type=21)
    value.propertysets_value.propertyset.add().keys.append("e")
    out.append(("value_types_skipped", p))

    return out


def sha256(path):
    with open(path, "rb") as f:
        return hashlib.sha256(f.read()).hexdigest()


def main(argv=None):
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--proto", required=True,
                        help="Eclipse Tahu's sparkplug_b.proto (see above for where to get it)")
    parser.add_argument("--out", required=True,
                        help="the file to write, one 'name hex' line per vector")
    args = parser.parse_args(argv)
    from importlib.metadata import version
    with tempfile.TemporaryDirectory() as generated:
        Payload = compile_schema(args.proto, generated).Payload
        made = [(name, payload.SerializeToString().hex())
                for name, payload in vectors(Payload)]
    lines = [f"# Made by make_vectors.py with protobuf {version('protobuf')} and"
             f" grpcio-tools {version('grpcio-tools')},",
             f"# from sparkplug_b.proto with sha256 {sha256(args.proto)}.",
             "# Each line: a name, then the payload's bytes in hex."]
    lines += [f"{name} {hex_bytes}" for name, hex_bytes in made]
    with open(args.out, "w", encoding="utf-8") as f:
        f.write("\n".join(lines) + "\n")
    print(f"wrote {len(made)} vectors to {args.out}", file=sys.stderr)


if __name__ == "__main__":
    main()
