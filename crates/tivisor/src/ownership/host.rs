//! The name of this host.

use std::fmt;
use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

use tivisor_common::sha256::sha256;

use super::HostId;

/// What systemd and D-Bus use too (`machine-id(5)`).
const MACHINE_ID: &str = "/etc/machine-id";
/// Digits in it.
const LEN: usize = 32;
/// Before the machine ID, so that nobody else gets the same value from it.
const PURPOSE: &[u8] = b"TiVisor: the host in an ownership record\n";

/// Why this host has no name.
///
/// The messages do not have the machine ID, which must not leave the host.
#[derive(Debug)]
pub enum HostIdError {
    /// The file cannot be read.
    Io(io::Error),
    /// The file has something else, for example before the first start of an installation is over.
    NotMachineId,
}

impl fmt::Display for HostIdError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(
                f,
                "cannot read {MACHINE_ID}, which identifies this host: {e}"
            ),
            Self::NotMachineId => write!(
                f,
                "{MACHINE_ID}, which identifies this host, does not have a machine ID of {LEN} \
                 hexadecimal digits"
            ),
        }
    }
}

impl std::error::Error for HostIdError {}

impl HostId {
    /// A name for this host that stays the same until somebody changes its machine ID.
    ///
    /// Whoever has the name does not learn the machine ID, which is a random number of 128 bits. But
    /// it can be guessed if it is not random, for example a fixed one in an image. A copy of a host has the same one, as
    /// long as nobody gives it another machine ID.
    pub fn of_this_host() -> Result<Self, HostIdError> {
        read(Path::new(MACHINE_ID))
    }
}

fn read(path: &Path) -> Result<HostId, HostIdError> {
    let mut data = Vec::new();
    let file = File::open(path).map_err(HostIdError::Io)?;
    // More than a correct file has.
    let mut file = file.take(LEN as u64 + 2);
    file.read_to_end(&mut data).map_err(HostIdError::Io)?;
    from_machine_id(&data).ok_or(HostIdError::NotMachineId)
}

fn from_machine_id(data: &[u8]) -> Option<HostId> {
    let id = data.strip_suffix(b"\n").unwrap_or(data);
    let is_digit = |byte: &u8| matches!(byte, b'0'..=b'9' | b'a'..=b'f');
    // All digits 0 are no ID.
    if id.len() != LEN || !id.iter().all(is_digit) || id.iter().all(|&byte| byte == b'0') {
        return None;
    }
    HostId::new(&sha256(&[PURPOSE, id].concat()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "0123456789abcdef0123456789abcdef";

    #[test]
    fn only_a_machine_id_is_accepted() {
        let name = |text: &str| from_machine_id(text.as_bytes());
        let host = name(ID).unwrap();
        assert_eq!(name(&format!("{ID}\n")).as_ref(), Some(&host));
        assert_ne!(name(&ID.replace('0', "1")), Some(host));
        for wrong in [
            "",
            "\n",
            "uninitialized\n",
            &ID[1..],
            &format!("{ID}0"),
            &format!("{ID}\n\n"),
            &format!(" {ID}"),
            &ID.to_uppercase(),
            &ID.replace('f', "g"),
            &"0".repeat(32),
        ] {
            assert_eq!(name(wrong), None, "{wrong:?}");
        }
    }

    /// If this changes, the hosts do not find their VMs again.
    #[test]
    fn the_name_stays_the_same() {
        // printf 'TiVisor: the host in an ownership record\nID' | sha256sum
        let expected = "aae9ff170d9ba87c0877f071634aadaf750b4e96c0ea2833ea76187be31c70d8";
        let host = from_machine_id(ID.as_bytes()).unwrap();
        let hex = |bytes: &[u8]| -> String { bytes.iter().map(|b| format!("{b:02x}")).collect() };
        assert_eq!(hex(host.as_bytes()), expected);
        // The machine ID itself is not in it, in either form.
        let digits = ID.as_bytes();
        assert!(
            !host
                .as_bytes()
                .windows(4)
                .any(|w| digits.windows(4).any(|d| d == w))
        );
    }

    #[test]
    fn errors_do_not_show_what_was_read() {
        let error = HostIdError::NotMachineId.to_string();
        assert!(error.contains(MACHINE_ID), "{error}");
        #[cfg(not(miri))]
        {
            let missing = read(Path::new("/dev/null/missing")).unwrap_err();
            assert!(matches!(missing, HostIdError::Io(_)), "{missing}");
            let wrong = read(Path::new("/dev/zero")).unwrap_err();
            assert!(matches!(wrong, HostIdError::NotMachineId), "{wrong}");
        }
    }
}
