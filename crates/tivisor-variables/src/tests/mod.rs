//! How the files are used, and what is left of them when something fails.

use tivisor_common::generation::{Generation, GenerationNumber, Reason, StoreId};

use crate::content::*;
use crate::store::*;

mod arguments;
pub(crate) mod files;
mod format;
mod guest;
mod hostile;
mod keep;
mod killed;
mod memory;
mod open;
mod power_loss;
#[path = "../../tests/common/requests.rs"]
mod requests;
mod rules;
mod serve;
mod state;
mod stops;
#[path = "../../../tivisor-common/tests/common/variable_peer.rs"]
#[allow(dead_code, reason = "other crates use the rest")]
mod variable_peer;
mod vm;
mod world;

pub(crate) const STORE: StoreId = StoreId::from_bytes([0x77; 16]);

pub(crate) fn about(reason: Reason) -> About {
    About {
        reason,
        note: String::new(),
        source: None,
    }
}

/// Variables that differ from those with each other number.
pub(crate) fn content(value: u32) -> Content {
    Content {
        settings: Settings {
            secure_boot: true,
            limits: Limits::MAX,
        },
        variables: vec![Variable {
            guid: [0x11; 16],
            name: "Test".encode_utf16().collect(),
            attributes: Variable::NON_VOLATILE | Variable::BOOT_SERVICE_ACCESS,
            value: value.to_le_bytes().into(),
            time: None,
            signer: None,
        }],
    }
}

/// The number that [`content`] has got.
pub(crate) fn value(content: &Content) -> u32 {
    u32::from_le_bytes(content.variables[0].value[..].try_into().unwrap())
}

/// The GUID of db and dbx.
pub(crate) const SECURITY: [u8; 16] = [
    0xcb, 0xb2, 0x19, 0xd7, 0x3a, 0x3d, 0x96, 0x45, 0xa3, 0xbc, 0xda, 0xd0, 0x0e, 0x67, 0x65, 0x6f,
];

/// As much as a store can have: the largest keys, and as many variables as possible.
pub(crate) fn full_content(seed: u32) -> Content {
    let variable = |guid: [u8; 16], name: String, len: usize| Variable {
        guid,
        name: name.encode_utf16().collect(),
        attributes: Variable::NON_VOLATILE | Variable::BOOT_SERVICE_ACCESS,
        value: (0..len)
            .map(|i| (i as u32).wrapping_mul(seed) as u8)
            .collect(),
        time: None,
        signer: None,
    };
    let limits = Limits::MAX;
    let fixed = variable([0; 16], "0000".into(), 1).stored_len() - 1;
    let count = limits.other_count as usize;
    let each = limits.other_bytes as usize / count - fixed;
    let mut variables: Vec<_> = (0..count)
        .map(|i| variable([0; 16], format!("{i:04}"), each))
        .collect();
    let mut key = |name: &str, len| {
        let mut key = variable(SECURITY, name.into(), 1);
        let fixed = key.stored_len() - 1;
        key = variable(SECURITY, name.into(), len - fixed);
        assert!(key.is_key());
        variables.push(key);
    };
    let half = limits.key_bytes as usize / 2;
    key("db", 65_460);
    // One variable cannot have a whole half.
    key("dbx", 65_460);
    assert!(2 * half - 2 * 65_460 < 200);
    Content {
        settings: Settings {
            secure_boot: true,
            limits,
        },
        variables,
    }
}

pub(crate) fn number(owner: u64, sequence: u64) -> GenerationNumber {
    GenerationNumber { owner, sequence }
}

/// The generation of [`STORE`] with this content, and the bytes of its file.
pub(crate) fn file(number: GenerationNumber, value: u32) -> (Generation, Vec<u8>) {
    Stored::to_file(STORE, number, &about(Reason::Guest), &content(value)).unwrap()
}

pub(crate) fn new_generation(reason: Reason, content: Content) -> Option<NewGeneration> {
    Some(NewGeneration {
        about: about(reason),
        content,
    })
}
