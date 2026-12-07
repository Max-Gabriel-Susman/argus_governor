//! The security floor's UEFI variable (docs/signed-boot.md): read before
//! the loader chooses a kernel, raised after it chooses a confirmed slot.
//! Only before ExitBootServices: the variable has boot-services access only.

use governor_boot::choice::{Floor, read_floor, variable};
use uefi::runtime::{self, VariableAttributes, VariableVendor};
use uefi::{CStr16, Status, cstr16, guid};

/// `variable::NAME`, as the firmware takes it.
const NAME: &CStr16 = cstr16!("GovernorSecurityFloor");
/// `variable::GUID`.
const VENDOR: VariableVendor = VariableVendor(guid!("2996c15f-c67d-4495-ab64-7606d0930020"));

/// What the loader found, for the line it prints.
#[derive(Clone, Copy)]
pub enum Found {
    /// No variable yet: the floor is 0.
    Absent,
    At(u32),
    /// One with runtime access, deleted: the floor is 0.
    Untrusted,
}

/// Reads the floor. Err for a variable that holds something else, from
/// which nothing may boot.
pub fn read() -> Result<(u32, Found), Status> {
    let mut buf = [0_u8; 16];
    let found = match runtime::get_variable(NAME, &VENDOR, &mut buf) {
        Ok((data, attributes)) => Some((attributes.bits(), &*data)),
        Err(e) if e.status() == Status::NOT_FOUND => None,
        // Longer than any floor, or unreadable.
        Err(e) if e.status() == Status::BUFFER_TOO_SMALL => return Err(e.status()),
        Err(e) => return Err(e.status()),
    };
    let absent = found.is_none();
    match read_floor(found) {
        Floor::At(0) if absent => Ok((0, Found::Absent)),
        Floor::At(n) => Ok((n, Found::At(n))),
        Floor::Untrusted => {
            // Deleting needs the attributes it has, runtime access included.
            let attributes = VariableAttributes::from_bits_retain(
                variable::ATTRIBUTES | variable::RUNTIME_ACCESS,
            );
            runtime::set_variable(NAME, &VENDOR, attributes, &[]).map_err(|e| e.status())?;
            Ok((0, Found::Untrusted))
        }
        Floor::Damaged => Err(Status::COMPROMISED_DATA),
    }
}

/// Writes the floor, raised.
pub fn raise(to: u32) -> Result<(), Status> {
    runtime::set_variable(
        NAME,
        &VENDOR,
        VariableAttributes::from_bits_retain(variable::ATTRIBUTES),
        &to.to_le_bytes(),
    )
    .map_err(|e| e.status())
}
