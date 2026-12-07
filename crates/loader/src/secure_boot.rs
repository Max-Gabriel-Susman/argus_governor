//! Whether the firmware checked this loader: its SecureBoot and SetupMode
//! variables (docs/secure-boot.md), read before ExitBootServices and
//! printed with the boot chain's lines after it.

use governor_boot::secure_boot::{self, State};
use uefi::runtime::{self, VariableVendor};
use uefi::{Guid, cstr16};

/// Reads the state. Only before ExitBootServices.
pub fn read() -> State {
    let global = VariableVendor(Guid::from_bytes(secure_boot::GLOBAL_VARIABLE));
    let mut a = [0_u8; 4];
    let mut b = [0_u8; 4];
    let secure = runtime::get_variable(cstr16!("SecureBoot"), &global, &mut a)
        .ok()
        .map(|(d, _)| &*d);
    let setup = runtime::get_variable(cstr16!("SetupMode"), &global, &mut b)
        .ok()
        .map(|(d, _)| &*d);
    secure_boot::state(secure, setup)
}
