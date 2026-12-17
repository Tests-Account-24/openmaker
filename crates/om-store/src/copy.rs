//! A copy of a member's state from its leader (`docs/server-storage.md`
//! section 7.5, "State, as built"): the places of pages, the table of
//! trees, what a request and an answer carry, the leader's side of a copy
//! ([`Serving`]) and the member's walk ([`Receiving`]).
//!
//! A page's **place** is its tree, by its position in the state's table,
//! and the path from the tree's root: each step the position of the page
//! among its parent's references ([`Page::references`]). The leader reads
//! a place from its pinned version by walking down from the root, every
//! page checked against the hash its parent holds. The member compares
//! each page the state names with its own page at the same place in its
//! published state: the same hash, and it keeps its page and the whole
//! subtree under it, after reading and checking every page of it; another
//! hash, or none of its own there, and it asks for the page, rebuilds it
//! with its own page numbers ([`Page::rebuild`]), checks it and writes it
//! to its page file ([`pagefile::Copy`]).
//!
//! The offer carries a **digest of the state's table** ([`table_digest`]),
//! which the leader computes from its pin: over the state's entry, the
//! tree format, the number of trees and every row in order, each name with
//! its root's hash. The member computes it over the rows it took, as soon
//! as it holds the whole table, and drops the copy when the two differ:
//! the rows' root hashes are bound to the state there, and every page to a
//! row's hash by its parents' hashes. A row's hash that equals a root the
//! member holds under that name is bound by nothing else, since the member
//! then keeps its own tree and asks for nothing. A row for the position
//! the member asks for next whose name does not sort after the rows it took
//! drops the copy too: those rows, or that row, are not the offer's table,
//! and the table would never be whole to be compared (a copy continued
//! under a new offer of the same state keeps the rows it took).
//!
//! Everything a leader sends is input from the network: a region is
//! rebuilt and checked as a read checks a page, its hash compared with
//! the one its parent names, and held to what its parent says by the
//! read's own checks ([`crate::tree::Below`]): a child one level below its
//! parent, written by the entry its parent names, never an empty leaf; an
//! overflow page of the length its owner's stream gives, written no later
//! than its owner; and no page stamped past the state's entry. A page that
//! fails is not taken, and is asked for again. A page the member keeps is
//! held to the same, and the pages under it, its own, to their hashes. Paths are at
//! most [`MAX_PATH`] steps, which the levels bound anyway; a request
//! names at most [`MAX_PLACES`] places, an answer carries at most
//! [`MAX_PAGES`] pages and [`MAX_ROWS`] rows of the table; nothing is
//! allocated by a number a message gives.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::Arc;

use crate::page::{self, Hash, Page, PageKind, PageNo, PageStore, Release, Root, TreeName};
use crate::pagefile::{self, CopyError, EntryId, PageFile, Pin, MAX_TREES};
use crate::tree::Below;

/// The most steps of a path: 40 levels of index pages and an overflow page.
pub const MAX_PATH: usize = page::MAX_LEVEL as usize + 1;
/// The most places one request names.
pub const MAX_PLACES: usize = 64;
/// The most pages one answer carries.
pub const MAX_PAGES: usize = 64;
/// The most rows of the table one answer carries.
pub const MAX_ROWS: usize = 256;

/// A page's place in a state (module docs).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Place {
    /// The tree's position in the state's table.
    pub tree: u32,
    /// The positions from the tree's root down, among each page's
    /// references.
    pub path: Vec<u16>,
}

impl Place {
    fn child(&self, i: usize) -> Option<Place> {
        let step = u16::try_from(i).ok()?;
        if self.path.len() >= MAX_PATH {
            return None;
        }
        let mut path = self.path.clone();
        path.push(step);
        Some(Place {
            tree: self.tree,
            path,
        })
    }

    /// Whether `other` lies under this place, this place excluded.
    fn above(&self, other: &Place) -> bool {
        other.tree == self.tree
            && other.path.len() > self.path.len()
            && other.path.starts_with(&self.path)
    }
}

/// The digest of a state's table of trees, which an offer carries (module
/// docs; section 7.5, "The offer"): SHA-256 over a tag, the state's entry
/// (its index, term and hash), the tree format version, the number of
/// trees, and each row in order, its name's length in four bytes, its name
/// and its root's hash. The leader computes it from the pinned state, the
/// member over the rows it took.
pub fn table_digest<'a>(
    at: EntryId,
    format: u8,
    count: u32,
    rows: impl IntoIterator<Item = (&'a TreeName, &'a Hash)>,
) -> Hash {
    use ring::digest::{Context, SHA256};
    let mut c = Context::new(&SHA256);
    c.update(b"om-store table\0");
    c.update(&at.index.to_le_bytes());
    c.update(&at.term.to_le_bytes());
    c.update(&at.hash.0);
    c.update(&[format]);
    c.update(&count.to_le_bytes());
    for (name, hash) in rows {
        let name = name.as_bytes();
        c.update(&(name.len() as u32).to_le_bytes());
        c.update(name);
        c.update(&hash.0);
    }
    let mut out = [0u8; 32];
    out.copy_from_slice(c.finish().as_ref());
    Hash(out)
}

/// A row of a state's table of trees: its position, its name and its root's
/// hash.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    pub index: u32,
    pub name: TreeName,
    pub hash: Hash,
}

/// What a member asks of a copy: the table's rows from `rows` on (none once
/// it has them all), and pages by place.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Want {
    pub rows: Option<u32>,
    pub places: Vec<Place>,
}

impl Want {
    /// Within the bounds a request keeps (module docs).
    pub fn bounded(&self) -> bool {
        self.places.len() <= MAX_PLACES && self.places.iter().all(|p| p.path.len() <= MAX_PATH)
    }
}

/// What a leader gives for a request: rows of the table and pages, each as
/// its region (server-storage-format.md 2.2), the bytes its hash covers.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Give {
    pub rows: Vec<Row>,
    pub pages: Vec<(Place, Vec<u8>)>,
}

impl Give {
    /// Within the bounds an answer keeps (module docs).
    pub fn bounded(&self) -> bool {
        self.rows.len() <= MAX_ROWS
            && self.pages.len() <= MAX_PAGES
            && self
                .pages
                .iter()
                .all(|(p, region)| p.path.len() <= MAX_PATH && region.len() <= page::PAGE_SIZE)
    }
}

/// What a leader holds for a copy it offered: its newest checkpoint,
/// pinned, so that the checkpoint's pages are neither reused nor retired
/// while the copy runs.
pub struct Serving {
    /// The copy's number.
    pub copy: u64,
    /// The member's start the copy is for.
    pub start: u64,
    /// The entry the state is at.
    pub at: EntryId,
    /// The pin; none only in the simulator's planted defect
    /// (`consensus::Plant::PinReleasedEarly`).
    pin: Option<Pin>,
    trees: Vec<(TreeName, Root)>,
    /// The most pages the pinned state can have: the pages in use in the
    /// leader's file when it pinned it, the pinned version's among them.
    pub pages: u64,
    /// The digest of the pinned state's table ([`table_digest`]).
    pub digest: Hash,
}

impl fmt::Debug for Serving {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Serving")
            .field("copy", &self.copy)
            .field("start", &self.start)
            .field("at", &self.at.index)
            .finish()
    }
}

impl Serving {
    /// Pins `pages`' newest checkpoint for copy `copy` of member start
    /// `start`.
    pub fn pin(pages: &PageFile, copy: u64, start: u64) -> Result<Serving, pagefile::PinError> {
        let (_, at) = pages.checkpoint_entry();
        let pin = pages.pin(at.index)?;
        let trees = pin.roots().to_vec();
        Ok(Serving {
            copy,
            start,
            at,
            pin: Some(pin),
            pages: in_use(pages).max(trees.len() as u64),
            digest: digest_of(at, &trees),
            trees,
        })
    }

    /// A leader whose offer and table are wrong, and its digest computed
    /// over them (tests): `forge` changes the entry offered and the table
    /// given, and the digest follows. What the digest does not hold
    /// against (section 7.1, "Trust"); the install's checks of the staged
    /// state do.
    #[cfg(test)]
    pub(crate) fn forge(&mut self, forge: Forge) {
        forge(&mut self.at, &mut self.trees);
        self.digest = digest_of(self.at, &self.trees);
    }

    /// The trees of the pinned state, in name order.
    pub fn trees(&self) -> &[(TreeName, Root)] {
        &self.trees
    }

    /// About the bytes of memory the copy holds on the leader: the table
    /// of its trees. The pin itself keeps pages on disk, not in memory.
    pub fn memory(&self) -> u64 {
        use std::mem::size_of;
        let trees: u64 = self
            .trees
            .iter()
            .map(|(n, _)| (size_of::<(TreeName, Root)>() + n.as_bytes().len()) as u64)
            .sum();
        size_of::<Serving>() as u64 + trees
    }

    /// The pinned checkpoint's own table, whatever a test forged
    /// ([`Serving::forge`]): its trees' names and roots' hashes, while the
    /// pin holds.
    #[cfg(test)]
    pub(crate) fn pinned_table(&self) -> Option<Vec<(TreeName, Hash)>> {
        let pin = self.pin.as_ref()?;
        Some(
            pin.roots()
                .iter()
                .map(|(n, r)| (n.clone(), r.hash))
                .collect(),
        )
    }

    /// The pinned entry, while the pin holds.
    pub fn entry(&self) -> Option<u64> {
        self.pin.as_ref().map(|p| p.entry())
    }

    /// Planted (`consensus::Plant::PinReleasedEarly`): the pin ends, and
    /// the copy goes on serving from what it held.
    #[cfg(test)]
    pub(crate) fn release_pin(&mut self) {
        self.pin = None;
    }

    /// What `want` asks, as far as the bounds allow: rows of the table from
    /// the one asked, and the pages at the places asked, in order, within
    /// `max_bytes` (at least one page). A place the pinned state does not
    /// have, or one whose page cannot be read and checked, is not answered.
    pub fn give(&self, pages: &PageFile, want: &Want, max_bytes: u64) -> Give {
        let mut out = Give::default();
        let mut bytes = 0u64;
        if let Some(from) = want.rows {
            for (i, (name, root)) in self
                .trees()
                .iter()
                .enumerate()
                .skip(from as usize)
                .take(MAX_ROWS)
            {
                bytes += (name.as_bytes().len() + 40) as u64;
                out.rows.push(Row {
                    index: i as u32,
                    name: name.clone(),
                    hash: root.hash,
                });
            }
        }
        for place in want.places.iter().take(MAX_PLACES) {
            if out.pages.len() >= MAX_PAGES {
                break;
            }
            let Some(page) = self.page_at(pages, place) else {
                continue;
            };
            let len = page.region().len() as u64;
            if !out.pages.is_empty() && bytes + len > max_bytes {
                break;
            }
            bytes += len;
            out.pages.push((place.clone(), page.region().to_vec()));
        }
        out
    }

    /// The page at `place` in the pinned state, every page on the way read
    /// and checked against the hash its parent holds.
    fn page_at(&self, pages: &PageFile, place: &Place) -> Option<Arc<Page>> {
        if place.path.len() > MAX_PATH {
            return None;
        }
        let (_, root) = self.trees().get(place.tree as usize)?;
        let mut page = pages.read(root.page, &root.hash).ok()?;
        for &step in &place.path {
            let (n, h) = *page.references().get(usize::from(step))?;
            page = pages.read(n, &h).ok()?;
        }
        Some(page)
    }
}

/// A test's change of a pinned state's entry and table ([`Serving::forge`]).
#[cfg(test)]
pub(crate) type Forge = fn(&mut EntryId, &mut Vec<(TreeName, Root)>);

/// The digest of the table `trees` of a state at `at`, in this build's tree
/// format.
fn digest_of(at: EntryId, trees: &[(TreeName, Root)]) -> Hash {
    let count = u32::try_from(trees.len()).unwrap_or(u32::MAX);
    table_digest(
        at,
        page::FORMAT_VERSION,
        count,
        trees.iter().map(|(n, r)| (n, &r.hash)),
    )
}

/// What a page at a place must be, from its parent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Expect {
    /// A tree's root: a leaf or an index page.
    Root,
    /// What its parent says, by the read's own checks
    /// ([`crate::tree::Below`]): a child at a level, written by an entry,
    /// never an empty leaf; or an overflow page of its owner's length,
    /// written no later than its owner.
    Below(Below),
}

impl Expect {
    /// Whether `page` is what is expected, as a read would check it.
    fn fits(&self, page: &Page) -> bool {
        match self {
            Expect::Root => page.kind() != PageKind::Overflow,
            Expect::Below(below) => below.fault(page).is_none(),
        }
    }
}

/// A page of the new state the member asked for.
#[derive(Clone, Copy, Debug)]
struct Asked {
    /// The number the member took for it.
    number: PageNo,
    /// The hash its parent names.
    hash: Hash,
    expect: Expect,
    /// The member's own page at the same place, if it has one: what the
    /// page's children are compared with.
    own: Option<(PageNo, Hash)>,
    received: bool,
}

/// Why a member's copy cannot go on: dropped, and offered again later.
#[derive(Debug)]
pub enum CopyFault {
    /// The page file: no room, a failed write, or a rule.
    Pages(CopyError),
    /// The state cannot be a state this member reads: more trees than a
    /// page file holds.
    State(&'static str),
}

impl fmt::Display for CopyFault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CopyFault::Pages(e) => write!(f, "{e}"),
            CopyFault::State(why) => f.write_str(why),
        }
    }
}

impl From<CopyError> for CopyFault {
    fn from(e: CopyError) -> Self {
        CopyFault::Pages(e)
    }
}

/// Why a copy whose table does not have the offer's digest is dropped.
pub const TABLE_DIFFERS: &str = "the table's rows do not have the digest the offer gave";

/// Why a copy given a row, for the position it asked for next, that does
/// not sort after the rows it took is dropped.
pub const ROWS_OUT_OF_ORDER: &str =
    "a row for the next position does not sort after the rows the copy took";

/// The pages in use in `pages`: every page the file has that is not free,
/// whichever versions hold it.
fn in_use(pages: &PageFile) -> u64 {
    let space = pages.space();
    space.end.saturating_sub(1).saturating_sub(space.free)
}

/// A member's copy of its leader's state, being walked (module docs).
pub struct Receiving {
    copy: pagefile::Copy,
    pages: Arc<PageFile>,
    /// The member's published version, pinned for the copy: what its pages
    /// are compared with, kept until the install.
    own: Arc<Pin>,
    /// The number of trees the offer gave.
    trees: u32,
    /// The digest of the table the offer gave ([`table_digest`]).
    digest: Hash,
    /// The rows taken, in order.
    rows: Vec<(TreeName, Hash)>,
    /// Planted (`consensus::Plant::RowsComparedAgain`, round 4's rule):
    /// under a new offer of the same state that continues the copy, the
    /// next row taken to compare with the leader's again, until each is.
    #[cfg(test)]
    rows_again: Option<u32>,
    /// The most pages the offer said the state has: the copy asks for no
    /// more.
    declared: u64,
    /// The new state's pages the member asked for, by place.
    asked: BTreeMap<Place, Asked>,
    /// Those not received yet.
    wanted: BTreeSet<Place>,
    /// The places whose own page, and everything under it, the member
    /// keeps: each with its own number and hash.
    kept: BTreeMap<Place, (PageNo, Hash)>,
    /// Pages received and taken.
    received: u64,
    /// The simulator's planted defects (`consensus::Plant`): a page taken
    /// whatever its hash, and an install planned once the table is taken.
    #[cfg(test)]
    unchecked: bool,
    #[cfg(test)]
    part_way: bool,
    #[cfg(test)]
    kept_unchecked: bool,
    #[cfg(test)]
    uncapped: bool,
    #[cfg(test)]
    digest_unchecked: bool,
    #[cfg(test)]
    rows_compared_again: bool,
}

impl fmt::Debug for Receiving {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Receiving")
            .field("at", &self.copy.entry().index)
            .field("rows", &self.rows.len())
            .field("wanted", &self.wanted.len())
            .field("kept", &self.kept.len())
            .finish()
    }
}

/// What taking an answer did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Taken {
    /// Rows and pages taken that were new.
    pub new: u64,
    /// Rows or pages not taken: not asked, already taken, or failing a
    /// check.
    pub refused: u64,
}

impl Receiving {
    /// Begins a copy of a state at `at` of `trees` trees whose table has
    /// the digest `digest`, and at most `declared` pages, against the
    /// member's published version `own` in `pages`. The pages the copy
    /// needs even if it keeps every page the member holds (the declared
    /// count less the pages in use in the member's file) are set aside at
    /// once: a state that cannot fit is refused before anything is asked.
    pub fn begin(
        pages: &Arc<PageFile>,
        own: Arc<Pin>,
        at: EntryId,
        trees: u32,
        digest: Hash,
        declared: u64,
    ) -> Result<Receiving, CopyFault> {
        if trees as usize > MAX_TREES {
            return Err(CopyFault::State("more trees than a page file holds"));
        }
        // A table of no trees is whole before any row.
        if trees == 0 && digest_of(at, &[]) != digest {
            return Err(CopyFault::State(TABLE_DIFFERS));
        }
        let mut copy = pages.begin_copy(at)?;
        copy.promise(declared.saturating_sub(in_use(pages)))?;
        Ok(Receiving {
            copy,
            pages: pages.clone(),
            own,
            trees,
            digest,
            declared,
            rows: Vec::new(),
            #[cfg(test)]
            rows_again: None,
            asked: BTreeMap::new(),
            wanted: BTreeSet::new(),
            kept: BTreeMap::new(),
            received: 0,
            #[cfg(test)]
            unchecked: false,
            #[cfg(test)]
            part_way: false,
            #[cfg(test)]
            kept_unchecked: false,
            #[cfg(test)]
            uncapped: false,
            #[cfg(test)]
            digest_unchecked: false,
            #[cfg(test)]
            rows_compared_again: false,
        })
    }

    /// Sets the simulator's planted defect of the walk, if `plant` is one.
    #[cfg(test)]
    pub(crate) fn plant(&mut self, plant: crate::store::CopyPlant) {
        use crate::store::CopyPlant;
        self.unchecked = plant == CopyPlant::HashUnchecked;
        self.part_way = plant == CopyPlant::PartWay;
        self.kept_unchecked = plant == CopyPlant::KeptUnchecked;
        self.uncapped = plant == CopyPlant::Uncapped;
        self.digest_unchecked = plant == CopyPlant::DigestUnchecked;
        self.rows_compared_again = plant == CopyPlant::RowsAgain;
        if plant == CopyPlant::PagesKept {
            self.copy.plant_pages_kept();
        }
    }

    /// The member's own pages the copy keeps, by number.
    #[cfg(test)]
    pub(crate) fn kept_pages(&self) -> Vec<PageNo> {
        self.kept.values().map(|(n, _)| *n).collect()
    }

    /// The entry the state is at.
    pub fn at(&self) -> EntryId {
        self.copy.entry()
    }

    /// The entry of the member's version it compares with.
    pub fn own_entry(&self) -> u64 {
        self.own.entry()
    }

    /// Whether the whole table is taken, and the pages received (tests).
    #[cfg(test)]
    pub(crate) fn progress(&self) -> (bool, u64) {
        (self.rows.len() == self.trees as usize, self.received)
    }

    /// Pages received and written, and places kept.
    pub fn counts(&self) -> (u64, u64) {
        (self.received, self.kept.len() as u64)
    }

    /// About the bytes of memory the copy holds: its places asked for,
    /// wanted and kept, each with its path, its rows, and the page file's
    /// numbers taken and written. By count and size: the B-trees' own
    /// nodes add to it.
    pub fn memory(&self) -> u64 {
        use std::mem::size_of;
        let place = |p: &Place| (size_of::<Place>() + p.path.len() * size_of::<u16>()) as u64;
        let asked: u64 = self
            .asked
            .keys()
            .map(|p| place(p) + size_of::<Asked>() as u64)
            .sum();
        let wanted: u64 = self.wanted.iter().map(place).sum();
        let kept: u64 = self
            .kept
            .keys()
            .map(|p| place(p) + size_of::<(PageNo, Hash)>() as u64)
            .sum();
        let rows: u64 = self
            .rows
            .iter()
            .map(|(n, _)| (size_of::<(TreeName, Hash)>() + n.as_bytes().len()) as u64)
            .sum();
        asked + wanted + kept + rows + self.copy.memory()
    }

    /// Whether every row and every page asked for is taken: the copy can
    /// be installed. A copy whose table is not the offer's digest's never
    /// gets here: it is dropped as it takes its last row.
    pub fn complete(&self) -> bool {
        #[cfg(test)]
        if self.part_way && self.rows.len() == self.trees as usize && self.received > 0 {
            return true;
        }
        #[cfg(test)]
        if self.rows_again.is_some() {
            return false;
        }
        self.rows.len() == self.trees as usize && self.wanted.is_empty()
    }

    /// Planted (`consensus::Plant::RowsComparedAgain`, round 4's rule): the
    /// copy, going on under a new offer of the same state, asks for the
    /// rows it took again, from the first, and compares them; a row that
    /// differs ends the copy. Unplanted, a copy that goes on keeps every
    /// row and page it took and asks for nothing again (section 7.5, "The
    /// pin"): what it took is the state the same digest names.
    #[cfg(test)]
    pub fn continued(&mut self) {
        if self.rows_compared_again {
            self.rows_again = (!self.rows.is_empty()).then_some(0);
        }
    }

    /// What to ask next: the rows missing, and the first places not
    /// received.
    pub fn want(&self) -> Want {
        let rows = (self.rows.len() < self.trees as usize).then_some(self.rows.len() as u32);
        #[cfg(test)]
        let rows = self.rows_again.or(rows);
        Want {
            rows,
            places: self.wanted.iter().take(MAX_PLACES).cloned().collect(),
        }
    }

    /// Takes what an answer gives: rows in order, and pages asked for, each
    /// checked (module docs). What fails a check, or was not asked for, is
    /// passed over and counted. An error of the page file, a row for the
    /// position asked next that does not sort after the rows taken, or a
    /// table whose digest is not the offer's, ends the copy.
    pub fn take(&mut self, give: &Give) -> Result<Taken, CopyFault> {
        let mut taken = Taken::default();
        for row in &give.rows {
            #[cfg(test)]
            if let Some(k) = self.rows_again {
                if row.index != k {
                    taken.refused += 1;
                    continue;
                }
                let same = self
                    .rows
                    .get(k as usize)
                    .is_some_and(|(n, h)| *n == row.name && *h == row.hash);
                if !same {
                    return Err(CopyFault::State(
                        "a row of the table differs from the one the copy took",
                    ));
                }
                self.rows_again = (k as usize + 1 < self.rows.len()).then_some(k + 1);
                taken.new += 1;
                continue;
            }
            if row.index as usize != self.rows.len() || !self.row(row)? {
                taken.refused += 1;
                continue;
            }
            taken.new += 1;
        }
        for (place, region) in &give.pages {
            if self.page(place, region)? {
                taken.new += 1;
            } else {
                taken.refused += 1;
            }
        }
        Ok(taken)
    }

    /// The next row of the table: its tree's root is kept, when the member
    /// holds a tree of that name with that root, whole and checked, or
    /// asked for. A row for that position whose name does not sort after
    /// the rows taken ends the copy (module docs).
    fn row(&mut self, row: &Row) -> Result<bool, CopyFault> {
        if self.rows.len() >= self.trees as usize {
            return Ok(false);
        }
        // The rows taken, or this one, are not the offer's table: passed
        // over, the copy asked for this position for ever, and a copy
        // continued under a new offer of the same state kept the rows
        // across every pin (the re-check of #1896's round 6, finding 1).
        if self.rows.last().is_some_and(|(n, _)| *n >= row.name) {
            return Err(CopyFault::State(ROWS_OUT_OF_ORDER));
        }
        let place = Place {
            tree: row.index,
            path: Vec::new(),
        };
        let own = self
            .own
            .roots()
            .iter()
            .find(|(n, _)| *n == row.name)
            .map(|(_, r)| (r.page, r.hash));
        self.rows.push((row.name.clone(), row.hash));
        // The whole table, against the offer's digest: a row's root hash
        // that matches the member's own tree of that name is bound by
        // nothing else (module docs).
        if self.rows.len() == self.trees as usize && !self.table_matches() {
            return Err(CopyFault::State(TABLE_DIFFERS));
        }
        self.decide(place, row.hash, Expect::Root, own)?;
        Ok(true)
    }

    /// Whether the rows taken have the digest the offer gave.
    fn table_matches(&self) -> bool {
        #[cfg(test)]
        if self.digest_unchecked {
            return true;
        }
        let rows = self.rows.iter().map(|(n, h)| (n, h));
        table_digest(self.at(), page::FORMAT_VERSION, self.trees, rows) == self.digest
    }

    /// Decides the page `hash` at `place`: kept, when `own` is the same page
    /// and everything under it reads back checked, or asked for.
    fn decide(
        &mut self,
        place: Place,
        hash: Hash,
        expect: Expect,
        own: Option<(PageNo, Hash)>,
    ) -> Result<(), CopyFault> {
        if let Some((n, h)) = own.filter(|(_, h)| *h == hash) {
            if self.whole(n, &h, expect) {
                self.kept.insert(place, (n, h));
                return Ok(());
            }
        }
        #[cfg(test)]
        let capped = !self.uncapped;
        #[cfg(not(test))]
        let capped = true;
        if capped && self.asked.len() as u64 >= self.declared {
            return Err(CopyFault::State("more pages than the offer declared"));
        }
        let number = self.copy.take()?;
        self.asked.insert(
            place.clone(),
            Asked {
                number,
                hash,
                expect,
                own,
                received: false,
            },
        );
        self.wanted.insert(place);
        Ok(())
    }

    /// Whether the member's own page `n` is what the state's parent says
    /// of the page at its place (`expect`, as a read checks it), and it and
    /// every page under it read back, each checked against the hash its
    /// parent holds. The pages under it are the member's own subtree,
    /// which its own writes made and the hashes hold to them.
    fn whole(&self, n: PageNo, hash: &Hash, expect: Expect) -> bool {
        #[cfg(test)]
        if self.kept_unchecked {
            return true;
        }
        let mut stack = vec![(n, *hash)];
        let mut top = true;
        while let Some((n, h)) = stack.pop() {
            // From the file, not the cache: a cached copy says nothing of
            // what the device holds now.
            match self.pages.read_fresh(n, &h) {
                Ok(page) if std::mem::take(&mut top) && !expect.fits(&page) => return false,
                Ok(page) => stack.extend(page.references()),
                Err(_) => return false,
            }
        }
        true
    }

    /// A page received for `place`: taken when it was asked for and not
    /// received yet, and its region checks; its references are decided, it
    /// is rebuilt with the member's numbers and written.
    fn page(&mut self, place: &Place, region: &[u8]) -> Result<bool, CopyFault> {
        let Some(asked) = self.asked.get(place).copied().filter(|a| !a.received) else {
            return Ok(false);
        };
        let Some(refs) = Page::region_references(region) else {
            return Ok(false);
        };
        // First with no numbers, to check it and learn its references.
        let Ok(page) = Page::rebuild(asked.number, region, &vec![0; refs]) else {
            return Ok(false);
        };
        #[cfg(test)]
        let hash_checked = !self.unchecked;
        #[cfg(not(test))]
        let hash_checked = true;
        if (hash_checked && page.hash() != asked.hash) || page.written() > self.at().index {
            return Ok(false);
        }
        if !asked.expect.fits(&page) {
            return Ok(false);
        }
        let own_refs: Vec<(PageNo, Hash)> = asked
            .own
            .and_then(|(n, h)| self.pages.read(n, &h).ok())
            .map(|p| p.references())
            .unwrap_or_default();
        let mut numbers = Vec::with_capacity(refs);
        let below = Below::of(&page);
        for (i, ((_, h), below)) in page.references().into_iter().zip(below).enumerate() {
            let Some(child) = place.child(i) else {
                return Ok(false);
            };
            let expect = Expect::Below(below);
            self.decide(child.clone(), h, expect, own_refs.get(i).copied())?;
            numbers.push(match self.kept.get(&child) {
                Some((n, _)) => *n,
                None => self.asked[&child].number,
            });
        }
        let Ok(page) = Page::rebuild(asked.number, region, &numbers) else {
            return Ok(false);
        };
        self.copy.write(&page)?;
        self.wanted.remove(place);
        if let Some(a) = self.asked.get_mut(place) {
            a.received = true;
        }
        self.received += 1;
        Ok(true)
    }

    /// The new table of trees and the releases of the install: every tree's
    /// root (its own, kept, or the page received), and the pages of the
    /// member's own trees the state does not keep, a page before those it
    /// refers to: dropped whole where nothing under it is kept, copied
    /// where something is (module docs). `None` while the copy is not
    /// complete, or when the member's own pages cannot be read to say.
    #[allow(clippy::type_complexity)]
    pub fn plan(&self) -> Option<(Vec<(TreeName, Root)>, Vec<(PageNo, Hash, Release)>)> {
        if !self.complete() {
            return None;
        }
        let mut trees = Vec::with_capacity(self.rows.len());
        for (i, (name, hash)) in self.rows.iter().enumerate() {
            let place = Place {
                tree: i as u32,
                path: Vec::new(),
            };
            let page = match (self.kept.get(&place), self.asked.get(&place)) {
                (Some((n, _)), _) => *n,
                (None, Some(a)) => a.number,
                (None, None) => return None,
            };
            trees.push((name.clone(), Root { page, hash: *hash }));
        }
        let mut released = Vec::new();
        for (name, root) in self.own.roots() {
            let Some(i) = self.rows.iter().position(|(n, _)| n == name) else {
                // A tree the state does not hold: the install drops it.
                continue;
            };
            let place = Place {
                tree: i as u32,
                path: Vec::new(),
            };
            self.release(&place, (root.page, root.hash), &mut released)?;
        }
        Some((trees, released))
    }

    /// The releases of the member's own page `own` at `place` and under it.
    fn release(
        &self,
        place: &Place,
        own: (PageNo, Hash),
        out: &mut Vec<(PageNo, Hash, Release)>,
    ) -> Option<()> {
        if self.kept.contains_key(place) {
            return Some(());
        }
        let below = self
            .kept
            .range(place.clone()..)
            .next()
            .is_some_and(|(p, _)| place.above(p));
        if !below {
            out.push((own.0, own.1, Release::Dropped));
            return Some(());
        }
        out.push((own.0, own.1, Release::Copied));
        let page = self.pages.read(own.0, &own.1).ok()?;
        for (i, r) in page.references().into_iter().enumerate() {
            self.release(&place.child(i)?, r, out)?;
        }
        Some(())
    }

    /// Gives back what the page file set aside for the copy and it did not
    /// take: a complete copy takes no more pages.
    pub fn release_promise(&mut self) {
        self.copy.release_promise();
    }

    /// The page file's copy, to install; planted, one that gives back what
    /// it took and did not write.
    pub fn into_copy(self) -> pagefile::Copy {
        #[allow(unused_mut)]
        let mut copy = self.copy;
        #[cfg(test)]
        if self.part_way {
            copy.plant_part_way();
        }
        copy
    }
}
