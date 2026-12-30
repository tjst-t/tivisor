//! What the messages say (3.3).
//!
//! **Three formats must never change**, not even with another [`VERSION`]: the header of a packet, the
//! beginning of `Hello` and [`Refusal`]. Two programs with different versions need them to tell the
//! user what is wrong.

use std::fmt;

use super::Problem;
use crate::codec::{Error, Item, Reader, read_all};
use crate::generation::{Generation, Reason, StoreId};
use crate::{codes, record};

/// The version of the messages. Until the first release, it does not change, because both programs
/// must have the same [`PROGRAM`].
pub const VERSION: u16 = 1;
/// The version of TiVisor.
pub const PROGRAM: &str = env!("CARGO_PKG_VERSION");
const MAGIC: [u8; 8] = *b"TVVARS\r\n";

/// The shortest request of the guest: the header around it.
///
/// The device of the VMM refuses every other length itself (07-variable-interface.md, 3.4), so the
/// guest cannot send anything that is an error here.
pub const MIN_REQUEST: usize = 24;
/// The longest request of the guest.
pub const MAX_REQUEST: usize = 64 << 10;
/// The longest message with a [`Saved`].
pub const MAX_SAVED: usize = 1 << 20;
/// The longest [`Note`], in bytes.
pub const MAX_NOTE: usize = 1024;
/// The most prepared generations in [`Opened::unused`].
pub const MAX_UNUSED: usize = 16;
/// The longest message of any other kind.
const MAX_OTHER: usize = 4 << 10;
/// The memory for the lists of such a message.
const MAX_MEMORY: usize = 16 << 10;
const MAX_PROGRAM: usize = 64;

/// The number of a reply is that of the request with this bit.
const REPLY: u16 = 0x8000;
const SAVING: u16 = 0xc001;
const REFUSED: u16 = 0xc002;

/// The kinds of requests. The numbers are part of the format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u16)]
pub enum Kind {
    /// The first message, which compares the versions.
    Hello = 1,
    /// Finds the candidate for a start.
    Open = 2,
    /// Gives the variables of the saved data.
    Load = 3,
    /// Prepares the generation for this start.
    Prepare = 4,
    /// Uses that generation. The guest runs after this.
    Activate = 5,
    /// Something that the guest wants.
    Guest = 6,
    /// The guest has reached another phase.
    Phase = 7,
    /// The VM is reset.
    Reset = 8,
    /// The VM is saved.
    Save = 9,
    /// Nothing is written after this.
    Finish = 10,
}

impl Kind {
    /// All of them, in the order of their numbers.
    pub const ALL: [Self; 10] = [
        Self::Hello,
        Self::Open,
        Self::Load,
        Self::Prepare,
        Self::Activate,
        Self::Guest,
        Self::Phase,
        Self::Reset,
        Self::Save,
        Self::Finish,
    ];

    pub(super) fn from_number(number: u16) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.number() == number)
    }

    pub(super) fn number(self) -> u16 {
        self as u16
    }

    /// Whether the request can be refused. After the last of these, the guest runs, and only an error
    /// of the connection is left.
    pub(super) fn can_be_refused(self) -> bool {
        self.number() <= Self::Activate.number()
    }

    /// The lengths that a request can have.
    pub(super) fn check_len(self, len: usize) -> Result<(), &'static str> {
        let (min, max) = match self {
            Self::Load => (1, MAX_SAVED),
            Self::Guest => (MIN_REQUEST, MAX_REQUEST),
            Self::Reset | Self::Save | Self::Finish => (0, 0),
            _ => (1, MAX_OTHER),
        };
        in_range(len, min, max)
    }

    /// The most bytes of a reply, except for [`Self::Guest`].
    fn max_reply(self) -> usize {
        match self {
            Self::Save => MAX_SAVED,
            _ => MAX_OTHER,
        }
    }
}

fn in_range(len: usize, min: usize, max: usize) -> Result<(), &'static str> {
    match (min..=max).contains(&len) {
        true => Ok(()),
        false => Err("a message has a length that its kind cannot have"),
    }
}

/// What the VMM has asked for, as far as its reply depends on that.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Asked {
    pub(super) kind: Kind,
    /// The length of the request.
    pub(super) len: usize,
}

/// A message from the process with the variables. Only its number is known.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Answer {
    Reply,
    Refused,
    Saving,
}

impl Asked {
    /// Decides what a message is, and checks its length. The limits do not depend on anything that the
    /// other process has said.
    pub(super) fn answer(self, number: u16, len: usize) -> Result<Answer, &'static str> {
        let Self { kind, len: asked } = self;
        let is_kind = number == kind.number() | REPLY;
        match number {
            // Whoever changes nothing but the content cannot change the length.
            _ if is_kind && kind == Kind::Guest => match len == asked {
                true => Ok(Answer::Reply),
                false => Err("the reply to a request of the guest has another length"),
            },
            _ if is_kind => in_range(len, 0, kind.max_reply()).map(|()| Answer::Reply),
            REFUSED if kind.can_be_refused() => {
                in_range(len, 1, MAX_OTHER).map(|()| Answer::Refused)
            }
            SAVING if kind == Kind::Guest => in_range(len, 1, 1).map(|()| Answer::Saving),
            _ => Err("this is no reply to the last request"),
        }
    }
}

/// Which firmware the guest has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Image {
    /// One that keeps its variables in this process (10.1).
    Variables,
}

codes!(Error; Image: u8 as "the kind of the firmware" { Variables = 1 });

/// The first message. The other program has to understand it, also if it has another version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hello {
    /// The versions of the messages that can be used, from the first to the last one.
    pub versions: [u16; 2],
    /// The version of TiVisor.
    pub program: String,
    /// The firmware of the guest.
    pub image: Image,
}

impl Hello {
    /// That of this program.
    pub fn new(image: Image) -> Self {
        Self {
            versions: [VERSION; 2],
            program: PROGRAM.into(),
            image,
        }
    }

    fn write(&self, out: &mut Vec<u8>) -> Result<(), Error> {
        out.extend(MAGIC);
        Item::<Error>::write(&self.versions, out)?;
        Text(self.program.clone()).write(out)?;
        self.image.write(out)
    }

    /// The text is for the VMM. Whatever follows the versions can have another format in another
    /// version, so it is not read before they fit.
    pub(super) fn read(content: &[u8]) -> Result<Result<Self, String>, Problem> {
        let mut input = Reader::new(content, MAX_MEMORY);
        if input.array()? != MAGIC {
            return Err("the first message is not from a VMM".into());
        }
        let versions = <[u16; 2] as Item<Error>>::read(&mut input)?;
        let [first, last] = versions;
        if !(first..=last).contains(&VERSION) {
            return Ok(Err(format!(
                "the VMM uses the versions {first} to {last} of the messages, but this program only \
                 has version {VERSION}. Use tivisor and tivisor-variables of the same release"
            )));
        }
        let Text(program) = Item::<Error>::read(&mut input)?;
        if program != PROGRAM {
            return Ok(Err(format!(
                "the VMM is TiVisor {program:?}, but this program is of TiVisor {PROGRAM}. Use both \
                 of the same release"
            )));
        }
        let image = Item::<Error>::read(&mut input)?;
        input.finish()?;
        Ok(Ok(Self {
            versions,
            program,
            image,
        }))
    }
}

/// A short text.
struct Text(String);

impl Item<Error> for Text {
    const MIN_LEN: usize = crate::codec::LIST_MIN_LEN;

    fn write(&self, out: &mut Vec<u8>) -> Result<(), Error> {
        crate::codec::write_list(self.0.as_bytes(), MAX_PROGRAM, out)
    }

    fn read(input: &mut Reader<'_>) -> Result<Self, Error> {
        read_text(input, MAX_PROGRAM).map(Self)
    }
}

fn read_text(input: &mut Reader<'_>, max: usize) -> Result<String, Error> {
    let bytes = crate::codec::read_list::<u8, Error>(input, max)?;
    String::from_utf8(bytes).map_err(|_| Error::Value("a text is not UTF-8"))
}

/// What the ownership record says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recorded {
    /// The number of the owner.
    pub owner: u64,
    /// The generation of the variables.
    pub generation: Option<Generation>,
}

record!(Error; Recorded {
    owner: u64,
    generation: Option<Generation>,
} check |recorded: &Recorded| match recorded.owner {
    0 => Err("an owner without a number"),
    _ => check_hashes(recorded.generation.iter()),
});

fn check_hashes<'a>(mut all: impl Iterator<Item = &'a Generation>) -> Result<(), &'static str> {
    match all.all(Generation::is_of_variables) {
        true => Ok(()),
        false => Err("the hash of a generation is not that of variables"),
    }
}

/// How far the guest is (07-variable-interface.md, 4). Later ones allow less. A guest can leave some
/// out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Phase {
    /// After the start and after each reset.
    Start,
    /// The firmware starts to use what is not its own.
    EndOfDxe,
    /// The firmware is about to start something.
    ReadyToBoot,
    /// The operating system has taken over.
    Runtime,
}

codes!(Error; Phase: u8 as "a phase" {
    Start = 0,
    EndOfDxe = 1,
    ReadyToBoot = 2,
    Runtime = 3,
});

impl Phase {
    /// All of them, in their order.
    pub const ALL: [Self; 4] = [
        Self::Start,
        Self::EndOfDxe,
        Self::ReadyToBoot,
        Self::Runtime,
    ];
}

/// The variables of a VM that is saved. The VMM keeps all of this and gives it back in a restore.
#[derive(Clone, PartialEq, Eq)]
pub struct Saved {
    /// The last generation in the store.
    pub generation: Generation,
    /// The phase. In a [`Reply::Saved`], it has to be the one that the VMM knows too.
    pub phase: Phase,
    /// Only the process with the variables knows what this is.
    pub state: Vec<u8>,
}

record!(Error; Saved {
    generation: Generation,
    phase: Phase,
    state: Vec<u8> [MAX_SAVED],
} check |saved: &Saved| check_hashes([&saved.generation].into_iter()));

/// The state can have secrets of the guest.
impl fmt::Debug for Saved {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Saved")
            .field("generation", &self.generation)
            .field("phase", &self.phase)
            .field("state", &format_args!("{} bytes", self.state.len()))
            .finish()
    }
}

/// A request of the guest, with the header around it.
///
/// Only those that the VMM may send have this type. The guest chooses the length, so the device has to
/// answer all others itself.
#[derive(Clone, PartialEq, Eq)]
pub struct GuestRequest(Vec<u8>);

impl GuestRequest {
    /// `None` if it is shorter than [`MIN_REQUEST`] or longer than [`MAX_REQUEST`].
    pub fn new(bytes: Vec<u8>) -> Option<Self> {
        let is_possible = Kind::Guest.check_len(bytes.len()).is_ok();
        is_possible.then_some(Self(bytes))
    }

    /// The bytes.
    pub fn bytes(&self) -> &[u8] {
        &self.0
    }

    /// The bytes, for the reply that is made of them.
    pub fn into_bytes(self) -> Vec<u8> {
        self.0
    }
}

/// It can have secrets.
impl fmt::Debug for GuestRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "GuestRequest({} bytes)", self.0.len())
    }
}

/// What the VMM wants.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Request {
    /// The first one.
    Hello(Hello),
    /// Finds the candidate. Changes nothing.
    Open(Recorded),
    /// Gives the saved variables, only for a restore. Changes nothing.
    Load(Saved),
    /// Removes prepared generations that the record does not name, and tells which generation the
    /// record has to name.
    Prepare {
        /// Creates a new one, with the variables of [`Self::Load`] or else those of the candidate.
        creates: bool,
    },
    /// Uses the generation, which the record names by now.
    Activate(Generation),
    /// What the guest wants.
    Guest(GuestRequest),
    /// The guest is in this phase, which is later than the one before.
    Phase(Phase),
    /// The VM is reset, and its guest begins again.
    Reset,
    /// Wants a [`Reply::Saved`].
    Save,
    /// Nothing is written after this.
    Finish,
}

record!(Error; Prepare { creates: bool });
struct Prepare {
    creates: bool,
}

impl Request {
    /// Which one it is.
    pub fn kind(&self) -> Kind {
        match self {
            Self::Hello(_) => Kind::Hello,
            Self::Open(_) => Kind::Open,
            Self::Load(_) => Kind::Load,
            Self::Prepare { .. } => Kind::Prepare,
            Self::Activate(_) => Kind::Activate,
            Self::Guest(_) => Kind::Guest,
            Self::Phase(_) => Kind::Phase,
            Self::Reset => Kind::Reset,
            Self::Save => Kind::Save,
            Self::Finish => Kind::Finish,
        }
    }

    /// The bytes. Fails if the other side would not accept them.
    pub(super) fn into_content(self) -> Result<Vec<u8>, Problem> {
        let kind = self.kind();
        let mut out = Vec::new();
        match self {
            Self::Hello(hello) => hello.write(&mut out)?,
            Self::Open(recorded) => recorded.write(&mut out)?,
            Self::Load(saved) => saved.write(&mut out)?,
            Self::Prepare { creates } => Prepare { creates }.write(&mut out)?,
            Self::Activate(generation) => write_generation(&generation, &mut out)?,
            Self::Guest(request) => out = request.0,
            Self::Phase(phase) => phase.write(&mut out)?,
            Self::Reset | Self::Save | Self::Finish => {}
        }
        kind.check_len(out.len())?;
        Ok(out)
    }

    /// Does not trust the content. [`Kind::check_len`] was true for its length. Not for
    /// [`Kind::Hello`], which has a [`Hello::read`] of its own.
    pub(super) fn read(kind: Kind, content: Vec<u8>) -> Result<Self, Problem> {
        Ok(match kind {
            Kind::Hello => return Err("the versions are compared twice".into()),
            Kind::Open => Self::Open(read(&content)?),
            Kind::Load => Self::Load(read_all::<_, Error>(&content, MAX_SAVED)?),
            Kind::Prepare => {
                let Prepare { creates } = read(&content)?;
                Self::Prepare { creates }
            }
            Kind::Activate => Self::Activate(read_generation(&content)?),
            Kind::Guest => {
                let request = GuestRequest::new(content);
                Self::Guest(request.ok_or("a request of the guest with a wrong length")?)
            }
            Kind::Phase => Self::Phase(read(&content)?),
            Kind::Reset => Self::Reset,
            Kind::Save => Self::Save,
            Kind::Finish => Self::Finish,
        })
    }
}

fn read<T: Item<Error>>(content: &[u8]) -> Result<T, Error> {
    read_all(content, MAX_MEMORY)
}

fn write_generation(generation: &Generation, out: &mut Vec<u8>) -> Result<(), Error> {
    Item::<Error>::write(generation, out)?;
    check_hashes([generation].into_iter()).map_err(Error::Value)
}

fn read_generation(content: &[u8]) -> Result<Generation, Error> {
    let generation = read(content)?;
    check_hashes([&generation].into_iter())?;
    Ok(generation)
}

/// What the process with the variables wants to tell the user, for example that it has removed a file.
///
/// **If somebody has taken that process over, the text can say anything.** So no program may depend on
/// it, and [`fmt::Display`] always says where it comes from. It is one line of ASCII, without quotation
/// marks, so it cannot look like a message of TiVisor, change the terminal or the direction of the
/// text. There is never more than one space, because many of them could move the rest to the start of a
/// line on a terminal.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Note(String);

impl Note {
    /// Replaces the characters that are not possible, and cuts a text that is too long.
    pub fn new(text: &str) -> Self {
        let replace = |c: char| match c {
            '"' => '\'',
            c if c.is_ascii_graphic() => c,
            c if c.is_whitespace() => ' ',
            _ => '?',
        };
        let mut one_line = String::new();
        for c in text.chars().map(replace) {
            if c != ' ' || !(one_line.is_empty() || one_line.ends_with(' ')) {
                one_line.push(c);
            }
        }
        let mut text = one_line;
        text.truncate(text.trim_end().len());
        if text.len() > MAX_NOTE {
            text.truncate(MAX_NOTE - 3);
            text.push_str("...");
        }
        Self(text)
    }

    /// Whether there is nothing to tell.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Only the text. For the user, use [`fmt::Display`].
    pub fn text(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Note {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "message from the process with the UEFI variables, not checked by TiVisor: \"{}\"",
            self.0
        )
    }
}

impl Item<Error> for Note {
    const MIN_LEN: usize = crate::codec::LIST_MIN_LEN;

    fn write(&self, out: &mut Vec<u8>) -> Result<(), Error> {
        crate::codec::write_list(self.0.as_bytes(), MAX_NOTE, out)
    }

    fn read(input: &mut Reader<'_>) -> Result<Self, Error> {
        read_text(input, MAX_NOTE).map(|text| Self::new(&text))
    }
}

/// A generation that a start can use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    /// Which one it is.
    pub generation: Generation,
    /// Why it exists.
    pub reason: Reason,
    /// It was prepared, but never used.
    pub is_prepared: bool,
    /// The generation before it, or the one in the saved data.
    pub source: Option<Generation>,
    /// The setting of the operator.
    pub secure_boot: bool,
}

record!(Error; Candidate {
    generation: Generation,
    reason: Reason,
    is_prepared: bool,
    source: Option<Generation>,
    secure_boot: bool,
});

/// What the store has. The rules of the ownership record decide whether the VM can start with it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Opened {
    /// The store is empty and gets the variables of the saved data (7.6).
    pub is_new: bool,
    /// Which store it is. `None` if no file tells it, because all of them are damaged. A new store has
    /// one already.
    pub store: Option<StoreId>,
    /// The generation that a start would use. If the store is not that of the record, it is only for
    /// messages.
    pub candidate: Option<Candidate>,
    /// The newest valid generation that can be read. Only for messages: which ones can be chosen instead of
    /// the candidate, or of what a restore has prepared.
    pub newest: Option<Generation>,
    /// Prepared generations that are newer than each valid one, but are not those of the record. The
    /// newest come first.
    pub unused: Vec<Generation>,
    /// Files that nobody needs, but that are damaged or have an unknown name.
    pub note: Note,
}

record!(Error; Opened {
    is_new: bool,
    store: Option<StoreId>,
    candidate: Option<Candidate>,
    newest: Option<Generation>,
    unused: Vec<Generation> [MAX_UNUSED],
    note: Note,
} check Opened::check);

impl Opened {
    fn check(&self) -> Result<(), &'static str> {
        let candidate = self.candidate.as_ref();
        let in_store = candidate.map(|c| &c.generation).into_iter();
        let in_store: Vec<_> = in_store.chain(&self.newest).chain(&self.unused).collect();
        if self.is_new && !in_store.is_empty() {
            return Err("a new store has generations");
        }
        if self.is_new && self.store.is_none() {
            return Err("a new store has no identity");
        }
        if in_store.iter().any(|g| Some(g.store) != self.store) {
            return Err("a generation does not belong to its store");
        }
        // This one can be from another store, if the VM was restored.
        let source = candidate.and_then(|c| c.source.as_ref());
        check_hashes(in_store.into_iter().chain(source))
    }
}

/// What has happened to a request that was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// The other process says that nothing has changed. **If somebody has taken it over, this can be
    /// wrong**, so it must not be the only reason for something that would be dangerous then.
    Unchanged,
    /// Nobody knows. Only for [`Kind::Activate`].
    Unknown,
}

codes!(Error; Outcome: u8 as "what a refusal means" { Unchanged = 0, Unknown = 1 });

/// Why a request was refused. The connection ends with it. **This format must never change.**
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    /// What has happened.
    pub outcome: Outcome,
    /// The reason, and what the user can do.
    pub note: Note,
}

record!(Error; Refusal { outcome: Outcome, note: Note });

/// An answer to a [`Request`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reply {
    /// To [`Request::Hello`].
    Hello {
        /// The version of the messages.
        version: u16,
        /// The longest request of the guest. At least [`MAX_REQUEST`].
        max_request: u32,
    },
    /// To [`Request::Open`].
    Opened(Box<Opened>),
    /// To [`Request::Load`]: the variables are correct.
    Loaded {
        /// They are those of the candidate.
        is_candidate: bool,
    },
    /// To [`Request::Prepare`]: what the record has to name.
    Prepared {
        /// The generation for this start.
        generation: Generation,
        /// Prepared generations that were removed. Somebody may have changed the keys with them.
        note: Note,
    },
    /// To [`Request::Activate`]: the guest can run.
    Activated {
        /// Damaged files that could not be renamed.
        note: Note,
    },
    /// To [`Request::Guest`], with the same length.
    Guest(Vec<u8>),
    /// To [`Request::Phase`].
    Phase,
    /// To [`Request::Reset`].
    Reset,
    /// To [`Request::Save`].
    Saved(Saved),
    /// To [`Request::Finish`]: the generation that the next start would use, if there is one.
    Finished(Option<Generation>),
    /// To anything until [`Request::Activate`]. The connection ends with it.
    Refused(Refusal),
}

record!(Error; HelloReply { version: u16, max_request: u32 });
struct HelloReply {
    version: u16,
    max_request: u32,
}
record!(Error; Loaded { is_candidate: bool });
struct Loaded {
    is_candidate: bool,
}
struct Prepared {
    generation: Generation,
    note: Note,
}
record!(Error; Prepared { generation: Generation, note: Note } check |prepared: &Prepared| {
    check_hashes([&prepared.generation].into_iter())
});
struct Finished {
    generation: Option<Generation>,
}
record!(Error; Finished { generation: Option<Generation> } check |finished: &Finished| {
    check_hashes(finished.generation.iter())
});

impl Reply {
    /// The request to which it belongs. `None` for [`Self::Refused`].
    fn kind(&self) -> Option<Kind> {
        Some(match self {
            Self::Hello { .. } => Kind::Hello,
            Self::Opened(_) => Kind::Open,
            Self::Loaded { .. } => Kind::Load,
            Self::Prepared { .. } => Kind::Prepare,
            Self::Activated { .. } => Kind::Activate,
            Self::Guest(_) => Kind::Guest,
            Self::Phase => Kind::Phase,
            Self::Reset => Kind::Reset,
            Self::Saved(_) => Kind::Save,
            Self::Finished(_) => Kind::Finish,
            Self::Refused(_) => return None,
        })
    }

    /// The number of the message and its bytes. Fails if the VMM would not accept them as an answer.
    pub(super) fn into_message(self, asked: Asked) -> Result<(u16, Vec<u8>), Problem> {
        let number = self.kind().map_or(REFUSED, |kind| kind.number() | REPLY);
        let mut out = Vec::new();
        match self {
            Self::Hello {
                version,
                max_request,
            } => HelloReply {
                version,
                max_request,
            }
            .write(&mut out)?,
            Self::Opened(opened) => opened.write(&mut out)?,
            Self::Loaded { is_candidate } => Loaded { is_candidate }.write(&mut out)?,
            Self::Prepared { generation, note } => Prepared { generation, note }.write(&mut out)?,
            Self::Activated { note } => note.write(&mut out)?,
            Self::Guest(bytes) => out = bytes,
            Self::Phase | Self::Reset => {}
            Self::Saved(saved) => saved.write(&mut out)?,
            Self::Finished(generation) => Finished { generation }.write(&mut out)?,
            Self::Refused(refusal) => {
                check_outcome(asked.kind, refusal.outcome)?;
                refusal.write(&mut out)?;
            }
        }
        asked.answer(number, out.len())?;
        Ok((number, out))
    }

    /// Does not trust the content. [`Asked::answer`] has accepted its length, and has said that it is a
    /// reply.
    pub(super) fn read(kind: Kind, content: Vec<u8>) -> Result<Self, Problem> {
        let empty = |reply| match content.is_empty() {
            true => Ok(reply),
            false => Err(Problem::Content(Error::ExtraData)),
        };
        Ok(match kind {
            Kind::Hello => {
                let HelloReply {
                    version,
                    max_request,
                } = read(&content)?;
                if version != VERSION {
                    return Err(
                        "the other process has chosen a version that was not offered".into(),
                    );
                }
                if (max_request as usize) < MAX_REQUEST {
                    return Err("the other process does not accept the longest requests".into());
                }
                Self::Hello {
                    version,
                    max_request,
                }
            }
            Kind::Open => Self::Opened(read(&content)?),
            Kind::Load => {
                let Loaded { is_candidate } = read(&content)?;
                Self::Loaded { is_candidate }
            }
            Kind::Prepare => {
                let Prepared { generation, note } = read(&content)?;
                Self::Prepared { generation, note }
            }
            Kind::Activate => Self::Activated {
                note: read(&content)?,
            },
            Kind::Guest => Self::Guest(content),
            Kind::Phase => return empty(Self::Phase),
            Kind::Reset => return empty(Self::Reset),
            Kind::Save => Self::Saved(read_all::<_, Error>(&content, MAX_SAVED)?),
            Kind::Finish => {
                let Finished { generation } = read(&content)?;
                Self::Finished(generation)
            }
        })
    }

    /// The same for [`Answer::Refused`].
    pub(super) fn read_refusal(kind: Kind, content: &[u8]) -> Result<Self, Problem> {
        let refusal: Refusal = read(content)?;
        check_outcome(kind, refusal.outcome)?;
        Ok(Self::Refused(refusal))
    }
}

fn check_outcome(kind: Kind, outcome: Outcome) -> Result<(), &'static str> {
    match outcome {
        Outcome::Unknown if kind != Kind::Activate => {
            Err("nothing can have changed, but the other process does not know that")
        }
        _ => Ok(()),
    }
}

record!(Error; Saving { was_delayed: bool });
struct Saving {
    was_delayed: bool,
}

/// The message that a change is being stored.
pub(super) fn saving(was_delayed: bool) -> Result<(u16, Vec<u8>), Problem> {
    let mut out = Vec::new();
    Saving { was_delayed }.write(&mut out)?;
    Ok((SAVING, out))
}

/// Whether the change had to wait, because there were too many (11).
pub(super) fn read_saving(content: &[u8]) -> Result<bool, Problem> {
    let Saving { was_delayed } = read(content)?;
    Ok(was_delayed)
}
