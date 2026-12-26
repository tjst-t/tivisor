//! The requests with a `request_id`, so that a client can repeat one without doing it twice (8.1 in
//! `docs/spec/02-management-api/02-vmm-socket.md`).

use std::time::{Duration, Instant};

use super::request::Question;

/// How many are kept.
const MOST: usize = 64;
/// How many of them only [`Question::Resume`] can use. Otherwise a pause could take the last room, and
/// nobody could resume the VM until a request is forgotten. One would be enough for that: a resume
/// is only kept if the VM was paused, and no pause is possible any more.
const KEPT_FOR_RESUME: usize = 8;
/// How long each is kept after its end.
pub(super) const KEPT: Duration = Duration::from_secs(600);

struct Record {
    id: String,
    question: Question,
    /// The reply and when it was ready, once the request has ended.
    done: Option<(Vec<u8>, Instant)>,
}

/// Nothing is forgotten too early: if there is no room, there cannot be a new one.
#[derive(Default)]
pub(super) struct Records(Vec<Record>);

/// What a request with an ID is.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Found {
    /// A new one, which has to be finished with [`Records::finish`].
    New,
    /// A repeated one, and the reply of the first one.
    Done(Vec<u8>),
    /// A repeated one. The first one has not ended yet.
    InProgress,
    /// The ID belongs to a request with another meaning.
    Other,
    /// A new one, but it is not possible to remember it.
    Full,
}

impl Records {
    /// Looks for a request, and remembers it if it is new.
    pub(super) fn begin(&mut self, id: &str, question: Question, now: Instant) -> Found {
        self.0.retain(|record| {
            let done = record.done.as_ref();
            done.is_none_or(|(_, end)| now.saturating_duration_since(*end) < KEPT)
        });
        if let Some(record) = self.0.iter().find(|record| record.id == id) {
            return match &record.done {
                _ if record.question != question => Found::Other,
                Some((reply, _)) => Found::Done(reply.clone()),
                None => Found::InProgress,
            };
        }
        let most = match question {
            Question::Resume { .. } => MOST,
            _ => MOST - KEPT_FOR_RESUME,
        };
        if self.0.len() >= most {
            return Found::Full;
        }
        self.0.push(Record {
            id: id.into(),
            question,
            done: None,
        });
        Found::New
    }

    /// Keeps the reply for whoever repeats the request. Without one, the request had no effect and
    /// is forgotten.
    pub(super) fn finish(&mut self, id: &str, reply: Option<Vec<u8>>, now: Instant) {
        let Some(index) = self.0.iter().position(|record| record.id == id) else {
            return;
        };
        match reply {
            Some(reply) => self.0[index].done = Some((reply, now)),
            None => drop(self.0.swap_remove(index)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RESET: Question = Question::Reset;

    #[test]
    fn a_request_is_only_new_once() {
        let start = Instant::now();
        let mut records = Records::default();
        assert_eq!(records.begin("a", RESET, start), Found::New);
        // However long it takes.
        let end = start + 2 * KEPT;
        assert_eq!(records.begin("a", RESET, end), Found::InProgress);
        assert_eq!(
            records.begin("a", Question::PressPowerButton, end),
            Found::Other
        );
        records.finish("a", Some(b"reply".into()), end);
        let last = end + KEPT - Duration::from_nanos(1);
        for now in [end, last] {
            assert_eq!(records.begin("a", RESET, now), Found::Done(b"reply".into()));
            assert_eq!(
                records.begin("a", Question::PressPowerButton, now),
                Found::Other
            );
        }
        assert_eq!(records.begin("a", RESET, end + KEPT), Found::New);
        // This one had no effect.
        records.finish("a", None, end);
        assert_eq!(records.begin("a", RESET, end), Found::New);
        // One that was not refused with another ID is not mixed up.
        assert_eq!(records.begin("A", RESET, end), Found::New);
    }

    #[test]
    fn nothing_is_forgotten_if_there_are_too_many() {
        let start = Instant::now();
        let mut records = Records::default();
        let most = MOST - KEPT_FOR_RESUME;
        for i in 0..most {
            let id = i.to_string();
            assert_eq!(records.begin(&id, RESET, start), Found::New);
            if i > 0 {
                records.finish(&id, Some(id.clone().into()), start);
            }
        }
        assert_eq!(records.begin("more", RESET, start), Found::Full);
        for i in 1..most {
            let id = i.to_string();
            let expected = Found::Done(id.clone().into());
            assert_eq!(records.begin(&id, RESET, start), expected);
        }
        // The one that is in progress stays.
        let later = start + KEPT;
        assert_eq!(records.begin("more", RESET, later), Found::New);
        assert_eq!(records.begin("0", RESET, later), Found::InProgress);
        assert_eq!(records.0.len(), 2);
    }
}
