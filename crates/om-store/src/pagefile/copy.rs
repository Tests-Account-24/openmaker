//! A copy of another server's state, written into this page file and
//! installed as a checkpoint (`docs/server-storage.md` section 7.5, "State,
//! as built"; `docs/server-storage-format.md` section 6.8).
//!
//! The pages of a copy go straight to disk as they arrive, each under a
//! number taken for the copy and held for it ([`Copy::take`],
//! [`Copy::write`]): a state of hundreds of megabytes is not held in
//! memory. Nothing names them until the install, so a crash leaves them
//! free in every map on disk, and a copy dropped gives them back. The
//! install ([`Copy::install`]) flushes them, reads each new root back,
//! commits one unit at the state's entry (the trees' new roots, and the
//! releases of what the old trees no longer keep), checkpoints that
//! version, and clears the other pair of superblock slots, retiring the
//! older checkpoint, from which the log no longer leads to the installed
//! entry.

use std::collections::BTreeSet;
use std::fmt;
use std::sync::Arc;

use super::{
    newest_entry, CheckpointError, Checkpointed, EntryId, PageFile, Purpose, SpaceError, TreeName,
    Version,
};
use crate::page::{Hash, Page, PageFault, PageKind, PageNo, Release, Root};
use crate::sys;

/// The pages a copy sets aside at a time.
const CHUNK: u64 = 16;

/// Why a copy's page was not taken or written, or why its install failed.
#[derive(Debug)]
pub enum CopyError {
    /// No room for another page (the copy is dropped; the store goes on).
    Space(SpaceError),
    /// A write or flush failed. A failed flush, or any failure from the
    /// install's checkpoint on, latches the page file's failure: the store
    /// stops and is opened again, on the old state or the installed one.
    Disk(sys::Error),
    /// A new root did not read back from the file as written.
    Root { tree: TreeName, fault: PageFault },
    /// The install's checkpoint failed or was refused.
    Checkpoint(CheckpointError),
    /// The call breaks a rule of the copy: nothing was changed.
    Refused(String),
}

impl fmt::Display for CopyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CopyError::Space(e) => write!(f, "{e}"),
            CopyError::Disk(e) => write!(f, "{e}"),
            CopyError::Root { tree, fault } => {
                write!(f, "the new root of tree {tree} did not read back: {fault}")
            }
            CopyError::Checkpoint(e) => write!(f, "the install's checkpoint: {e}"),
            CopyError::Refused(why) => write!(f, "refused: {why}"),
        }
    }
}

impl std::error::Error for CopyError {}

/// A copy of a state at an entry past this page file's newest version,
/// being written (module docs).
pub struct Copy {
    file: Arc<PageFile>,
    entry: EntryId,
    /// Pages set aside and not taken yet.
    promised: u64,
    /// Numbers taken for the copy, held from every other use.
    taken: BTreeSet<PageNo>,
    /// Of those, the ones written.
    written: BTreeSet<PageNo>,
    /// Installed: what it took is the new version's.
    installed: bool,
    /// The simulator's planted defect (`consensus::Plant::InstalledPartWay`):
    /// installed with pages taken and not written, which go back free.
    #[cfg(test)]
    part_way: bool,
    /// Planted (`consensus::Plant::CopyPagesKept`): dropped, it keeps the
    /// pages it took held.
    #[cfg(test)]
    pages_kept: bool,
}

impl fmt::Debug for Copy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Copy")
            .field("entry", &self.entry)
            .field("taken", &self.taken.len())
            .field("written", &self.written.len())
            .finish()
    }
}

impl PageFile {
    /// Begins a copy of a state at `entry`, which must be past the newest
    /// version: the page file's versions only move on.
    pub fn begin_copy(self: &Arc<Self>, entry: EntryId) -> Result<Copy, CopyError> {
        {
            let inner = self.lock();
            if inner.failed {
                return Err(CopyError::Space(SpaceError::Failed));
            }
            if entry.index <= newest_entry(&inner) || entry.index <= inner.cutoff() {
                return Err(CopyError::Refused(format!(
                    "a state at entry {}, not past the newest version's ({})",
                    entry.index,
                    newest_entry(&inner)
                )));
            }
        }
        Ok(Copy {
            file: self.clone(),
            entry,
            promised: 0,
            taken: BTreeSet::new(),
            written: BTreeSet::new(),
            installed: false,
            #[cfg(test)]
            part_way: false,
            #[cfg(test)]
            pages_kept: false,
        })
    }
}

impl Copy {
    /// Sets the planted defect of a copy that keeps its pages held.
    #[cfg(test)]
    pub(crate) fn plant_pages_kept(&mut self) {
        self.pages_kept = true;
    }

    /// Sets the planted defect of an install part way.
    #[cfg(test)]
    pub(crate) fn plant_part_way(&mut self) {
        self.part_way = true;
    }

    /// The entry the state is at.
    pub fn entry(&self) -> EntryId {
        self.entry
    }

    /// The pages written so far.
    pub fn written(&self) -> u64 {
        self.written.len() as u64
    }

    /// About the bytes of memory the copy's numbers take: those taken and
    /// those written, by count and size.
    pub fn memory(&self) -> u64 {
        ((self.taken.len() + self.written.len()) * std::mem::size_of::<PageNo>()) as u64
    }

    /// The page file.
    pub fn file(&self) -> &Arc<PageFile> {
        &self.file
    }

    /// Sets aside `pages` more for the copy at once, as an entry's pages
    /// are: refused, with nothing set aside, when they do not fit even
    /// after the file grows.
    pub fn promise(&mut self, pages: u64) -> Result<(), CopyError> {
        if pages > 0 {
            self.file
                .set_aside(self.entry.index, pages, Purpose::Entry, false)
                .map_err(CopyError::Space)?;
            self.promised += pages;
        }
        Ok(())
    }

    /// Gives back what is set aside for the copy and not taken: a copy
    /// that is complete takes no more.
    pub fn release_promise(&mut self) {
        if self.promised > 0 {
            self.file.lock().promised -= self.promised;
            self.promised = 0;
        }
    }

    /// A number for the next page of the copy: a free page, held for the
    /// copy, as a unit's pages are, from what is set aside for it (set
    /// aside as an entry's pages are, leaving the reserve alone).
    pub fn take(&mut self) -> Result<PageNo, CopyError> {
        if self.promised == 0 {
            self.file
                .set_aside(self.entry.index, CHUNK, Purpose::Entry, false)
                .map_err(CopyError::Space)?;
            self.promised = CHUNK;
        }
        let mut inner = self.file.lock();
        if inner.failed {
            return Err(CopyError::Space(SpaceError::Failed));
        }
        let Some(n) = inner.map.take_lowest() else {
            return Err(CopyError::Space(SpaceError::Full {
                wanted: 1,
                available: 0,
            }));
        };
        inner.promised -= 1;
        self.promised -= 1;
        inner.held.insert(n);
        self.taken.insert(n);
        Ok(n)
    }

    /// Writes `page`, under a number [`Copy::take`] gave and not written
    /// yet. Nothing is flushed until the install. A failed write leaves the
    /// page file as it was: nothing names the page.
    pub fn write(&mut self, page: &Page) -> Result<(), CopyError> {
        let n = page.number();
        if !self.taken.contains(&n) || self.written.contains(&n) {
            return Err(CopyError::Refused(format!(
                "page {n} written without being taken for the copy, or twice"
            )));
        }
        if page.written() > self.entry.index {
            return Err(CopyError::Refused(format!(
                "page {n} is stamped with entry {}, past the state's {}",
                page.written(),
                self.entry.index
            )));
        }
        if self.file.lock().failed {
            return Err(CopyError::Space(SpaceError::Failed));
        }
        self.file
            .file
            .write_at(n * super::PAGE, page.bytes())
            .map_err(CopyError::Disk)?;
        self.written.insert(n);
        Ok(())
    }

    /// Checks everything the install checks before it changes anything
    /// ([`Copy::install`]): every page taken is written, no unit,
    /// reservation or checkpoint is open, the state is past the newest
    /// version, no page of the newest version waits in memory, and the
    /// table and the releases keep the install's rules. The store runs it
    /// before the install's record (format section 6.8, "Before step 0"),
    /// so that the install refuses nothing it could have known then.
    /// Refused, changing nothing.
    pub fn check(
        &mut self,
        trees: &[(TreeName, Root)],
        released: &[(PageNo, Hash, Release)],
    ) -> Result<(), CopyError> {
        #[cfg(test)]
        self.give_back_unwritten();
        if self.written.len() != self.taken.len() {
            return Err(CopyError::Refused(format!(
                "{} pages taken for the copy are not written",
                self.taken.len() - self.written.len()
            )));
        }
        let inner = self.file.lock();
        if inner.failed {
            return Err(CopyError::Space(SpaceError::Failed));
        }
        self.vet(&inner, trees, released)
            .map(|_| ())
            .map_err(CopyError::Refused)
    }

    /// Planted (`consensus::Plant::InstalledPartWay`): the pages taken and
    /// not written go back free, and the install goes on without them.
    #[cfg(test)]
    fn give_back_unwritten(&mut self) {
        if !self.part_way {
            return;
        }
        let unwritten: Vec<PageNo> = self.taken.difference(&self.written).copied().collect();
        let mut inner = self.file.lock();
        for n in unwritten {
            self.taken.remove(&n);
            inner.held.remove(&n);
            inner.map.give(n);
        }
    }

    /// The install's rules of the page file's state, the table and the
    /// releases, under its lock (step 2): the releases the unit makes, the
    /// roots of trees the state does not hold among them, or why not.
    fn vet(
        &self,
        inner: &super::Inner,
        trees: &[(TreeName, Root)],
        released: &[(PageNo, Hash, Release)],
    ) -> Result<Vec<(PageNo, Hash, Release)>, String> {
        if inner.unit_open || inner.fixed.is_some() || !inner.reservations.is_empty() {
            return Err("a unit, a reservation or a checkpoint is open".into());
        }
        if self.entry.index <= newest_entry(inner) || self.entry.index <= inner.cutoff() {
            return Err("the state is not past the newest version".into());
        }
        if inner.live_dirty() > 0 {
            return Err(
                "pages of the newest version wait in memory for a checkpoint: checkpoint first"
                    .into(),
            );
        }
        // The table: names in order, once each; roots this copy wrote, or a
        // tree's root as the newest version holds it; no page the root of
        // two trees.
        let mut roots: BTreeSet<PageNo> = BTreeSet::new();
        let mut previous: Option<&TreeName> = None;
        for (name, root) in trees {
            if previous.is_some_and(|p| p >= name) {
                return Err("the trees out of order, or named twice".into());
            }
            previous = Some(name);
            let unchanged = inner.trees.get(name) == Some(root);
            if !unchanged && !self.written.contains(&root.page) {
                return Err(format!(
                    "tree {name}'s root is neither a page of the copy nor its root now"
                ));
            }
            if !roots.insert(root.page) {
                return Err(format!("page {} is the root of two trees", root.page));
            }
        }
        if trees.len() > super::MAX_TREES {
            return Err(format!("more than {} trees", super::MAX_TREES));
        }
        // The releases: pages of the newest version, once each, none
        // shared (clones are not built), none a root that stays.
        let staying: BTreeSet<PageNo> = trees
            .iter()
            .filter(|(n, r)| inner.trees.get(n) == Some(r))
            .map(|(_, r)| r.page)
            .collect();
        let mut all: Vec<(PageNo, Hash, Release)> = released.to_vec();
        for (name, old) in &inner.trees {
            let kept = trees.iter().any(|(n, _)| n == name);
            if !kept && !released.iter().any(|(n, _, _)| *n == old.page) {
                all.push((old.page, old.hash, Release::Dropped));
            }
            let changed = trees.iter().any(|(n, r)| n == name && r != old);
            if changed && !released.iter().any(|(n, _, _)| *n == old.page) {
                return Err(format!(
                    "tree {name} takes a new root and its old one is not released"
                ));
            }
        }
        let mut seen = BTreeSet::new();
        for (n, h, _) in &all {
            if !seen.insert(*n)
                || self.taken.contains(n)
                || inner.held.contains(n)
                || inner.newest_meta.contains(n)
                || staying.contains(n)
                || !inner.map.in_use(*n)
                || inner.map.count(*n) > 1
                || inner.dirty.get(n).is_some_and(|p| p.hash() != *h)
            {
                return Err(format!(
                    "page {n} released though it is not in use, shared, or with another hash"
                ));
            }
        }
        Ok(all)
    }

    /// Installs the copy (format section 6.8, steps 1 to 4): `trees` is the
    /// state's whole table of trees, each root a page this copy wrote or
    /// the unchanged root of a tree the newest version holds; `released`
    /// are the pages of the newest version's trees the state does not keep,
    /// a page before the pages it refers to, each the way [`Release`] says
    /// (the roots of trees that change among them; the roots of trees the
    /// state does not hold are released here, dropped). Refused, changing
    /// nothing, while a unit, a reservation or a checkpoint is open, while
    /// pages of the newest version wait in memory for a checkpoint (the
    /// caller checkpoints first), or when anything given breaks those
    /// rules. Once the unit is committed, a failure latches the page file's
    /// failure: opened again, it is on the old checkpoint or the new one.
    pub fn install(
        mut self,
        trees: &[(TreeName, Root)],
        released: &[(PageNo, Hash, Release)],
        number: Option<u64>,
    ) -> Result<Checkpointed, CopyError> {
        let refused = |why: String| Err(CopyError::Refused(why));
        #[cfg(test)]
        self.give_back_unwritten();
        if self.written.len() != self.taken.len() {
            return refused(format!(
                "{} pages taken for the copy are not written",
                self.taken.len() - self.written.len()
            ));
        }
        // 1. The pages flushed, each new root read back and checked.
        if let Err(e) = self.file.file.flush() {
            self.file.lock().failed = true;
            return Err(CopyError::Disk(e));
        }
        for (tree, root) in trees {
            if !self.written.contains(&root.page) {
                continue;
            }
            match self.file.read_uncached(root.page, &root.hash) {
                Ok(page) if page.kind() != PageKind::Overflow => {}
                Ok(_) => return refused(format!("tree {tree}'s root is an overflow page")),
                Err(fault) => {
                    return Err(CopyError::Root {
                        tree: tree.clone(),
                        fault: PageFault {
                            page: root.page,
                            hash: root.hash,
                            fault,
                        },
                    })
                }
            }
        }
        // 2. One unit at the state's entry.
        {
            let file = self.file.clone();
            let mut inner = file.lock();
            if inner.failed {
                return Err(CopyError::Space(SpaceError::Failed));
            }
            // The same checks as `Copy::check`, which the store ran before
            // the install's record; nothing has changed them since.
            let all = match self.vet(&inner, trees, released) {
                Ok(all) => all,
                Err(why) => return refused(why),
            };
            // Everything is checked: from here on, nothing fails.
            for n in &self.taken {
                inner.held.remove(n);
            }
            inner.promised -= self.promised;
            self.promised = 0;
            self.installed = true;
            inner.last_unit = self.entry.index;
            let at = Version::at(self.entry.index);
            let mut died = Vec::new();
            for (n, h, how) in &all {
                let birth = inner.in_memory(*n, h).map(|p| Version::at(p.written()));
                let r = inner
                    .map
                    .release(*n, *h, birth, at, *how == Release::Dropped, None);
                if r == Ok(super::map::Released::Died) {
                    died.push(*n);
                }
            }
            inner.trees.clear();
            inner.root_pages.clear();
            inner.names = 0;
            for (name, root) in trees {
                inner.names += name.as_bytes().len();
                *inner.root_pages.entry(root.page).or_default() += 1;
                inner.trees.insert(name.clone(), *root);
            }
            let kept = file.kept(&inner);
            let mut twice = Vec::new();
            inner.settle(died, &kept, &mut twice);
        }
        // 3. The checkpoint of that version at the entry.
        let done = match self.file.checkpoint_numbered(self.entry, None, number) {
            Ok(done) => done,
            Err(e) => {
                self.file.lock().failed = true;
                return Err(CopyError::Checkpoint(e));
            }
        };
        // 4. The other pair cleared: the older checkpoint is retired.
        self.file.retire_older().map_err(CopyError::Disk)?;
        Ok(done)
    }
}

impl Drop for Copy {
    /// A copy dropped before its install gives back every page it took and
    /// what it set aside: nothing on disk names them.
    fn drop(&mut self) {
        if self.installed {
            return;
        }
        #[cfg(test)]
        if self.pages_kept {
            return;
        }
        let mut inner = self.file.lock();
        for &n in &self.taken {
            inner.held.remove(&n);
            inner.map.give(n);
        }
        inner.promised -= self.promised;
    }
}
