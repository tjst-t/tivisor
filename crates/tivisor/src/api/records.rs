//! The requests with a `request_id`, so that a client can repeat one without doing it twice (8.1 in
//! `docs/spec/02-management-api/02-vmm-socket.md`).

use std::time::{Duration, Instant};

use super::device_jobs;
use super::request::Question;

/// How many are kept, without the changes of devices.
const MOST: usize = 64;
/// How many of them only [`Question::Resume`] can use. Otherwise a pause could take the last room, and
/// nobody could resume the VM until a request is forgotten. One would be enough for that: a resume
/// is only kept if the VM was paused, and no pause is possible any more.
const KEPT_FOR_RESUME: usize = 8;
/// How many are kept besides these, for the changes of devices. A client can make so many of them
/// that they would otherwise prevent the pauses and saves of the others for minutes.
const MOST_CHANGES: usize = device_jobs::MAX_KEPT;
/// How long each is kept after its end.
pub(super) const KEPT: Duration = Duration::from_secs(600);

struct Record {
    id: String,
    question: Question,
    done: Option<Done>,
}

/// What a request has led to.
enum Done {
    /// This reply, and when it was ready.
    Reply(Vec<u8>, Instant),
    /// The job with this number. It is newer than the reply, so whoever repeats the request gets its
    /// state.
    Job(u64),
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
    /// A repeated one, which has begun the job with this number.
    Job(u64),
    /// A repeated one. The first one has not ended yet.
    InProgress,
    /// The ID belongs to a request with another meaning.
    Other,
    /// A new one, but it is not possible to remember it.
    Full,
}

impl Records {
    /// Looks for a request, and remembers it if it is new. A request that has begun a job is kept as
    /// long as that, so whoever repeats it late still gets the truth, and the VM is not saved twice.
    /// `has_job` tells whether there is still one with this number.
    pub(super) fn begin(
        &mut self,
        id: &str,
        question: Question,
        now: Instant,
        has_job: impl Fn(u64) -> bool,
    ) -> Found {
        self.0.retain(|record| match &record.done {
            None => true,
            Some(Done::Reply(_, end)) => now.saturating_duration_since(*end) < KEPT,
            Some(Done::Job(number)) => has_job(*number),
        });
        if let Some(record) = self.0.iter().find(|record| record.id == id) {
            return match &record.done {
                _ if record.question != question => Found::Other,
                Some(Done::Reply(reply, _)) => Found::Done(reply.clone()),
                Some(Done::Job(number)) => Found::Job(*number),
                None => Found::InProgress,
            };
        }
        let changes_devices = question.changes_devices();
        let most = match question {
            _ if changes_devices => MOST_CHANGES,
            Question::Resume { .. } => MOST,
            _ => MOST - KEPT_FOR_RESUME,
        };
        let same = |record: &&Record| record.question.changes_devices() == changes_devices;
        if self.0.iter().filter(same).count() >= most {
            return Found::Full;
        }
        self.0.push(Record {
            id: id.into(),
            question,
            done: None,
        });
        Found::New
    }

    /// The request has begun a job, and gets its reply now.
    pub(super) fn begins_job(&mut self, id: &str, number: u64) {
        if let Some(record) = self.0.iter_mut().find(|record| record.id == id) {
            record.done = Some(Done::Job(number));
        }
    }

    /// Keeps the reply for whoever repeats the request. Without one, the request had no effect and
    /// is forgotten. A request that has begun a job stays as it is, because the job has its result.
    pub(super) fn finish(&mut self, id: &str, reply: Option<Vec<u8>>, now: Instant) {
        let Some(index) = self.0.iter().position(|record| record.id == id) else {
            return;
        };
        match reply {
            _ if matches!(self.0[index].done, Some(Done::Job(_))) => {}
            Some(reply) => self.0[index].done = Some(Done::Reply(reply, now)),
            None => drop(self.0.swap_remove(index)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RESET: Question = Question::Reset;

    fn begin(records: &mut Records, id: &str, question: Question, now: Instant) -> Found {
        records.begin(id, question, now, |number| {
            panic!("there is no job {number}")
        })
    }

    #[test]
    fn a_request_is_only_new_once() {
        let start = Instant::now();
        let mut records = Records::default();
        assert_eq!(begin(&mut records, "a", RESET, start), Found::New);
        // However long it takes.
        let end = start + 2 * KEPT;
        assert_eq!(begin(&mut records, "a", RESET, end), Found::InProgress);
        assert_eq!(
            begin(&mut records, "a", Question::PressPowerButton, end),
            Found::Other
        );
        records.finish("a", Some(b"reply".into()), end);
        let last = end + KEPT - Duration::from_nanos(1);
        for now in [end, last] {
            assert_eq!(
                begin(&mut records, "a", RESET, now),
                Found::Done(b"reply".into())
            );
            assert_eq!(
                begin(&mut records, "a", Question::PressPowerButton, now),
                Found::Other
            );
        }
        assert_eq!(begin(&mut records, "a", RESET, end + KEPT), Found::New);
        // This one had no effect.
        records.finish("a", None, end);
        assert_eq!(begin(&mut records, "a", RESET, end), Found::New);
        // One that was not refused with another ID is not mixed up.
        assert_eq!(begin(&mut records, "A", RESET, end), Found::New);
    }

    #[test]
    fn nothing_is_forgotten_if_there_are_too_many() {
        let start = Instant::now();
        let mut records = Records::default();
        let most = MOST - KEPT_FOR_RESUME;
        for i in 0..most {
            let id = i.to_string();
            assert_eq!(begin(&mut records, &id, RESET, start), Found::New);
            if i > 0 {
                records.finish(&id, Some(id.clone().into()), start);
            }
        }
        assert_eq!(begin(&mut records, "more", RESET, start), Found::Full);
        for i in 1..most {
            let id = i.to_string();
            let expected = Found::Done(id.clone().into());
            assert_eq!(begin(&mut records, &id, RESET, start), expected);
        }
        // The one that is in progress stays.
        let later = start + KEPT;
        assert_eq!(begin(&mut records, "more", RESET, later), Found::New);
        assert_eq!(begin(&mut records, "0", RESET, later), Found::InProgress);
        assert_eq!(records.0.len(), 2);
    }

    /// However long ago that was, and only together with it.
    #[test]
    fn a_request_is_kept_as_long_as_its_job() {
        let start = Instant::now();
        let mut records = Records::default();
        assert_eq!(begin(&mut records, "a", RESET, start), Found::New);
        records.begins_job("a", 7);
        for now in [start, start + 2 * KEPT] {
            let found = |question| records.begin("a", question, now, |number| number == 7);
            let mut found = found;
            assert_eq!(found(RESET), Found::Job(7));
            assert_eq!(found(Question::PressPowerButton), Found::Other);
        }
        let found = records.begin("a", RESET, start, |number| number != 7);
        assert_eq!(found, Found::New);
    }
}
