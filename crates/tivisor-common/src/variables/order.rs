//! Which request can come after which (3.3).

use super::messages::{Kind, Phase, Reply, Request, Saved};
use crate::generation::{Generation, StoreId};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage {
    New,
    Greeted,
    Opened,
    Loaded,
    Prepared,
    /// The guest can run.
    Active,
    Finished,
}

/// What has happened on a connection. Both sides use the same rules.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Order {
    stage: Stage,
    phase: Phase,
    /// Whether the variables of saved data can replace the others. Only at the VMM, this is always
    /// true, because it does not know how the other process was started.
    accepts_load: bool,
    /// What the store is, according to [`Reply::Opened`].
    store: Option<StoreId>,
    /// The last one that the process with the variables has told, from [`Reply::Prepared`] on.
    generation: Option<Generation>,
    /// Whether [`Request::Activate`] was sent. Nothing changes before.
    was_activated: bool,
}

impl Order {
    pub(super) fn new(accepts_load: bool) -> Self {
        Self {
            stage: Stage::New,
            phase: Phase::Start,
            accepts_load,
            store: None,
            generation: None,
            was_activated: false,
        }
    }

    /// Whether this kind can come next.
    pub(super) fn allows(&self, kind: Kind) -> bool {
        use Stage::{Active, Finished, Greeted, Loaded, New, Opened, Prepared};
        match kind {
            Kind::Hello => self.stage == New,
            Kind::Open => self.stage == Greeted,
            // Later, somebody who has taken the VMM over could replace the keys with it.
            Kind::Load => self.stage == Opened && self.accepts_load,
            Kind::Prepare => matches!(self.stage, Opened | Loaded),
            Kind::Activate => self.stage == Prepared,
            Kind::Guest | Kind::Phase => self.stage == Active,
            // A new VM can wait before its guest runs.
            Kind::Save | Kind::Reset => matches!(self.stage, Prepared | Active),
            Kind::Finish => !matches!(self.stage, New | Greeted | Finished),
        }
    }

    /// Goes on with this request, if it can come next.
    pub(super) fn accept(&mut self, request: &Request) -> Result<(), &'static str> {
        if !self.allows(request.kind()) {
            return Err("a request comes at the wrong time");
        }
        match request {
            Request::Hello(_) => self.stage = Stage::Greeted,
            Request::Open(_) => self.stage = Stage::Opened,
            Request::Load(saved) => {
                self.stage = Stage::Loaded;
                self.phase = saved.phase;
            }
            Request::Prepare { .. } => self.stage = Stage::Prepared,
            // Otherwise the record would name another generation than the one that is used.
            Request::Activate(generation) if self.generation.as_ref() != Some(generation) => {
                return Err("another generation is used than the prepared one");
            }
            Request::Activate(_) => {
                self.stage = Stage::Active;
                self.was_activated = true;
            }
            Request::Phase(phase) if *phase <= self.phase => {
                return Err("the guest cannot go back to an earlier phase");
            }
            Request::Phase(phase) => self.phase = *phase,
            Request::Reset => self.phase = Phase::Start,
            Request::Finish => self.stage = Stage::Finished,
            Request::Guest(_) | Request::Save => {}
        }
        Ok(())
    }

    /// Looks at the reply to the last request. The process with the variables cannot say one thing
    /// first, and another one later.
    pub(super) fn answer(&mut self, reply: &Reply) -> Result<(), &'static str> {
        let generation = match reply {
            Reply::Opened(opened) => {
                self.store = opened.store;
                None
            }
            Reply::Prepared { generation, .. } => Some(generation),
            Reply::Saved(Saved { phase, .. }) if *phase != self.phase => {
                return Err("the guest is in another phase");
            }
            Reply::Saved(saved) => Some(&saved.generation),
            Reply::Finished(generation) => generation.as_ref(),
            _ => None,
        };
        if generation.is_some_and(|generation| Some(generation.store) != self.store) {
            return Err("a generation belongs to another store");
        }
        // The record gets the last one, so it must never go back. Each change gets the next number.
        if let (Reply::Saved(_) | Reply::Finished(_), Some(last)) = (reply, &self.generation) {
            let is_possible = |told: &Generation| match told.number == last.number {
                true => told == last,
                false => self.was_activated && told.number > last.number,
            };
            if !generation.is_some_and(is_possible) {
                return Err(match self.was_activated {
                    true => "a generation is neither the last one nor a newer one",
                    false => "the generation is not the prepared one, although no guest has run",
                });
            }
        }
        if let (Reply::Prepared { .. } | Reply::Saved(_), Some(generation)) = (reply, generation) {
            self.generation = Some(generation.clone());
        }
        Ok(())
    }
}
