#!/usr/bin/env python3
"""Make the Sparkplug B payload vectors that governor_sparkplug's codec is
checked against.

The payloads are built and serialized by Google's protobuf runtime for
Python (the `protobuf` package), from the Sparkplug B `Payload` schema in the
Eclipse Sparkplug 3.0.0 specification (its protobuf annex). The schema is
declared below as a descriptor, field by field, rather than compiled from a
.proto file, so no protoc is needed. It covers the payload's fields, the
metric's fields and the value fields up to `bytes_value`, and the MetaData,
PropertySet and PropertyValue messages that some vectors fill in as fields
the Rust codec doesn't use and must skip. The DataSet, Template and
extension value types are left out: no vector uses them.

Each output line is a name and the payload's bytes in hex. The Rust test
(crates/sparkplug/tests/vectors.rs) decodes every vector and compares it with
what it expects, and encodes what it expects and compares the bytes.

Run it from anywhere, and commit what it writes:

    python3 crates/sparkplug/vectors/make_vectors.py \\
        --out crates/sparkplug/vectors/payloads.txt
"""

import argparse
import sys

from google.protobuf import descriptor_pb2, descriptor_pool, message_factory

F = descriptor_pb2.FieldDescriptorProto

# Sparkplug datatypes, by their numbers in the specification.
INT32, INT64, UINT16, UINT32, UINT64, BOOLEAN = 3, 4, 6, 7, 8, 11

NOW = 1764500000000
SAMPLE_MS = NOW - 1000


def field(message, name, number, kind, label=F.LABEL_OPTIONAL, type_name=None, oneof=None):
    f = message.field.add()
    f.name, f.number, f.type, f.label = name, number, kind, label
    if type_name:
        f.type_name = type_name
    if oneof is not None:
        f.oneof_index = oneof
    return f


def schema():
    """The Payload message and the nested ones the vectors use."""
    file = descriptor_pb2.FileDescriptorProto()
    file.name = "sparkplug_b_subset.proto"
    file.package = "org.eclipse.tahu.protobuf"
    file.syntax = "proto2"

    payload = file.message_type.add()
    payload.name = "Payload"

    meta = payload.nested_type.add()
    meta.name = "MetaData"
    field(meta, "is_multi_part", 1, F.TYPE_BOOL)
    field(meta, "content_type", 2, F.TYPE_STRING)
    field(meta, "size", 3, F.TYPE_UINT64)
    field(meta, "seq", 4, F.TYPE_UINT64)
    field(meta, "file_name", 5, F.TYPE_STRING)
    field(meta, "file_type", 6, F.TYPE_STRING)
    field(meta, "md5", 7, F.TYPE_STRING)
    field(meta, "description", 8, F.TYPE_STRING)

    prop_value = payload.nested_type.add()
    prop_value.name = "PropertyValue"
    prop_value.oneof_decl.add().name = "value"
    field(prop_value, "type", 1, F.TYPE_UINT32)
    field(prop_value, "is_null", 2, F.TYPE_BOOL)
    field(prop_value, "int_value", 3, F.TYPE_UINT32, oneof=0)
    field(prop_value, "long_value", 4, F.TYPE_UINT64, oneof=0)
    field(prop_value, "float_value", 5, F.TYPE_FLOAT, oneof=0)
    field(prop_value, "double_value", 6, F.TYPE_DOUBLE, oneof=0)
    field(prop_value, "boolean_value", 7, F.TYPE_BOOL, oneof=0)
    field(prop_value, "string_value", 8, F.TYPE_STRING, oneof=0)

    prop_set = payload.nested_type.add()
    prop_set.name = "PropertySet"
    field(prop_set, "keys", 1, F.TYPE_STRING, F.LABEL_REPEATED)
    field(prop_set, "values", 2, F.TYPE_MESSAGE, F.LABEL_REPEATED,
          ".org.eclipse.tahu.protobuf.Payload.PropertyValue")

    metric = payload.nested_type.add()
    metric.name = "Metric"
    metric.oneof_decl.add().name = "value"
    field(metric, "name", 1, F.TYPE_STRING)
    field(metric, "alias", 2, F.TYPE_UINT64)
    field(metric, "timestamp", 3, F.TYPE_UINT64)
    field(metric, "datatype", 4, F.TYPE_UINT32)
    field(metric, "is_historical", 5, F.TYPE_BOOL)
    field(metric, "is_transient", 6, F.TYPE_BOOL)
    field(metric, "is_null", 7, F.TYPE_BOOL)
    field(metric, "metadata", 8, F.TYPE_MESSAGE,
          type_name=".org.eclipse.tahu.protobuf.Payload.MetaData")
    field(metric, "properties", 9, F.TYPE_MESSAGE,
          type_name=".org.eclipse.tahu.protobuf.Payload.PropertySet")
    field(metric, "int_value", 10, F.TYPE_UINT32, oneof=0)
    field(metric, "long_value", 11, F.TYPE_UINT64, oneof=0)
    field(metric, "float_value", 12, F.TYPE_FLOAT, oneof=0)
    field(metric, "double_value", 13, F.TYPE_DOUBLE, oneof=0)
    field(metric, "boolean_value", 14, F.TYPE_BOOL, oneof=0)
    field(metric, "string_value", 15, F.TYPE_STRING, oneof=0)
    field(metric, "bytes_value", 16, F.TYPE_BYTES, oneof=0)

    field(payload, "timestamp", 1, F.TYPE_UINT64)
    field(payload, "metrics", 2, F.TYPE_MESSAGE, F.LABEL_REPEATED,
          ".org.eclipse.tahu.protobuf.Payload.Metric")
    field(payload, "seq", 3, F.TYPE_UINT64)
    field(payload, "uuid", 4, F.TYPE_STRING)
    field(payload, "body", 5, F.TYPE_BYTES)

    pool = descriptor_pool.DescriptorPool()
    pool.Add(file)
    return message_factory.GetMessageClass(
        pool.FindMessageTypeByName("org.eclipse.tahu.protobuf.Payload"))


def bits32(value):
    """An Int32 in int_value: its two's complement bits, as Sparkplug says."""
    return value & 0xFFFFFFFF


# The site's metrics, as in crates/sparkplug/src/metrics.rs: name, alias
# (None for bdSeq) and datatype, in the NBIRTH's order.
METRICS = [
    ("bdSeq", None, INT64),
    ("Node Control/Rebirth", 1, BOOLEAN),
    ("Telemetry/Ack", 2, UINT64),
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
]


def vectors(Payload):
    out = []

    out.append(("empty", Payload()))

    # metrics::death(200)
    p = Payload()
    m = p.metrics.add(name="bdSeq", datatype=INT64, long_value=200)
    out.append(("death_bdseq_200", p))

    # metrics::birth(NOW, 4, 0, &Birth { boot_nonce: 0xFEED_FACE_CAFE_0042,
    #     last_lease_sequence: Some(41), acked: Some(77) })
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

    # metrics::lease_command(&lease)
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

    return out


def main(argv=None):
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--out", required=True,
                        help="the file to write, one 'name hex' line per vector")
    args = parser.parse_args(argv)
    import google.protobuf
    Payload = schema()
    lines = [f"# Made by make_vectors.py with protobuf {google.protobuf.__version__}.",
             "# Each line: a name, then the payload's bytes in hex."]
    for name, payload in vectors(Payload):
        lines.append(f"{name} {payload.SerializeToString().hex()}")
    with open(args.out, "w", encoding="utf-8") as f:
        f.write("\n".join(lines) + "\n")
    print(f"wrote {len(lines) - 2} vectors to {args.out}", file=sys.stderr)


if __name__ == "__main__":
    main()
