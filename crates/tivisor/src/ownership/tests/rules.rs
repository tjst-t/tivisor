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

fn record(states: [State; 2], usage: Usage, rollback: Option<Rollback>) -> Record {
    Record::new(recorded(states, usage, rollback)).unwrap()
}

fn recorded(states: [State; 2], usage: Usage, rollback: Option<Rollback>) -> Contents {
    let [variables, tpm] = states.map(|state| state.generations()[0].clone());
    Contents {
        owner: Owner {
            host: host("here"),
            number: OWNER,
        },
        generations: Generations { variables, tpm },
        variables_chosen: false,
        usage,
        generation_id: OLD_ID,
        rollback,
        saved_state: None,
    }
}

fn request(states: [State; 2], cause: Cause) -> StartRequest {
    let [variables, tpm] = states.map(|state| state.generations()[1].clone());
    StartRequest {
        host: host("here"),
        number: Some(OWNER),
        cause,
        restored: None,
        found: Generations { variables, tpm },
        variables: None,
        unverified: Unverified::Start,
        new_generation_id: NEW_ID,
    }
}

fn requested(claim: Claim) -> Cause {
    Cause::Requested {
        claim,
        accepted: None,
    }
}

/// Somebody saw these problems of the record and the request, and accepts them.
fn accept(record: &Record, request: &StartRequest, claim: Claim, problems: Problems) -> Cause {
    Cause::Requested {
        claim,
        accepted: Some(Report {
            problems,
            revision: record.revision(),
            found: request.found.clone(),
            claim,
        }),
    }
}

fn create(states: [State; 2]) -> Cause {
    let [variables, tpm] = states.map(|state| state.generations()[1].clone());
    Cause::Create {
        prepared: Generations { variables, tpm },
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
const BOTH: Problems = Problems {
    mismatch: true,
    ..UNVERIFIED
};
const INCOMPLETE: Problems = Problems {
    incomplete_rollback: true,
    ..NONE
};

/// Whether the VM starts, with which ID, and with which problems.
fn outcome(record: &Record, request: &StartRequest) -> Result<([u8; 16], Problems), Refusal> {
    let start = decide(Some(record), request)?;
    let id = start.contents.generation_id;
    assert_eq!(start.generation_id_changed, id != OLD_ID);
    let expected = Contents {
        owner: record.contents().owner.clone(),
        generations: request.found.clone(),
        variables_chosen: false,
        usage: Usage::InUse,
        generation_id: id,
        rollback: None,
        saved_state: None,
    };
    assert_eq!(start.contents, expected);
    Ok((id, start.problems))
}

/// The same, but only with the problems of a refusal. What else it reports is checked here.
fn problems(record: &Record, request: &StartRequest) -> Result<([u8; 16], Problems), Problems> {
    outcome(record, request).map_err(|refusal| match refusal {
        Refusal::Problems(report, None) => {
            assert_eq!(report.revision, record.revision());
            assert_eq!(report.found, request.found);
            report.problems
        }
        other => panic!("{other:?}"),
    })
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
            // That the VM was not stopped is reported too.
            let refused = match usage {
                Stopped => MISMATCH,
                InUse => BOTH,
            };
            for cause in [requested(Claim::Continues), Cause::Automatic] {
                let expected = match expected {
                    Some(problems) => Ok((OLD_ID, problems)),
                    None => Err(refused),
                };
                let found = problems(&record, &request(states, cause));
                assert_eq!(found, expected, "{usage:?} {states:?}");
            }
            // Whoever accepts a rollback that nobody claimed gets a new ID.
            let expected = match expected {
                Some(problems) => (OLD_ID, problems),
                None => (NEW_ID, refused),
            };
            let mut request = request(states, Cause::Automatic);
            request.cause = accept(&record, &request, Claim::Continues, expected.1);
            let found = problems(&record, &request);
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
                let record = record(states, usage, None);
                let mut request = request(states, Cause::Automatic);
                let refusal = Refusal::ForeignGeneration {
                    kind: match states[1] == state {
                        false => StoreKind::Variables,
                        true => StoreKind::Tpm,
                    },
                    generation: generation(owner, sequence, b"hash"),
                    owner: OWNER,
                };
                assert_eq!(outcome(&record, &request), Err(refusal.clone()));
                for problems in [MISMATCH, BOTH] {
                    request.cause = accept(&record, &request, Claim::Unknown, problems);
                    assert_eq!(outcome(&record, &request), Err(refusal.clone()));
                }
            }
        }
    }
}

/// The same with the correct numbers, but in another store.
#[test]
fn another_store_is_never_used() {
    let everything = Claim::RolledBack(Rollback::ALL);
    let states = STATES.into_iter().filter(|state| {
        let generations = state.generations();
        generations.iter().all(Option::is_some)
    });
    for state in states {
        for is_tpm in [false, true] {
            let states = if is_tpm { [Same, state] } else { [state, Same] };
            for usage in [Usage::InUse, Usage::Stopped] {
                let record = record(states, usage, None);
                let mut request = request(states, Cause::Automatic);
                let found = match is_tpm {
                    false => request.found.variables.as_mut().unwrap(),
                    true => request.found.tpm.as_mut().unwrap(),
                };
                found.store = StoreId::from_bytes([0x78; 16]);
                let refusal = Refusal::OtherStore(Box::new(OtherStore {
                    kind: match is_tpm {
                        false => StoreKind::Variables,
                        true => StoreKind::Tpm,
                    },
                    recorded: state.generations()[0].clone().unwrap(),
                    found: found.clone(),
                    prepared: Vec::new(),
                    owner: OWNER,
                }));
                assert_eq!(outcome(&record, &request), Err(refusal.clone()));
                for claim in [Claim::Continues, Claim::Unknown, everything] {
                    for problems in [MISMATCH, BOTH] {
                        request.cause = accept(&record, &request, claim, problems);
                        assert_eq!(outcome(&record, &request), Err(refusal.clone()));
                    }
                    request.cause = requested(claim);
                    assert_eq!(outcome(&record, &request), Err(refusal.clone()));
                }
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
                false => Err(INCOMPLETE),
            };
            let request = request(states, cause);
            assert_eq!(problems(&record, &request), expected, "{request:?}");
        }
        let record = record(states, Usage::Stopped, None);
        let mut request = request(states, Cause::Automatic);
        let seen = if complete { NONE } else { INCOMPLETE };
        request.cause = accept(&record, &request, claim, seen);
        assert_eq!(problems(&record, &request), Ok((NEW_ID, seen)));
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
        assert_eq!(problems(&in_use, &refuse(cause)), Err(UNVERIFIED));
    }
    let mut request = refuse(Cause::Automatic);
    request.cause = accept(&in_use, &request, Claim::Continues, UNVERIFIED);
    assert_eq!(problems(&in_use, &request), Ok((OLD_ID, UNVERIFIED)));
    let stopped = record(states, Usage::Stopped, None);
    assert_eq!(
        outcome(&stopped, &refuse(Cause::Automatic)),
        Ok((OLD_ID, NONE))
    );
}

/// The same problems are something else with another claim: this one keeps the VM Generation ID,
/// and nobody saw that.
#[test]
fn accepted_problems_only_count_for_the_claim_that_was_shown() {
    let states = [Same, Same];
    let in_use = record(states, Usage::InUse, None);
    let mut request = StartRequest {
        unverified: Unverified::Refuse,
        ..request(states, requested(Claim::Unknown))
    };
    let Err(Refusal::Problems(shown, None)) = decide(Some(&in_use), &request) else {
        panic!("somebody has to accept this");
    };
    request.cause = Cause::Requested {
        claim: Claim::Continues,
        accepted: Some((*shown).clone()),
    };
    assert_eq!(problems(&in_use, &request), Err(UNVERIFIED));
    request.cause = Cause::Requested {
        claim: Claim::Unknown,
        accepted: Some(*shown),
    };
    assert_eq!(problems(&in_use, &request), Ok((NEW_ID, UNVERIFIED)));
}

/// Whoever accepts problems only accepts the ones that they saw, and only once.
#[test]
fn only_what_somebody_saw_can_be_accepted() {
    let states = [Older, Same];
    let old = record(states, Usage::InUse, None);
    let good = |record: &Record| {
        let mut request = request(states, Cause::Automatic);
        request.cause = accept(record, &request, Claim::Continues, BOTH);
        request
    };
    assert_eq!(problems(&old, &good(&old)), Ok((NEW_ID, BOTH)));

    for seen in [NONE, UNVERIFIED, MISMATCH, INCOMPLETE] {
        let mut request = good(&old);
        request.cause = accept(&old, &request, Claim::Continues, seen);
        assert_eq!(problems(&old, &request), Err(BOTH), "{seen:?}");
    }
    // Somebody wrote the record again.
    let new = Record::new(old.contents().clone()).unwrap();
    assert_eq!(problems(&new, &good(&old)), Err(BOTH));
    // The stores changed, but their problems have the same name.
    for states in [[OlderOfFormerOwner, Same], [Older, OtherContent]] {
        let changed = StartRequest {
            found: request(states, Cause::Automatic).found,
            ..good(&old)
        };
        assert_eq!(problems(&old, &changed), Err(BOTH), "{states:?}");
    }

    // Even if nothing is wrong any more, whoever accepted something has to look again.
    let stopped = record([Same, Same], Usage::Stopped, None);
    let request = StartRequest {
        cause: good(&old).cause,
        ..request([Same, Same], Cause::Automatic)
    };
    let refusal = outcome(&stopped, &request).unwrap_err();
    assert_eq!(problems(&stopped, &request), Err(NONE));
    assert!(!refusal.to_string().is_empty());
}

#[test]
fn only_the_owner_starts_the_vm() {
    let states = [Absent, Absent];
    let record = record(states, Usage::Stopped, None);
    let refused = || Err(Refusal::NotOwner(record.contents().owner.clone()));
    for cause in [Cause::Automatic, requested(Claim::Unknown)] {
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
        requested(Claim::Unknown),
    ] {
        let found = decide(None, &request(states, cause));
        assert_eq!(found, Err(Refusal::NoRecord));
    }
    let prepared = [Appeared, NewerThanFormerOwner];
    let new = request(prepared, create(prepared));
    let start = decide(None, &new).unwrap();
    let expected = Contents {
        generations: new.found.clone(),
        generation_id: NEW_ID,
        ..recorded(states, Usage::InUse, None)
    };
    assert_eq!(start.contents, expected);
    assert!(start.generation_id_changed);
    assert_eq!(start.problems, NONE);

    let first = StartRequest {
        number: None,
        ..request(states, create(states))
    };
    let start = decide(None, &first).unwrap();
    assert_eq!(start.contents.owner.number, 1);

    for states in [[OfNextOwner, Absent], [Absent, OfNextOwner]] {
        let found = decide(None, &request(states, create(states)));
        assert!(matches!(found, Err(Refusal::ForeignGeneration { .. })));
    }

    let existing = record(states, Usage::Stopped, None);
    let found = decide(Some(&existing), &request(states, create(states)));
    assert_eq!(found, Err(Refusal::Exists));
}

/// What is left of an earlier VM must not become a part of a new one.
#[test]
fn a_new_vm_only_has_what_was_prepared() {
    for (prepared, found) in [
        ([Absent, Absent], [Appeared, Absent]),
        ([Absent, Absent], [Absent, Appeared]),
        ([Appeared, Absent], [Newer, Absent]),
        ([Appeared, Absent], [Appeared, Appeared]),
        ([Same, Absent], [OtherContent, Absent]),
        ([Appeared, Appeared], [Appeared, Absent]),
        ([Appeared, Appeared], [Absent, Appeared]),
    ] {
        let result = decide(None, &request(found, create(prepared)));
        assert_eq!(result, Err(Refusal::NotPrepared), "{prepared:?} {found:?}");
    }
}

/// What memory the VM has, what its disks are, and what somebody says about them. The rest is the
/// same as in [`all_combinations_follow_the_rules`].
#[test]
fn the_memory_has_to_fit_to_the_disks() {
    let ids = [1, 2].map(|byte| SavedId([byte; 16]));
    let disk = Rollback::new(true, false, false).unwrap();
    let not_disk = Rollback::new(false, true, false).unwrap();
    let mut combinations = 0;
    // The state of the VM, and what the last save has.
    for (usage, last) in [
        (Usage::InUse, None),
        (Usage::Stopped, None),
        (Usage::Stopped, Some(ids[0])),
        (Usage::Stopped, Some(ids[1])),
    ] {
        for registered in [None, Some(disk), Some(not_disk)] {
            let contents = Contents {
                saved_state: last,
                ..recorded([Absent, Absent], usage, registered)
            };
            let record = Record::new(contents).unwrap();
            for keeps_generation_id in [false, true] {
                for restored in [None, Some(ids[0])] {
                    for claim in [
                        None,
                        Some(Claim::Continues),
                        Some(Claim::Unknown),
                        Some(Claim::RolledBack(disk)),
                        Some(Claim::RolledBack(Rollback::ALL)),
                        Some(Claim::RolledBack(not_disk)),
                    ] {
                        combinations += 1;
                        let request = StartRequest {
                            restored: restored.map(|id| RestoredFrom {
                                id,
                                keeps_generation_id,
                            }),
                            ..request([Absent, Absent], claim.map_or(Cause::Automatic, requested))
                        };
                        let is_set_back = matches!(
                            claim,
                            Some(Claim::RolledBack(rollback)) if rollback != not_disk
                        );
                        let refusal = match (restored, last) {
                            _ if is_set_back => None,
                            (None, None) => None,
                            (None, Some(id)) => Some(Refusal::HasSavedState(id)),
                            (Some(_), _) if claim == Some(Claim::Unknown) => {
                                Some(Refusal::UnknownDisks)
                            }
                            (Some(id), Some(last)) if id == last && registered != Some(disk) => {
                                None
                            }
                            (Some(_), last) => Some(Refusal::NotLastState { last, usage }),
                        };
                        let is_same_vm = matches!(claim, None | Some(Claim::Continues))
                            && registered.is_none()
                            && (restored.is_none() || keeps_generation_id);
                        let id = if is_same_vm { OLD_ID } else { NEW_ID };
                        let problems = Problems {
                            unverified: usage == Usage::InUse,
                            ..NONE
                        };
                        let expected = refusal.map_or(Ok((id, problems)), Err);
                        let found = outcome(&record, &request);
                        assert_eq!(found, expected, "{record:?} {request:?}");
                    }
                }
            }
        }
    }
    assert_eq!(combinations, 4 * 3 * 2 * 2 * 6);
}

/// Nobody accepts by the way that the memory does not fit.
#[test]
fn saved_data_that_do_not_fit_cannot_be_accepted() {
    let states = [Older, Absent];
    let old = record(states, Usage::InUse, None);
    let mut request = StartRequest {
        restored: Some(RestoredFrom {
            id: SavedId([1; 16]),
            keeps_generation_id: false,
        }),
        ..request(states, Cause::Automatic)
    };
    request.cause = accept(&old, &request, Claim::Continues, BOTH);
    let refusal = Refusal::NotLastState {
        last: None,
        usage: Usage::InUse,
    };
    assert_eq!(outcome(&old, &request), Err(refusal));
}

#[test]
fn each_refusal_about_saved_data_has_its_own_text() {
    let id = SavedId([0xab; 16]);
    let not_last = |last, usage| Refusal::NotLastState { last, usage };
    let texts = [
        Refusal::HasSavedState(id),
        not_last(Some(id), Usage::Stopped),
        not_last(None, Usage::Stopped),
        not_last(None, Usage::InUse),
        Refusal::UnknownDisks,
    ]
    .map(|refusal| refusal.to_string());
    for (i, text) in texts.iter().enumerate() {
        assert_eq!(text.contains(&id.to_string()), i < 2, "{text}");
        assert!(!texts[..i].contains(text), "{text}");
    }
}

/// All combinations, against the rules in other words.
#[test]
fn all_combinations_follow_the_rules() {
    let flags = [false, true];
    let rollbacks: Vec<Option<Rollback>> = (0..8)
        .map(|bits| Rollback::new(bits & 1 != 0, bits & 2 != 0, bits & 4 != 0))
        .collect();
    // What somebody claims, if anybody does, and which problems they accept.
    let mut causes = vec![(None, None)];
    let claims = [Claim::Continues, Claim::Unknown].into_iter();
    for claim in claims.chain(rollbacks.iter().flatten().copied().map(Claim::RolledBack)) {
        causes.push((Some(claim), None));
        for mismatch in flags {
            for incomplete_rollback in flags {
                causes.extend(flags.map(|unverified| {
                    let problems = Problems {
                        mismatch,
                        incomplete_rollback,
                        unverified,
                    };
                    (Some(claim), Some(problems))
                }));
            }
        }
    }
    let mut combinations = 0;
    for a in STATES {
        for b in STATES {
            for usage in [Usage::InUse, Usage::Stopped] {
                for &registered in &rollbacks {
                    let states = [a, b];
                    let record = record(states, usage, registered);
                    for &(claim, accepted) in &causes {
                        for unverified in [Unverified::Start, Unverified::Refuse] {
                            if cfg!(miri) && combinations % 997 != 0 {
                                combinations += 1;
                                continue;
                            }
                            let mut request = StartRequest {
                                unverified,
                                ..request(states, Cause::Automatic)
                            };
                            if let Some(claim) = claim {
                                request.cause = match accepted {
                                    None => requested(claim),
                                    Some(seen) => accept(&record, &request, claim, seen),
                                };
                            }
                            let found = outcome(&record, &request).map_err(|e| match e {
                                Refusal::Problems(report, None) => Some(report.problems),
                                Refusal::ForeignGeneration { .. } => None,
                                other => panic!("{other:?}"),
                            });
                            let cause = (claim, accepted);
                            let expected = expect(states, usage, registered, cause, unverified);
                            assert_eq!(found, expected, "{record:?} {request:?}");
                            combinations += 1;
                        }
                    }
                }
            }
        }
    }
    assert_eq!(combinations, 12 * 12 * 2 * 8 * 82 * 2);
}

fn expect(
    states: [State; 2],
    usage: Usage,
    registered: Option<Rollback>,
    (claim, accepted): (Option<Claim>, Option<Problems>),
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
    let unknown = claim == Some(Claim::Unknown);
    if let Some(Claim::RolledBack(rollback)) = claim {
        add(rollback);
    }
    let exists = [true, states[0] != Absent, states[1] != Absent];
    let relevant = || rolled_back.iter().zip(exists).filter(|(_, exists)| *exists);
    let count = relevant().filter(|(rolled_back, _)| **rolled_back).count();

    let problems = Problems {
        mismatch,
        incomplete_rollback: count > 0 && count < relevant().count(),
        unverified: usage == Usage::InUse,
    };
    let refuses = problems.mismatch
        || problems.incomplete_rollback
        || (problems.unverified && unverified == Unverified::Refuse);
    if accepted.is_some_and(|seen| seen != problems) || refuses && accepted.is_none() {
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
    let report = Report {
        problems: all,
        revision: record([Same, Same], Usage::InUse, None).revision(),
        found: Generations::default(),
        claim: Claim::Continues,
    };
    let text = Refusal::Problems(Box::new(report), None).to_string();
    assert_eq!(text.split("; ").count(), 3, "{text}");
    assert_eq!(MISMATCH.to_string(), text.split("; ").next().unwrap());
    assert_eq!(NONE.to_string(), "");
}
