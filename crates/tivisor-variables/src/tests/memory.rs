//! A directory in memory that knows what is on the disk.
//!
//! After a loss of power, each change of a name since the last successful `sync_names` can be there or
//! not, in every combination. A file that was not synced can be empty, have a part of its data, or
//! have all of them.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::io;
use std::rc::Rc;

use crate::directory::{Files, LoadError, Name};

type Inode = Rc<RefCell<FileState>>;

#[derive(Debug, Clone, Default)]
pub(crate) struct FileState {
    data: Vec<u8>,
    is_synced: bool,
}

/// What one operation changes: names that are removed, and names that lead to a file.
#[derive(Debug, Clone)]
struct Change(Vec<(String, Option<Inode>)>);

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Operation {
    Names,
    Load,
    Create,
    Write,
    Sync,
    Rename,
    Remove,
    SyncNames,
    /// The ownership record is written. That is not a part of the directory.
    Record,
}

/// What happens to the operation with the number of [`Memory::plan`], counted from 0.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Plan {
    Works,
    /// The process ends before the operation with this number.
    StopsAt(usize),
    /// Only this one fails.
    FailsAt(usize, i32),
    /// Just before this one, somebody exchanges the contents of the first and the last file.
    ExchangesAt(usize),
}

/// The names after changes in the memory, which are not on the disk yet.
#[derive(Debug, Default)]
pub(crate) struct Memory {
    now: RefCell<BTreeMap<String, Inode>>,
    disk: RefCell<BTreeMap<String, Inode>>,
    pending: RefCell<Vec<Change>>,
    /// Since the last failed `sync_names`: a later success says nothing about these.
    forgotten: RefCell<Vec<Change>>,
    plan: Cell<Option<Plan>>,
    kept: Cell<Option<&'static str>>,
    /// All operations that were tried.
    log: RefCell<Vec<Operation>>,
    is_released: Cell<bool>,
}

impl Clone for Memory {
    /// A copy of the directory, as it is now and all on the disk.
    fn clone(&self) -> Self {
        Self::of(self.contents())
    }
}

impl Memory {
    pub(crate) fn of(files: impl IntoIterator<Item = (String, Vec<u8>)>) -> Self {
        let names: BTreeMap<_, _> = files
            .into_iter()
            .map(|(name, data)| {
                let is_synced = true;
                (name, Rc::new(RefCell::new(FileState { data, is_synced })))
            })
            .collect();
        Self {
            now: RefCell::new(names.clone()),
            disk: RefCell::new(names),
            ..Self::default()
        }
    }

    pub(crate) fn planned(self, plan: Plan) -> Self {
        self.set_plan(plan);
        self
    }

    /// From now on, the operations are counted from 0.
    pub(crate) fn set_plan(&self, plan: Plan) {
        self.plan.set(Some(plan));
        self.log.borrow_mut().clear();
    }

    /// Whether another process can use the store.
    pub(crate) fn is_released(&self) -> bool {
        self.is_released.get()
    }

    /// Files with this end stay.
    pub(crate) fn forbid_removing(&self, end: &'static str) {
        self.kept.set(Some(end));
    }

    /// The names and data that a process sees now.
    pub(crate) fn contents(&self) -> BTreeMap<String, Vec<u8>> {
        let data = |inode: &Inode| inode.borrow().data.clone();
        let now = self.now.borrow();
        now.iter()
            .map(|(n, inode)| (n.clone(), data(inode)))
            .collect()
    }

    /// Somebody else writes a file.
    pub(crate) fn add(&self, name: &str, data: &[u8]) {
        let state = FileState {
            data: data.into(),
            is_synced: true,
        };
        let inode = Rc::new(RefCell::new(state));
        self.now.borrow_mut().insert(name.into(), inode);
    }

    pub(crate) fn names(&self) -> Vec<String> {
        self.now.borrow().keys().cloned().collect()
    }

    pub(crate) fn log(&self) -> Vec<Operation> {
        self.log.borrow().clone()
    }

    /// Everything that the disk can have after a loss of power.
    pub(crate) fn after_power_loss(&self) -> Vec<BTreeMap<String, Vec<u8>>> {
        let forgotten = self.forgotten.borrow();
        let pending = self.pending.borrow();
        let changes: Vec<_> = forgotten.iter().chain(&*pending).collect();
        assert!(changes.len() < 12, "too many combinations");
        let mut all = Vec::new();
        for chosen in 0..1_u32 << changes.len() {
            let mut names = self.disk.borrow().clone();
            for (i, Change(change)) in changes.iter().enumerate() {
                if chosen & 1 << i == 0 {
                    continue;
                }
                for (name, inode) in change {
                    match inode {
                        Some(inode) => names.insert(name.clone(), inode.clone()),
                        None => names.remove(name),
                    };
                }
            }
            let len = |inode: &Inode| inode.borrow().data.len();
            for state in 0..3 {
                let of_state = |inode: &Inode| match (inode.borrow().is_synced, state) {
                    (true, _) | (_, 0) => inode.borrow().data.clone(),
                    (_, 1) => inode.borrow().data[..len(inode) / 2].to_vec(),
                    _ => Vec::new(),
                };
                let files = names.iter().map(|(n, inode)| (n.clone(), of_state(inode)));
                let files: BTreeMap<_, _> = files.collect();
                if !all.contains(&files) {
                    all.push(files);
                }
            }
        }
        all
    }

    /// Has to be called before the record changes.
    pub(crate) fn before_record(&self) -> io::Result<()> {
        self.step(Operation::Record)
    }

    fn step(&self, operation: Operation) -> io::Result<()> {
        let number = self.log.borrow().len();
        self.log.borrow_mut().push(operation);
        match self.plan.get() {
            Some(Plan::StopsAt(at)) if number >= at => Err(io::Error::other("the process ended")),
            Some(Plan::FailsAt(at, error)) if number == at => {
                Err(io::Error::from_raw_os_error(error))
            }
            Some(Plan::ExchangesAt(at)) if number == at => {
                let now = self.now.borrow();
                let mut files = now.values();
                let (first, last) = (files.next().unwrap(), files.next_back().unwrap());
                first.swap(last);
                Ok(())
            }
            _ => Ok(()),
        }
    }

    fn change(&self, change: Vec<(String, Option<Inode>)>) {
        let mut now = self.now.borrow_mut();
        for (name, inode) in &change {
            match inode {
                Some(inode) => now.insert(name.clone(), inode.clone()),
                None => now.remove(name),
            };
        }
        self.pending.borrow_mut().push(Change(change));
    }

    fn find(&self, name: Name) -> io::Result<Inode> {
        let now = self.now.borrow();
        let inode = now.get(&name.to_string()).cloned();
        inode.ok_or_else(|| io::Error::from_raw_os_error(libc::ENOENT))
    }
}

impl Files for Memory {
    type File = Inode;

    fn names(&self, _: usize) -> io::Result<Vec<Vec<u8>>> {
        self.step(Operation::Names)?;
        Ok(self.names().into_iter().map(String::into_bytes).collect())
    }

    fn load(&self, name: Name) -> Result<Vec<u8>, LoadError> {
        self.step(Operation::Load)?;
        Ok(self.find(name)?.borrow().data.clone())
    }

    fn create(&self) -> io::Result<Inode> {
        self.step(Operation::Create)?;
        if self.find(Name::Writing).is_ok() {
            return Err(io::Error::from_raw_os_error(libc::EEXIST));
        }
        let inode = Inode::default();
        self.change(vec![(Name::Writing.to_string(), Some(inode.clone()))]);
        Ok(inode)
    }

    fn write(&self, file: &Inode, data: &[u8]) -> io::Result<()> {
        // A failed write leaves a part.
        file.borrow_mut().data = data[..data.len() / 3].to_vec();
        self.step(Operation::Write)?;
        file.borrow_mut().data = data.to_vec();
        Ok(())
    }

    fn sync(&self, file: &Inode) -> io::Result<()> {
        self.step(Operation::Sync)?;
        file.borrow_mut().is_synced = true;
        Ok(())
    }

    fn rename(&self, from: Name, to: Name) -> io::Result<()> {
        self.step(Operation::Rename)?;
        let inode = self.find(from)?;
        if self.find(to).is_ok() {
            return Err(io::Error::from_raw_os_error(libc::EEXIST));
        }
        self.change(vec![
            (from.to_string(), None),
            (to.to_string(), Some(inode)),
        ]);
        Ok(())
    }

    fn remove(&self, name: Name) -> io::Result<()> {
        self.step(Operation::Remove)?;
        if self
            .kept
            .get()
            .is_some_and(|end| name.to_string().ends_with(end))
        {
            return Err(io::Error::from_raw_os_error(libc::EPERM));
        }
        self.find(name)?;
        self.change(vec![(name.to_string(), None)]);
        Ok(())
    }

    fn sync_names(&self) -> io::Result<()> {
        let pending = self.pending.take();
        if let Err(e) = self.step(Operation::SyncNames) {
            self.forgotten.borrow_mut().extend(pending);
            return Err(e);
        }
        let mut disk = self.disk.borrow_mut();
        for Change(change) in pending {
            for (name, inode) in change {
                match inode {
                    Some(inode) => disk.insert(name, inode),
                    None => disk.remove(&name),
                };
            }
        }
        Ok(())
    }
    fn release(&self) {
        self.is_released.set(true);
    }
}

/// So that a test can look at the files that a store uses.
impl<F: Files> Files for Rc<F> {
    type File = F::File;

    fn release(&self) {
        F::release(self);
    }

    fn names(&self, max: usize) -> io::Result<Vec<Vec<u8>>> {
        F::names(self, max)
    }
    fn load(&self, name: Name) -> Result<Vec<u8>, LoadError> {
        F::load(self, name)
    }
    fn create(&self) -> io::Result<F::File> {
        F::create(self)
    }
    fn write(&self, file: &F::File, data: &[u8]) -> io::Result<()> {
        F::write(self, file, data)
    }
    fn sync(&self, file: &F::File) -> io::Result<()> {
        F::sync(self, file)
    }
    fn rename(&self, from: Name, to: Name) -> io::Result<()> {
        F::rename(self, from, to)
    }
    fn remove(&self, name: Name) -> io::Result<()> {
        F::remove(self, name)
    }
    fn sync_names(&self) -> io::Result<()> {
        F::sync_names(self)
    }
}
