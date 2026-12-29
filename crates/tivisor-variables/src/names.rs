//! Names that UEFI, or this process, gives a meaning (07-variable-interface.md, 5).

use tivisor_common::codec::{Error, LIST_MIN_LEN};
use tivisor_common::record;

use crate::content::MAX_VARIABLE;

pub(crate) type Guid = [u8; 16];

/// The longest name of a variable, without the zero at its end. With that and the shortest value of one
/// byte, one byte of [`MAX_VARIABLE`] is left, which is too little for another character.
pub(crate) const MAX_NAME: usize = (MAX_VARIABLE - 1) / 2 - 1;

/// The bytes in memory of a GUID that is usually written with these numbers.
const fn guid(first: u32, second: u16, third: u16, rest: [u8; 8]) -> Guid {
    let [a, b, c, d] = first.to_le_bytes();
    let [e, f] = second.to_le_bytes();
    let [g, h] = third.to_le_bytes();
    let [i, j, k, l, m, n, o, p] = rest;
    [a, b, c, d, e, f, g, h, i, j, k, l, m, n, o, p]
}

/// 8be4df61-93ca-11d2-aa0d-00e098032b8c: what UEFI defines.
pub(crate) const GLOBAL: Guid = guid(
    0x8be4_df61,
    0x93ca,
    0x11d2,
    [0xaa, 0x0d, 0x00, 0xe0, 0x98, 0x03, 0x2b, 0x8c],
);
/// d719b2cb-3d3a-4596-a3bc-dad00e67656f: db, dbx and others of the same kind.
pub(crate) const SECURITY: Guid = guid(
    0xd719_b2cb,
    0x3d3a,
    0x4596,
    [0xa3, 0xbc, 0xda, 0xd0, 0x0e, 0x67, 0x65, 0x6f],
);
/// f0a30bc7-af08-4556-99c4-001009c93a44: `SecureBootEnable`.
pub(crate) const SECURE_BOOT_ENABLE: Guid = guid(
    0xf0a3_0bc7,
    0xaf08,
    0x4556,
    [0x99, 0xc4, 0x00, 0x10, 0x09, 0xc9, 0x3a, 0x44],
);
/// c076ec0c-7028-4399-a072-71ee5c448b9f: `CustomMode`.
pub(crate) const CUSTOM_MODE: Guid = guid(
    0xc076_ec0c,
    0x7028,
    0x4399,
    [0xa0, 0x72, 0x71, 0xee, 0x5c, 0x44, 0x8b, 0x9f],
);
/// 9073e4e0-60ec-4b6e-9903-4c223c260f3c: `VendorKeysNv`.
const VENDOR_KEYS: Guid = guid(
    0x9073_e4e0,
    0x60ec,
    0x4b6e,
    [0x99, 0x03, 0x4c, 0x22, 0x3c, 0x26, 0x0f, 0x3c],
);
/// d9bee56e-75dc-49d9-b4d7-b534210f637a: `certdb` and `certdbv`.
const CERTIFICATES: Guid = guid(
    0xd9be_e56e,
    0x75dc,
    0x49d9,
    [0xb4, 0xd7, 0xb5, 0x34, 0x21, 0x0f, 0x63, 0x7a],
);

/// What names a variable. Ordered as the variables in a file.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Id {
    pub(crate) guid: Guid,
    /// Without the zero at the end.
    pub(crate) name: Vec<u16>,
}

record!(Error; Id {
    guid: Guid,
    name: Vec<u16> [MAX_NAME],
} check |id: &Id| match id.name.contains(&0) {
    true => Err("the name of a variable"),
    false => Ok(()),
});

impl Id {
    pub(crate) fn new(guid: Guid, name: &str) -> Self {
        Self {
            guid,
            name: name.encode_utf16().collect(),
        }
    }

    pub(crate) fn is(&self, guid: Guid, name: &str) -> bool {
        self.guid == guid && is(&self.name, name)
    }

    /// No variable can have this name, and it cannot be saved. The guest can still send it.
    pub(crate) fn is_too_long(&self) -> bool {
        self.name.len() > MAX_NAME
    }

    /// How many bytes it needs in saved data.
    pub(crate) fn stored_len(&self) -> usize {
        size_of::<Guid>() + LIST_MIN_LEN + 2 * self.name.len()
    }

    /// The guest can never write these, and they are not stored, even if they do not exist. This
    /// process makes some of them from its state.
    pub(crate) fn is_reserved(&self) -> bool {
        const NAMES: [(Guid, &[&str]); 5] = [
            (
                GLOBAL,
                &[
                    "SetupMode",
                    "SecureBoot",
                    "SignatureSupport",
                    "VendorKeys",
                    "AuditMode",
                    "DeployedMode",
                    "VendorKeysNv",
                ],
            ),
            (SECURE_BOOT_ENABLE, &["SecureBootEnable"]),
            (CUSTOM_MODE, &["CustomMode"]),
            (VENDOR_KEYS, &["VendorKeysNv"]),
            (CERTIFICATES, &["certdb", "certdbv"]),
        ];
        let is_here =
            |(guid, names): &(Guid, &[&str])| names.iter().any(|name| self.is(*guid, name));
        NAMES.iter().any(is_here)
    }

    /// Only signed changes are possible, whether the variable exists or not.
    pub(crate) fn is_always_signed(&self) -> bool {
        is_key(self.guid, &self.name) || self.guid == SECURITY
    }
}

pub(crate) fn is(name: &[u16], expected: &str) -> bool {
    expected.encode_utf16().eq(name.iter().copied())
}

/// PK, KEK, db and dbx.
pub(crate) fn is_key(guid: Guid, name: &[u16]) -> bool {
    let keys: [&str; 2] = match guid {
        GLOBAL => ["PK", "KEK"],
        SECURITY => ["db", "dbx"],
        _ => return false,
    };
    keys.iter().any(|key| is(name, key))
}

/// Whether a character is a digit of a hexadecimal number.
pub(crate) fn is_hex(c: u16) -> bool {
    char::from_u32(c.into()).is_some_and(|c| c.is_ascii_hexdigit())
}
