//! The tables of S-R4 and S-A7.

use super::*;

const OLD_ID: [u8; 16] = [1; 16];
const NEW_ID: [u8; 16] = [2; 16];
const OWNER: u64 = 5;

/// What the record says about one store, and what is there.
#[derive(Debug, Clone, Copy, PartialEq)]
enum State {
    /// The VM does not have this.
    Absent,
    Same,
    /// The same, from before the VM came to this owner.
    SameOfFormerOwner,
    Newer,
    /// The first one that this owner wrote.
    NewerThanFormerOwner,
    /// The first one of all.
    Appeared,
    Older,
    OlderOfFormerOwner,
    OtherContent,
    Missing,
    /// A former owner went on writing.
    WrittenByFormerOwner,
    /// Prepared for a next owner.
    OfNextOwner,
}

use State::*;

const STATES: [State; 12] = [
    Absent,
    Same,
    SameOfFormerOwner,
    Newer,
    NewerThanFormerOwner,
    Appeared,
    Older,
    OlderOfFormerOwner,
    OtherContent,
    Missing,
    WrittenByFormerOwner,
    OfNextOwner,
];

impl State {
    /// The generation in the record, and the one in the store.
    fn generations(self) -> [Option<Generation>; 2] {
        let g = |owner, sequence| Some(generation(owner, sequence, b"hash"));
        match self {
            Absent => [None, None],
            Same => [g(OWNER, 7), g(OWNER, 7)],
            SameOfFormerOwner => [g(OWNER - 1, 7), g(OWNER - 1, 7)],
            Newer => [g(OWNER, 7), g(OWNER, 8)],
            NewerThanFormerOwner => [g(OWNER - 1, 7), g(OWNER, 1)],
            Appeared => [None, g(OWNER, 1)],
            Older => [g(OWNER, 7), g(OWNER, 6)],
            OlderOfFormerOwner => [g(OWNER, 7), g(OWNER - 1, 9)],
            OtherContent => [g(OWNER, 7), Some(generation(OWNER, 7, b"other"))],
            Missing => [g(OWNER, 7), None],
            WrittenByFormerOwner => [g(OWNER - 1, 7), g(OWNER - 1, 8)],
            OfNextOwner => [g(OWNER, 7), g(OWNER + 1, 1)],
        }
    }
}

fn record(states: [State; 2], usage: Usage, rollback: Option<Rollback>) -> Contents {
    let [variables, tpm] = states.map(|state| state.generations()[0].clone());
    Contents {
        owner: Owner {
            host: host("here"),
            number: OWNER,
        },
        generations: Generations { variables, tpm },
        usage,
        generation_id: OLD_ID,
        rollback,
    }
}

fn request(states: [State; 2], cause: Cause) -> StartRequest {
    let [variables, tpm] = states.map(|state| state.generations()[1].clone());
    StartRequest {
        host: host("here"),
        number: Some(OWNER),
        cause,
        found: Generations { variables, tpm },
        unverified: Unverified::Start,
        new_generation_id: NEW_ID,
    }
}

fn requested(claim: Claim) -> Cause {
    Cause::Requested {
        claim,
        accept_problems: false,
    }
}

fn accepted(claim: Claim) -> Cause {
    Cause::Requested {
        claim,
        accept_problems: true,
    }
}

const NONE: Problems = Problems {
    mismatch: false,
    incomplete_rollback: false,
    unverified: false,
};
const MISMATCH: Problems = Problems {
    mismatch: true,
    ..NONE
};
const UNVERIFIED: Problems = Problems {
    unverified: true,
    ..NONE
};
const INCOMPLETE: Problems = Problems {
    incomplete_rollback: true,
    ..NONE
};

/// Whether the VM starts, with which ID, and with which problems.
fn outcome(record: &Contents, request: &StartRequest) -> Result<([u8; 16], Problems), Refusal> {
    let start = decide(Some(record), request)?;
    let id = start.contents.generation_id;
    assert_eq!(start.generation_id_changed, id != OLD_ID);
    let expected = Contents {
        owner: record.owner.clone(),
        generations: request.found.clone(),
        usage: Usage::InUse,
        generation_id: id,
        rollback: None,
    };
    assert_eq!(start.contents, expected);
    Ok((id, start.problems))
}

/// Each row of the table in S-R4, if somebody says that the VM continues, and if the host starts
/// it by itself.
#[test]
fn the_record_is_compared_with_the_stores() {
    use Usage::{InUse, Stopped};
    for (usage, state, expected) in [
        (Stopped, Absent, Some(NONE)),
        (Stopped, Same, Some(NONE)),
        (Stopped, SameOfFormerOwner, Some(NONE)),
        (Stopped, Newer, None),
        (Stopped, NewerThanFormerOwner, None),
        (Stopped, Appeared, None),
        (Stopped, Older, None),
        (Stopped, OlderOfFormerOwner, None),
        (Stopped, OtherContent, None),
        (Stopped, Missing, None),
        (InUse, Absent, Some(UNVERIFIED)),
        (InUse, Same, Some(UNVERIFIED)),
        (InUse, SameOfFormerOwner, Some(UNVERIFIED)),
        (InUse, Newer, Some(UNVERIFIED)),
        (InUse, NewerThanFormerOwner, Some(UNVERIFIED)),
        (InUse, Appeared, Some(UNVERIFIED)),
        (InUse, Older, None),
        (InUse, OlderOfFormerOwner, None),
        (InUse, OtherContent, None),
        (InUse, Missing, None),
    ] {
        for states in [[state, Absent], [Absent, state]] {
            let record = record(states, usage, None);
            for cause in [requested(Claim::Continues), Cause::Automatic] {
                let expected = match expected {
                    Some(problems) => Ok((OLD_ID, problems)),
                    None => Err(Refusal::Problems(MISMATCH)),
                };
                let found = outcome(&record, &request(states, cause));
                assert_eq!(found, expected, "{usage:?} {states:?} {cause:?}");
            }
            // Whoever accepts a rollback that nobody claimed gets a new ID.
            let expected = match expected {
                Some(problems) => (OLD_ID, problems),
                None => (NEW_ID, MISMATCH),
            };
            let found = outcome(&record, &request(states, accepted(Claim::Continues)));
            assert_eq!(found, Ok(expected), "{usage:?} {states:?}");
        }
    }
}

#[test]
fn a_foreign_generation_is_never_used() {
    for (state, owner, sequence) in [
        (WrittenByFormerOwner, OWNER - 1, 8),
        (OfNextOwner, OWNER + 1, 1),
    ] {
        for states in [[state, Same], [Same, state]] {
            for usage in [Usage::InUse, Usage::Stopped] {
                let request = request(states, accepted(Claim::Unknown));
                let refusal = Refusal::ForeignGeneration(GenerationNumber { owner, sequence });
                let found = outcome(&record(states, usage, None), &request);
                assert_eq!(found, Err(refusal));
            }
        }
    }
}

/// The table of claims in S-A7, for a VM that was stopped and matches the record.
#[test]
fn the_claim_decides_about_the_generation_id() {
    let disk = Rollback::new(true, false, false);
    let without_state = [Absent, Absent];
    for (claim, registered, id) in [
        (Claim::Continues, None, OLD_ID),
        (Claim::Continues, disk, NEW_ID),
        (Claim::Unknown, None, NEW_ID),
        (Claim::Unknown, disk, NEW_ID),
        (Claim::RolledBack(disk.unwrap()), None, NEW_ID),
        (Claim::RolledBack(disk.unwrap()), disk, NEW_ID),
    ] {
        let record = record(without_state, Usage::Stopped, registered);
        let found = outcome(&record, &request(without_state, requested(claim)));
        assert_eq!(found, Ok((id, NONE)), "{claim:?} {registered:?}");
        if claim == Claim::Continues {
            let found = outcome(&record, &request(without_state, Cause::Automatic));
            assert_eq!(found, Ok((id, NONE)), "{registered:?}");
        }
    }
}

#[test]
fn everything_has_to_be_rolled_back_together() {
    let rollback = |disk, variables, tpm| Rollback::new(disk, variables, tpm).unwrap();
    for (states, rollback, complete) in [
        ([Absent, Absent], rollback(true, false, false), true),
        ([Same, Absent], rollback(true, false, false), false),
        ([Same, Absent], rollback(false, true, false), false),
        ([Same, Absent], rollback(true, true, false), true),
        ([Absent, Same], rollback(true, true, false), false),
        ([Absent, Same], rollback(true, false, true), true),
        ([Same, Same], rollback(true, true, false), false),
        ([Same, Same], rollback(false, true, true), false),
        ([Same, Same], Rollback::ALL, true),
    ] {
        // It makes no difference who says it.
        let claim = Claim::RolledBack(rollback);
        for (registered, cause) in [
            (None, requested(claim)),
            (Some(rollback), requested(Claim::Continues)),
            (Some(rollback), Cause::Automatic),
        ] {
            let record = record(states, Usage::Stopped, registered);
            let expected = match complete {
                true => Ok((NEW_ID, NONE)),
                false => Err(Refusal::Problems(INCOMPLETE)),
            };
            let found = outcome(&record, &request(states, cause));
            assert_eq!(found, expected, "{states:?} {rollback:?} {cause:?}");
        }
        let record = record(states, Usage::Stopped, None);
        assert!(outcome(&record, &request(states, accepted(claim))).is_ok());
    }
    // A part is registered, and the other part claimed.
    let states = [Same, Same];
    let record = record(states, Usage::Stopped, Rollback::new(true, false, false));
    let claim = Claim::RolledBack(rollback(false, true, true));
    let found = outcome(&record, &request(states, requested(claim)));
    assert_eq!(found, Ok((NEW_ID, NONE)));
}

#[test]
fn a_vm_can_refuse_to_start_unverified() {
    let states = [Same, Same];
    let refuse = |cause| StartRequest {
        unverified: Unverified::Refuse,
        ..request(states, cause)
    };
    let in_use = record(states, Usage::InUse, None);
    for cause in [requested(Claim::Continues), Cause::Automatic] {
        let found = outcome(&in_use, &refuse(cause));
        assert_eq!(found, Err(Refusal::Problems(UNVERIFIED)));
    }
    let found = outcome(&in_use, &refuse(accepted(Claim::Continues)));
    assert_eq!(found, Ok((OLD_ID, UNVERIFIED)));
    let stopped = record(states, Usage::Stopped, None);
    assert_eq!(
        outcome(&stopped, &refuse(Cause::Automatic)),
        Ok((OLD_ID, NONE))
    );
}

#[test]
fn only_the_owner_starts_the_vm() {
    let states = [Absent, Absent];
    let record = record(states, Usage::Stopped, None);
    let refused = || Err(Refusal::NotOwner(record.owner.clone()));
    for cause in [Cause::Automatic, accepted(Claim::Unknown)] {
        let good = request(states, cause);
        for number in [Some(OWNER), None] {
            let here = StartRequest {
                number,
                ..good.clone()
            };
            assert!(outcome(&record, &here).is_ok());
            let elsewhere = StartRequest {
                host: host("elsewhere"),
                ..here
            };
            assert_eq!(outcome(&record, &elsewhere), refused());
        }
        for number in [OWNER - 1, OWNER + 1] {
            let number = Some(number);
            let other = StartRequest {
                number,
                ..good.clone()
            };
            assert_eq!(outcome(&record, &other), refused());
        }
    }
}

#[test]
fn only_a_new_vm_starts_without_a_record() {
    let states = [Absent, Absent];
    for cause in [
        Cause::Automatic,
        requested(Claim::Continues),
        accepted(Claim::Unknown),
    ] {
        let found = decide(None, &request(states, cause));
        assert_eq!(found, Err(Refusal::NoRecord));
    }
    let create = request([Appeared, Absent], Cause::Create);
    let start = decide(None, &create).unwrap();
    let expected = Contents {
        generations: create.found.clone(),
        generation_id: NEW_ID,
        ..record(states, Usage::InUse, None)
    };
    assert_eq!(start.contents, expected);
    assert!(start.generation_id_changed);
    assert_eq!(start.problems, NONE);

    let first = StartRequest {
        number: None,
        ..request(states, Cause::Create)
    };
    let start = decide(None, &first).unwrap();
    assert_eq!(start.contents.owner.number, 1);

    for states in [[OfNextOwner, Absent], [Absent, OfNextOwner]] {
        let found = decide(None, &request(states, Cause::Create));
        assert!(matches!(found, Err(Refusal::ForeignGeneration(_))));
    }

    let existing = record(states, Usage::Stopped, None);
    let found = decide(Some(&existing), &request(states, Cause::Create));
    assert_eq!(found, Err(Refusal::Exists));
}

/// All combinations, against the rules in other words.
#[test]
fn all_combinations_follow_the_rules() {
    let flags = [false, true];
    let rollbacks: Vec<Option<Rollback>> = (0..8)
        .map(|bits| Rollback::new(bits & 1 != 0, bits & 2 != 0, bits & 4 != 0))
        .collect();
    let mut causes = vec![Cause::Automatic];
    for accept_problems in flags {
        let claims = [Claim::Continues, Claim::Unknown].into_iter();
        let claims = claims.chain(rollbacks.iter().flatten().copied().map(Claim::RolledBack));
        causes.extend(claims.map(|claim| Cause::Requested {
            claim,
            accept_problems,
        }));
    }
    let mut combinations = 0;
    for a in STATES {
        for b in STATES {
            for usage in [Usage::InUse, Usage::Stopped] {
                for &registered in &rollbacks {
                    for &cause in &causes {
                        for unverified in [Unverified::Start, Unverified::Refuse] {
                            if cfg!(miri) && combinations % 997 != 0 {
                                combinations += 1;
                                continue;
                            }
                            let states = [a, b];
                            let record = record(states, usage, registered);
                            let request = StartRequest {
                                unverified,
                                ..request(states, cause)
                            };
                            let found = outcome(&record, &request).map_err(|e| match e {
                                Refusal::Problems(problems) => Some(problems),
                                Refusal::ForeignGeneration(_) => None,
                                other => panic!("{other:?}"),
                            });
                            let expected = expect(states, usage, registered, cause, unverified);
                            assert_eq!(found, expected, "{record:?} {request:?}");
                            combinations += 1;
                        }
                    }
                }
            }
        }
    }
    assert_eq!(combinations, 12 * 12 * 2 * 8 * 19 * 2);
}

fn expect(
    states: [State; 2],
    usage: Usage,
    registered: Option<Rollback>,
    cause: Cause,
    unverified: Unverified,
) -> Result<([u8; 16], Problems), Option<Problems>> {
    if states.contains(&WrittenByFormerOwner) || states.contains(&OfNextOwner) {
        return Err(None);
    }
    let is_one_of = |list: &[State]| states.iter().any(|state| list.contains(state));
    let set_back = is_one_of(&[Older, OlderOfFormerOwner, OtherContent, Missing]);
    let went_on = is_one_of(&[Newer, NewerThanFormerOwner, Appeared]);
    let mismatch = set_back || (went_on && usage == Usage::Stopped);

    // Disk, variables, TPM.
    let mut rolled_back = [false; 3];
    let mut add = |rollback: Rollback| {
        rolled_back[0] |= rollback.disk();
        rolled_back[1] |= rollback.variables();
        rolled_back[2] |= rollback.tpm();
    };
    registered.map(&mut add);
    let (mut unknown, mut accept) = (false, false);
    if let Cause::Requested {
        claim,
        accept_problems,
    } = cause
    {
        accept = accept_problems;
        match claim {
            Claim::Continues => {}
            Claim::Unknown => unknown = true,
            Claim::RolledBack(rollback) => add(rollback),
        }
    }
    let exists = [true, states[0] != Absent, states[1] != Absent];
    let relevant = || rolled_back.iter().zip(exists).filter(|(_, exists)| *exists);
    let count = relevant().filter(|(rolled_back, _)| **rolled_back).count();

    let problems = Problems {
        mismatch,
        incomplete_rollback: count > 0 && count < relevant().count(),
        unverified: usage == Usage::InUse && !mismatch,
    };
    let refuses = problems.mismatch
        || problems.incomplete_rollback
        || (problems.unverified && unverified == Unverified::Refuse);
    if refuses && !accept {
        return Err(Some(problems));
    }
    let dangerous = mismatch || unknown || rolled_back.contains(&true);
    Ok((if dangerous { NEW_ID } else { OLD_ID }, problems))
}

#[test]
fn problems_have_a_text() {
    let all = Problems {
        mismatch: true,
        incomplete_rollback: true,
        unverified: true,
    };
    let text = Refusal::Problems(all).to_string();
    assert_eq!(text.split("; ").count(), 3, "{text}");
    assert_eq!(MISMATCH.to_string(), text.split("; ").next().unwrap());
    assert_eq!(NONE.to_string(), "");
}
