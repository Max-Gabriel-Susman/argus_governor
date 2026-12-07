//! What the CPU reports about itself through CPUID.
//!
//! The inventory needs the vendor and model, the instruction set extensions
//! that decide whether code runs on the box, and what the time driver will
//! need. Queries go through the [`Cpuid`] trait, so the decoding can be unit
//! tested on the host with recorded answers.

use core::arch::x86_64::{__cpuid_count, CpuidResult};

/// Something that answers CPUID queries: the CPU itself, or a recording.
pub trait Cpuid {
    fn query(&self, leaf: u32, subleaf: u32) -> CpuidResult;
}

/// The CPU this code is running on.
pub struct ThisCpu;

impl Cpuid for ThisCpu {
    fn query(&self, leaf: u32, subleaf: u32) -> CpuidResult {
        __cpuid_count(leaf, subleaf)
    }
}

/// The register of a CPUID leaf that a feature flag is in.
#[derive(Clone, Copy)]
enum Register {
    Ebx,
    Ecx,
    Edx,
}

/// A feature flag: one bit in one register of one CPUID leaf.
pub struct Feature {
    pub name: &'static str,
    leaf: u32,
    register: Register,
    bit: u32,
}

const fn flag(name: &'static str, leaf: u32, register: Register, bit: u32) -> Feature {
    Feature {
        name,
        leaf,
        register,
        bit,
    }
}

/// The flags the inventory reports. The first thirteen decide which
/// instructions compiled code may use; the x5-E3940 should have the first
/// seven and none of the other six. The last three matter to the time driver.
pub const FEATURES: [Feature; 16] = [
    flag("sse4.2", 1, Register::Ecx, 20),
    flag("popcnt", 1, Register::Ecx, 23),
    flag("movbe", 1, Register::Ecx, 22),
    flag("aes", 1, Register::Ecx, 25),
    flag("sha", 7, Register::Ebx, 29),
    RDRAND,
    flag("rdseed", 7, Register::Ebx, 18),
    flag("avx", 1, Register::Ecx, 28),
    flag("avx2", 7, Register::Ebx, 5),
    flag("fma", 1, Register::Ecx, 12),
    flag("bmi1", 7, Register::Ebx, 3),
    flag("bmi2", 7, Register::Ebx, 8),
    flag("lzcnt", 0x8000_0001, Register::Ecx, 5),
    X2APIC,
    TSC_DEADLINE,
    INVARIANT_TSC,
];

/// RDRAND, the hardware random number generator, for the node's boot nonce.
pub const RDRAND: Feature = flag("rdrand", 1, Register::Ecx, 30);
/// The local APIC's x2APIC mode, where its registers are MSRs.
pub const X2APIC: Feature = flag("x2apic", 1, Register::Ecx, 21);
/// The local APIC timer's TSC-deadline mode.
pub const TSC_DEADLINE: Feature = flag("tsc-deadline", 1, Register::Ecx, 24);
/// A TSC that runs at one rate in every power and performance state.
pub const INVARIANT_TSC: Feature = flag("invariant-tsc", 0x8000_0007, Register::Edx, 8);

/// No-execute pages (leaf 0x8000_0001, EDX bit 20), which the page tables
/// use when the CPU has them. Every x86-64 CPU the node targets does; it's
/// not in [`FEATURES`], so the inventory's lines stay as they were.
pub const NX: Feature = flag("nx", 0x8000_0001, Register::Edx, 20);

/// Leaf 1, ECX: set when running under a hypervisor.
const HYPERVISOR_BIT: u32 = 1 << 31;

/// Family, model and stepping, numbered as Intel and AMD both do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Signature {
    pub family: u32,
    pub model: u32,
    pub stepping: u32,
}

impl Signature {
    /// Decodes EAX of CPUID leaf 1. The extended model only counts for
    /// families 6 and 15, the extended family only for family 15.
    pub fn decode(eax: u32) -> Self {
        let stepping = eax & 0xF;
        let base_model = (eax >> 4) & 0xF;
        let base_family = (eax >> 8) & 0xF;
        let extended_model = (eax >> 16) & 0xF;
        let extended_family = (eax >> 20) & 0xFF;
        let family = match base_family {
            0xF => base_family + extended_family,
            _ => base_family,
        };
        let model = match base_family {
            0x6 | 0xF => (extended_model << 4) | base_model,
            _ => base_model,
        };
        Self {
            family,
            model,
            stepping,
        }
    }
}

/// CPUID leaf 0x15. The TSC runs at the core crystal clock's frequency times
/// `numerator / denominator`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TscLeaf {
    pub denominator: u32,
    pub numerator: u32,
    /// Zero when the CPU doesn't say.
    pub crystal_hz: u32,
}

impl TscLeaf {
    /// The TSC's frequency, if the leaf gives everything needed for it.
    pub fn frequency_hz(&self) -> Option<u64> {
        if self.denominator == 0 || self.numerator == 0 || self.crystal_hz == 0 {
            return None;
        }
        let hz = u64::from(self.crystal_hz) * u64::from(self.numerator);
        Some(hz / u64::from(self.denominator))
    }
}

/// CPUID, with the range check every query needs.
pub struct CpuInfo<C: Cpuid> {
    cpu: C,
    max_leaf: u32,
    max_extended_leaf: u32,
}

impl<C: Cpuid> CpuInfo<C> {
    pub fn new(cpu: C) -> Self {
        let max_leaf = cpu.query(0, 0).eax;
        let max_extended_leaf = cpu.query(0x8000_0000, 0).eax;
        Self {
            cpu,
            max_leaf,
            max_extended_leaf,
        }
    }

    /// Subleaf 0 of `leaf`, or None if the CPU's leaves stop before it.
    fn leaf(&self, leaf: u32) -> Option<CpuidResult> {
        let max = if leaf >= 0x8000_0000 {
            self.max_extended_leaf
        } else {
            self.max_leaf
        };
        (leaf <= max).then(|| self.cpu.query(leaf, 0))
    }

    /// The vendor string, such as `GenuineIntel`.
    pub fn vendor(&self) -> [u8; 12] {
        let leaf = self.cpu.query(0, 0);
        twelve_bytes(leaf.ebx, leaf.edx, leaf.ecx)
    }

    pub fn signature(&self) -> Signature {
        Signature::decode(self.cpu.query(1, 0).eax)
    }

    /// The brand string, such as `Intel(R) Atom(TM) Processor E3940 @ 1.60GHz`.
    pub fn brand(&self) -> Option<[u8; 48]> {
        let mut brand = [0; 48];
        for (leaf, chunk) in (0x8000_0002..=0x8000_0004).zip(brand.chunks_mut(16)) {
            let leaf = self.leaf(leaf)?;
            chunk[..4].copy_from_slice(&leaf.eax.to_le_bytes());
            chunk[4..8].copy_from_slice(&leaf.ebx.to_le_bytes());
            chunk[8..12].copy_from_slice(&leaf.ecx.to_le_bytes());
            chunk[12..].copy_from_slice(&leaf.edx.to_le_bytes());
        }
        Some(brand)
    }

    /// The hypervisor's vendor string, such as `KVMKVMKVM`, if the CPU says
    /// there is a hypervisor.
    pub fn hypervisor(&self) -> Option<[u8; 12]> {
        if self.cpu.query(1, 0).ecx & HYPERVISOR_BIT == 0 {
            return None;
        }
        let leaf = self.cpu.query(0x4000_0000, 0);
        Some(twelve_bytes(leaf.ebx, leaf.ecx, leaf.edx))
    }

    pub fn has(&self, feature: &Feature) -> bool {
        self.leaf(feature.leaf).is_some_and(|leaf| {
            let register = match feature.register {
                Register::Ebx => leaf.ebx,
                Register::Ecx => leaf.ecx,
                Register::Edx => leaf.edx,
            };
            register & (1 << feature.bit) != 0
        })
    }

    /// How many bits a physical address has, from leaf 0x8000_0008, or 36
    /// when the CPU doesn't say: the width of every x86-64 CPU's oldest
    /// relative, and what Intel's manual says to assume. Goldmont has 39.
    pub fn physical_address_bits(&self) -> u8 {
        self.leaf(0x8000_0008)
            .map(|leaf| leaf.eax as u8)
            .filter(|&bits| bits != 0)
            .unwrap_or(36)
    }

    pub fn tsc(&self) -> Option<TscLeaf> {
        self.leaf(0x15).map(|leaf| TscLeaf {
            denominator: leaf.eax,
            numerator: leaf.ebx,
            crystal_hz: leaf.ecx,
        })
    }
}

/// Three registers as the 12 characters of a CPUID string.
fn twelve_bytes(a: u32, b: u32, c: u32) -> [u8; 12] {
    let mut bytes = [0; 12];
    bytes[..4].copy_from_slice(&a.to_le_bytes());
    bytes[4..8].copy_from_slice(&b.to_le_bytes());
    bytes[8..].copy_from_slice(&c.to_le_bytes());
    bytes
}

/// A CPUID string as text. They're ASCII, padded with spaces or NUL bytes.
pub fn text(bytes: &[u8]) -> &str {
    core::str::from_utf8(bytes)
        .unwrap_or("?")
        .trim_matches([' ', '\0'])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decoded(eax: u32) -> (u32, u32, u32) {
        let signature = Signature::decode(eax);
        (signature.family, signature.model, signature.stepping)
    }

    #[test]
    fn signatures() {
        // Apollo Lake, as on the box.
        assert_eq!(decoded(0x0005_06CA), (6, 0x5C, 0xA));
        // QEMU's Denverton model.
        assert_eq!(decoded(0x0005_06F1), (6, 0x5F, 1));
        // An AMD Zen 3, where the family is 15 plus the extended family.
        assert_eq!(decoded(0x00A2_0F10), (0x19, 0x21, 0));
    }

    fn regs(eax: u32, ebx: u32, ecx: u32, edx: u32) -> CpuidResult {
        CpuidResult { eax, ebx, ecx, edx }
    }

    fn word(text: &[u8]) -> u32 {
        u32::from_le_bytes(text.try_into().unwrap())
    }

    /// Recorded answers. Leaves that aren't recorded answer zero.
    struct Recorded(Vec<(u32, CpuidResult)>);

    impl Recorded {
        /// Records a brand string in leaves 0x8000_0002 to 0x8000_0004.
        fn record_brand(&mut self, brand: &str) {
            let mut bytes = [0; 48];
            bytes[..brand.len()].copy_from_slice(brand.as_bytes());
            for (leaf, chunk) in (0x8000_0002..).zip(bytes.chunks(16)) {
                let [a, b, c, d] = [0, 4, 8, 12].map(|at| word(&chunk[at..at + 4]));
                self.0.push((leaf, regs(a, b, c, d)));
            }
        }
    }

    impl Cpuid for Recorded {
        fn query(&self, leaf: u32, _subleaf: u32) -> CpuidResult {
            let recorded = self.0.iter().find(|(l, _)| *l == leaf);
            recorded.map_or(regs(0, 0, 0, 0), |&(_, answer)| answer)
        }
    }

    const BRAND: &str = "Intel(R) Atom(TM) Processor E3940 @ 1.60GHz";

    /// A made-up Goldmont-like CPU under KVM: SSE4.2, AES and SHA but no AVX
    /// or BMI, basic leaves up to 0x15, and a 19.2 MHz crystal.
    fn goldmont_like() -> Recorded {
        let intel = regs(0x15, word(b"Genu"), word(b"ntel"), word(b"ineI"));
        // SSE4.2, MOVBE, POPCNT, AES and RDRAND, and the hypervisor bit.
        let features = (1 << 20) | (1 << 22) | (1 << 23) | (1 << 25) | (1 << 30) | HYPERVISOR_BIT;
        let sha_rdseed = (1 << 29) | (1 << 18);
        let kvm = regs(0, word(b"KVMK"), word(b"VMKV"), word(b"M\0\0\0"));
        let mut cpu = Recorded(vec![
            (0, intel),
            (1, regs(0x0005_06CA, 0, features, 0)),
            (7, regs(0, sha_rdseed, 0, 0)),
            (0x15, regs(3, 250, 19_200_000, 0)),
            (0x4000_0000, kvm),
            (0x8000_0000, regs(0x8000_0008, 0, 0, 0)),
        ]);
        cpu.record_brand(BRAND);
        cpu
    }

    fn has(cpu: &CpuInfo<Recorded>, name: &str) -> bool {
        cpu.has(FEATURES.iter().find(|f| f.name == name).unwrap())
    }

    #[test]
    fn strings() {
        let cpu = CpuInfo::new(goldmont_like());
        assert_eq!(text(&cpu.vendor()), "GenuineIntel");
        assert_eq!(text(&cpu.brand().unwrap()), BRAND);
        assert_eq!(text(&cpu.hypervisor().unwrap()), "KVMKVMKVM");
    }

    #[test]
    fn features_come_from_their_bits() {
        let cpu = CpuInfo::new(goldmont_like());
        let names: Vec<_> = FEATURES
            .iter()
            .filter(|f| cpu.has(f))
            .map(|f| f.name)
            .collect();
        let present = names.join(" ");
        assert_eq!(present, "sse4.2 popcnt movbe aes sha rdrand rdseed");
    }

    #[test]
    fn leaves_past_the_last_one_are_not_read() {
        // The invariant TSC bit is set in leaf 0x8000_0007, but this CPU says
        // its extended leaves stop at 0x8000_0004, so the bit doesn't count.
        let mut cpu = goldmont_like();
        cpu.0.retain(|(leaf, _)| *leaf != 0x8000_0000);
        cpu.0.push((0x8000_0000, regs(0x8000_0004, 0, 0, 0)));
        cpu.0.push((0x8000_0007, regs(0, 0, 0, 1 << 8)));
        assert!(!has(&CpuInfo::new(cpu), "invariant-tsc"));
    }

    #[test]
    fn no_hypervisor_bit_means_no_hypervisor() {
        let mut cpu = goldmont_like();
        cpu.0[1].1.ecx &= !HYPERVISOR_BIT;
        assert_eq!(CpuInfo::new(cpu).hypervisor(), None);
    }

    #[test]
    fn physical_address_bits_come_from_leaf_0x8000_0008() {
        let mut cpu = goldmont_like();
        cpu.0.push((0x8000_0008, regs(0x3027, 0, 0, 0)));
        assert_eq!(CpuInfo::new(cpu).physical_address_bits(), 39);
        // No leaf, or a zero in it, means the oldest width.
        assert_eq!(CpuInfo::new(goldmont_like()).physical_address_bits(), 36);
        let mut cpu = goldmont_like();
        cpu.0.retain(|(leaf, _)| *leaf != 0x8000_0000);
        cpu.0.push((0x8000_0000, regs(0x8000_0004, 0, 0, 0)));
        cpu.0.push((0x8000_0008, regs(0x3027, 0, 0, 0)));
        assert_eq!(CpuInfo::new(cpu).physical_address_bits(), 36);
    }

    #[test]
    fn tsc_frequency() {
        let mut tsc = CpuInfo::new(goldmont_like()).tsc().unwrap();
        assert_eq!(tsc.frequency_hz(), Some(1_600_000_000));
        tsc.crystal_hz = 0;
        assert_eq!(tsc.frequency_hz(), None);
    }
}
