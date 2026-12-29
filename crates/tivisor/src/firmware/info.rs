//! Which kind of firmware an image is (S-F1, D-66).
//!
//! An image that keeps the UEFI variables outside of the guest needs a device for them, and a VM
//! with that device needs such an image. Nobody can see the kind in an image, so
//! `scripts/build-firmware.sh` puts a file with the information next to it.
//!
//! **This only finds mistakes, such as the wrong file.** The information has no signature, and
//! whoever can replace the image can replace it too. So a result without an error does not mean
//! that nobody has changed the image.
//!
//! The caller reads the files, and gives the bytes to [`check_with_variables`],
//! [`check_without_variables`] or, for a saved VM, [`Info::check`], after the restrictions of
//! [`crate::isolation`] have begun. `tivisor run` uses the first two.

use std::fmt;

use tivisor_common::generation::from_hex;
use tivisor_common::sha256::sha256;

/// The first line without the version.
const NAME: &str = "tivisor-firmware-info ";
const VERSION: &str = "1";

/// The versions and options of the source that were tested with variables. See
/// `scripts/build-firmware.sh`.
///
/// The addresses of the PCI windows (S-F4) and the order in which the firmware uses its devices
/// depend on both. Add an entry when the script changes. An old one can stay as long as its images
/// are tested. The hash of the image is not here, because it also depends on the versions of the
/// tools.
const TESTED: &[(&str, &str)] = &[(
    "556dcfb466e9f05affeaff881d738807f8156d3c",
    "-D SECURE_BOOT_ENABLE=TRUE -D NETWORK_ISCSI_ENABLE=FALSE \
     --pcd gEfiMdeModulePkgTokenSpaceGuid.PcdConOutColumn=80 \
     --pcd gEfiMdeModulePkgTokenSpaceGuid.PcdConOutRow=25 \
     -D QEMU_PV_VARS=TRUE -D TPM2_ENABLE=TRUE -D TPM1_ENABLE=FALSE \
     -D SMM_REQUIRE=FALSE -D STANDALONE_MM_ENABLE=FALSE",
)];

/// What the firmware needs from the VM.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// No device for UEFI variables. They are only in the RAM of the guest.
    Plain,
    /// The device for UEFI variables (07-variable-interface.md). Without it, the firmware stands
    /// still before it prints anything.
    ///
    /// A firmware that needs another device is another kind, but a new version of the same one is
    /// not.
    Variables,
}

impl Kind {
    const ALL: [Self; 2] = [Self::Plain, Self::Variables];

    fn name(self) -> &'static str {
        match self {
            Self::Plain => "plain",
            Self::Variables => "variables",
        }
    }
}

/// The information about one image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Info {
    kind: Kind,
    /// The commit ID of EDK II.
    source: String,
    /// The options of the build, with one space between them.
    options: String,
    /// SHA-256 of the image.
    hash: [u8; 32],
}

/// Why the image cannot be used for this VM, or the information not for this image.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Problem {
    /// There is no information.
    Missing,
    /// It is not what the script writes.
    Damaged,
    /// It has another format, or a kind that this version does not know.
    Unknown,
    /// It is about another image.
    OtherImage,
    /// The VM needs the other kind. This is the one of the image.
    WrongKind(Kind),
    /// Nobody has tested this version of TiVisor with this source and these options.
    NotTested,
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        const BUILD: &str = "scripts/build-firmware.sh variables";
        match self {
            Self::Missing => write!(
                f,
                "there is no information about the image of the firmware\nhint: the image and the \
                 file with .info at the end of its name belong together; copy both, or build them \
                 with {BUILD}"
            ),
            Self::Damaged => write!(
                f,
                "the information about the image of the firmware is damaged\nhint: copy the image \
                 and its file .info again, or build them again"
            ),
            Self::Unknown => write!(
                f,
                "the information about the image of the firmware has a format or a kind that this \
                 version of TiVisor does not know\nhint: use the image that \
                 scripts/build-firmware.sh of this version makes"
            ),
            Self::OtherImage => write!(
                f,
                "the information is about another image of the firmware\nhint: the image and the \
                 file with .info at the end of its name belong together; copy both again, or \
                 build them again"
            ),
            Self::WrongKind(Kind::Plain) => write!(
                f,
                "this image of the firmware does not keep UEFI variables, but the VM has a store \
                 for them\nhint: use the image that {BUILD} makes"
            ),
            Self::WrongKind(Kind::Variables) => write!(
                f,
                "this image of the firmware needs a store for UEFI variables, and the VM has \
                 none, so it would not start\nhint: use the image that scripts/build-firmware.sh \
                 makes without an argument, or --variables-with, which is experimental, see \
                 docs/uefi-variables.md"
            ),
            Self::NotTested => write!(
                f,
                "this version of TiVisor was not tested with the version of EDK II and the \
                 options of this image of the firmware; that does not mean that the image is \
                 wrong\nhint: build an image for this version with {BUILD}"
            ),
        }
    }
}

impl std::error::Error for Problem {}

impl Info {
    /// The most bytes that the information can have. Of a longer file, read one byte more than
    /// this: the rest makes no difference.
    pub const MAX_LEN: usize = 4096;

    /// Reads the information. The data are not trusted.
    ///
    /// Each information has only one form, so anything else, for example another end of a line, is
    /// damaged.
    pub fn parse(data: &[u8]) -> Result<Self, Problem> {
        Self::parse_text(data).unwrap_or(Err(Problem::Damaged))
    }

    /// Nothing if the data are damaged.
    fn parse_text(data: &[u8]) -> Option<Result<Self, Problem>> {
        let is_possible = |byte: &u8| matches!(byte, b' '..=b'~' | b'\n');
        if data.len() > Self::MAX_LEN || !data.iter().all(is_possible) {
            return None;
        }
        let text = str::from_utf8(data).ok()?.strip_suffix('\n')?;
        let (first, rest) = text.split_once('\n')?;
        // Another version can have anything after the first line.
        let version = first.strip_prefix(NAME)?;
        if version != VERSION {
            let is_number = !version.starts_with('0')
                && (1..=9).contains(&version.len())
                && version.bytes().all(|byte| byte.is_ascii_digit());
            return is_number.then_some(Err(Problem::Unknown));
        }

        let lines: Vec<_> = rest.split('\n').collect();
        let [kind, source, options, hash] = lines[..] else {
            return None;
        };
        let kind = kind.strip_prefix("kind ")?;
        let source = source.strip_prefix("edk2 ")?;
        let options = options.strip_prefix("options ")?;
        let hash = from_hex(hash.strip_prefix("sha256 ")?)?.try_into().ok()?;
        if from_hex(source)?.len() != 20 || options.split(' ').any(str::is_empty) {
            return None;
        }
        let Some(kind) = Kind::ALL.into_iter().find(|k| k.name() == kind) else {
            let is_name = !kind.is_empty()
                && kind
                    .bytes()
                    .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-'));
            return is_name.then_some(Err(Problem::Unknown));
        };
        Some(Ok(Self {
            kind,
            source: source.into(),
            options: options.into(),
            hash,
        }))
    }

    /// The kind of the image.
    pub fn kind(&self) -> Kind {
        self.kind
    }

    /// Whether this is about `image`, and `image` has the kind that the VM needs.
    ///
    /// This is all that a restore checks. It must not ask for a tested version, because a saved VM
    /// keeps its image when TiVisor is updated.
    pub fn check(&self, image: &[u8], kind: Kind) -> Result<(), Problem> {
        if self.hash != sha256(image) {
            return Err(Problem::OtherImage);
        }
        if self.kind != kind {
            return Err(Problem::WrongKind(self.kind));
        }
        Ok(())
    }

    fn is_tested(&self) -> bool {
        TESTED.contains(&(&*self.source, &*self.options))
    }
}

/// Checks the image for a new VM with a store for UEFI variables. `info` is the content of the
/// file with the information. An error must prevent the start.
pub fn check_with_variables(image: &[u8], info: Option<&[u8]>) -> Result<Info, Problem> {
    let info = Info::parse(info.ok_or(Problem::Missing)?)?;
    info.check(image, Kind::Variables)?;
    if !info.is_tested() {
        return Err(Problem::NotTested);
    }
    Ok(info)
}

/// Checks the image for a new VM that has no store for UEFI variables. An error must prevent the
/// start.
///
/// The value is a problem that is only worth a warning. The VM has no variables that need
/// protection, and starts without the information too. If its image needs a store after all, it
/// stands still at the beginning.
pub fn check_without_variables(
    image: &[u8],
    info: Option<&[u8]>,
) -> Result<Option<Problem>, Problem> {
    let Some(info) = info else {
        return Ok(None);
    };
    match Info::parse(info).and_then(|info| info.check(image, Kind::Plain)) {
        Ok(()) => Ok(None),
        Err(problem @ Problem::WrongKind(_)) => Err(problem),
        Err(problem) => Ok(Some(problem)),
    }
}

#[cfg(test)]
mod tests;
