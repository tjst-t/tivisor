//! The files with the variables, and which of them is the current one (6).
//!
//! Each file has all variables, and never changes. A *generation* is one of them. A store goes
//! through these states, each of which is a type, so that nothing can happen in the wrong order:
//!
//! 1. [`Directory::open`](Directory::open), and [`Locked::lock`]: no other process uses the store.
//! 2. [`Locked::open`] finds the *candidate*, which is the generation that a start would use. It
//!    changes nothing.
//! 3. [`Opened::prepare`] writes a new generation if one is needed, but does not use it yet. Then the
//!    ownership record is written, which decides everything.
//! 4. [`Prepared::activate`] uses it, just before the guest runs.
//! 5. [`Active::commit`] writes a change of the guest.
//!
//! Each state can end the use of the store by dropping it, or with `finish`, which tells what the
//! last generation is. There is no way back, so that nobody who takes the VMM over can prepare other
//! variables while the guest runs.
//!
//! The ownership record comes from the VMM. An attacker who has taken it over can have written it, so
//! it never leads to a generation that is older than the newest valid one (6.4).

use std::collections::BTreeSet;
use std::fmt;
use std::io;
use std::time::Instant;

use tivisor_common::codec;
use tivisor_common::generation::{Generation, GenerationNumber, StoreId};

pub use crate::directory::{Directory, DirectoryError, Kind, Name};

use crate::content::{About, Content, FormatError, Problem, Stored};
use crate::directory::{Files, LoadError, Parsed, printable};

/// The most generations that are shown because the record does not name them. The VMM accepts as many.
pub const MAX_UNUSED: usize = 16;
/// The most files with generations. Usually there are up to five: two valid ones, one more until it is
/// removed, and two prepared ones. Those that were damaged and are only kept for people do not count.
pub const MAX_GENERATIONS: usize = 64;
/// The most names of any kind. Nobody can make a start wait for long with many files.
pub const MAX_NAMES: usize = 1024;
/// How many valid generations stay: the current one, and one more for repairs.
const KEPT: usize = 2;
/// If old ones cannot be removed, this many stop further changes. The next start still works.
const MAX_VALID: usize = 16;
/// A number of the record that is so much larger than those of the store is not from normal use: with
/// four changes in each second, it takes more than 30 years. Whoever has taken the VMM over could use up
/// the numbers (6.5).
const MAX_DISTANCE: u64 = 1 << 32;

/// What the ownership record says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recorded {
    /// The number of the owner.
    pub owner: u64,
    /// The generation of the variables.
    pub generation: Option<Generation>,
}

/// A store that no other process uses.
#[derive(Debug)]
pub struct Locked<F: Files = Directory> {
    files: F,
}

/// Why a store was not locked.
#[derive(Debug)]
pub enum LockError {
    /// Another process still uses it.
    Busy,
    /// The host failed.
    Io(io::Error),
}

impl fmt::Display for LockError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Busy => write!(f, "another process uses these UEFI variables"),
            Self::Io(e) => write!(f, "cannot lock the UEFI variables: {e}"),
        }
    }
}

impl std::error::Error for LockError {}

impl Locked {
    /// Waits for an earlier process until `deadline`. It tries at least once.
    pub fn lock(directory: Directory, deadline: Instant) -> Result<Self, LockError> {
        match directory.lock(deadline) {
            Ok(true) => Ok(Self { files: directory }),
            Ok(false) => Err(LockError::Busy),
            Err(e) => Err(LockError::Io(e)),
        }
    }
}

#[cfg(test)]
impl<F: Files> Locked<F> {
    /// Files that are not in a directory of the host.
    pub(crate) fn of(files: F) -> Self {
        Self { files }
    }
}

#[cfg(test)]
impl<F: Files> Opened<F> {
    /// Tests compare a new store with one that they know.
    pub(crate) fn set_store(&mut self, store: StoreId) {
        self.store = Some(store);
    }
}

/// Why the content of a file cannot be used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Damage {
    /// The host cannot read it, or it is no regular file. That can be different the next time.
    Unreadable(String),
    /// The content is wrong.
    Format(FormatError),
    /// It has the number of another generation.
    Number(GenerationNumber),
}

impl fmt::Display for Damage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unreadable(text) => write!(f, "it cannot be read: {text}"),
            Self::Format(e) => e.fmt(f),
            Self::Number(GenerationNumber { owner, sequence }) => {
                write!(f, "it belongs to the number {owner:016x}-{sequence:016x}")
            }
        }
    }
}

/// Why a store cannot be used. Nothing was changed.
///
/// `docs/spec/03-firmware-boot/06-variable-service.md` (6.7) says for each of them what to do.
#[derive(Debug)]
pub enum OpenError {
    /// There are no variables. The path can be wrong, and an empty store would have no keys (S-S4).
    Empty,
    /// The directory for a new store has something in it.
    NotEmpty(String),
    /// A file looks like a generation, but its name is not correct. It could be the newest one.
    StrangeName(String),
    /// There are more than [`MAX_GENERATIONS`] generations.
    TooManyGenerations,
    /// There are more than [`MAX_NAMES`] names.
    TooManyNames,
    /// Other people can change this file, or it belongs to one of them, for example because root has
    /// copied it back.
    Access(Name),
    /// This file was written by another version of TiVisor.
    Version(Name, u32),
    /// These files belong to different stores.
    MixedStores(Name, Name),
    /// The newest valid generation is damaged. An older one is never used by itself.
    NewestDamaged(Name, Damage),
    /// The generation of the record is prepared, but damaged. Somebody may have changed the keys with
    /// it, and that must not get lost silently.
    RecordedDamaged(Name, Damage),
    /// The record leads to variables that are older than these, which were in use.
    Older(GenerationNumber),
    /// The number of the owner in the record is smaller than this one.
    OwnerTooSmall(u64),
    /// This file could not be read.
    File(Name, io::Error),
    /// The host failed.
    Io(io::Error),
}

impl From<io::Error> for OpenError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

impl fmt::Display for OpenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => write!(f, "there are no UEFI variables in this directory"),
            Self::NotEmpty(name) => write!(
                f,
                "a new store for UEFI variables needs an empty directory, but there is {name}"
            ),
            Self::StrangeName(name) => write!(
                f,
                "{name} looks like UEFI variables, but this is not a name that TiVisor uses. It could \
                 have the newest ones, so none are used"
            ),
            Self::TooManyGenerations => write!(
                f,
                "there are more than {MAX_GENERATIONS} files with UEFI variables"
            ),
            Self::TooManyNames => write!(
                f,
                "there are more than {MAX_NAMES} files in the directory with the UEFI variables"
            ),
            Self::Access(name) => write!(
                f,
                "{name} has to belong to the user of this process, and nobody else may be able to \
                 change it. If nobody else can have changed it, give it to that user (chown), and \
                 use: chmod 600 {name}"
            ),
            Self::Version(name, found) => write!(
                f,
                "{name} has version {found} of the format, which this version of TiVisor does not \
                 support"
            ),
            Self::MixedStores(one, other) => write!(
                f,
                "{one} and {other} belong to different stores. Use a directory with the files of only \
                 one store"
            ),
            Self::NewestDamaged(name, damage) => write!(
                f,
                "the newest UEFI variables ({name}) are damaged: {damage}. Older ones are not used by \
                 themselves, because changes of the keys would get lost"
            ),
            Self::RecordedDamaged(name, damage) => write!(
                f,
                "the UEFI variables for the next start ({name}) are damaged: {damage}. If you go back \
                 to the ones before, changes of the keys may get lost"
            ),
            Self::Older(GenerationNumber { owner, sequence }) => write!(
                f,
                "the ownership record does not lead to the newest UEFI variables, which are \
                 {owner:016x}-{sequence:016x}. Older ones are not used, because their keys and their \
                 revocation list are older too"
            ),
            Self::OwnerTooSmall(number) => write!(
                f,
                "the owner in the ownership record has a smaller number than the owner who has \
                 written the UEFI variables ({number})"
            ),
            Self::File(name, e) => write!(f, "cannot read the UEFI variables {name}: {e}"),
            Self::Io(e) => write!(f, "cannot read the UEFI variables: {e}"),
        }
    }
}

impl std::error::Error for OpenError {}

/// A generation that can be used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    /// Which one it is.
    pub generation: Generation,
    /// Where it comes from.
    pub about: About,
    /// The variables.
    pub content: Content,
    /// It was prepared, but never used.
    pub is_prepared: bool,
}

/// What somebody should know about files that do not prevent the start.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Notices {
    /// Names that have nothing to do with a store. They are never used or removed.
    pub unknown: Vec<String>,
    /// Generations that are not needed, and are damaged.
    pub damaged: Vec<(Name, Damage)>,
}

/// One generation in the directory.
#[derive(Debug, Clone)]
struct Found {
    number: GenerationNumber,
    content: Result<Generation, Damage>,
}

/// All generations in the directory, each list from the smallest to the largest number.
#[derive(Debug, Default)]
struct Listing {
    valid: Vec<Found>,
    prepared: Vec<Found>,
    broken: Vec<GenerationNumber>,
}

impl Listing {
    fn numbers(&self) -> impl Iterator<Item = GenerationNumber> {
        let found = self.valid.iter().chain(&self.prepared);
        found
            .map(|found| found.number)
            .chain(self.broken.iter().copied())
    }

    fn newest_valid(&self) -> Option<GenerationNumber> {
        self.valid.last().map(|found| found.number)
    }
}

fn read<F: Files>(files: &F, name: Name) -> Result<Result<Stored, Damage>, OpenError> {
    let Name::Generation(number, _) = name else {
        unreachable!("this file has no generation");
    };
    let data = match files.load(name) {
        Ok(data) => data,
        Err(LoadError::Damaged(text)) => return Ok(Err(Damage::Unreadable(text))),
        Err(LoadError::Access) => return Err(OpenError::Access(name)),
        Err(LoadError::Io(e)) => return Err(OpenError::File(name, e)),
    };
    match Stored::from_bytes(&data) {
        // This one is not damaged, so it must not be renamed or removed either.
        Err(FormatError::Version(found)) => Err(OpenError::Version(name, found)),
        Err(e) => Ok(Err(Damage::Format(e))),
        Ok(stored) if stored.generation.number != number => {
            Ok(Err(Damage::Number(stored.generation.number)))
        }
        Ok(stored) => Ok(Ok(stored)),
    }
}

/// Which generation a start uses.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Choice {
    /// The usual rules (6.4).
    Recorded,
    /// The newest valid one that is not damaged (10.3).
    Undamaged,
}

impl<F: Files> Locked<F> {
    /// Finds the candidate. This changes nothing.
    pub fn open(self, recorded: Recorded) -> Result<Opened<F>, OpenError> {
        self.find(recorded, Choice::Recorded)
    }

    /// Goes back to the newest generation that is not damaged. Only for a command that somebody uses on
    /// purpose while the VM is stopped (`change --recover`, 10.3), because changes of the keys can get
    /// lost. A new generation has to be prepared from it.
    pub fn open_undamaged(self, recorded: Recorded) -> Result<Opened<F>, OpenError> {
        self.find(recorded, Choice::Undamaged)
    }

    /// Uses an empty directory for a new store, which gets a new identity. There is no candidate.
    pub fn open_new(self, recorded: Recorded) -> Result<Opened<F>, OpenError> {
        check_owner(&recorded)?;
        if let Some(name) = self.files.names(0)?.first() {
            return Err(OpenError::NotEmpty(printable(name)));
        }
        Ok(Opened {
            files: self.files,
            store: Some(StoreId::random()?),
            is_new: true,
            is_of_other_store: false,
            candidate: None,
            newest: None,
            choice: Choice::Recorded,
            unused: Vec::new(),
            notices: Notices::default(),
            listing: Listing::default(),
            recorded,
        })
    }

    fn find(self, recorded: Recorded, choice: Choice) -> Result<Opened<F>, OpenError> {
        check_owner(&recorded)?;
        let files = self.files;
        let mut notices = Notices::default();
        let listing = list(&files, &mut notices)?;
        let mut undamaged = [&listing.valid, &listing.prepared]
            .into_iter()
            .zip([Kind::Valid, Kind::Prepared])
            .flat_map(|(all, kind)| all.iter().map(move |found| (found, kind)))
            .filter_map(|(found, kind)| found.content.as_ref().ok().map(|g| (g, kind)));
        let name_of = |(g, kind): (&Generation, Kind)| Name::Generation(g.number, kind);
        let first = undamaged.next();
        if let Some(first) = first
            && let Some(other) = undamaged.find(|(g, _)| g.store != first.0.store)
        {
            return Err(OpenError::MixedStores(name_of(first), name_of(other)));
        }

        let newest = listing.newest_valid();
        // If all files are damaged, this returns an error below, or does not find a candidate.
        let store = first.map(|(generation, _)| generation.store);
        drop(undamaged);
        let recorded_store = recorded.generation.as_ref().map(|g| g.store);
        let is_of_other_store =
            recorded_store.is_some() && store.is_some() && store != recorded_store;
        let last_of = |all: &[Found]| {
            all.iter()
                .rev()
                .find_map(|found| found.content.clone().ok())
        };

        if choice == Choice::Recorded {
            // Only the newest one counts. The others are kept for `open_undamaged`.
            let is_newer = |found: &&Found| Some(found.number) > newest;
            let is_recorded = |found: &&Found| match (&found.content, &recorded.generation) {
                (Ok(generation), Some(recorded)) => generation == recorded,
                (Err(_), Some(recorded)) => found.number == recorded.number,
                _ => false,
            };
            let recorded_prepared = listing.prepared.iter().filter(is_newer).find(is_recorded);
            if let Some(Found { number, content }) = recorded_prepared
                && let Err(damage) = content
                && !is_of_other_store
            {
                let name = Name::Generation(*number, Kind::Prepared);
                return Err(OpenError::RecordedDamaged(name, damage.clone()));
            }
            if let Some(Found { number, content }) = listing.valid.last()
                && let Err(damage) = content
                && (recorded_prepared.is_none() || is_of_other_store)
            {
                let name = Name::Generation(*number, Kind::Valid);
                return Err(OpenError::NewestDamaged(name, damage.clone()));
            }
        }

        let owners = listing.valid.iter().map(|found| found.number.owner);
        if let Some(owner) = owners.max().filter(|owner| *owner > recorded.owner)
            && !is_of_other_store
        {
            return Err(OpenError::OwnerTooSmall(owner));
        }

        let candidate = if choice == Choice::Undamaged {
            last_of(&listing.valid)
        } else if is_of_other_store {
            // The VMM refuses it, and shows both.
            last_of(&listing.valid).or_else(|| last_of(&listing.prepared))
        } else {
            let generations = |all: &'_ [Found]| -> Vec<Generation> {
                all.iter().filter_map(|f| f.content.clone().ok()).collect()
            };
            let is_recorded = |g: &Generation| Some(g) == recorded.generation.as_ref();
            let mut usable = generations(&listing.valid);
            usable.retain(|g| g.number.owner == recorded.owner || is_recorded(g));
            let mut prepared = generations(&listing.prepared);
            prepared.retain(|g| Some(g.number) > newest && is_recorded(g));
            usable.append(&mut prepared);
            let candidate = usable.into_iter().max_by_key(|g| g.number);
            if let (Some(candidate), Some(newest)) = (&candidate, newest)
                && candidate.number < newest
            {
                return Err(OpenError::Older(newest));
            }
            candidate
        };

        // The record names nothing of another store, so there the candidate can be one of them.
        let is_unused = |g: &Generation| {
            Some(g.number) > newest && (is_of_other_store || Some(g) != candidate.as_ref())
        };
        let all = listing.prepared.iter().rev();
        let all = all.filter_map(|found| found.content.clone().ok());
        let unused = all.filter(is_unused).take(MAX_UNUSED).collect();
        for (all, kind) in [
            (&listing.valid, Kind::Valid),
            (&listing.prepared, Kind::Prepared),
        ] {
            for Found { number, content } in all {
                if let Err(damage) = content {
                    let name = Name::Generation(*number, kind);
                    notices.damaged.push((name, damage.clone()));
                }
            }
        }

        let candidate = candidate.map(|g| load_candidate(&files, &listing, g));
        Ok(Opened {
            newest: last_of(&listing.valid),
            candidate: candidate.transpose()?,
            files,
            store,
            is_new: false,
            is_of_other_store,
            choice,
            unused,
            notices,
            listing,
            recorded,
        })
    }
}

/// No correct record has a generation of a later owner.
fn check_owner(recorded: &Recorded) -> Result<(), OpenError> {
    let owner = recorded.generation.as_ref().map(|g| g.number.owner);
    match owner.filter(|owner| *owner > recorded.owner) {
        Some(owner) => Err(OpenError::OwnerTooSmall(owner)),
        None => Ok(()),
    }
}

/// Reads the names and all generations. Only the identity of each stays in the memory.
fn list<F: Files>(files: &F, notices: &mut Notices) -> Result<Listing, OpenError> {
    let mut listing = Listing::default();
    let names = files.names(MAX_NAMES)?;
    if names.len() > MAX_NAMES {
        return Err(OpenError::TooManyNames);
    }
    let mut generations = BTreeSet::new();
    for name in &names {
        match Name::parse(name) {
            Parsed::Known(Name::Writing) => {}
            Parsed::Known(Name::Generation(number, Kind::Broken)) => listing.broken.push(number),
            Parsed::Known(Name::Generation(number, kind)) => {
                generations.insert((number, kind));
            }
            Parsed::Strange => return Err(OpenError::StrangeName(printable(name))),
            Parsed::Unknown => notices.unknown.push(printable(name)),
        }
    }
    if generations.is_empty() {
        return Err(OpenError::Empty);
    }
    if generations.len() > MAX_GENERATIONS {
        return Err(OpenError::TooManyGenerations);
    }
    for (number, kind) in generations {
        let content = read(files, Name::Generation(number, kind))?;
        let found = Found {
            number,
            content: content.map(|stored| stored.generation),
        };
        match kind {
            Kind::Valid => listing.valid.push(found),
            _ => listing.prepared.push(found),
        }
    }
    Ok(listing)
}

/// Reads a generation again, with its content.
fn load_candidate<F: Files>(
    files: &F,
    listing: &Listing,
    generation: Generation,
) -> Result<Candidate, OpenError> {
    let is_valid = |found: &Found| found.content.as_ref() == Ok(&generation);
    let is_prepared = !listing.valid.iter().any(is_valid);
    let kind = match is_prepared {
        true => Kind::Prepared,
        false => Kind::Valid,
    };
    let name = Name::Generation(generation.number, kind);
    match read(files, name)? {
        Ok(stored) if stored.generation == generation => Ok(Candidate {
            generation,
            about: stored.about,
            content: stored.content,
            is_prepared,
        }),
        // It was good a moment ago, so this is about the disk.
        Err(Damage::Unreadable(text)) => Err(OpenError::File(name, io::Error::other(text))),
        _ => Err(io::Error::other("a file has changed while the store was locked").into()),
    }
}

/// A store with a known candidate.
#[derive(Debug)]
pub struct Opened<F: Files = Directory> {
    files: F,
    store: Option<StoreId>,
    is_new: bool,
    is_of_other_store: bool,
    candidate: Option<Candidate>,
    newest: Option<Generation>,
    choice: Choice,
    unused: Vec<Generation>,
    notices: Notices,
    listing: Listing,
    recorded: Recorded,
}

/// A generation that does not exist yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewGeneration {
    /// Where it comes from.
    pub about: About,
    /// The variables.
    pub content: Content,
}

/// Why nothing was prepared. The record was not written yet, so the VM is as before.
#[derive(Debug)]
pub enum PrepareError {
    /// The store is not that of the record.
    OtherStore,
    /// The new store has the identity of the saved data or of the record. It is a random number, so this
    /// is an error in a program. Nobody could tell the two stores apart.
    SameStore,
    /// The store is not new, but a start would not find any variables in it.
    NoCandidate,
    /// The candidate must not be used itself (6.5), and no new generation was given.
    NeedsNew,
    /// The sequence has reached its largest number.
    SequenceFull,
    /// The numbers of the record are too far from those of the store.
    TooFar,
    /// No file can have this content.
    Content(codec::Error),
    /// This file could not be removed. A generation would stay usable for whoever takes the VMM over, and
    /// [`Name::Writing`] is the name for the new one.
    Remove(Name, io::Error),
    /// The new generation could not be written.
    Io(io::Error),
}

impl fmt::Display for PrepareError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OtherStore => write!(f, "the UEFI variables are not those of the record"),
            Self::SameStore => write!(
                f,
                "the new store of the UEFI variables has the identity of an earlier one"
            ),
            Self::NoCandidate => write!(
                f,
                "the ownership record does not lead to any UEFI variables"
            ),
            Self::NeedsNew => write!(f, "these UEFI variables can only be used as new ones"),
            Self::SequenceFull => write!(f, "there are no more numbers for new UEFI variables"),
            Self::TooFar => write!(
                f,
                "the numbers in the ownership record are much larger than those of the UEFI variables"
            ),
            Self::Content(e) => write!(f, "cannot store these UEFI variables: {}", Problem(*e)),
            Self::Remove(name, e) => write!(f, "{}", NotRemoved(*name, e)),
            Self::Io(e) => write!(f, "cannot write the UEFI variables: {e}"),
        }
    }
}

impl std::error::Error for PrepareError {}

/// The text about a file that could not be removed.
struct NotRemoved<'a>(Name, &'a io::Error);

impl fmt::Display for NotRemoved<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self(name, e) = self;
        match name {
            // Only this program uses the name, so it is something strange, such as a directory.
            Name::Writing => write!(
                f,
                "cannot remove \"{name}\" from the directory with the UEFI variables, so no new ones \
                 can be written. Move it to another place: {e}"
            ),
            Name::Generation(..) => {
                write!(f, "cannot remove the unused UEFI variables {name}: {e}")
            }
        }
    }
}

impl<F: Files> Opened<F> {
    /// The identity of the store. A new one has got it just now. `None` if no file can be read.
    pub fn store(&self) -> Option<StoreId> {
        self.store
    }

    /// Whether the store was created just now.
    pub fn is_new(&self) -> bool {
        self.is_new
    }

    /// The generation that a start would use. `None` for a new store, or if there is none for this
    /// owner. If the store is not that of the record, this is its newest one, and only for messages.
    pub fn candidate(&self) -> Option<&Candidate> {
        self.candidate.as_ref()
    }

    /// The newest valid generation that is not damaged. If there is no candidate, somebody has to choose
    /// (6.5), and this is what there is: for example, the store was set back to a copy from before the
    /// owner has changed.
    pub fn newest(&self) -> Option<&Generation> {
        self.newest.as_ref()
    }

    /// Prepared generations that are newer than each valid one, but are not the candidate. The newest
    /// come first. Somebody may have changed the keys with them. If the store is not that of the record,
    /// the candidate can be here too.
    ///
    /// After [`Locked::open_undamaged`], which never has a prepared candidate, the one that the record
    /// names is here. Going back would lose it although it is not damaged, so the caller has to refuse
    /// this.
    pub fn unused(&self) -> &[Generation] {
        &self.unused
    }

    /// What somebody should know.
    pub fn notices(&self) -> &Notices {
        &self.notices
    }

    /// Removes the prepared generations that the record does not name, and writes `new` if there is
    /// one. Without it, the candidate is used as it is.
    pub fn prepare(self, new: Option<NewGeneration>) -> Result<Prepared<F>, PrepareError> {
        if self.is_of_other_store {
            return Err(PrepareError::OtherStore);
        }
        let Some(store) = self
            .store
            .filter(|_| self.is_new || self.candidate.is_some())
        else {
            return Err(PrepareError::NoCandidate);
        };
        if self.is_new {
            let source = new.as_ref().and_then(|new| new.about.source.as_ref());
            let mut earlier = source.into_iter().chain(&self.recorded.generation);
            if earlier.any(|generation| generation.store == store) {
                return Err(PrepareError::SameStore);
            }
        }
        self.check_distance(new.as_ref())?;
        let is_as_recorded = |candidate: &&Candidate| {
            Some(&candidate.generation) == self.recorded.generation.as_ref()
                && candidate.generation.number.owner == self.recorded.owner
                && self.choice == Choice::Recorded
        };
        let unchanged = self.candidate.as_ref().filter(is_as_recorded);
        let new = match (&new, unchanged) {
            (Some(new), _) => {
                let number = self.next_number()?;
                let NewGeneration { about, content } = new;
                let new = Stored::to_file(store, number, about, content);
                Ok(new.map_err(PrepareError::Content)?)
            }
            (None, Some(candidate)) => Err((candidate.generation.clone(), candidate.is_prepared)),
            (None, None) => return Err(PrepareError::NeedsNew),
        };

        let Self {
            files,
            mut listing,
            recorded,
            choice,
            ..
        } = self;
        let is_recorded = |found: &Found| match &found.content {
            Ok(generation) => Some(generation) == recorded.generation.as_ref(),
            // Until the record names something else, the next start has to notice the damage (10.3).
            Err(_) => {
                let named = recorded.generation.as_ref().map(|g| g.number);
                choice == Choice::Undamaged && named == Some(found.number)
            }
        };
        let (kept, superfluous) = listing.prepared.into_iter().partition(is_recorded);
        listing.prepared = kept;
        let mut removed = Vec::new();
        let superfluous: Vec<_> = superfluous;
        for found in superfluous {
            let name = Name::Generation(found.number, Kind::Prepared);
            remove(&files, name).map_err(|e| PrepareError::Remove(name, e))?;
            removed.push((name, found.content.err()));
        }
        // Also if there was nothing to remove: an earlier start may have failed here.
        files.sync_names().map_err(PrepareError::Io)?;

        let (used, is_prepared) = match new {
            Err(unchanged) => unchanged,
            Ok((generation, data)) => {
                let name = Name::Generation(generation.number, Kind::Prepared);
                write_file(&files, &data, name).map_err(|e| match e {
                    WriteError::InTheWay(e) => PrepareError::Remove(Name::Writing, e),
                    WriteError::NotWritten(e) | WriteError::Unknown(e) => PrepareError::Io(e),
                })?;
                listing.prepared.push(Found {
                    number: generation.number,
                    content: Ok(generation.clone()),
                });
                (generation, true)
            }
        };
        Ok(Prepared {
            files,
            store,
            used,
            is_prepared,
            listing,
            removed,
        })
    }

    /// Fails if somebody has given the record numbers that would use up those of the store.
    fn check_distance(&self, new: Option<&NewGeneration>) -> Result<(), PrepareError> {
        let mut known: Vec<_> = self.listing.numbers().collect();
        // A new store is compared with the saved data that it is made from.
        if self.is_new {
            let source = new.and_then(|new| new.about.source.as_ref());
            known.extend(source.map(|source| source.number));
        }
        let recorded = self.recorded.generation.as_ref().map(|g| g.number);
        let is_far = |recorded: u64, known: Option<u64>| {
            recorded.saturating_sub(known.unwrap_or(0)) >= MAX_DISTANCE
        };
        let owner = known.iter().map(|number| number.owner).max();
        let sequence = known.iter().map(|number| number.sequence).max();
        if is_far(self.recorded.owner, owner)
            || recorded.is_some_and(|recorded| is_far(recorded.sequence, sequence))
        {
            return Err(PrepareError::TooFar);
        }
        Ok(())
    }

    /// Larger than each number of this owner that was ever used, as far as the files and the record
    /// tell.
    fn next_number(&self) -> Result<GenerationNumber, PrepareError> {
        let owner = self.recorded.owner;
        let recorded = self.recorded.generation.iter().map(|g| g.number);
        let own = self.listing.numbers().chain(recorded);
        let own = own.filter(|number| number.owner == owner);
        let last = own.map(|number| number.sequence).max().unwrap_or(0);
        let sequence = last.checked_add(1).ok_or(PrepareError::SequenceFull)?;
        Ok(GenerationNumber { owner, sequence })
    }

    /// Ends the use of the store without a change, and tells which generation a start would use.
    pub fn finish(self) -> Option<Generation> {
        self.candidate.map(|candidate| candidate.generation)
    }
}

/// Removes a file, if it is there.
fn remove<F: Files>(files: &F, name: Name) -> io::Result<()> {
    match files.remove(name) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

/// Why a file is not there with its final name.
enum WriteError {
    /// [`Name::Writing`] is there and cannot be removed.
    InTheWay(io::Error),
    NotWritten(io::Error),
    /// The new file can be there or not, now and after a loss of power.
    Unknown(io::Error),
}

/// Writes a whole file, which is there with all of its data or not at all (6.2).
fn write_file<F: Files>(files: &F, data: &[u8], name: Name) -> Result<(), WriteError> {
    // Always a new file. After an error, the host may have forgotten which data are not on the disk.
    remove(files, Name::Writing).map_err(WriteError::InTheWay)?;
    let written = files.create().and_then(|file| {
        files.write(&file, data)?;
        files.sync(&file)
    });
    let not_written = |e| {
        // The next attempt removes it otherwise. A full disk has space again.
        let _ = files.remove(Name::Writing);
        WriteError::NotWritten(e)
    };
    written.map_err(not_written)?;
    match files.rename(Name::Writing, name) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => return Err(not_written(e)),
        Err(e) => return Err(WriteError::Unknown(e)),
    }
    files.sync_names().map_err(WriteError::Unknown)
}

/// A store whose next generation is known. The ownership record decides whether it is used.
#[derive(Debug)]
pub struct Prepared<F: Files = Directory> {
    files: F,
    store: StoreId,
    used: Generation,
    is_prepared: bool,
    listing: Listing,
    removed: Vec<(Name, Option<Damage>)>,
}

/// Why the generation is not in use.
#[derive(Debug)]
pub enum ActivateError {
    /// Nothing has changed. The record can be set back.
    NotChanged(io::Error),
    /// It can be in use or not, or another one that nobody needs could not be removed. The guest must
    /// not run, and the record has to stay.
    Unknown(io::Error),
}

impl fmt::Display for ActivateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotChanged(e) => write!(f, "the new UEFI variables were not used: {e}"),
            Self::Unknown(e) => write!(
                f,
                "it is not known whether the new UEFI variables are in use: {e}"
            ),
        }
    }
}

impl std::error::Error for ActivateError {}

impl<F: Files> Prepared<F> {
    /// What the record has to name. The VMM checks it again.
    pub fn used(&self) -> &Generation {
        &self.used
    }

    /// Prepared generations that were removed, because the record did not name them. If one was
    /// damaged, nobody can know any more what it had.
    pub fn removed(&self) -> &[(Name, Option<Damage>)] {
        &self.removed
    }

    /// Uses the generation. The record has to name it before this.
    pub fn activate(self) -> Result<Active<F>, ActivateError> {
        let Self {
            files,
            store,
            used,
            is_prepared,
            mut listing,
            ..
        } = self;
        let unknown = ActivateError::Unknown;
        if is_prepared {
            let [from, to] =
                [Kind::Prepared, Kind::Valid].map(|kind| Name::Generation(used.number, kind));
            match files.rename(from, to) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                    return Err(ActivateError::NotChanged(e));
                }
                Err(e) => return Err(unknown(e)),
            }
            files.sync_names().map_err(unknown)?;
            listing.prepared.retain(|found| found.number != used.number);
            listing.valid.push(Found {
                number: used.number,
                content: Ok(used.clone()),
            });
        }
        // The one that the record had named before. It could be older variables.
        if !listing.prepared.is_empty() {
            for found in std::mem::take(&mut listing.prepared) {
                let name = Name::Generation(found.number, Kind::Prepared);
                remove(&files, name).map_err(unknown)?;
            }
            files.sync_names().map_err(unknown)?;
        }

        let mut active = Active {
            files,
            store,
            current: used,
            valid: listing.valid,
            not_renamed: Vec::new(),
            is_lost: false,
        };
        active.put_damaged_aside();
        active.remove_old();
        Ok(active)
    }

    /// Ends the use of the store without using the generation. If the record names it, the next start
    /// does.
    pub fn finish(self) -> Generation {
        self.used
    }
}

/// The store of a VM that runs.
#[derive(Debug)]
pub struct Active<F: Files = Directory> {
    files: F,
    store: StoreId,
    current: Generation,
    valid: Vec<Found>,
    not_renamed: Vec<(Name, io::Error)>,
    is_lost: bool,
}

/// Why a change was not stored.
#[derive(Debug)]
pub enum CommitError {
    /// Nothing has changed, and the next change can work.
    NotChanged(io::Error),
    /// The sequence has reached its largest number, so no change works any more (6.2). A new store is
    /// needed (10.4).
    SequenceFull,
    /// No file can have this content.
    Content(codec::Error),
    /// The change can be there or not. This store must not be used any more, and each further call
    /// fails.
    Unknown(io::Error),
}

impl fmt::Display for CommitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotChanged(e) => write!(f, "a change of the UEFI variables was not stored: {e}"),
            Self::SequenceFull => write!(f, "there are no more numbers for new UEFI variables"),
            Self::Content(e) => write!(f, "cannot store these UEFI variables: {}", Problem(*e)),
            Self::Unknown(e) => write!(
                f,
                "it is not known whether a change of the UEFI variables was stored: {e}"
            ),
        }
    }
}

impl std::error::Error for CommitError {}

/// An earlier change has failed so that nobody knows what the store has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Lost;

impl fmt::Display for Lost {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "it is not known which UEFI variables are the last ones")
    }
}

impl std::error::Error for Lost {}

impl<F: Files> Active<F> {
    /// The last generation that was stored.
    pub fn current(&self) -> &Generation {
        &self.current
    }

    /// Damaged files that should have got another name. The VM can run, but the next start may be
    /// refused if a newer file gets lost.
    pub fn not_renamed(&self) -> &[(Name, io::Error)] {
        &self.not_renamed
    }

    /// Stores all variables after a change. After a success, they survive a loss of power.
    pub fn commit(&mut self, about: &About, content: &Content) -> Result<&Generation, CommitError> {
        if self.is_lost {
            return Err(CommitError::Unknown(io::Error::other(Lost)));
        }
        let GenerationNumber { owner, sequence } = self.current.number;
        let sequence = sequence.checked_add(1).ok_or(CommitError::SequenceFull)?;
        let number = GenerationNumber { owner, sequence };
        let new = Stored::to_file(self.store, number, about, content);
        let (new, data) = new.map_err(CommitError::Content)?;
        if self.valid.len() >= MAX_VALID {
            self.remove_old();
        }
        if self.valid.len() >= MAX_VALID {
            let text = "the files with older UEFI variables cannot be removed";
            return Err(CommitError::NotChanged(io::Error::other(text)));
        }
        match write_file(&self.files, &data, Name::Generation(number, Kind::Valid)) {
            Ok(()) => {}
            Err(WriteError::InTheWay(e)) => {
                let text = NotRemoved(Name::Writing, &e).to_string();
                return Err(CommitError::NotChanged(io::Error::new(e.kind(), text)));
            }
            Err(WriteError::NotWritten(e)) => return Err(CommitError::NotChanged(e)),
            Err(WriteError::Unknown(e)) => {
                self.is_lost = true;
                return Err(CommitError::Unknown(e));
            }
        }
        self.valid.push(Found {
            number,
            content: Ok(new.clone()),
        });
        self.current = new;
        self.remove_old();
        Ok(&self.current)
    }

    /// Files that were damaged before get a name that nobody uses. If that fails, the VM still runs.
    fn put_damaged_aside(&mut self) {
        let files = &self.files;
        let not_renamed = &mut self.not_renamed;
        self.valid.retain(|found| {
            match &found.content {
                Ok(_) => return true,
                // It may be good the next time, and is needed if the newest one gets damaged.
                Err(Damage::Unreadable(_)) => {}
                Err(Damage::Format(_) | Damage::Number(_)) => {
                    let [from, to] = [Kind::Valid, Kind::Broken]
                        .map(|kind| Name::Generation(found.number, kind));
                    if let Err(e) = files.rename(from, to) {
                        not_renamed.push((from, e));
                    }
                }
            }
            // It is not one of those that `remove_old` can remove.
            false
        });
    }

    /// Keeps the current generation and the one before. What cannot be removed is tried again with the
    /// next change.
    fn remove_old(&mut self) {
        let superfluous = self.valid.len().saturating_sub(KEPT);
        let mut index = 0;
        let files = &self.files;
        self.valid.retain(|found| {
            index += 1;
            let name = Name::Generation(found.number, Kind::Valid);
            index > superfluous || remove(files, name).is_err()
        });
    }

    /// Ends the use of the store. Nothing is written after this, so the record can say that the VM was
    /// stopped with this generation.
    pub fn finish(self) -> Result<Generation, Lost> {
        match self.is_lost {
            true => Err(Lost),
            false => Ok(self.current),
        }
    }
}
