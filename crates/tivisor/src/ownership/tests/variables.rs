//! VMs that keep their UEFI variables: 6.3 to 6.5, 7.6 and 10.3 in
//! `docs/spec/03-firmware-boot/06-variable-service.md`.

use super::*;

const OLD_ID: [u8; 16] = [1; 16];
const NEW_ID: [u8; 16] = [2; 16];
const OWNER: u64 = 5;
const OTHER_STORE: StoreId = StoreId::from_bytes([0x78; 16]);

/// A row of the table in 6.4, in more detail.
#[derive(Debug)]
struct Row {
    name: &'static str,
    recorded: Option<Generation>,
    found: Option<Generation>,
    /// Whether they differ in a way that somebody has to accept, after the VM was stopped and after it
    /// was not.
    differs: [bool; 2],
    /// Nobody can accept it.
    is_foreign: bool,
    /// The same: this store is not the one of the record.
    is_other_store: bool,
    /// Nobody can know whether it is the store of the VM.
    is_unknown_store: bool,
    /// `rolled-back` is enough (6.5).
    is_rollback: bool,
    /// The VM can use it as it is.
    is_usable: bool,
}

fn rows() -> Vec<Row> {
    let g = |owner, sequence| Some(generation(owner, sequence, b"hash"));
    let other = |owner| Some(generation(owner, 7, b"other"));
    let elsewhere = |owner, sequence| {
        g(owner, sequence).map(|generation| Generation {
            store: OTHER_STORE,
            ..generation
        })
    };
    let row = |name, recorded, found, stopped, in_use, rest: &str| Row {
        name,
        recorded,
        found,
        differs: [stopped, in_use],
        is_foreign: rest == "foreign",
        is_other_store: rest == "other",
        is_unknown_store: rest == "unknown",
        is_rollback: rest == "rollback",
        is_usable: rest == "usable",
    };
    vec![
        row("nothing yet", None, None, false, false, ""),
        row("missing", g(5, 7), None, true, true, ""),
        row("same", g(5, 7), g(5, 7), false, false, "usable"),
        row("same of former", g(4, 7), g(4, 7), false, false, ""),
        row("newer", g(5, 7), g(5, 9), true, false, ""),
        row("newer than former", g(4, 7), g(5, 1), true, false, ""),
        row("appeared", None, g(5, 1), true, false, "unknown"),
        row("older", g(5, 7), g(5, 6), true, true, "rollback"),
        row("other content", g(5, 7), other(5), true, true, "rollback"),
        row("older of former", g(5, 7), g(4, 9), true, true, ""),
        row("older, both of former", g(4, 7), g(4, 6), true, true, ""),
        row("other content of former", g(4, 7), other(4), true, true, ""),
        row("written by former", g(4, 7), g(4, 8), true, true, "foreign"),
        row("appeared of former", None, g(4, 8), true, true, "foreign"),
        row("of next", g(5, 7), g(6, 1), true, true, "foreign"),
        row(
            "same number elsewhere",
            g(5, 7),
            elsewhere(5, 7),
            true,
            true,
            "other",
        ),
        row(
            "newer elsewhere",
            g(5, 7),
            elsewhere(5, 9),
            true,
            true,
            "other",
        ),
        row(
            "older elsewhere",
            g(5, 7),
            elsewhere(5, 6),
            true,
            true,
            "other",
        ),
        row(
            "next elsewhere",
            g(5, 7),
            elsewhere(6, 1),
            true,
            true,
            "other",
        ),
    ]
}

/// The variables in the saved data of a restore.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Saved {
    None,
    LikeStore,
    /// Older than everything else.
    Older,
    /// Newer than everything else.
    Newer,
    OtherStore,
}

/// What [`decide`] can say, without the details.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Reason {
    Foreign,
    OtherStore,
    CannotDiscard,
    NoVariables,
    OtherVariables,
    Choose,
    HasSavedState,
    NotLastState,
    UnknownDisks,
    Problems,
}

fn reason(refusal: &Refusal) -> Reason {
    match refusal {
        Refusal::ForeignGeneration { .. } => Reason::Foreign,
        Refusal::OtherStore(_) => Reason::OtherStore,
        Refusal::CannotDiscard => Reason::CannotDiscard,
        Refusal::NoVariables(_) => Reason::NoVariables,
        Refusal::OtherVariables { .. } => Reason::OtherVariables,
        Refusal::ChooseVariables(_) => Reason::Choose,
        Refusal::HasSavedState(_) => Reason::HasSavedState,
        Refusal::NotLastState { .. } => Reason::NotLastState,
        Refusal::UnknownDisks => Reason::UnknownDisks,
        Refusal::Problems(..) => Reason::Problems,
        other => panic!("{other:?}"),
    }
}

/// One start.
#[derive(Debug, Clone, Copy)]
struct Case<'a> {
    row: &'a Row,
    /// The TPM was set back.
    tpm_differs: bool,
    is_in_use: bool,
    /// Somebody has chosen the variables of the record.
    is_chosen: bool,
    /// The saved data of the record.
    last: Option<u8>,
    /// The first saved data, with these variables.
    restored: Option<Saved>,
    has_unused: bool,
    is_empty: bool,
    /// `None` for an automatic start.
    claim: Option<Claim>,
    registered: Option<Rollback>,
    /// `Some(true)` if somebody accepts exactly the problems that there are.
    accepted: Option<bool>,
    refuses_unverified: bool,
}

impl Case<'_> {
    /// What the documents say, in words that are not those of the implementation: all reasons against
    /// the start. If there are several, it makes no difference which one the user gets first.
    fn reasons(&self) -> Vec<Reason> {
        let Self { row, claim, .. } = *self;
        let rolled_back = match claim {
            Some(Claim::RolledBack(rollback)) => Some(rollback),
            _ => None,
        };
        let disks_too = rolled_back.is_some_and(Rollback::disk);
        let variables_too = rolled_back.is_some_and(Rollback::variables);
        let differs = row.differs[usize::from(self.is_in_use)];
        let mut reasons = Vec::new();
        let mut add = |reason, applies| {
            if applies {
                reasons.push(reason);
            }
        };

        // 6.4: newer, from another owner.
        add(Reason::Foreign, row.is_foreign);
        // 6.1: what the identifier of the store is for.
        add(Reason::OtherStore, row.is_other_store);
        add(Reason::Choose, row.is_unknown_store);
        // 6.5: the table of `discards-saved`.
        let discards = claim == Some(Claim::DiscardsSaved);
        add(Reason::CannotDiscard, discards && self.restored.is_some());
        // 4.2 in the document about the record: the memory and the disks.
        if !disks_too {
            match self.restored {
                None => add(Reason::HasSavedState, self.last.is_some() && !discards),
                Some(_) if claim == Some(Claim::Unknown) => add(Reason::UnknownDisks, true),
                Some(_) => {
                    let registered = self.registered.is_some_and(Rollback::disk);
                    add(Reason::NotLastState, self.last != Some(1) || registered);
                }
            }
        }
        // 6.4 and 7.6: a VM without variables does not start, except that a restore can create them.
        let creates = self.is_empty
            && variables_too
            && self.restored.is_some_and(|saved| saved != Saved::None);
        let is_missing = row.found.is_none();
        // 7.3: then it makes no difference what the store has.
        let is_replaced = self.restored.is_some() && variables_too;
        // Whoever has chosen variables gets to know that these are missing.
        let is_choice_open = self.is_chosen && !is_replaced;
        add(
            Reason::NoVariables,
            is_missing && !creates && !is_choice_open,
        );
        // 7.3: what a restore needs.
        match self.restored {
            Some(Saved::None) => add(Reason::OtherVariables, true),
            Some(Saved::Older | Saved::Newer | Saved::OtherStore) => {
                add(Reason::OtherVariables, !variables_too);
            }
            Some(Saved::LikeStore) | None => {}
        }
        // 6.5: what the claim accepts, and what it does not.
        let is_run = self.restored.is_none();
        // 10.3: a choice counts until the VM starts.
        let is_exact = row.found == row.recorded;
        add(Reason::Choose, is_choice_open && !is_exact);
        let loses_change = is_run && differs && self.has_unused;
        if variables_too {
            let is_enough = (row.is_rollback && !loses_change) || is_replaced;
            add(Reason::Choose, differs && !is_enough);
            add(Reason::Choose, is_run && is_missing && self.has_unused);
        } else {
            add(Reason::Choose, loses_change && self.accepted == Some(true));
        }
        // What somebody has to accept, and has not.
        let problems = self.problems();
        let is_open = (differs && !variables_too)
            || self.tpm_differs
            || problems.incomplete_rollback
            || (problems.unverified && self.refuses_unverified);
        let is_refused = match self.accepted {
            None => is_open,
            Some(is_right) => !is_right,
        };
        add(Reason::Problems, is_refused);
        reasons
    }

    /// The rollbacks that count: disks, variables, TPM.
    fn rolled_back(&self) -> [bool; 3] {
        let claimed = match self.claim {
            Some(Claim::RolledBack(rollback)) => Some(rollback),
            _ => None,
        };
        let has = |part: fn(Rollback) -> bool| {
            claimed.is_some_and(part) || self.registered.is_some_and(part)
        };
        [
            has(Rollback::disk),
            has(Rollback::variables),
            has(Rollback::tpm),
        ]
    }

    fn problems(&self) -> Problems {
        let [disks, variables, tpm] = self.rolled_back();
        let mut parts = vec![disks, variables];
        if self.tpm_differs {
            parts.push(tpm);
        }
        Problems {
            mismatch: self.row.differs[usize::from(self.is_in_use)] || self.tpm_differs,
            incomplete_rollback: parts.contains(&true) && parts.contains(&false),
            unverified: self.is_in_use,
        }
    }

    /// 7.3: what a restore has to tell, if the variables are those of the saved data.
    fn replaced(&self, saved: Generation) -> ReplacedVariables {
        let Self { row, .. } = self;
        let same_as_saved = Some(saved.clone());
        let recorded = row.recorded.as_ref();
        // Nothing shows a change after the save.
        let store_ends_there = row.found == same_as_saved;
        let record_ends_there = recorded.is_none_or(|recorded| {
            let has_order = recorded.store == saved.store;
            *recorded == saved || (has_order && saved.number > recorded.number)
        });
        let is_last_known = self.is_empty && !self.is_in_use && row.recorded == same_as_saved;
        let is_unchanged = (store_ends_there && record_ends_there) || is_last_known;
        ReplacedVariables {
            loses_changes: self.is_chosen || self.has_unused || !is_unchanged,
            is_from_other_store: match recorded {
                Some(recorded) => recorded.store != saved.store,
                None => false,
            },
        }
    }

    /// 4.6 in the document about the record: whoever does what a refusal tells does not get the same one
    /// again, and there is always something to do, except if only other files help.
    fn check_steps(&self, record: &Record, request: &StartRequest, refusal: &Refusal) {
        let steps = refusal.steps(request);
        let newest = match refusal {
            Refusal::NoVariables(unclear) | Refusal::ChooseVariables(unclear) => {
                unclear.newest.clone()
            }
            Refusal::Problems(_, Some(unclear)) => unclear.newest.clone(),
            _ => None,
        };
        // Only these files have what somebody has changed while the VM was stopped.
        if let Refusal::OtherStore(other) = refusal {
            for unused in &other.prepared {
                assert!(steps.contains(&Step::Choose(unused.clone())), "{self:?}");
            }
        }
        // 7.6: a restore into a new store does not need the old one.
        let is_restore = request.restored.is_some();
        if is_restore && !self.is_empty && matches!(refusal, Refusal::NoVariables(_)) {
            assert!(steps.contains(&Step::RestoreIntoNewStore), "{self:?}");
        }
        let needs_files = matches!(refusal, Refusal::OtherVariables { saved: None, .. });
        // Somebody has to accept these, and no command can do that yet.
        let needs_consent = matches!(refusal, Refusal::Problems(report, None)
            if !report.problems.incomplete_rollback);
        assert_eq!(steps.is_empty(), needs_files || needs_consent, "{self:?}");
        // A rollback would also accept a store that was set back.
        if let Refusal::HasSavedState(id) = refusal {
            let discard = Step::Claim(Claim::DiscardsSaved);
            assert_eq!(steps, [Step::Restore(*id), discard], "{self:?}");
        }
        for step in steps {
            match step {
                Step::Claim(claim) => {
                    let request = StartRequest {
                        cause: Cause::Requested {
                            claim,
                            accepted: None,
                        },
                        ..request.clone()
                    };
                    let next = decide(Some(record), &request);
                    assert_ne!(next.as_ref().err(), Some(refusal), "{claim:?} {self:?}");
                }
                Step::Choose(to) => assert!(to.number.owner <= OWNER, "{self:?}"),
                Step::CreateFrom => {
                    let found = self.row.found.as_ref();
                    let shown = found.or(newest.as_ref()).unwrap();
                    assert!(shown.number.owner > OWNER, "{self:?}");
                }
                Step::Restore(id) => assert_eq!(record.contents().saved_state, Some(id)),
                Step::RestoreIntoNewStore | Step::CreateStore => {
                    let is_missing = self.row.found.is_none();
                    assert!(is_missing || self.row.is_other_store, "{self:?}");
                }
            }
        }
    }

    fn check(&self) {
        // Nobody else than the user has to know the newest one if there is a candidate.
        self.check_with(generation(3, 1, b"newest"));
        if self.row.found.is_none() && !self.is_empty {
            // A former owner has written it after the record.
            self.check_with(generation(OWNER - 1, 40, b"newest"));
            self.check_with(generation(OWNER + 1, 1, b"newest"));
        }
    }

    /// `newest` only counts if there is no candidate.
    fn check_with(&self, newest: Generation) {
        let row = self.row;
        let tpm = |sequence| generation(OWNER, sequence, b"tpm");
        let contents = Contents {
            owner: Owner {
                host: host("here"),
                number: OWNER,
            },
            generations: Generations {
                variables: row.recorded.clone(),
                tpm: self.tpm_differs.then(|| tpm(3)),
            },
            variables_chosen: self.is_chosen,
            usage: match self.is_in_use {
                true => Usage::InUse,
                false => Usage::Stopped,
            },
            generation_id: OLD_ID,
            rollback: self.registered,
            saved_state: self.last.map(|byte| SavedId([byte; 16])),
        };
        let record = Record::new(contents).unwrap();
        let found = Generations {
            variables: row.found.clone(),
            tpm: self.tpm_differs.then(|| tpm(2)),
        };
        let unused = generation(OWNER, 20, b"unused");
        let mut store = match self.is_empty {
            true => VariableStore::empty(),
            false => {
                VariableStore::new(Vec::from_iter(self.has_unused.then(|| unused.clone()))).unwrap()
            }
        };
        // The other process always tells it.
        if !self.is_empty {
            store = store.with_newest(newest.clone());
        }
        let saved = match (self.restored, &row.found) {
            (None | Some(Saved::None), _) => None,
            (Some(Saved::LikeStore), Some(found)) => Some(found.clone()),
            (Some(Saved::LikeStore | Saved::Older), _) => Some(generation(3, 3, b"saved")),
            (Some(Saved::Newer), _) => Some(generation(OWNER, 30, b"saved")),
            (Some(Saved::OtherStore), _) => Some(Generation {
                store: OTHER_STORE,
                ..generation(OWNER, 30, b"saved")
            }),
        };
        if let Some(saved) = &saved {
            store = store.with_saved(saved.clone());
        }
        let problems = self.problems();
        let cause = match self.claim {
            None => Cause::Automatic,
            Some(claim) => Cause::Requested {
                claim,
                accepted: self.accepted.map(|is_right| Report {
                    problems: Problems {
                        mismatch: problems.mismatch == is_right,
                        ..problems
                    },
                    revision: record.revision(),
                    found: found.clone(),
                    claim,
                }),
            },
        };
        let request = StartRequest {
            host: host("here"),
            number: None,
            cause,
            restored: self.restored.map(|_| RestoredFrom {
                id: SavedId([1; 16]),
                keeps_generation_id: false,
            }),
            found: found.clone(),
            variables: Some(store),
            unverified: match self.refuses_unverified {
                true => Unverified::Refuse,
                false => Unverified::Start,
            },
            new_generation_id: NEW_ID,
        };
        let reasons = self.reasons();
        let start = match decide(Some(&record), &request) {
            Err(refusal) => {
                assert!(
                    reasons.contains(&reason(&refusal)),
                    "{refusal:?} instead of {reasons:?}: {self:?}"
                );
                // Whoever claims a rollback does not have to accept something first that does not help.
                let claims_variables =
                    matches!(self.claim, Some(Claim::RolledBack(r)) if r.variables());
                if claims_variables && reasons.contains(&Reason::Choose) {
                    assert_ne!(reason(&refusal), Reason::Problems, "{self:?}");
                }
                self.check_steps(&record, &request, &refusal);
                let is_new = self.is_empty || row.found.is_some();
                let unclear = UnclearVariables {
                    is_chosen: self.is_chosen,
                    recorded: row.recorded.clone(),
                    found: row.found.clone(),
                    newest: (!is_new).then_some(newest),
                    prepared: Vec::from_iter(self.has_unused.then_some(unused)),
                    owner: OWNER,
                };
                match refusal {
                    Refusal::Problems(report, shown) => {
                        assert_eq!(report.problems, problems, "{self:?}");
                        let is_open = row.differs[usize::from(self.is_in_use)] && !claims_variables;
                        assert_eq!(shown, is_open.then(|| unclear.into()), "{self:?}");
                    }
                    Refusal::ChooseVariables(shown) | Refusal::NoVariables(shown) => {
                        assert_eq!(*shown, unclear, "{self:?}");
                    }
                    Refusal::OtherVariables { saved: s, found } => {
                        assert_eq!((s, found), (saved, row.found.clone()));
                    }
                    Refusal::OtherStore(other) => {
                        let expected = OtherStore {
                            kind: StoreKind::Variables,
                            recorded: row.recorded.clone().unwrap(),
                            found: row.found.clone().unwrap(),
                            prepared: unclear.prepared,
                            owner: OWNER,
                        };
                        assert_eq!(*other, expected);
                    }
                    Refusal::ForeignGeneration {
                        kind,
                        generation,
                        owner,
                    } => {
                        assert_eq!((kind, owner), (StoreKind::Variables, OWNER));
                        assert_eq!(Some(generation), row.found);
                    }
                    _ => {}
                }
                return;
            }
            Ok(start) => start,
        };
        assert_eq!(reasons, [], "{self:?}");
        // 4.3 in the document about the record, and 6.5.
        let is_new_id = !matches!(self.claim, None | Some(Claim::Continues))
            || self.registered.is_some()
            || problems.mismatch
            || self.restored.is_some();
        let replaces = self.restored.is_some()
            && matches!(self.claim, Some(Claim::RolledBack(r)) if r.variables());
        let expected = Start {
            contents: Contents {
                owner: record.contents().owner.clone(),
                generations: found,
                variables_chosen: false,
                usage: Usage::InUse,
                generation_id: if is_new_id { NEW_ID } else { OLD_ID },
                rollback: None,
                saved_state: None,
            },
            generation_id_changed: is_new_id,
            problems,
            // 6.5: chosen ones may not survive a loss of power.
            variables: match row.is_usable && !replaces && !self.is_chosen {
                true => VariablesAtStart::AsFound,
                false => VariablesAtStart::New,
            },
            replaced: match replaces {
                true => Some(self.replaced(saved.unwrap())),
                false => None,
            },
        };
        assert_eq!(start, expected, "{}: {self:?}", row.name);
    }
}

/// All combinations, against the rules in other words.
#[test]
fn all_combinations_follow_the_rules_for_variables() {
    let rollback = |disk, variables| Rollback::new(disk, variables, false);
    let claimed = [
        Some(Rollback::ALL),
        rollback(true, true),
        rollback(true, false),
        rollback(false, true),
    ];
    let mut claims = vec![
        None,
        Some(Claim::Continues),
        Some(Claim::Unknown),
        Some(Claim::DiscardsSaved),
    ];
    claims.extend(claimed.map(|rollback| Some(Claim::RolledBack(rollback.unwrap()))));
    let registrations = [
        None,
        rollback(true, false),
        rollback(false, true),
        Some(Rollback::ALL),
    ];
    let flags = [false, true];
    let rows = rows();
    let (mut combinations, mut starts) = (0, 0);
    for row in &rows {
        for tpm_differs in flags {
            for (is_in_use, is_chosen, last) in [
                (true, false, None),
                (true, true, None),
                (false, false, None),
                (false, true, None),
                (false, false, Some(1)),
                (false, false, Some(2)),
            ] {
                if is_chosen && row.recorded.is_none() {
                    continue;
                }
                for restored in [
                    None,
                    Some(Saved::None),
                    Some(Saved::LikeStore),
                    Some(Saved::Older),
                    Some(Saved::Newer),
                    Some(Saved::OtherStore),
                ] {
                    // An empty store has nothing.
                    for (has_unused, is_empty) in [(false, false), (true, false), (false, true)] {
                        if is_empty && row.found.is_some() {
                            continue;
                        }
                        for &claim in &claims {
                            for registered in registrations {
                                for accepted in [None, Some(true), Some(false)] {
                                    if claim.is_none() && accepted.is_some() {
                                        continue;
                                    }
                                    for refuses_unverified in flags {
                                        combinations += 1;
                                        if cfg!(miri) && combinations % 997 != 0 {
                                            continue;
                                        }
                                        let case = Case {
                                            row,
                                            tpm_differs,
                                            is_in_use,
                                            is_chosen,
                                            last,
                                            restored,
                                            has_unused,
                                            is_empty,
                                            claim,
                                            registered,
                                            accepted,
                                            refuses_unverified,
                                        };
                                        case.check();
                                        starts += usize::from(case.reasons().is_empty());
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    // 2 of the 19 rows have no generation in the store, and can have an empty one. 3 have none in the
    // record, so nobody has chosen it: one of these 2, and 2 others.
    let states = (3 + 15 * 2) * 6 + (3 + 2 * 2) * 4;
    assert_eq!(combinations, states * 2 * 6 * (7 * 3 + 1) * 4 * 2);
    println!("{combinations} combinations, and the VM starts in {starts}");
    // Miri only gets a few of the combinations.
    assert!(cfg!(miri) || starts > 100);
}

/// The VMs of today have no other claims than before.
#[test]
fn a_vm_without_variables_cannot_discard_saved_data() {
    for saved_state in [None, Some(SavedId([1; 16]))] {
        let contents = Contents {
            saved_state,
            ..Contents::of_new_vm(host("here"), OLD_ID, None)
        };
        let request = request(Claim::DiscardsSaved, None, None);
        let result = decide(Some(&Record::new(contents).unwrap()), &request);
        assert_eq!(result, Err(Refusal::CannotDiscard));
    }
}

#[test]
fn a_new_vm_needs_its_variables() {
    let new = |variables: Option<Generation>| StartRequest {
        number: Some(OWNER),
        cause: Cause::Create {
            prepared: Generations {
                variables: variables.clone(),
                tpm: None,
            },
        },
        ..request(Claim::Continues, variables, Some(VariableStore::default()))
    };
    let refused = decide(None, &new(None)).unwrap_err();
    assert!(matches!(&refused, Refusal::NoVariables(_)));
    // There is no record in which somebody could choose.
    assert_eq!(refused.steps(&new(None)), []);
    let start = decide(None, &new(Some(generation(OWNER, 1, b"x")))).unwrap();
    assert_eq!(start.variables, VariablesAtStart::AsFound);
}

fn request(
    claim: Claim,
    found: Option<Generation>,
    variables: Option<VariableStore>,
) -> StartRequest {
    StartRequest {
        host: host("here"),
        number: None,
        cause: Cause::Requested {
            claim,
            accepted: None,
        },
        restored: None,
        found: Generations {
            variables: found,
            tpm: None,
        },
        variables,
        unverified: Unverified::Start,
        new_generation_id: NEW_ID,
    }
}

/// "Create a new record" in `docs/uefi-variables.md`: it only works with the variables of saved data.
#[test]
fn a_new_record_accepts_only_a_new_store() {
    let saved = generation(OWNER, 16, b"x");
    let record = Record::new(Contents::of_new_vm(host("here"), OLD_ID, None)).unwrap();
    let everything = Claim::RolledBack(Rollback::ALL);
    let restore = |found, store: VariableStore| {
        let request = StartRequest {
            restored: Some(RestoredFrom {
                id: SavedId([1; 16]),
                keeps_generation_id: false,
            }),
            ..request(everything, found, Some(store.with_saved(saved.clone())))
        };
        decide(Some(&record), &request)
    };
    let start = restore(None, VariableStore::empty()).unwrap();
    assert_eq!(start.variables, VariablesAtStart::New);
    let refused = restore(Some(saved.clone()), VariableStore::default());
    assert!(refused.is_err());
    for store in [VariableStore::empty(), VariableStore::default()] {
        let run = request(everything, None, Some(store));
        assert!(decide(Some(&record), &run).is_err());
    }
}

#[test]
fn the_number_of_prepared_generations_is_limited() {
    let many = |count| vec![generation(1, 1, b"x"); count];
    assert!(VariableStore::new(many(16)).is_some());
    assert!(VariableStore::new(many(17)).is_none());
}

pub(super) fn sha256(owner: u64, sequence: u64, byte: u8) -> Generation {
    let mut hash = vec![byte; 33];
    hash[0] = 1;
    generation(owner, sequence, &hash)
}

#[test]
fn a_generation_and_a_revision_have_one_text() {
    let known = sha256(0x1a, u64::MAX, 0xcd);
    let start = "77".repeat(16);
    let text = format!(
        "{start}:000000000000001a-ffffffffffffffff:01{}",
        "cd".repeat(32)
    );
    assert_eq!(known.to_string(), text);
    assert_eq!(text.parse(), Ok(known));
    let zero = sha256(1, 0, 0);
    assert_eq!(zero.to_string().parse(), Ok(zero));

    let ascii = text.as_str();
    for wrong in [
        String::new(),
        ascii[..ascii.len() - 1].into(),
        ascii[..ascii.len() - 2].into(),
        format!("{ascii}0"),
        format!("{ascii}00"),
        format!("{ascii}\n"),
        format!(" {ascii}"),
        ascii[1..].into(),
        ascii.to_uppercase(),
        ascii.replace(':', "-"),
        ascii.replace('-', ":"),
        ascii.replace(":01", ":02"),
        ascii.replacen("00", "+0", 1),
        ascii.replacen("77", "+7", 1),
        ascii[2..].into(),
        format!("77{ascii}"),
        // Without the store.
        ascii[33..].into(),
        ascii[32..].into(),
        ascii.replace("000000000000001a", "0000000000000000"),
        ascii.replacen("cd", "\u{e9}", 1),
    ] {
        let found = wrong.parse::<Generation>();
        assert_eq!(found, Err(TextError::Generation), "{wrong:?}");
    }

    let record = Record::new(Contents::of_new_vm(host("a"), OLD_ID, None)).unwrap();
    let text = record.revision().to_string();
    assert_eq!(text.parse(), Ok(record.revision()));
    for wrong in ["", &text[1..], &text[2..], &format!("{text}00"), "x"] {
        let found = wrong.parse::<Revision>();
        assert_eq!(found, Err(TextError::Revision), "{wrong:?}");
    }
    for error in [TextError::Revision, TextError::Generation] {
        assert!(!error.to_string().is_empty());
    }
}

/// With records in files.
#[cfg(not(miri))]
mod with_files {
    use super::super::files::TestDirectory;
    use super::super::stores::{Event, Script};
    use super::super::variable_files::variable_world::{Model, Store};
    use super::*;

    struct Vm {
        directory: TestDirectory,
        files: Model,
    }

    impl Vm {
        /// `is_used` is false if its first variables were never used.
        fn new(first: Generation, is_used: bool) -> Self {
            let directory = TestDirectory::new();
            let contents = Contents::of_new_vm(host("here"), OLD_ID, Some(first.clone()));
            let record = Record::new(contents).unwrap();
            directory.store().replace(None, &record).unwrap();
            let mut files = Model::new(first.store);
            match is_used {
                true => files.valid.push(first),
                false => files.prepared.push(first),
            }
            Self { directory, files }
        }

        fn record(&self) -> Record {
            self.directory.store().read().unwrap().unwrap()
        }

        fn start(&mut self, claim: Claim) -> Result<Started, String> {
            let store = self.directory.store();
            let current = read(&store, store.lock().unwrap()).unwrap();
            let record = current.record().unwrap().contents().clone();
            let (found, variables) = self.files.open(&record)?;
            let request = request(claim, found.clone(), Some(variables));
            let mut prepared = current.prepare(&request).map_err(|e| e.to_string())?;
            let used = match prepared.start().variables {
                VariablesAtStart::AsFound => found.unwrap(),
                VariablesAtStart::New => {
                    let content = found.unwrap().hash[1];
                    self.files.prepare(&record, Some(content)).unwrap()
                }
                VariablesAtStart::NotKept => panic!("it has variables"),
            };
            prepared.set_variables(used.clone()).unwrap();
            let started = prepared.begin(&store).map_err(|e| e.to_string())?;
            self.files.activate(&used);
            Ok(started)
        }

        /// Runs the guest, which changes this many variables, and stops it. Returns the content that it
        /// had at first.
        fn run(&mut self, claim: Claim, changes: &[u8], saved: Option<SavedId>) -> u8 {
            let started = self.start(claim).unwrap();
            let contents = started.record().contents().clone();
            let first = contents.generations.variables.clone().unwrap();
            let mut last = first.clone();
            for &content in changes {
                last = self.files.change(&last, content);
            }
            let last = Generations {
                variables: Some(last),
                tpm: None,
            };
            finish(&self.directory.store(), started, &last, saved).unwrap();
            first.hash[1]
        }

        fn choose(&self, to: &Generation, discards_saved: bool) -> Result<Record, OwnershipError> {
            let store = self.directory.store();
            let choice = VariablesChoice {
                host: host("here"),
                revision: self.record().revision(),
                to: to.clone(),
                discards_saved,
            };
            choose_variables(&store, store.lock().unwrap(), &choice)
        }

        /// `rolled-back` shows both, and changes nothing.
        fn has_to_choose(&mut self, prepared: &Generation) {
            let before = self.record();
            for claim in [Claim::Continues, Claim::Unknown, Claim::DiscardsSaved] {
                assert!(self.start(claim).is_err(), "{claim:?}");
            }
            let everything = Claim::RolledBack(Rollback::ALL);
            assert!(self.start(everything).is_err());
            let (found, variables) = self.files.open(before.contents()).unwrap();
            let request = request(everything, found, Some(variables));
            let shown = match decide(Some(&before), &request) {
                Err(Refusal::ChooseVariables(shown) | Refusal::NoVariables(shown)) => shown,
                other => panic!("{other:?}"),
            };
            assert_eq!(shown.prepared, std::slice::from_ref(prepared));
            let newest = shown.found.as_ref().or(shown.newest.as_ref());
            assert_eq!(newest, self.files.valid.last());
            assert_eq!(self.record(), before);
        }
    }

    /// After the other process was asked to use the variables, the record only becomes as before if that
    /// can have changed nothing.
    #[test]
    fn only_a_start_with_the_saved_variables_can_be_undone_after_they_were_used() {
        let id = SavedId([9; 16]);
        let saved = sha256(1, 5, 50);
        let others = [
            Generation {
                store: OTHER_STORE,
                ..saved.clone()
            },
            sha256(1, 6, 50),
            sha256(1, 5, 51),
        ];
        // The generation of the record, that of the saved data, and the one that is used.
        let start = |recorded: &Generation, saved: &Generation, used: &Generation, claim| {
            let vm = Vm::new(recorded.clone(), true);
            let store = vm.directory.store();
            let last = vm.record();
            let mut contents = last.contents().clone();
            contents.saved_state = Some(id);
            let record = Record::new(contents).unwrap();
            store.replace(Some(last.revision()), &record).unwrap();
            let variables = VariableStore::default().with_saved(saved.clone());
            let mut request = request(claim, Some(recorded.clone()), Some(variables));
            request.restored = Some(RestoredFrom {
                id,
                keeps_generation_id: false,
            });
            let current = read(&store, store.lock().unwrap()).unwrap();
            let mut prepared = current.prepare(&request).unwrap();
            prepared.set_variables(used.clone()).unwrap();
            (prepared.begin(&store).unwrap(), vm)
        };
        let (started, vm) = start(&saved, &saved, &saved, Claim::Continues);
        assert!(started.accepts_again(id, &saved, &saved));
        assert!(!started.accepts_again(SavedId([8; 16]), &saved, &saved));
        for other in &others {
            assert!(!started.accepts_again(id, other, &saved), "{other}");
            assert!(!started.accepts_again(id, &saved, other), "{other}");
            assert!(!started.accepts_again(id, other, other), "{other}");
        }
        drop((started, vm));

        // A reset tried to write another generation. Whether the record has it is not certain.
        let (mut started, vm) = start(&saved, &saved, &saved, Claim::Continues);
        let variables = VariableStore::default();
        let reopened = started.reopen_variables(Some(others[1].clone()), variables);
        std::fs::remove_file(vm.directory.0.join("record")).unwrap();
        let store = vm.directory.store();
        let next = sha256(1, 7, 50);
        let result = started.renew_variables(&store, reopened.unwrap(), next);
        result.unwrap_err();
        assert!(!started.accepts_again(id, &saved, &saved));
        drop((started, vm));

        // A new generation, whatever the other process then says.
        let everything = Claim::RolledBack(Rollback::ALL);
        let new = &others[1];
        let (started, vm) = start(&saved, &saved, new, everything);
        for last in [&saved, new] {
            assert!(!started.accepts_again(id, &saved, last));
        }
        drop((started, vm));
        // The record is an older copy, so the new generation is the same as that of the saved data.
        let (started, _vm) = start(&saved, new, new, everything);
        assert!(!started.accepts_again(id, new, new));
    }

    /// Somebody changes the keys while the VM is stopped, and copies the store before the VM runs again.
    /// After the copy was restored, the change must not vanish without a message.
    #[test]
    fn a_change_of_the_keys_survives_a_copy() {
        for saved in [None, Some(SavedId([9; 16]))] {
            for uses_change in [true, false] {
                let mut vm = Vm::new(sha256(3, 1, 10), true);
                vm.run(Claim::Continues, &[11], None);
                let old = vm.files.valid.last().unwrap().clone();
                let changed = {
                    let record = vm.record();
                    vm.files.prepare(record.contents(), Some(77)).unwrap()
                };
                vm.choose(&changed, false).unwrap();
                let copy = vm.files.clone();
                assert_eq!(vm.run(Claim::Continues, &[12, 13], saved), 77);

                vm.files = copy;
                vm.has_to_choose(&changed);
                let (to, content) = match uses_change {
                    true => (&changed, 77),
                    false => (&old, 11),
                };
                if let Some(id) = saved {
                    let result = vm.choose(to, false);
                    let refused = matches!(
                        result,
                        Err(OwnershipError::Refused(Refusal::HasSavedState(found))) if found == id
                    );
                    assert!(refused, "{result:?}");
                }
                vm.choose(to, true).unwrap();
                let id = vm.record().contents().generation_id;
                assert_eq!(
                    vm.run(Claim::RolledBack(Rollback::ALL), &[14], None),
                    content
                );
                assert_eq!(id == NEW_ID, vm.record().contents().generation_id != NEW_ID);
                assert_eq!(vm.files.prepared, []);
                assert_eq!(vm.run(Claim::Continues, &[], None), 14);
            }
        }
    }

    /// The same directly after a new store was created: then it has no valid generation at all.
    #[test]
    fn a_new_store_survives_a_copy() {
        for saved in [None, Some(SavedId([9; 16]))] {
            let first = sha256(1, 1, 10);
            let mut vm = Vm::new(first.clone(), false);
            let copy = vm.files.clone();
            assert_eq!(vm.run(Claim::Continues, &[11], saved), 10);
            vm.files = copy;
            vm.has_to_choose(&first);
            assert_eq!(vm.choose(&first, false).is_ok(), saved.is_none());
            if saved.is_some() {
                vm.choose(&first, true).unwrap();
            }
            assert_eq!(vm.run(Claim::RolledBack(Rollback::ALL), &[], None), 10);
        }
    }

    /// A usual copy only needs the claim, and the next generation is not one that was used before.
    #[test]
    fn a_store_that_was_set_back_gets_a_new_generation() {
        let mut vm = Vm::new(sha256(1, 1, 10), true);
        let copy = vm.files.clone();
        vm.run(Claim::Continues, &[11, 12], None);
        vm.files = copy;
        for claim in [Claim::Continues, Claim::Unknown, Claim::DiscardsSaved] {
            assert!(vm.start(claim).is_err(), "{claim:?}");
        }
        let started = vm.start(Claim::RolledBack(Rollback::ALL)).unwrap();
        assert!(started.problems().mismatch);
        let expected = Some(sha256(1, 4, 10));
        assert_eq!(started.record().contents().generations.variables, expected);
        drop(started);

        // After it was killed, the guest has written more than the record knows.
        vm.files.valid.push(sha256(1, 5, 15));
        vm.files.valid.push(sha256(1, 6, 16));
        let started = vm.start(Claim::Continues).unwrap();
        assert!(started.problems().unverified && !started.problems().mismatch);
        let expected = Some(sha256(1, 7, 16));
        assert_eq!(started.record().contents().generations.variables, expected);
    }

    /// The store and the record were created again (10.4), and then somebody uses the store from before.
    /// The numbers make no difference.
    #[test]
    fn a_store_from_before_new_numbers_is_refused() {
        for (before, after) in [(1 << 40, 1), (3, 7), (1, 1)] {
            for is_killed in [false, true] {
                let old = sha256(before, 9, 10);
                let first = Generation {
                    store: OTHER_STORE,
                    ..sha256(after, 1, 10)
                };
                let mut vm = Vm::new(first, true);
                assert_eq!(vm.record().contents().owner.number, after);
                vm.run(Claim::Continues, &[11], None);
                if is_killed {
                    drop(vm.start(Claim::Continues).unwrap());
                }
                let new_files = vm.files.clone();
                vm.files = Model::new(STORE);
                vm.files.valid.push(old.clone());
                let everything = Claim::RolledBack(Rollback::ALL);
                let record = vm.record();
                let refusal = Refusal::OtherStore(Box::new(OtherStore {
                    kind: StoreKind::Variables,
                    recorded: record.contents().generations.variables.clone().unwrap(),
                    found: old.clone(),
                    prepared: Vec::new(),
                    owner: after,
                }));
                for claim in [Claim::Continues, Claim::Unknown, everything] {
                    assert_eq!(vm.start(claim).unwrap_err(), refusal.to_string());
                }
                // Somebody who knows what they do can use it, but only with a number that the record
                // allows.
                let result = vm.choose(&old, false);
                if before > after {
                    let refused = matches!(
                        &result,
                        Err(OwnershipError::Refused(Refusal::ForeignGeneration { generation, .. }))
                            if *generation == old
                    );
                    assert!(refused, "{result:?}");
                    continue;
                }
                result.unwrap();
                let started = vm.start(everything).unwrap();
                let next = if before == after { 10 } else { 1 };
                let expected = Some(sha256(after, next, 10));
                assert_eq!(started.record().contents().generations.variables, expected);
                drop(started);
                // Now the other one is wrong.
                vm.files = new_files;
                assert!(vm.start(everything).is_err());
            }
        }
    }

    /// Two VMs have the same number of the owner, so only the store can tell them apart. After a VM was
    /// killed, newer variables are usually its own.
    #[test]
    fn the_store_of_another_vm_is_refused() {
        let everything = Claim::RolledBack(Rollback::ALL);
        for claim in [Claim::Continues, Claim::Unknown, everything] {
            let mut vm = Vm::new(sha256(1, 1, 10), true);
            let first = Generation {
                store: OTHER_STORE,
                ..sha256(1, 1, 20)
            };
            let mut other = Vm::new(first, true);
            other.run(Claim::Continues, &[21, 22], None);
            drop(vm.start(Claim::Continues).unwrap());
            let before = vm.record();
            vm.files = other.files.clone();
            let result = vm.start(claim);
            assert!(
                result.is_err_and(|text| text.contains("this is not the store of the VM")),
                "{claim:?}"
            );
            assert_eq!(vm.record(), before);
        }
    }

    /// Somebody chooses older variables, but does not set the store back.
    #[test]
    fn only_the_chosen_variables_are_used() {
        for is_killed in [false, true] {
            for claim in [Claim::Continues, Claim::RolledBack(Rollback::ALL)] {
                let first = sha256(1, 1, 10);
                let mut vm = Vm::new(first.clone(), true);
                vm.run(Claim::Continues, &[11], None);
                if is_killed {
                    drop(vm.start(Claim::Continues).unwrap());
                }
                vm.choose(&first, false).unwrap();
                let result = vm.start(claim);
                assert!(
                    result.is_err_and(|text| text.contains("that somebody has chosen")),
                    "{is_killed} {claim:?}"
                );
                // The other ones can still be chosen.
                let newest = vm.files.valid.last().unwrap().clone();
                vm.choose(&newest, false).unwrap();
                assert_eq!(vm.run(claim, &[], None), 11);
            }
        }
    }

    /// A choice counts until the VM has started, and not longer.
    #[test]
    fn a_choice_ends_when_the_vm_starts() {
        let mut vm = Vm::new(sha256(1, 1, 10), true);
        let choice = {
            let record = vm.record();
            vm.files.prepare(record.contents(), Some(77)).unwrap()
        };
        vm.choose(&choice, false).unwrap();
        let chosen = vm.record();
        assert!(chosen.contents().variables_chosen);

        // Nothing has run, so everything is as before.
        let files = vm.files.clone();
        let started = vm.start(Claim::Continues).unwrap();
        // Not the chosen one itself, but one with the same content.
        let used = started.record().contents().generations.variables.clone();
        assert_eq!(used, Some(sha256(1, 3, 77)));
        assert!(!started.record().contents().variables_chosen);
        assert!(!vm.record().contents().variables_chosen);
        undo(&vm.directory.store(), started).unwrap();
        assert_eq!(vm.record().contents(), chosen.contents());
        vm.files = files;

        // After it was killed, newer variables are usually its own again.
        let started = vm.start(Claim::Continues).unwrap();
        drop(started);
        let used = vm.record().contents().generations.variables.clone();
        vm.files.change(&used.unwrap(), 78);
        assert_eq!(vm.run(Claim::Continues, &[], None), 78);
        assert!(!vm.record().contents().variables_chosen);

        // Something else than a start has written the record while the VM was running.
        let started = vm.start(Claim::Continues).unwrap();
        let store = vm.directory.store();
        let old = vm.record();
        let contents = Contents {
            variables_chosen: true,
            ..old.contents().clone()
        };
        let last = contents.generations.clone();
        let new = Record::new(contents).unwrap();
        store.replace(Some(old.revision()), &new).unwrap();
        finish(&store, started, &last, None).unwrap();
        assert!(!vm.record().contents().variables_chosen);
    }

    /// Whatever happens to the record between the first and the last step, the VM does not start.
    #[test]
    fn a_record_that_changes_after_it_was_read_prevents_the_start() {
        for change_at in 0..4 {
            for same_contents in [true, false] {
                let first = sha256(1, 1, 10);
                let vm = Vm::new(first.clone(), true);
                let store = vm.directory.store();
                let change = |step| {
                    if step != change_at {
                        return;
                    }
                    let old = store.read().unwrap().unwrap();
                    let mut contents = old.contents().clone();
                    if !same_contents {
                        contents.rollback = Some(Rollback::ALL);
                    }
                    let new = Record::new(contents).unwrap();
                    store.replace(Some(old.revision()), &new).unwrap();
                };
                let current = read(&store, store.lock().unwrap()).unwrap();
                change(0);
                let record = current.record().unwrap().contents().clone();
                let (found, variables) = vm.files.open(&record).unwrap();
                change(1);
                let request = request(Claim::Continues, found, Some(variables));
                let mut prepared = current.prepare(&request).unwrap();
                change(2);
                prepared.set_variables(first).unwrap();
                change(3);
                let before = store.read().unwrap();
                let result = prepared.begin(&store);
                assert!(
                    matches!(result, Err(OwnershipError::Conflict)),
                    "{result:?}"
                );
                assert_eq!(store.read().unwrap(), before);
                assert!(store.lock().is_ok());
            }
        }
    }

    /// The answer of the other process is not trusted.
    #[test]
    fn only_the_right_variables_can_be_used() {
        let recorded = sha256(3, 7, 1);
        for (found, right, wrong) in [
            // As it is.
            (
                sha256(3, 7, 1),
                sha256(3, 7, 1),
                vec![sha256(3, 7, 2), sha256(3, 6, 1), sha256(3, 8, 1)],
            ),
            // A new one, after the store.
            (
                sha256(3, 9, 1),
                sha256(3, 10, 1),
                vec![
                    sha256(3, 9, 1),
                    sha256(3, 8, 1),
                    sha256(2, 10, 1),
                    sha256(4, 10, 1),
                    Generation {
                        store: OTHER_STORE,
                        ..sha256(3, 10, 1)
                    },
                ],
            ),
            // A new one, after the record.
            (
                sha256(3, 5, 1),
                sha256(3, 8, 1),
                vec![sha256(3, 5, 1), sha256(3, 6, 1), sha256(3, 7, 3)],
            ),
        ] {
            let vm = Vm::new(recorded.clone(), true);
            let store = vm.directory.store();
            let contents = Contents {
                usage: Usage::InUse,
                ..vm.record().contents().clone()
            };
            let record = Record::new(contents).unwrap();
            let old = vm.record().revision();
            store.replace(Some(old), &record).unwrap();
            let request = request(
                Claim::RolledBack(Rollback::ALL),
                Some(found),
                Some(VariableStore::default()),
            );
            let prepare = || prepare(&store, store.lock().unwrap(), &request).unwrap();
            for wrong in wrong {
                let mut prepared = prepare();
                let result = prepared.set_variables(wrong.clone());
                assert_eq!(result, Err(Refusal::WrongVariables(wrong.clone())));
                let result = prepared.begin(&store);
                let refused = matches!(
                    result,
                    Err(OwnershipError::Refused(Refusal::VariablesNotPrepared))
                );
                assert!(refused, "{wrong}: {result:?}");
            }
            assert_eq!(vm.record(), record);
            let mut prepared = prepare();
            prepared.set_variables(right.clone()).unwrap();
            // Only once.
            assert!(prepared.set_variables(right.clone()).is_err());
            let started = prepared.begin(&store).unwrap();
            assert_eq!(
                started.record().contents().generations.variables,
                Some(right)
            );
            assert_eq!(&vm.record(), started.record());
            // Nothing has run, so everything is as before.
            undo(&store, started).unwrap();
            assert_eq!(vm.record().contents(), record.contents());
        }

        // A VM of today has nothing to prepare.
        let vm = Vm::new(recorded.clone(), true);
        let store = vm.directory.store();
        let request = request(Claim::Continues, Some(recorded.clone()), None);
        let mut prepared = prepare(&store, store.lock().unwrap(), &request).unwrap();
        assert!(prepared.set_variables(recorded).is_err());
        assert!(prepared.begin(&store).is_ok());
    }

    /// The new store of a restore is not the one of the record or of the saved data, whatever the other
    /// process says.
    #[test]
    fn a_new_store_has_a_new_id() {
        let vm = Vm::new(sha256(3, 7, 1), true);
        // The store was already created again after the save.
        let saved = Generation {
            store: StoreId::from_bytes([0x79; 16]),
            ..sha256(3, 5, 1)
        };
        let store = vm.directory.store();
        let request = StartRequest {
            restored: Some(RestoredFrom {
                id: SavedId([1; 16]),
                keeps_generation_id: false,
            }),
            ..request(
                Claim::RolledBack(Rollback::ALL),
                None,
                Some(VariableStore::empty().with_saved(saved.clone())),
            )
        };
        let mut prepared = prepare(&store, store.lock().unwrap(), &request).unwrap();
        let owner = prepared.start().contents.owner.number;
        let same_store = sha256(owner, 8, 1);
        let new_store = Generation {
            store: OTHER_STORE,
            ..same_store.clone()
        };
        let as_saved = Generation {
            store: saved.store,
            ..same_store.clone()
        };
        for wrong in [same_store, as_saved] {
            let result = prepared.set_variables(wrong.clone());
            assert_eq!(result, Err(Refusal::WrongVariables(wrong)));
        }
        prepared.set_variables(new_store.clone()).unwrap();
        let started = prepared.begin(&store).unwrap();
        let variables = &started.record().contents().generations.variables;
        assert_eq!(variables.as_ref(), Some(&new_store));
    }

    #[test]
    fn a_choice_only_changes_the_variables_and_the_saved_data() {
        let id = SavedId([9; 16]);
        let to = sha256(OWNER, 1, 1);
        for usage in [Usage::Stopped, Usage::InUse] {
            for variables in [None, Some(generation(OWNER, 9, b"x"))] {
                for saved_state in [None, Some(id)] {
                    if usage == Usage::InUse && saved_state.is_some() {
                        continue;
                    }
                    let before = Contents {
                        owner: Owner {
                            host: host("here"),
                            number: OWNER,
                        },
                        generations: Generations {
                            variables: variables.clone(),
                            tpm: Some(generation(2, 2, b"tpm")),
                        },
                        variables_chosen: false,
                        usage,
                        generation_id: OLD_ID,
                        rollback: Rollback::new(true, false, false),
                        saved_state,
                    };
                    for discards_saved in [false, true] {
                        let directory = TestDirectory::new();
                        let store = directory.store();
                        let record = Record::new(before.clone()).unwrap();
                        store.replace(None, &record).unwrap();
                        let choice = VariablesChoice {
                            host: host("here"),
                            revision: record.revision(),
                            to: to.clone(),
                            discards_saved,
                        };
                        let result = choose_variables(&store, store.lock().unwrap(), &choice);
                        let after = store.read().unwrap().unwrap();
                        assert!(store.lock().is_ok());
                        if saved_state.is_some() && !discards_saved {
                            let refused = matches!(
                                result,
                                Err(OwnershipError::Refused(Refusal::HasSavedState(found)))
                                    if found == id
                            );
                            assert!(refused, "{result:?}");
                            assert_eq!(after, record);
                            continue;
                        }
                        assert_eq!(result.unwrap(), after);
                        assert_ne!(after.revision(), record.revision());
                        let mut expected = before.clone();
                        expected.generations.variables = Some(to.clone());
                        expected.variables_chosen = true;
                        expected.saved_state = None;
                        assert_eq!(after.contents(), &expected);
                    }
                }
            }
        }
    }

    #[test]
    fn a_choice_is_refused_if_the_record_is_not_the_one_that_was_seen() {
        let to = sha256(OWNER, 2, 1);
        let vm = Vm::new(sha256(OWNER, 1, 1), true);
        let store = vm.directory.store();
        let record = vm.record();
        let good = VariablesChoice {
            host: host("here"),
            revision: record.revision(),
            to,
            discards_saved: true,
        };
        let choose = |choice: &VariablesChoice| {
            choose_variables(&store, store.lock().unwrap(), choice).map_err(|e| match e {
                OwnershipError::Refused(refusal) => Some(refusal),
                OwnershipError::Conflict => None,
                e => panic!("{e:?}"),
            })
        };
        let elsewhere = VariablesChoice {
            host: host("elsewhere"),
            ..good.clone()
        };
        let owner = record.contents().owner.clone();
        assert_eq!(choose(&elsewhere), Err(Some(Refusal::NotOwner(owner))));
        let later = VariablesChoice {
            to: sha256(OWNER + 1, 1, 1),
            ..good.clone()
        };
        let foreign = Refusal::ForeignGeneration {
            kind: StoreKind::Variables,
            generation: later.to.clone(),
            owner: OWNER,
        };
        assert_eq!(choose(&later), Err(Some(foreign)));
        assert_eq!(vm.record(), record);

        // The lock of another VM says nothing about this one.
        let other = TestDirectory::new();
        let result = choose_variables(&store, other.store().lock().unwrap(), &good);
        assert!(matches!(result, Err(OwnershipError::WrongLock)));
        assert_eq!(vm.record(), record);

        // It ran in between, with the same variables at the end.
        let same = Record::new(record.contents().clone()).unwrap();
        store.replace(Some(record.revision()), &same).unwrap();
        assert_eq!(choose(&good), Err(None));
        assert_eq!(vm.record(), same);

        // It was saved in between. Whoever has seen an older record has not seen these saved data, and
        // is told to look again instead of how to give them up.
        let mut contents = same.contents().clone();
        contents.saved_state = Some(SavedId([1; 16]));
        let saved = Record::new(contents).unwrap();
        store.replace(Some(same.revision()), &saved).unwrap();
        let keeps_saved = VariablesChoice {
            discards_saved: false,
            ..good.clone()
        };
        assert_eq!(choose(&keeps_saved), Err(None));
        assert_eq!(vm.record(), saved);

        let nothing = TestDirectory::new().store();
        let result = choose_variables(&nothing, nothing.lock().unwrap(), &good);
        assert!(matches!(
            result,
            Err(OwnershipError::Refused(Refusal::NoRecord))
        ));
    }

    /// A VM that runs, whose last variables are `recorded`, with a store that can fail.
    fn running(directory: &TestDirectory, recorded: &Generation) -> (Script, Started) {
        let contents = Contents::of_new_vm(host("here"), OLD_ID, Some(recorded.clone()));
        let store = Script::new(Some(contents), &[]);
        let variables = Some(VariableStore::default());
        let request = request(Claim::Continues, Some(recorded.clone()), variables);
        let lock = directory.store().lock().unwrap();
        let mut prepared = prepare(&store, lock, &request).unwrap();
        prepared.set_variables(recorded.clone()).unwrap();
        let started = prepared.begin(&store).unwrap();
        (store, started)
    }

    /// Whoever keeps the variables has failed, and another process has opened the store.
    #[test]
    fn a_reset_only_changes_the_variables_of_the_record() {
        use Event::*;
        let directory = TestDirectory::new();
        let recorded = sha256(1, 1, 1);
        let found = sha256(1, 4, 9);
        let new = sha256(1, 5, 9);
        // As many as `start::ATTEMPTS`.
        let mut last_attempt = [Registers; 100];
        last_attempt[99] = Vanishes;
        for (events, error) in [
            (&[][..], ""),
            (&[UnknownBefore], ""),
            (&[UnknownAfter], ""),
            // That changes nothing for this VM, and stays.
            (&[Registers], ""),
            (&[UnknownThenRegisters], ""),
            (&[Fails], "store"),
            (&[UnknownBefore; 3], "unknown"),
            (&[UnknownAfter; 3], "unknown"),
            (&[GivesAway], "conflict"),
            (&[ChangesHost], "conflict"),
            (&[ChangesNumber], "conflict"),
            (&[Vanishes], "refused"),
            (&last_attempt[..], "refused"),
            (&[UnknownBefore, GivesAway], "conflict"),
        ] {
            let (store, mut started) = running(&directory, &recorded);
            let before = store.contents().unwrap();
            let variables = VariableStore::default();
            let reopened = started.reopen_variables(Some(found.clone()), variables);
            let reopened = reopened.unwrap();
            assert!(reopened.is_new());
            assert!(!started.has_new_variables());
            store.then(events);
            let result = started.renew_variables(&store, reopened, new.clone());
            let name = match &result {
                Ok(()) => "",
                Err(OwnershipError::Store(_)) => "store",
                Err(OwnershipError::Conflict) => "conflict",
                Err(OwnershipError::Unknown(_)) => "unknown",
                Err(OwnershipError::Refused(_) | OwnershipError::WrongLock) => "refused",
            };
            assert_eq!(name, error, "{events:?}");
            // Also if nobody knows whether it was written.
            assert!(started.has_new_variables());
            if result.is_ok() {
                let after = store.contents().unwrap();
                let mut expected = before;
                expected.generations.variables = Some(new.clone());
                if events.contains(&Registers) || events.contains(&UnknownThenRegisters) {
                    expected.rollback = after.rollback;
                    assert!(after.rollback.is_some());
                }
                assert_eq!(after, expected, "{events:?}");
                assert_eq!(started.record().contents(), &after);
                // The end compares with these.
                let end = |variables: &Generation| Generations {
                    variables: Some(variables.clone()),
                    tpm: None,
                };
                let refused = finish(&store, started, &end(&found), None).unwrap_err();
                let is_older = matches!(
                    refused.error,
                    OwnershipError::Refused(Refusal::RolledBackAtEnd)
                );
                assert!(is_older, "{refused:?}");
            }
        }

        // The same variables again.
        let (store, mut started) = running(&directory, &recorded);
        let before = store.contents();
        let variables = VariableStore::default();
        let reopened = started.reopen_variables(Some(recorded.clone()), variables);
        let reopened = reopened.unwrap();
        assert!(!reopened.is_new());
        started.renew_variables(&store, reopened, recorded).unwrap();
        assert!(!started.has_new_variables());
        assert_eq!(store.contents(), before);
        // It can still be undone.
        undo(&store, started).unwrap();
        assert_eq!(store.contents().unwrap().usage, Usage::Stopped);
    }

    /// After whatever shows that somebody else has used the VM or its record.
    #[test]
    fn a_reset_is_refused_if_the_record_is_not_the_one_of_this_vm() {
        let directory = TestDirectory::new();
        let recorded = sha256(1, 1, 1);
        let new = sha256(1, 2, 1);
        type Change = fn(&mut Contents);
        let changes: [Change; 5] = [
            |contents| contents.owner.host = host("elsewhere"),
            |contents| contents.owner.number += 1,
            |contents| contents.usage = Usage::Stopped,
            |contents| contents.generations.variables = Some(sha256(1, 1, 2)),
            |contents| contents.variables_chosen = true,
        ];
        for (index, change) in changes.into_iter().enumerate() {
            let (store, mut started) = running(&directory, &recorded);
            store.change(change);
            let before = store.contents();
            // Also if the variables stay the same.
            for (found, used) in [(&recorded, &recorded), (&new, &sha256(1, 3, 1))] {
                let variables = VariableStore::default();
                let reopened = started.reopen_variables(Some(found.clone()), variables);
                let result = started.renew_variables(&store, reopened.unwrap(), used.clone());
                assert!(matches!(result, Err(OwnershipError::Conflict)), "{index}");
                assert_eq!(store.contents(), before, "{index}");
            }
        }

        // It was removed.
        let vm = Vm::new(recorded.clone(), true);
        let store = vm.directory.store();
        let variables = Some(VariableStore::default());
        let request = request(Claim::Continues, Some(recorded.clone()), variables);
        let mut prepared = prepare(&store, store.lock().unwrap(), &request).unwrap();
        prepared.set_variables(recorded.clone()).unwrap();
        let mut started = prepared.begin(&store).unwrap();
        let found = Some(sha256(1, 2, 1));
        let reopened = started.reopen_variables(found, VariableStore::default());
        std::fs::remove_file(vm.directory.0.join("record")).unwrap();
        let result = started.renew_variables(&store, reopened.unwrap(), sha256(1, 3, 1));
        assert!(result.unwrap_err().is_removed());

        // With the lock of another VM.
        let other = TestDirectory::new();
        let (_, mut started) = running(&other, &recorded);
        let reopened = started.reopen_variables(Some(recorded.clone()), VariableStore::default());
        let vm = Vm::new(recorded.clone(), true);
        let store = vm.directory.store();
        let result = started.renew_variables(&store, reopened.unwrap(), recorded);
        assert!(matches!(result, Err(OwnershipError::WrongLock)));
    }

    /// Neither the store nor the other process can give the VM variables that are not its last ones.
    #[test]
    fn a_reset_only_accepts_the_last_variables() {
        let directory = TestDirectory::new();
        let recorded = sha256(3, 7, 1);
        let elsewhere = |sequence| Generation {
            store: OTHER_STORE,
            ..sha256(3, sequence, 1)
        };
        let (store, mut started) = running(&directory, &recorded);
        let before = store.contents();
        for (found, reason) in [
            (None, Reason::NoVariables),
            (Some(sha256(3, 6, 1)), Reason::Problems),
            (Some(sha256(3, 7, 2)), Reason::Problems),
            (Some(sha256(4, 1, 1)), Reason::Foreign),
            (Some(elsewhere(9)), Reason::OtherStore),
        ] {
            let refused = started.reopen_variables(found.clone(), VariableStore::default());
            let (refusal, request) = *refused.unwrap_err();
            assert_eq!(super::reason(&refusal), reason, "{found:?}");
            assert_eq!(request.found.variables, found);
        }
        for (found, wrong) in [
            (recorded.clone(), vec![sha256(3, 8, 1), sha256(3, 7, 2)]),
            (
                sha256(3, 9, 1),
                vec![
                    sha256(3, 9, 1),
                    sha256(3, 8, 1),
                    sha256(4, 1, 1),
                    sha256(2, 10, 1),
                    elsewhere(10),
                ],
            ),
        ] {
            for wrong in wrong {
                let variables = VariableStore::default();
                let reopened = started.reopen_variables(Some(found.clone()), variables);
                let result = started.renew_variables(&store, reopened.unwrap(), wrong.clone());
                let is_wrong = matches!(
                    &result,
                    Err(OwnershipError::Refused(Refusal::WrongVariables(w))) if *w == wrong
                );
                assert!(is_wrong, "{wrong}: {result:?}");
            }
        }
        assert_eq!(store.contents(), before);
        assert!(!started.has_new_variables());
    }

    #[test]
    fn a_choice_finds_out_whether_it_was_written() {
        use Event::*;
        let directory = TestDirectory::new();
        let contents = Contents::of_new_vm(host("here"), OLD_ID, Some(sha256(1, 1, 1)));
        for (events, is_written, is_conflict) in [
            (&[UnknownBefore][..], true, false),
            (&[UnknownAfter], true, false),
            (&[Registers], false, true),
            (&[Fails], false, false),
            (&[UnknownBefore; 3], false, false),
        ] {
            let store = Script::new(Some(contents.clone()), events);
            let choice = VariablesChoice {
                host: host("here"),
                revision: store.read().unwrap().unwrap().revision(),
                to: sha256(1, 2, 2),
                discards_saved: false,
            };
            let lock = directory.store().lock().unwrap();
            let result = choose_variables(&store, lock, &choice);
            assert_eq!(result.is_ok(), is_written, "{events:?}");
            let conflict = matches!(result, Err(OwnershipError::Conflict));
            assert_eq!(conflict, is_conflict, "{events:?}");
            let found = store.contents().unwrap().generations.variables;
            assert_eq!(found == Some(sha256(1, 2, 2)), is_written, "{events:?}");
        }
    }
}
