//! What the saved data of a VM have about its variables (06-variable-service.md, 7.5).
//!
//! The file of the last generation is in it as it is in the store, so its hash shows that it is that
//! generation, and the same function checks its form.

use tivisor_common::codec::{Error, read_all};
use tivisor_common::generation::Generation;
use tivisor_common::record;
use tivisor_common::variables::{MAX_SAVED, Saved};

use crate::content::{About, Content, FormatError, MAX_LEN, Problem, Stored};
use crate::names::Id;
use crate::policy::{self, Policy};
use crate::rules::{self, Changing, Variables, check_form, check_names, check_supported};

/// Changes whenever anything in the format changes.
const VERSION: u32 = 1;
/// Numbers, flags and lengths, also those of the message around it.
const MAX_REST: usize = 1 << 10;
// A guest that uses up everything can still be saved.
const _: () = assert!(
    MAX_LEN + rules::MAX_VOLATILE_BYTES + policy::MAX_BYTES + MAX_REST <= MAX_SAVED,
    "the variables of a VM do not fit into its saved data"
);
/// How much memory the lists can need.
const MEMORY: usize = MAX_SAVED
    + rules::MAX_VOLATILE_COUNT * 2 * size_of::<crate::content::Variable>()
    + policy::MAX_COUNT * (size_of::<Policy>() + size_of::<policy::State>() + size_of::<Id>());

struct State {
    version: u32,
    file: Vec<u8>,
    changing: Changing,
}

record!(Error; State {
    version: u32,
    file: Vec<u8> [MAX_LEN],
    changing: Changing,
} check |state: &State| match state.version {
    VERSION => Ok(()),
    _ => Err("the version of the saved UEFI variables, which is of another TiVisor"),
});

/// What a restore has got.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Loaded {
    pub(crate) generation: Generation,
    pub(crate) about: About,
    pub(crate) variables: Variables,
}

/// `generation` and `about` belong to the content of `variables`.
pub(crate) fn save(
    generation: &Generation,
    about: &About,
    variables: &Variables,
) -> Result<Saved, Error> {
    let (found, file) = Stored::to_file(
        generation.store,
        generation.number,
        about,
        variables.content(),
    )?;
    if found != *generation {
        return Err(Error::Value("the current generation"));
    }
    let state = State {
        version: VERSION,
        file,
        changing: variables.changing(),
    };
    let mut bytes = Vec::new();
    tivisor_common::codec::Item::<Error>::write(&state, &mut bytes)?;
    Ok(Saved {
        generation: found,
        phase: variables.phase(),
        state: bytes,
    })
}

/// Checks saved data as if the guest had sent it.
pub(crate) fn load(saved: &Saved) -> Result<Loaded, String> {
    let State { file, changing, .. } =
        read_all::<_, Error>(&saved.state, MEMORY).map_err(|e| Problem(e).to_string())?;
    let stored = Stored::from_bytes(&file).map_err(|e: FormatError| e.to_string())?;
    let Stored {
        generation,
        about,
        content,
    } = stored;
    if generation != saved.generation {
        return Err("they are another generation than the saved data say".into());
    }
    check_content(&content)?;
    let variables = Variables::restored(content, changing)?;
    if variables.phase() != saved.phase {
        return Err("the VMM and the variables were not in the same phase".into());
    }
    Ok(Loaded {
        generation,
        about,
        variables,
    })
}

/// What the format of a file does not check.
pub(crate) fn check_content(content: &Content) -> Result<(), &'static str> {
    check_names(content)?;
    check_supported(content)?;
    check_form(content)
}
