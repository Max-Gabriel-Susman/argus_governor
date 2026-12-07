//! The four COM ports: where each one's registers are and which IRQ it
//! raises, from the ACPI namespace where the firmware describes them
//! plainly, and from the legacy addresses where a UART answers otherwise.
//!
//! The namespace is in the DSDT and the SSDTs, as AML bytecode (ACPI 6.5,
//! chapter 20). A COM port is a Device whose `_HID` is EisaId("PNP0501"), a
//! 16550-compatible UART, and whose `_CRS` lists its resources: an I/O port
//! range and an IRQ (section 6.4's descriptors). This is a scan of the
//! bytecode for that pattern, not an AML interpreter: it reads a `_CRS`
//! only when it's a plain `Name` holding a buffer, as QEMU writes it. A
//! firmware that computes `_CRS` in a method (common where a Super I/O chip
//! can move its ports) gets counted, and its ports come from the legacy
//! addresses instead, each confirmed by the UART's scratch register.
//!
//! COM n is the PNP0501 device whose `_UID` is n, or else the one at COM n's
//! legacy address; COM3 and COM4 take any left over in the order found. The
//! IRQs default to the box's: 4 for COM1, 3 for COM2, and 7 for COM3 and
//! COM4, which share it.

use core::fmt;

use crate::acpi::Bytes;

/// The legacy addresses of COM1 to COM4.
pub const LEGACY_BASES: [u16; 4] = [0x3F8, 0x2F8, 0x3E8, 0x2E8];
/// The box's IRQs for COM1 to COM4, where ACPI gives none.
pub const DEFAULT_IRQS: [u8; 4] = [4, 3, 7, 7];

/// EisaId("PNP0501") as AML stores it: a DWordConst, little-endian.
const PNP0501: [u8; 4] = [0x41, 0xD0, 0x05, 0x01];

/// How many PNP0501 devices are kept.
pub const MAX_UARTS: usize = 8;

/// A UART the namespace describes with a plain `_CRS`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AcpiUart {
    /// The device's name: the last segment of its path.
    pub name: [u8; 4],
    pub uid: Option<u64>,
    /// The first I/O port of its first I/O descriptor.
    pub base: u16,
    /// The first IRQ of its first IRQ or extended interrupt descriptor.
    pub irq: Option<u8>,
}

/// What the scan found.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Found {
    pub uarts: [Option<AcpiUart>; MAX_UARTS],
    /// PNP0501 devices whose `_CRS` a method computes, or that have none
    /// this scan can read.
    pub unreadable: u8,
}

impl Found {
    fn push(&mut self, uart: AcpiUart) {
        if let Some(slot) = self.uarts.iter_mut().find(|slot| slot.is_none()) {
            *slot = Some(uart);
        }
    }
}

/// One byte of the table, or None past its end.
fn byte(aml: &(impl Bytes + ?Sized), at: usize) -> Option<u8> {
    let mut b = [0];
    aml.get(at, &mut b).then_some(b[0])
}

fn bytes<const N: usize>(aml: &(impl Bytes + ?Sized), at: usize) -> Option<[u8; N]> {
    let mut b = [0; N];
    aml.get(at, &mut b).then_some(b)
}

/// A PkgLength at `at`: the length it encodes (which counts its own bytes)
/// and how many bytes it takes.
fn pkg_length(aml: &(impl Bytes + ?Sized), at: usize) -> Option<(usize, usize)> {
    let lead = byte(aml, at)?;
    let follow = usize::from(lead >> 6);
    if follow == 0 {
        return Some((usize::from(lead & 0x3F), 1));
    }
    let mut length = usize::from(lead & 0x0F);
    for i in 0..follow {
        length |= usize::from(byte(aml, at + 1 + i)?) << (4 + 8 * i);
    }
    Some((length, 1 + follow))
}

fn is_lead_name_char(b: u8) -> bool {
    b.is_ascii_uppercase() || b == b'_'
}

fn is_name_char(b: u8) -> bool {
    is_lead_name_char(b) || b.is_ascii_digit()
}

/// A NameString at `at`: its last segment and how many bytes it takes.
fn name_string(aml: &(impl Bytes + ?Sized), at: usize) -> Option<([u8; 4], usize)> {
    let mut i = at;
    match byte(aml, i)? {
        b'\\' => i += 1,
        b'^' => {
            while byte(aml, i)? == b'^' {
                i += 1;
            }
        }
        _ => {}
    }
    let segments = match byte(aml, i)? {
        0x2E => {
            i += 1;
            2
        }
        0x2F => {
            i += 2;
            usize::from(byte(aml, i - 1)?)
        }
        _ => 1,
    };
    if segments == 0 {
        return None;
    }
    let mut last = [0; 4];
    for _ in 0..segments {
        let segment: [u8; 4] = bytes(aml, i)?;
        if !is_lead_name_char(segment[0]) || !segment[1..].iter().all(|&b| is_name_char(b)) {
            return None;
        }
        last = segment;
        i += 4;
    }
    Some((last, i - at))
}

/// A Device at `at` (its ExtOpPrefix): where its body starts and ends, and
/// its name. None if the bytes there only look like one.
fn device(aml: &(impl Bytes + ?Sized), at: usize, end: usize) -> Option<(usize, usize, [u8; 4])> {
    if bytes(aml, at)? != [0x5B, 0x82] {
        return None;
    }
    let (length, size) = pkg_length(aml, at + 2)?;
    let device_end = (at + 2).checked_add(length)?;
    if length < size || device_end > end {
        return None;
    }
    let (name, name_size) = name_string(aml, at + 2 + size)?;
    let body = at + 2 + size + name_size;
    (body <= device_end).then_some((body, device_end, name))
}

/// An integer constant at `at`: its value and size.
fn integer(aml: &(impl Bytes + ?Sized), at: usize) -> Option<(u64, usize)> {
    Some(match byte(aml, at)? {
        0x00 => (0, 1),
        0x01 => (1, 1),
        0xFF => (u64::MAX, 1),
        0x0A => (byte(aml, at + 1)?.into(), 2),
        0x0B => (u16::from_le_bytes(bytes(aml, at + 1)?).into(), 3),
        0x0C => (u32::from_le_bytes(bytes(aml, at + 1)?).into(), 5),
        0x0E => (u64::from_le_bytes(bytes(aml, at + 1)?), 9),
        _ => return None,
    })
}

/// What a device's `_HID`, `_UID` and `_CRS` say, from its own body (not its
/// children's).
#[derive(Default)]
struct Ids {
    uart: bool,
    uid: Option<u64>,
    resources: Option<(Option<u16>, Option<u8>)>,
}

fn ids(aml: &(impl Bytes + ?Sized), body: usize, end: usize) -> Ids {
    let mut ids = Ids::default();
    let mut at = body;
    while at < end {
        if let Some((_, child_end, _)) = device(aml, at, end) {
            at = child_end;
            continue;
        }
        if let Some([0x08, a, b, c, d]) = bytes::<5>(aml, at) {
            let value = at + 5;
            match &[a, b, c, d] {
                b"_HID" => {
                    ids.uart |= bytes::<5>(aml, value)
                        .is_some_and(|v| v[0] == 0x0C && v[1..] == PNP0501)
                        || bytes::<9>(aml, value).is_some_and(|v| &v == b"\x0DPNP0501\0");
                }
                b"_UID" => ids.uid = integer(aml, value).map(|(uid, _)| uid),
                b"_CRS" => {
                    ids.resources = buffer(aml, value, end).map(|(s, e)| resources(aml, s, e))
                }
                _ => {}
            }
        }
        at += 1;
    }
    ids
}

/// A Buffer at `at`: where its bytes start and end.
fn buffer(aml: &(impl Bytes + ?Sized), at: usize, end: usize) -> Option<(usize, usize)> {
    if byte(aml, at)? != 0x11 {
        return None;
    }
    let (length, size) = pkg_length(aml, at + 1)?;
    let buffer_end = (at + 1).checked_add(length)?;
    let (_, integer_size) = integer(aml, at + 1 + size)?;
    let start = at + 1 + size + integer_size;
    (start <= buffer_end && buffer_end <= end).then_some((start, buffer_end))
}

/// The first I/O port and the first IRQ in a resource template.
fn resources(aml: &(impl Bytes + ?Sized), start: usize, end: usize) -> (Option<u16>, Option<u8>) {
    let (mut base, mut irq) = (None, None);
    let mut at = start;
    while at < end {
        let Some(tag) = byte(aml, at) else { break };
        if tag & 0x80 == 0 {
            // A small item: type in bits 6 to 3, length in bits 2 to 0.
            let length = usize::from(tag & 0x07);
            match tag >> 3 {
                // IRQ: a 16-bit mask of IRQs.
                0x04 if length >= 2 => {
                    let mask = bytes(aml, at + 1).map(u16::from_le_bytes).unwrap_or(0);
                    if mask != 0 {
                        irq = irq.or(Some(mask.trailing_zeros() as u8));
                    }
                }
                // I/O port: decode, minimum, maximum, alignment, length.
                0x08 if length >= 7 => base = base.or(bytes(aml, at + 2).map(u16::from_le_bytes)),
                // Fixed I/O port: a 10-bit base.
                0x09 if length >= 3 => {
                    base = base.or(bytes(aml, at + 1).map(|b| u16::from_le_bytes(b) & 0x3FF))
                }
                0x0F => break,
                _ => {}
            }
            at += 1 + length;
        } else {
            // A large item: type in bits 6 to 0, then a 16-bit length.
            let Some(length) = bytes(aml, at + 1).map(u16::from_le_bytes) else {
                break;
            };
            // Extended interrupt: flags, a count, then 32-bit interrupts.
            if tag & 0x7F == 0x09
                && length >= 6
                && let Some(first) = bytes(aml, at + 5).map(u32::from_le_bytes)
            {
                irq = irq.or(u8::try_from(first).ok().filter(|&i| i < 16));
            }
            at += 3 + usize::from(length);
        }
    }
    (base, irq)
}

/// Adds the PNP0501 devices in the AML table `aml` (a DSDT or an SSDT,
/// header included) to `found`.
pub fn scan(aml: &(impl Bytes + ?Sized), found: &mut Found) {
    let end = aml.len();
    for at in crate::acpi::HEADER_LEN..end.saturating_sub(1) {
        let Some((body, device_end, name)) = device(aml, at, end) else {
            continue;
        };
        let ids = ids(aml, body, device_end);
        if !ids.uart {
            continue;
        }
        match ids.resources {
            Some((Some(base), irq)) => found.push(AcpiUart {
                name,
                uid: ids.uid,
                base,
                irq,
            }),
            _ => found.unreadable = found.unreadable.saturating_add(1),
        }
    }
}

/// Where a COM port's address came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    /// A PNP0501 device in the namespace, by name.
    Acpi([u8; 4]),
    /// The legacy address, where ACPI described no port and a UART answers.
    Legacy,
}

/// One COM port.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Port {
    pub base: u16,
    pub irq: u8,
    pub source: Source,
    /// Whether a UART answers there (its scratch register).
    pub answers: bool,
}

/// COM1 to COM4 from what the scan found, with `answers` saying whether a
/// UART answers at an address. A port neither ACPI nor a UART at its legacy
/// address gives is None.
pub fn assign(found: &Found, answers: impl Fn(u16) -> bool) -> [Option<Port>; 4] {
    let uarts = &found.uarts;
    let mut taken = [false; MAX_UARTS];
    let mut ports = [None; 4];
    let claim = |i: usize, taken: &mut [bool; MAX_UARTS], com: usize| {
        taken[i] = true;
        let uart = uarts[i].expect("a found UART");
        Port {
            base: uart.base,
            irq: uart.irq.unwrap_or(DEFAULT_IRQS[com]),
            source: Source::Acpi(uart.name),
            answers: answers(uart.base),
        }
    };
    let find = |taken: &[bool; MAX_UARTS], wanted: &dyn Fn(&AcpiUart) -> bool| {
        (0..MAX_UARTS).find(|&i| !taken[i] && uarts[i].as_ref().is_some_and(wanted))
    };
    // By _UID first, then by legacy address.
    for (com, port) in ports.iter_mut().enumerate() {
        let uid = com as u64 + 1;
        if let Some(i) = find(&taken, &|u| u.uid == Some(uid)) {
            *port = Some(claim(i, &mut taken, com));
        }
    }
    for (com, port) in ports.iter_mut().enumerate() {
        if port.is_none()
            && let Some(i) = find(&taken, &|u| {
                u.base == LEGACY_BASES[com] && !matches!(u.uid, Some(1..=4))
            })
        {
            *port = Some(claim(i, &mut taken, com));
        }
    }
    // Any other UART ACPI describes fills COM3, then COM4.
    for (com, port) in ports.iter_mut().enumerate().skip(2) {
        if port.is_none()
            && let Some(i) = find(&taken, &|u| {
                !LEGACY_BASES.contains(&u.base) && !matches!(u.uid, Some(1..=4))
            })
        {
            *port = Some(claim(i, &mut taken, com));
        }
    }
    // Where ACPI gave nothing, the legacy address, if a UART answers there
    // and no other port has it.
    for com in 0..4 {
        let base = LEGACY_BASES[com];
        let used = ports.iter().flatten().any(|p| p.base == base);
        if ports[com].is_none() && !used && answers(base) {
            ports[com] = Some(Port {
                base,
                irq: DEFAULT_IRQS[com],
                source: Source::Legacy,
                answers: true,
            });
        }
    }
    ports
}

/// The boot log's COM port line.
pub struct Report<'a> {
    pub ports: &'a [Option<Port>; 4],
    pub found: &'a Found,
}

impl fmt::Display for Report<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("COM ports:")?;
        for (com, port) in self.ports.iter().enumerate() {
            let separator = if com == 0 { " " } else { ", " };
            write!(f, "{separator}COM{} ", com + 1)?;
            match port {
                Some(port) => {
                    write!(f, "at {:#x} on IRQ {}", port.base, port.irq)?;
                    match port.source {
                        Source::Acpi(name) => {
                            let name = core::str::from_utf8(&name).unwrap_or("????");
                            write!(f, " (ACPI's {name}")?;
                            if !port.answers {
                                f.write_str(", but no UART answers there")?;
                            }
                            f.write_str(")")?;
                        }
                        Source::Legacy => f.write_str(" (legacy address, not in ACPI)")?,
                    }
                }
                None => f.write_str("none")?,
            }
        }
        match self.found.unreadable {
            0 => {}
            1 => f.write_str(
                "; 1 more PNP0501 device in ACPI has resources a method computes, which this scan doesn't run",
            )?,
            n => write!(
                f,
                "; {n} more PNP0501 devices in ACPI have resources a method computes, which this scan doesn't run"
            )?,
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::acpi::build::table;

    /// A PkgLength for `length` bytes after it, counting itself.
    fn pkg(length: usize) -> Vec<u8> {
        if length + 1 < 0x40 {
            vec![(length + 1) as u8]
        } else {
            let total = length + 2;
            assert!(total < 0x1000);
            vec![0x40 | (total & 0x0F) as u8, (total >> 4) as u8]
        }
    }

    fn device(name: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut inner = name.to_vec();
        inner.extend(body);
        let mut out = vec![0x5B, 0x82];
        out.extend(pkg(inner.len()));
        out.extend(inner);
        out
    }

    fn name(name: &[u8; 4], value: &[u8]) -> Vec<u8> {
        let mut out = vec![0x08];
        out.extend(name);
        out.extend(value);
        out
    }

    fn eisa_pnp0501() -> Vec<u8> {
        let mut v = vec![0x0C];
        v.extend(PNP0501);
        v
    }

    /// Name (_CRS, ResourceTemplate () { IO (Decode16, base, base, 1, 8)
    /// IRQNoFlags () {irq} }), as QEMU writes a COM port's.
    fn crs(base: u16, irq: u8) -> Vec<u8> {
        let mut template = vec![0x47, 0x01];
        template.extend(base.to_le_bytes());
        template.extend(base.to_le_bytes());
        template.extend([0x01, 0x08]);
        template.push(0x22);
        template.extend((1u16 << irq).to_le_bytes());
        template.extend([0x79, 0x00]);
        let mut buffer = vec![0x0A, template.len() as u8];
        buffer.extend(template);
        let mut value = vec![0x11];
        value.extend(pkg(buffer.len()));
        value.extend(buffer);
        name(b"_CRS", &value)
    }

    fn com(device_name: &[u8; 4], uid: u8, base: u16, irq: u8) -> Vec<u8> {
        let mut body = name(b"_HID", &eisa_pnp0501());
        body.extend(name(b"_UID", &[0x0A, uid]));
        body.extend(name(b"_STA", &[0x0A, 0x0F]));
        body.extend(crs(base, irq));
        device(device_name, &body)
    }

    /// Scope (\_SB.PCI0.LPCB) { contents }, wrapped in a DSDT.
    fn dsdt(contents: &[u8]) -> Vec<u8> {
        let mut scope_body = vec![b'\\', 0x2F, 3];
        scope_body.extend(b"_SB_PCI0LPCB");
        scope_body.extend(contents);
        let mut scope = vec![0x10];
        scope.extend(pkg(scope_body.len()));
        scope.extend(scope_body);
        table(b"DSDT", 2, &scope)
    }

    fn scanned(aml: &[u8]) -> Found {
        let mut found = Found::default();
        scan(aml, &mut found);
        found
    }

    #[test]
    fn plain_crs_buffers_give_the_ports() {
        let mut contents = com(b"COM1", 1, 0x3F8, 4);
        contents.extend(com(b"UAR3", 3, 0x3E8, 7));
        let found = scanned(&dsdt(&contents));
        assert_eq!(
            found.uarts[..2],
            [
                Some(AcpiUart {
                    name: *b"COM1",
                    uid: Some(1),
                    base: 0x3F8,
                    irq: Some(4)
                }),
                Some(AcpiUart {
                    name: *b"UAR3",
                    uid: Some(3),
                    base: 0x3E8,
                    irq: Some(7)
                }),
            ]
        );
        assert_eq!(found.unreadable, 0);
    }

    #[test]
    fn a_ports_children_and_its_parents_other_devices_are_not_mixed_up() {
        // A parent device with a PNP0501 child, and a sibling that isn't
        // a UART but has a _CRS of its own.
        let mut parent_body = name(b"_HID", &[0x0C, 0x41, 0xD0, 0x0A, 0x06]);
        parent_body.extend(com(b"UAR4", 4, 0x2E8, 7));
        parent_body.extend(crs(0x60, 1));
        let found = scanned(&dsdt(&device(b"SIO1", &parent_body)));
        assert_eq!(found.uarts.iter().flatten().count(), 1);
        assert_eq!(found.uarts[0].unwrap().base, 0x2E8);
    }

    #[test]
    fn a_crs_method_is_counted_not_read() {
        // Method (_CRS, 0) { Return (CRS1) }
        let mut method = vec![0x14];
        let mut inner = b"_CRS".to_vec();
        inner.extend([0x00, 0xA4]);
        inner.extend(b"CRS1");
        method.extend(pkg(inner.len()));
        method.extend(inner);
        let mut body = name(b"_HID", &eisa_pnp0501());
        body.extend(method);
        let found = scanned(&dsdt(&device(b"UAR1", &body)));
        assert_eq!(found.uarts, [None; MAX_UARTS]);
        assert_eq!(found.unreadable, 1);
    }

    #[test]
    fn a_string_hid_and_an_extended_interrupt_are_read_too() {
        let mut template = vec![0x4B];
        template.extend(0x3E8u16.to_le_bytes());
        template.push(8);
        template.extend([0x89, 0x06, 0x00, 0x01, 0x01]);
        template.extend(7u32.to_le_bytes());
        template.extend([0x79, 0x00]);
        let mut buffer = vec![0x0A, template.len() as u8];
        buffer.extend(template);
        let mut value = vec![0x11];
        value.extend(pkg(buffer.len()));
        value.extend(buffer);
        let mut body = name(b"_HID", b"\x0DPNP0501\0");
        body.extend(name(b"_CRS", &value));
        let found = scanned(&dsdt(&device(b"COMC", &body)));
        assert_eq!(
            found.uarts[0],
            Some(AcpiUart {
                name: *b"COMC",
                uid: None,
                base: 0x3E8,
                irq: Some(7)
            })
        );
    }

    #[test]
    fn garbage_finds_nothing_and_never_reads_past_the_end() {
        // Device openings with lengths running off the table, and a cut-off
        // name.
        let found = scanned(&table(
            b"SSDT",
            2,
            &[0x5B, 0x82, 0x7F, b'U', 0x5B, 0x82, 0x4F, 0xFF],
        ));
        assert_eq!(found, Found::default());
    }

    fn uart(name: &[u8; 4], uid: Option<u64>, base: u16, irq: Option<u8>) -> Option<AcpiUart> {
        Some(AcpiUart {
            name: *name,
            uid,
            base,
            irq,
        })
    }

    fn found(uarts: &[Option<AcpiUart>]) -> Found {
        let mut found = Found::default();
        found.uarts[..uarts.len()].copy_from_slice(uarts);
        found
    }

    #[test]
    fn uids_decide_first() {
        // COM3 described at an address other than its legacy one.
        let found = found(&[
            uart(b"UAR4", Some(4), 0x2E8, None),
            uart(b"UAR1", Some(1), 0x3F8, Some(4)),
            uart(b"UAR3", Some(3), 0x2F0, Some(7)),
        ]);
        let ports = assign(&found, |_| true);
        assert_eq!(ports[0].unwrap().source, Source::Acpi(*b"UAR1"));
        assert_eq!(
            ports[1].unwrap().source,
            Source::Legacy,
            "COM2 answers at 0x2f8"
        );
        assert_eq!(ports[2].unwrap().base, 0x2F0);
        assert_eq!(
            ports[3],
            Some(Port {
                base: 0x2E8,
                irq: 7,
                source: Source::Acpi(*b"UAR4"),
                answers: true
            }),
            "IRQ 7 by default"
        );
    }

    #[test]
    fn without_uids_legacy_addresses_then_order_decide() {
        let found = found(&[
            uart(b"SER2", None, 0x2F0, Some(5)),
            uart(b"SER0", None, 0x3F8, Some(4)),
        ]);
        let ports = assign(&found, |base| base != 0x2F8);
        assert_eq!(ports[0].unwrap().source, Source::Acpi(*b"SER0"));
        assert_eq!(ports[1], None, "nothing at 0x2f8");
        assert_eq!(ports[2].unwrap().base, 0x2F0);
        assert_eq!(ports[2].unwrap().irq, 5);
        assert_eq!(ports[3].unwrap().source, Source::Legacy);
    }

    #[test]
    fn with_no_acpi_ports_only_answering_addresses_count() {
        let ports = assign(&Found::default(), |base| base == 0x3F8 || base == 0x3E8);
        assert_eq!(
            ports.map(|p| p.map(|p| (p.base, p.irq))),
            [Some((0x3F8, 4)), None, Some((0x3E8, 7)), None]
        );
    }

    #[test]
    fn the_report_line() {
        let found = Found {
            unreadable: 2,
            ..found(&[uart(b"COM1", Some(1), 0x3F8, Some(4))])
        };
        let ports = assign(&found, |base| base == 0x3E8);
        assert_eq!(
            format!(
                "{}",
                Report {
                    ports: &ports,
                    found: &found
                }
            ),
            "COM ports: COM1 at 0x3f8 on IRQ 4 (ACPI's COM1, but no UART answers there), COM2 \
             none, COM3 at 0x3e8 on IRQ 7 (legacy address, not in ACPI), COM4 none; 2 more \
             PNP0501 devices in ACPI have resources a method computes, which this scan doesn't run"
        );
    }
}
