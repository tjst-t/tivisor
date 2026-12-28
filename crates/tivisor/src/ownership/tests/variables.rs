//! VMs that keep their UEFI variables: 6.3 to 6.5, 7.6 and 10.3 in
//! `docs/spec/03-firmware-boot/06-variable-service.md`.

use super::*;

const OLD_ID: [u8; 16] = [1; 16];
const NEW_ID: [u8; 16] = [2; 16];
const OWNER: u64 = 5;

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
    /// `rolled-back` is enough (6.5).
    is_rollback: bool,
    /// The VM can use it as it is.
    is_usable: bool,
}

fn rows() -> Vec<Row> {
    let g = |owner, sequence| Some(generation(owner, sequence, b"hash"));
    let other = |owner| Some(generation(owner, 7, b"other"));
    let row = |name, recorded, found, stopped, in_use, rest: &str| Row {
        name,
        recorded,
        found,
        differs: [stopped, in_use],
        is_foreign: rest == "foreign",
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
        row("appeared", None, g(5, 1), true, false, ""),
        row("older", g(5, 7), g(5, 6), true, true, "rollback"),
        row("other content", g(5, 7), other(5), true, true, "rollback"),
        row("older of former", g(5, 7), g(4, 9), true, true, ""),
        row("older, both of former", g(4, 7), g(4, 6), true, true, ""),
        row("other content of former", g(4, 7), other(4), true, true, ""),
        row("written by former", g(4, 7), g(4, 8), true, true, "foreign"),
        row("appeared of former", None, g(4, 8), true, true, "foreign"),
        row("of next", g(5, 7), g(6, 1), true, true, "foreign"),
    ]
}

/// The variables in the saved data of a restore.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Saved {
    None,
    LikeStore,
    Different,
}

/// What [`decide`] can say, without the details.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Reason {
    Foreign,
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
        Refusal::ForeignGeneration(_) => Reason::Foreign,
        Refusal::CannotDiscard => Reason::CannotDiscard,
        Refusal::NoVariables => Reason::NoVariables,
        Refusal::OtherVariables => Reason::OtherVariables,
        Refusal::ChooseVariables { .. } => Reason::Choose,
        Refusal::HasSavedState(_) => Reason::HasSavedState,
        Refusal::NotLastState { .. } => Reason::NotLastState,
        Refusal::UnknownDisks => Reason::UnknownDisks,
        Refusal::Problems(_) => Reason::Problems,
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
        add(Reason::NoVariables, is_missing && !creates);
        // 7.3: what a restore needs.
        match self.restored {
            Some(Saved::None) => add(Reason::OtherVariables, true),
            Some(Saved::Different) => add(Reason::OtherVariables, !variables_too),
            Some(Saved::LikeStore) | None => {}
        }
        // 6.5: what the claim accepts, and what it does not.
        let is_run = self.restored.is_none();
        let is_replaced = is_missing && creates;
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

    fn check(&self) {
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
        match (self.restored, &row.found) {
            (Some(Saved::LikeStore), Some(found)) => store = store.with_saved(found.clone()),
            (Some(Saved::LikeStore | Saved::Different), _) => {
                store = store.with_saved(generation(3, 3, b"saved"));
            }
            (Some(Saved::None) | None, _) => {}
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
                match refusal {
                    Refusal::Problems(report) => assert_eq!(report.problems, problems, "{self:?}"),
                    Refusal::ChooseVariables {
                        recorded,
                        found,
                        prepared,
                    } => {
                        assert_eq!((&recorded, &found), (&row.recorded, &row.found));
                        assert_eq!(prepared.contains(&unused), self.has_unused);
                    }
                    _ => {}
                }
                return;
            }
            Ok(start) => start,
        };
        assert_eq!(reasons, [], "{self:?}");
        // 4.3 in the document about the record, and 6.5.
        let is_new_id = matches!(self.claim, Some(Claim::RolledBack(_) | Claim::Unknown))
            || self.registered.is_some()
            || problems.mismatch
            || self.restored.is_some();
        let replaces = self.restored.is_some()
            && matches!(self.claim, Some(Claim::RolledBack(r)) if r.variables());
        let expected = Start {
            contents: Contents {
                owner: record.contents().owner.clone(),
                generations: found,
                usage: Usage::InUse,
                generation_id: if is_new_id { NEW_ID } else { OLD_ID },
                rollback: None,
                saved_state: None,
            },
            generation_id_changed: is_new_id,
            problems,
            variables: match row.is_usable && !replaces {
                true => VariablesAtStart::AsFound,
                false => VariablesAtStart::New,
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
            for (is_in_use, last) in [
                (true, None),
                (false, None),
                (false, Some(1)),
                (false, Some(2)),
            ] {
                for restored in [
                    None,
                    Some(Saved::None),
                    Some(Saved::LikeStore),
                    Some(Saved::Different),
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
    // 2 of the 15 rows have no generation in the store.
    assert_eq!(combinations, (15 * 2 + 2) * 2 * 4 * 4 * (7 * 3 + 1) * 4 * 2);
    println!("{combinations} combinations, and the VM starts in {starts}");
    assert!(starts > 100);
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
    assert_eq!(decide(None, &new(None)), Err(Refusal::NoVariables));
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

#[test]
fn the_number_of_prepared_generations_is_limited() {
    let many = |count| vec![generation(1, 1, b"x"); count];
    assert!(VariableStore::new(many(16)).is_some());
    assert!(VariableStore::new(many(17)).is_none());
}

fn sha256(owner: u64, sequence: u64, byte: u8) -> Generation {
    let mut hash = vec![byte; 33];
    hash[0] = 1;
    generation(owner, sequence, &hash)
}

#[test]
fn a_generation_and_a_revision_have_one_text() {
    let known = sha256(0x1a, u64::MAX, 0xcd);
    let text = format!("000000000000001a-ffffffffffffffff:01{}", "cd".repeat(32));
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
    use super::*;

    /// The files of the other process, as far as the record needs them (6.3 and 6.4).
    #[derive(Debug, Clone, Default)]
    struct Files {
        valid: Vec<Generation>,
        prepared: Vec<Generation>,
    }

    impl Files {
        /// The candidate, and what else a start has to know. The error is a refusal of that process.
        fn open(&self, record: &Contents) -> Result<(Option<Generation>, VariableStore), &str> {
            if self.valid.is_empty() && self.prepared.is_empty() {
                return Ok((None, VariableStore::empty()));
            }
            let newest = self.valid.iter().map(|valid| valid.number).max();
            let owners = self.valid.iter().map(|valid| valid.number.owner);
            if owners.max() > Some(record.owner.number) {
                return Err("the number of the owner is too small");
            }
            let recorded = record.generations.variables.as_ref();
            let (named, unused): (Vec<_>, Vec<_>) = self
                .prepared
                .iter()
                .filter(|prepared| Some(prepared.number) > newest)
                .cloned()
                .partition(|prepared| Some(prepared) == recorded);
            let usable = self.valid.iter().filter(|valid| {
                valid.number.owner == record.owner.number || Some(*valid) == recorded
            });
            let candidate = usable.chain(&named).max_by_key(|usable| usable.number);
            if candidate.is_some_and(|candidate| Some(candidate.number) < newest) {
                return Err("the variables are older than the newest ones");
            }
            Ok((candidate.cloned(), VariableStore::new(unused).unwrap()))
        }

        /// A new generation with other content (10.3) or the same (6.5).
        fn prepare(&mut self, record: &Contents, content: u8) -> Generation {
            let owner = record.owner.number;
            let recorded = record.generations.variables.iter();
            let all = self.valid.iter().chain(&self.prepared).chain(recorded);
            let own = all.filter(|generation| generation.number.owner == owner);
            let last = own.map(|generation| generation.number.sequence).max();
            let new = sha256(owner, last.unwrap_or(0) + 1, content);
            let recorded = record.generations.variables.clone();
            self.prepared
                .retain(|prepared| Some(prepared) == recorded.as_ref());
            self.prepared.push(new.clone());
            new
        }

        fn activate(&mut self, used: &Generation) {
            if self.prepared.contains(used) {
                self.valid.push(used.clone());
            }
            self.prepared.clear();
        }
    }

    struct Vm {
        directory: TestDirectory,
        files: Files,
    }

    impl Vm {
        /// `is_used` is false if its first variables were never used.
        fn new(first: Generation, is_used: bool) -> Self {
            let directory = TestDirectory::new();
            let contents = Contents::of_new_vm(host("here"), OLD_ID, Some(first.clone()));
            let record = Record::new(contents).unwrap();
            directory.store().replace(None, &record).unwrap();
            let mut files = Files::default();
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
                    self.files.prepare(&record, content)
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
                last = sha256(last.number.owner, last.number.sequence + 1, content);
                self.files.valid.push(last.clone());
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
            let text = self.start(Claim::RolledBack(Rollback::ALL)).unwrap_err();
            for shown in self.files.valid.iter().last().into_iter().chain([prepared]) {
                assert!(text.contains(&shown.to_string()), "{shown} {text}");
            }
            assert_eq!(self.record(), before);
        }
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
                    vm.files.prepare(record.contents(), 77)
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

    /// The store and the record got new numbers (10.4), and then somebody uses the store from before.
    #[test]
    fn a_store_from_before_new_numbers_is_refused() {
        for (before, after) in [(1 << 40, 1), (3, 7)] {
            let old = sha256(before, 9, 10);
            let mut vm = Vm::new(sha256(after, 1, 10), true);
            assert_eq!(vm.record().contents().owner.number, after);
            vm.run(Claim::Continues, &[11], None);
            vm.files = Files {
                valid: vec![old.clone()],
                prepared: Vec::new(),
            };
            let everything = Claim::RolledBack(Rollback::ALL);
            for claim in [Claim::Continues, Claim::Unknown, everything] {
                assert!(vm.start(claim).is_err(), "{claim:?}");
                // Also without the checks of the other process.
                let request = request(claim, Some(old.clone()), Some(VariableStore::default()));
                let refusal = decide(Some(&vm.record()), &request).unwrap_err();
                match refusal {
                    Refusal::ForeignGeneration(number) => {
                        assert!(before > after);
                        assert_eq!(number, old.number);
                    }
                    Refusal::ChooseVariables {
                        recorded, found, ..
                    } => {
                        assert!(before < after && claim == everything);
                        assert_eq!(recorded, vm.record().contents().generations.variables);
                        assert_eq!(found.as_ref(), Some(&old));
                    }
                    Refusal::Problems(_) => assert!(before < after && claim != everything),
                    other => panic!("{other:?}"),
                }
            }
            // Somebody who knows what they do can use it, but only with a number that the record allows.
            let result = vm.choose(&old, false);
            if before > after {
                let refused = matches!(
                    result,
                    Err(OwnershipError::Refused(Refusal::ForeignGeneration(number)))
                        if number == old.number
                );
                assert!(refused, "{result:?}");
            } else {
                result.unwrap();
                let started = vm.start(everything).unwrap();
                let expected = Some(sha256(after, 1, 10));
                assert_eq!(started.record().contents().generations.variables, expected);
            }
        }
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
                assert_eq!(result, Err(Refusal::WrongVariables(wrong.number)));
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
        let foreign = Refusal::ForeignGeneration(later.to.number);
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
