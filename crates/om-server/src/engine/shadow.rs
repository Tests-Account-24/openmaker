//! The store engine's backing run as a shadow of the file engine's, for
//! tests only (debug builds; docs/server-storage.md 5, "The operations'
//! transaction"). Each operation the file engine runs over a transaction
//! is run again, on a twin of the file in a page store in memory, over the
//! store engine's backing (`super::backing::store`), with the same draws
//! of the clock and the random source, and what the two runs give is
//! compared. A difference panics, once the file engine's operation is done
//! (stored or taken back, its locks let go), failing the test that made it.
//!
//! **The twin** of a load of a file is made from the file engine's tree
//! at its first operation, each node put in key order, a batch of them a
//! unit of the store's; it is one tree of an `om_store::page::MemStore`.
//! After each operation the net edits of the twin's draft
//! (`Draft::edits`) are applied to it in one unit, the entry the store
//! engine's log will hold, or nothing when the file engine took the change
//! back. It is made again from the file engine's tree when that tree
//! changed outside a shadowed operation (the file engine counts its tree's
//! changes in a debug build, `Store::tree_changes`: a write the engine made
//! outside an operation, a serial value issued, an operation left by a
//! panic), when a save that failed took out an index
//! (`Store::drop_unwritable_indexes`), and after a counted difference.
//! Each operation starts from the file engine's state beside the tree, as
//! it is then: after the last operation it was the twin's, compared.
//!
//! **Compared**, for each operation: its outcome (the reply, the notices,
//! the read-only hold); what the transaction keeps beside its writes (a
//! commit begun, ids reserved, member keys written, the log lines to write
//! once stored, the libraries released or emptied); whether the change
//! wrote the tree, has effects, or had a write refused; the calls it makes
//! of the lock table (recorded on the file engine's run with their answers
//! and given those answers on the twin's, which touches no table: the same
//! calls, in the same order) and what the operation keeps of its locks to
//! release once stored or to take back;
//! the draws, the same in number, kind and order; how the change ended
//! ([`FileEnd`]) against the store engine's refusal before logging (a save
//! that failed on content refused by the store engine with the same error,
//! whose text the reply carries, counted as refused alike; a change the
//! file engine stored, which the store engine would store, but for the
//! stated differences); and, once the file
//! engine stored the change or took it back, the tree node for node and
//! kind for kind (the twin's net edits applied in one unit, or the twin as
//! it was) at and beneath every path either backing changed (the paths the
//! file engine's writes changed, `Transaction`'s `Changed`, and those of
//! the twin's net edits), the two trees being equal elsewhere since the
//! twin was made, compared whole, and the derived state (catalog, accounts,
//! locale), the verified-index marks, the kept counts and the bases of
//! stored calculations.
//!
//! **What a difference prints** tells where to look and holds no content
//! of the file or of the request, as a debug server run on a real file
//! writes it to its log: which part differs (the reply, the notices, the
//! read-only hold; a flag of what the transaction keeps; a list of the
//! locks; a call of the lock table; a draw), each side's reply kind and
//! enum causes, numbers (notices, log lines, locks, draws, reads), short
//! digests of the values that differ, and paths (the tree's first
//! difference, a library, a lock's path) with every segment that can hold
//! content as its length alone: an index's key is the text indexed, so
//! nothing beneath a field's index is printed, nor any segment longer than
//! an id (`backing::shown_path`). Never a reply's or a notice's values, a
//! log line's text, a lock holder's name, a draw's bytes, a storage error's
//! own text or a panic's message (the panic hook prints that).
//!
//! **Not run on the twin**, counted by operation and why: an account edit
//! that carries passwords (they are never copied, `super::Password`); a
//! file whose tree holds a value or a path past what the store holds; a
//! file with a node that has children and no list flag, which the store
//! holds as a list and the backings then answer otherwise
//! ([`unlisted_parent`]); a file whose tree the store holds otherwise.
//! **Counted differences**: a value over 65,535 bytes, which the store
//! holds in the writer's pieces (`super::backing::store`'s "Bounds") and
//! the file engine whole until it loads its save again, a list carrying an
//! empty value, and a write past what the store holds, which no operation
//! is known to make: counted only when the file engine kept the change,
//! as known once its save ended; a change it did not keep (refused on
//! content, or taken back) is compared as any other, so a refusal is
//! compared with the refusal before logging (review of #1838, round 3).
//! The run's answers are not compared then. The twin is
//! then made again only once the file engine's tree holds nothing past what
//! the store holds, so not until the file is hosted again, each operation
//! of that load counted as not run until then; net edits past one entry's
//! bounds (`Bounds::of` the default log), which this pull request's store
//! logs nothing of; an operation whose failed save took an index the file
//! cannot hold out of the file engine's tree, whose outcome is compared and
//! whose tree, state and end are not (the twin still holds the index, and
//! is made again). The
//! oracles print these counts at their end ([`ShadowCounts::line`]). While
//! the twin runs, the tests' hooks that panic on this thread are switched
//! off, and a test's failed read (`READ_FAULT`) is counted from where it
//! stood when the file engine's run began, so that the twin's run fails the
//! same read: the fault tests (`field_work_faults`, the commits' and field
//! work's failing reads) run every failed read on the store backing too,
//! and the number of reads and what the failed read found (past the first
//! write, beside the tree) are compared as well. The twin's run writes the
//! operation's log lines again; a test that reads the log leaves those out
//! ([`in_twin`]).
//!
//! **Switched on** with the write check (`FileEngine::check_writes`, so
//! `Server::checking_reads`), and in the oracles, when `OM_STORE_SHADOW` is
//! set to anything but `0`. It is off otherwise: om-server's suite took
//! 1.9 times as long with it (266 s against 141 s), past the 1.5 times it
//! was to stay within to be on by default, mostly in one script commit of
//! 50,000 new records on a small table, whose every record's checks read
//! the records node's first page while the records before it wait to be
//! applied (docs/performance/transaction-backings.md). With `OM_STORE_SHADOW_LOG` set to a file, each
//! operation notes there, in a line of tab-separated columns, its binary,
//! test, kind, what became of it and the hosted file's name (quoted, with
//! anything but plain characters escaped: a name is the host's input).
//!
//! **Under real clients.** A debug build of the server switches the shadow
//! on at its start when `OM_STORE_SHADOW` is set
//! (`Server::shadowing_writes_when_asked`, [`Shadow::live`]), without the
//! read and write checks of a test server, so that the operations real
//! clients send are run on both backings. There the shadow changes nothing
//! a client sees but the time an operation takes:
//!
//! - a difference is written to the log as an error and never panics: the
//!   operation answers as the file engine answered it, and what follows
//!   its answer (the staged records settled, the notices to other clients)
//!   happens as without the shadow. A test's shadow panics, so that the
//!   test fails;
//! - the notes go to a file the server makes new at its start and keeps
//!   open, when `OM_STORE_SHADOW_LOG` names one: a name that exists (a
//!   hosted file, a link to one), ends in `.fmp12` or `.omsave` (where a
//!   save makes a hosted file's new copy), or is not plain ASCII (which a
//!   folder may fold onto one of those) is refused, and the server does
//!   not start. A test's shadow appends to the file named, a
//!   line at a time, so that the binaries of a suite share it;
//! - a twin whose store has grown past twice the pages it was made with
//!   and [`TWIN_SLACK`] more is made again from the file engine's tree: a
//!   twin's pages are held in memory and none is ever freed, so a file
//!   written for long would otherwise grow without bound.
//!
//! What it costs stays: the twin is made, and each operation run again and
//! compared, while the operation holds the file for writing, so the file's
//! other clients wait for it (making a twin reads the whole tree). That is
//! the comparison's price: it compares the two backings on the same state
//! and the same lock table, which nothing else holds still. And one gap:
//! the deferred work a file is opened with at the server's start runs
//! before the shadow is on; the same work after a file is closed and
//! opened again is compared.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use om_hbam::OwnedNode;
use om_store::draft::Bounds;
use om_store::page::{MemStore, Numbering, Root, TreeName};

use super::backing::store::{put_tree, Beneath, State, Stats, StoreBacking, Unstorable};
use super::backing::{shown_path, shown_read_error, Backing};
use super::paged::{apply_unit, PagedView};
use super::transaction::{Hold, LockAnswer, LockAsk, Locks, LocksState, Transaction};
use super::view::{View, NO_LIMIT};
use super::{run, Credentials, Environment, NoRandom, Operation, Outcome};
use crate::hosting::Hosted;
use crate::locks::LockTable;
use crate::store::Store;

/// How many nodes a unit of a twin's making puts.
const MAKING_BATCH: usize = 4_096;

thread_local! {
    /// Whether this thread runs an operation on a twin now.
    static IN_TWIN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether this thread runs an operation on a twin now: the operation's
/// log lines are written again by the twin's run, and a test that reads
/// the log leaves those out (the field-work oracle's digest of it).
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn in_twin() -> bool {
    IN_TWIN.with(std::cell::Cell::get)
}

/// Whether `OM_STORE_SHADOW` asks for the shadow (the module doc): set,
/// and not to `0`.
pub(crate) fn asked() -> bool {
    std::env::var("OM_STORE_SHADOW").is_ok_and(|value| value != "0")
}

/// The pages a twin's store may grow by, past twice those it was made with,
/// before the twin is made again ([`Twin::outgrown`]).
pub(crate) const TWIN_SLACK: usize = 4_096;

/// Why a twin is made again though the file engine's tree is the one it
/// followed: its store grew past its bound.
pub(crate) const OUTGROWN: &str = "the twin's store grew past its bound";

/// A server's shadow: the twins of its files and what it compared.
pub(crate) struct Shadow {
    /// By file id and load (`Derived::instance`): the twin, taken out while
    /// an operation runs on it; `None` while it is made again.
    twins: Mutex<HashMap<(u32, u64), Twin>>,
    counts: Mutex<ShadowCounts>,
    /// The test that switched it on (its thread's name).
    test: Option<String>,
    /// Under real clients ([`Shadow::live`]): a difference is logged, and
    /// the notes go to `log` alone. A test's shadow panics on a difference
    /// and appends its notes to the file `OM_STORE_SHADOW_LOG` names.
    live: bool,
    /// A live shadow's log, made new and kept open.
    log: Option<Mutex<std::fs::File>>,
    /// [`TWIN_SLACK`], but in tests.
    slack: std::sync::atomic::AtomicUsize,
}

impl Default for Shadow {
    fn default() -> Self {
        Shadow {
            twins: Default::default(),
            counts: Default::default(),
            test: std::thread::current().name().map(str::to_owned),
            live: false,
            log: None,
            slack: TWIN_SLACK.into(),
        }
    }
}

/// The file at `path` made new for a live shadow's notes: never one that
/// exists (a hosted file, or a link to one, would be written to), nor a
/// name the server hosts (`.fmp12`) or keeps for itself beside a hosted
/// file: `<file>.omsave` is where every save of that file makes its new
/// copy (`store::save_copy_path`), and a log under that name would fail
/// the file's saves until it was moved (review of #1941). Any case of
/// either ending: a folder may fold case. And only a file name of plain
/// ASCII: a folder that folds case by Unicode's rules (ext4's casefold)
/// takes `omſave`, with a long s, for `omsave`, so a name with any other
/// character is refused whole rather than folded here.
fn new_log(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    use std::io::{Error, ErrorKind};
    let named = format!("OM_STORE_SHADOW_LOG names {}", path.display());
    let plain = path
        .file_name()
        .is_some_and(|name| name.as_encoded_bytes().is_ascii());
    if !plain {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            format!(
                "{named}, whose file name is not plain ASCII: give the log a name of plain \
                 letters and digits, which no folder folds onto a name the server keeps"
            ),
        ));
    }
    let ends_in = |ending: &str| {
        path.extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case(ending))
    };
    if ends_in("fmp12") {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            format!("{named}, a database's name: give the log a name of its own"),
        ));
    }
    if ends_in("omsave") {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            format!(
                "{named}, a name the server keeps for a save's new copy of a file: give the \
                 log a name of its own"
            ),
        ));
    }
    std::fs::OpenOptions::new()
        .append(true)
        .create_new(true)
        .open(path)
        .map_err(|error| match error.kind() {
            ErrorKind::AlreadyExists => Error::new(
                ErrorKind::AlreadyExists,
                format!(
                    "{named}, which exists: the log is made new, so that nothing that is \
                     there is written to; give a name that does not exist yet"
                ),
            ),
            kind => Error::new(kind, format!("{named}: {error}")),
        })
}

/// What a shadow compared and did not (the module doc).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ShadowCounts {
    /// Operations run on both engines' backings and compared, by kind.
    pub compared: BTreeMap<String, u64>,
    /// Of those compared, the operations whose change was taken back.
    pub taken_back: u64,
    /// Of those taken back, the changes whose save failed on content on the
    /// file engine and that the store engine's backing refused before
    /// logging alike, with the same error.
    pub refused: u64,
    /// Operations not run on the twin, by kind and why.
    pub skipped: BTreeMap<(String, &'static str), u64>,
    /// Twins made from the file engine's tree, by why.
    pub made: BTreeMap<&'static str, u64>,
    /// Counted differences, by kind and what.
    pub stated: BTreeMap<(String, &'static str), u64>,
    /// The store backing's batches, the edits they held, and those a read
    /// made.
    pub batches: u64,
    pub batch_edits: u64,
    pub forced_by_reads: u64,
    /// Operations, by kind, whose run on the twin read with a limit, which
    /// the store backing does not answer as the file engine
    /// (`backing::store`, "Reads with a limit"): compared as they answered.
    pub limited: BTreeMap<String, u64>,
}

impl ShadowCounts {
    /// `other`'s counts added to these: what several servers' shadows
    /// compared, as the oracles sum them over their seeds.
    pub fn add(&mut self, other: &ShadowCounts) {
        fn sum<K: Clone + Ord>(into: &mut BTreeMap<K, u64>, from: &BTreeMap<K, u64>) {
            for (key, count) in from {
                *into.entry(key.clone()).or_default() += count;
            }
        }
        sum(&mut self.compared, &other.compared);
        self.taken_back += other.taken_back;
        self.refused += other.refused;
        sum(&mut self.skipped, &other.skipped);
        sum(&mut self.made, &other.made);
        sum(&mut self.stated, &other.stated);
        self.batches += other.batches;
        self.batch_edits += other.batch_edits;
        self.forced_by_reads += other.forced_by_reads;
        sum(&mut self.limited, &other.limited);
    }

    /// The counts on one line, each by why rather than by kind: compared
    /// (and of those taken back), not run, and counted differences.
    pub fn line(&self) -> String {
        fn by_why(counts: &BTreeMap<(String, &'static str), u64>) -> String {
            let mut whys: BTreeMap<&str, u64> = BTreeMap::new();
            for ((_, why), count) in counts {
                *whys.entry(why).or_default() += count;
            }
            let whys: Vec<String> = whys.iter().map(|(why, n)| format!("{why} {n}")).collect();
            match whys.is_empty() {
                true => "none".into(),
                false => whys.join(", "),
            }
        }
        format!(
            "shadow: compared {} ({} taken back, {} refused alike); not run: {}; counted \
             differences: {}",
            self.compared.values().sum::<u64>(),
            self.taken_back,
            self.refused,
            by_why(&self.skipped),
            by_why(&self.stated),
        )
    }
}

/// One file's twin (the module doc).
struct Twin {
    pages: Arc<MemStore>,
    beneath: Arc<Beneath>,
    name: TreeName,
    root: Root,
    /// The last entry applied to it.
    entry: u64,
    /// How many times the file engine's tree had changed after the twin's
    /// last operation (`Store::tree_changes`).
    tree_changes: u64,
    state: State,
    /// How many indexes failed saves had taken out of the file engine's
    /// tree then (`Store::dropped_indexes`).
    dropped: usize,
    /// The pages its store held when it was made ([`Twin::outgrown`]).
    made_pages: usize,
}

/// The name of `operation`'s kind: its variant, the start of its `Debug`
/// (written only that far: a commit's records can be many).
fn kind_of(operation: &Operation) -> String {
    use std::fmt::Write;
    struct Variant(String);
    impl Write for Variant {
        fn write_str(&mut self, text: &str) -> std::fmt::Result {
            for c in text.chars() {
                if matches!(c, '(' | ' ' | '{') {
                    return Err(std::fmt::Error);
                }
                self.0.push(c);
            }
            Ok(())
        }
    }
    let mut variant = Variant(String::new());
    let _ = write!(variant, "{operation:?}");
    variant.0
}

/// Why no twin is made of a tree with a node that has children and no
/// list flag ([`unlisted_parent`]).
const UNLISTED: &str = "a node holds children without a list flag, which the store holds as a list";

/// What is counted of an operation whose failed save took an index the
/// file cannot hold out of the file engine's tree
/// (`Store::drop_unwritable_indexes`): its outcome and what it kept were
/// compared, the tree and the state beside it were not, as the twin still
/// holds the index.
const INDEX_DROPPED: &str =
    "a failed save took out an index: the outcome compared, the tree and the state not";

/// Why no twin is made of a tree with a value or a path past what the store
/// holds (`om_store::tree::check_edits`).
pub(super) const PAST_BOUNDS: &str = "a value or a path past what the store holds";

/// The counted difference of a write past what the store holds, which the
/// file engine accepts (the module doc).
pub(super) const BEYOND: &str = "a write past what the store holds";

/// The counted difference of a change the file engine keeps in memory
/// without a save, which the store engine's backing refuses before logging:
/// the file engine's next save fails on it.
pub(super) const UNSAVED_REFUSED: &str =
    "a change the file engine keeps unsaved, refused before logging";

/// The counted difference of a value over 65,535 bytes, which the store
/// holds in the writer's pieces and the file engine whole (the module doc).
pub(super) const SPLIT: &str = "a value over 65,535 bytes, held in the writer's pieces";

/// The counted difference of a list carrying an empty value, stored: the
/// file engine's save writes a bare list, so after its next load a download
/// of that node differs from the store engine's, which keeps the empty
/// value ([#754](https://github.com/OpenMaker-Dev/openmaker/issues/754)).
pub(super) const EMPTY_LIST_VALUE: &str =
    "a list carrying an empty value, which the file engine's save writes bare";

/// Whether a node of `root`, but the root, has children and no list flag
/// (`push`). A file can hold one: the file engine's reader keeps a key that
/// slots beneath it made a parent without a push of its own as it found it
/// (`om_hbam::tree::read_owned`), from the shapes the store engine's
/// import refuses (#792). The store holds every node with children as a
/// list, so the two backings answer such a node otherwise: a put beneath it
/// is a change of it on the file engine alone, and the delete of its last
/// child leaves it a value there and a list in the store
/// (`backing::store::tests::a_node_with_children_and_no_list_flag_answers_otherwise_on_each_backing`).
fn unlisted_parent(root: &OwnedNode) -> bool {
    let mut stack: Vec<&OwnedNode> = root.children.iter().collect();
    while let Some(node) = stack.pop() {
        if !node.push && !node.children.is_empty() {
            return true;
        }
        stack.extend(node.children.iter());
    }
    false
}

#[cfg(test)]
impl Shadow {
    /// The twin of the load `key` as the store engine's export of it would
    /// be: written into `target` with `page_zero` from `change_number`
    /// (`export::write_checked`). `None` when the load has no twin now.
    pub(crate) fn export_twin(
        &self,
        key: (u32, u64),
        page_zero: &[u8],
        change_number: u64,
        target: &mut std::fs::File,
    ) -> Option<Result<(), super::export::ExportError>> {
        let twins = self.twins.lock().unwrap_or_else(PoisonError::into_inner);
        let twin = twins.get(&key)?;
        let view = match PagedView::open(&*twin.pages, twin.root) {
            Ok(view) => view,
            Err(error) => return Some(Err(super::export::ExportError::Read(error))),
        };
        Some(super::export::write_checked(
            &view,
            page_zero,
            change_number,
            target,
            super::export::Progress::none(),
        ))
    }
}

#[cfg(test)]
thread_local! {
    /// A defect planted in the store engine's backing of each twin run on
    /// this thread, for a test to see the shadow find it.
    pub(crate) static TWIN_PLANT: std::cell::Cell<Option<super::backing::store::Plant>> =
        const { std::cell::Cell::new(None) };
}

/// How the file engine's change ended (`FileEngine::submit_write`): the
/// twin follows it, and the store engine's refusal before logging must
/// agree with it.
#[derive(Debug)]
pub(crate) enum FileEnd {
    /// Saved, or written with an unknown outcome: the file holds it.
    Stored,
    /// Kept in memory without a save: what a file hosted read-only holds,
    /// or an operation that saves nothing.
    Unsaved,
    /// Its save failed on content (`InvalidData`): what the file writer
    /// refused, or a write of the change that was refused. The save's
    /// error, whose text the reply carries.
    Content(String),
    /// Not stored for another reason: a test's failed save, a file hosted
    /// read-only, a read that failed.
    NotStored,
}

impl FileEnd {
    fn kept(&self) -> bool {
        matches!(self, FileEnd::Stored | FileEnd::Unsaved)
    }
}

/// What the store engine does with an operation's change once its run is
/// over, before anything would be logged (docs/server-storage.md 5, "A
/// read that fails" and "The refusal before logging"): the accounts follow
/// the change, as on the file engine; then a transaction that met a read
/// that failed is never stored; then the refusal before logging; else it
/// is stored, the net edits its entry carries.
#[derive(Debug)]
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) enum StoreEnd {
    Stored(Vec<om_store::tree::Edit>),
    Unread,
    Refused(Unstorable),
}

#[cfg_attr(not(test), allow(dead_code))]
impl StoreEnd {
    /// The end of `tx`'s change, over the store engine's backing.
    pub(crate) fn of(tx: Transaction<'_>) -> StoreEnd {
        let unread = tx.failed_read();
        let Transaction { backing, .. } = tx;
        let Some(mut backing) = backing.into_store() else {
            unreachable!("a transaction over the store engine's backing");
        };
        backing.follow_accounts();
        if unread.or_else(|| backing.read_failure()).is_some() {
            return StoreEnd::Unread;
        }
        match backing.refusal() {
            Ok(Some(refused)) => StoreEnd::Refused(refused),
            Err(_) => StoreEnd::Unread,
            Ok(None) => {
                let unbounded = Bounds {
                    edits: usize::MAX,
                    bytes: usize::MAX,
                    pages: None,
                };
                match backing.net(&unbounded) {
                    Ok(net) => StoreEnd::Stored(net.edits),
                    Err(_) => StoreEnd::Unread,
                }
            }
        }
    }
}

/// The page store of a twin of `store`'s tree and a store engine's backing
/// over it, made anew at each call: for a test that runs an operation on
/// the store engine's backing alone. `None` when the store cannot hold the
/// tree as the file engine holds it.
#[cfg(test)]
pub(crate) fn twin_backings(store: &Store) -> Option<(Arc<MemStore>, impl Fn() -> StoreBacking)> {
    let twin = Twin::of(store).ok()?;
    let (version, read_only) = (store.version(), store.is_read_only());
    let pages = Arc::clone(&twin.pages);
    let backing = move || {
        StoreBacking::over(
            Arc::clone(&twin.beneath),
            twin.root,
            twin.entry,
            version,
            twin.state.clone(),
            read_only,
        )
        .expect("a draft of the twin")
    };
    Some((pages, backing))
}

impl Twin {
    /// The twin of `store`'s tree and state: `Err` with why when the store
    /// cannot hold the tree as the file engine holds it.
    fn of(store: &Store) -> Result<Twin, &'static str> {
        if unlisted_parent(store.tree()) {
            return Err(UNLISTED);
        }
        let pages = Arc::new(MemStore::trusting(Numbering::Sequential));
        let name = TreeName::new(b"twin".to_vec()).ok_or("no tree name")?;
        let (root, entry) =
            put_tree(&*pages, &name, store.tree(), MAKING_BATCH).map_err(|error| match error {
                om_store::tree::Error::Refused { .. } => PAST_BOUNDS,
                _ => "the store does not hold the file engine's tree",
            })?;
        let twin = Twin {
            beneath: Arc::new(Beneath::new(Arc::clone(&pages))),
            made_pages: pages.len(),
            pages,
            name,
            root,
            entry,
            tree_changes: store.tree_changes(),
            state: State {
                derived: store.derived().clone(),
                bases: store.bases().clone(),
                generation: 0,
                accounts_at: 0,
            },
            dropped: store.dropped_indexes().len(),
        };
        if twin.tree_differs(store).is_some() {
            return Err("the store holds the file engine's tree otherwise");
        }
        Ok(twin)
    }

    /// Whether the twin's store has grown by more than `slack` pages past
    /// twice those it was made with. Its pages are held in memory and none
    /// is freed (`MemStore`), every operation writing a few anew, so a twin
    /// kept for as long as its file is written would grow without bound: it
    /// is made again instead, from the file engine's tree, which costs what
    /// making it cost and no more often than the tree is written over once.
    fn outgrown(&self, slack: usize) -> bool {
        self.pages.len() > self.made_pages.saturating_mul(2).saturating_add(slack)
    }

    /// The twin's tree, owned.
    fn tree(&self) -> Result<OwnedNode, String> {
        let unread = |error| shown_read_error(&error);
        let view = PagedView::open(&*self.pages, self.root).map_err(unread)?;
        let tree = view.subtree(&[], NO_LIMIT).map_err(unread)?;
        Ok(tree.map(Cow::into_owned).unwrap_or_default())
    }

    /// Where the twin's tree first differs from `store`'s, node for node
    /// and kind for kind (the root's own flags are no content).
    fn tree_differs(&self, store: &Store) -> Option<String> {
        let theirs = store.tree();
        match self.tree() {
            Err(error) => Some(format!("the twin's tree could not be read: {error}")),
            Ok(mut ours) => {
                ours.segment = theirs.segment.clone();
                ours.value = theirs.value.clone();
                ours.push = theirs.push;
                super::checking::first_difference(&ours, theirs)
                    .map(|path| format!("the tree differs, first at {}", shown_path(&path)))
            }
        }
    }

    /// Where the twin's tree first differs from `store`'s at or beneath one
    /// of `paths`, node for node and kind for kind: the subtrees an
    /// operation changed on either backing, everything else of the two
    /// trees being as it was on both.
    fn subtrees_differ(&self, store: &Store, mut paths: Vec<Vec<Vec<u8>>>) -> Option<String> {
        paths.sort();
        paths.dedup();
        let mut tops: Vec<Vec<Vec<u8>>> = Vec::new();
        for path in paths {
            if !tops.last().is_some_and(|top| path.starts_with(top)) {
                tops.push(path);
            }
        }
        if tops.first().is_some_and(Vec::is_empty) {
            return self.tree_differs(store);
        }
        let view = match PagedView::open(&*self.pages, self.root) {
            Ok(view) => view,
            Err(error) => {
                return Some(format!(
                    "the twin's tree could not be read: {}",
                    shown_read_error(&error)
                ))
            }
        };
        for path in tops {
            let segments: Vec<&[u8]> = path.iter().map(Vec::as_slice).collect();
            let ours = match view.subtree(&segments, NO_LIMIT) {
                Ok(ours) => ours.map(Cow::into_owned),
                Err(error) => {
                    return Some(format!(
                        "the twin's tree could not be read: {}",
                        shown_read_error(&error)
                    ))
                }
            };
            let theirs = store.tree().at(&segments);
            let differs = match (&ours, theirs) {
                (None, None) => None,
                (Some(ours), Some(theirs)) => super::checking::first_difference(ours, theirs)
                    .map(|below| [path.clone(), below].concat()),
                _ => Some(path.clone()),
            };
            if let Some(at) = differs {
                return Some(format!("the tree differs, first at {}", shown_path(&at)));
            }
        }
        None
    }

    /// What of the state beside the tree differs from `store`'s.
    fn state_differs(&self, store: &Store) -> Option<&'static str> {
        let (ours, theirs) = (&self.state.derived, store.derived());
        if !ours.same_as(theirs, true) {
            Some("the derived state differs")
        } else if ours.marks() != theirs.marks() {
            Some("the verified-index marks differ")
        } else if ours.counts() != theirs.counts() {
            Some("the kept counts differ")
        } else if *self.state.bases != **store.bases() {
            Some("the bases of stored calculations differ")
        } else {
            None
        }
    }
}

impl Shadow {
    /// A server's shadow under real clients (the module doc): a difference
    /// is logged, and the notes go to `log`, made new and kept open. An
    /// error when `log` cannot be made new.
    pub(crate) fn live(log: Option<&std::path::Path>) -> std::io::Result<Shadow> {
        let log = match log {
            Some(path) => Some(Mutex::new(new_log(path)?)),
            None => None,
        };
        Ok(Shadow {
            live: true,
            log,
            ..Shadow::default()
        })
    }

    /// Whether a difference is logged rather than panicked with: under real
    /// clients, where the operation answers as the file engine answered it.
    pub(crate) fn logs_differences(&self) -> bool {
        self.live
    }

    /// Make a twin again once its store has grown by `pages` past twice
    /// those it was made with: for tests, in place of [`TWIN_SLACK`].
    #[cfg(test)]
    pub(crate) fn set_slack(&self, pages: usize) {
        self.slack
            .store(pages, std::sync::atomic::Ordering::Relaxed);
    }

    fn count(&self, what: impl FnOnce(&mut ShadowCounts), file: &str, kind: &str, note: &str) {
        what(&mut self.counts.lock().unwrap_or_else(PoisonError::into_inner));
        self.note(file, kind, note);
    }

    /// Note `kind` and `what`, with the test's name, and last the name of
    /// the hosted file `file`, so that a server hosting several files says
    /// which one each operation was of: a live shadow in its own log, a
    /// test's in the file `OM_STORE_SHADOW_LOG` names.
    fn note(&self, file: &str, kind: &str, what: &str) {
        use std::io::Write;
        let shared = match (&self.log, self.live) {
            (Some(_), _) => None,
            (None, true) => return,
            (None, false) => match std::env::var_os("OM_STORE_SHADOW_LOG") {
                Some(path) => Some(path),
                None => return,
            },
        };
        let test = self.test.as_deref().unwrap_or("?");
        let binary = std::env::current_exe()
            .ok()
            .and_then(|exe| Some(exe.file_stem()?.to_string_lossy().into_owned()))
            .unwrap_or_default();
        let line = format!("{binary}\t{test}\t{kind}\t{what}\t{file:?}\n");
        match (&self.log, shared) {
            (Some(log), _) => {
                let mut log = log.lock().unwrap_or_else(PoisonError::into_inner);
                let _ = log.write_all(line.as_bytes());
            }
            (None, Some(path)) => {
                if let Ok(mut log) = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(path)
                {
                    let _ = log.write_all(line.as_bytes());
                }
            }
            (None, None) => {}
        }
    }

    /// What the shadow compared so far.
    pub(crate) fn counts(&self) -> ShadowCounts {
        self.counts
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Let go of the twin of the load of a file under `key`, whose close
    /// completed.
    pub(crate) fn release(&self, key: (u32, u64)) {
        let twin = self
            .twins
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&key);
        drop(twin);
    }

    /// An operation of `file` begins on the file engine, `store` taken for
    /// writing: the twin it will run on and the operation; `None` when it
    /// is not run on the twin (counted).
    pub(crate) fn begin(
        self: &Arc<Self>,
        file: &Hosted,
        store: &Store,
        operation: &Operation,
        credentials: &Credentials,
    ) -> Option<Shadowed> {
        let kind = kind_of(operation);
        let skip = |why: &'static str| {
            self.count(
                |c| *c.skipped.entry((kind.clone(), why)).or_default() += 1,
                &file.name,
                &kind,
                why,
            );
        };
        if !matches!(credentials, Credentials::None) {
            skip("carries passwords, which are never copied");
            return None;
        }
        let key = (file.id, store.derived().instance());
        let kept = self
            .twins
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&key);
        let slack = self.slack.load(std::sync::atomic::Ordering::Relaxed);
        let twin = match kept {
            Some(mut twin)
                if twin.tree_changes == store.tree_changes() && !twin.outgrown(slack) =>
            {
                // The state beside the tree as the file engine has it now:
                // it was the twin's after the last operation, compared, and
                // anything outside the operations that changed it since
                // (the accounts followed, a test's switch) is not the
                // operation's.
                twin.state.derived = store.derived().clone();
                twin.state.bases = store.bases().clone();
                twin
            }
            kept => {
                let why = match &kept {
                    None => "the first operation of a load",
                    Some(twin) if twin.tree_changes != store.tree_changes() => {
                        "the tree changed outside a shadowed operation"
                    }
                    Some(_) => OUTGROWN,
                };
                // The old twin's store goes before the new one is made.
                drop(kept);
                match Twin::of(store) {
                    Ok(twin) => {
                        self.count(
                            |c| *c.made.entry(why).or_default() += 1,
                            &file.name,
                            &kind,
                            why,
                        );
                        twin
                    }
                    Err(no) => {
                        skip(no);
                        return None;
                    }
                }
            }
        };
        Some(Shadowed {
            #[cfg(test)]
            fault: fault_now(),
            shadow: Arc::clone(self),
            key,
            name: Arc::from(file.name.as_str()),
            kind,
            operation: operation.clone(),
            version: store.version(),
            read_only: store.is_read_only(),
            twin,
        })
    }
}

/// An operation begun on the file engine and to be run on its twin
/// ([`Shadow::begin`]).
pub(crate) struct Shadowed {
    /// The read a test fails, as it stood when the file engine's run
    /// began (`READ_FAULT`): the twin's run fails the same read.
    #[cfg(test)]
    fault: Fault,
    shadow: Arc<Shadow>,
    key: (u32, u64),
    /// The hosted file's name, for the log's notes.
    name: Arc<str>,
    kind: String,
    operation: Operation,
    version: u64,
    read_only: bool,
    twin: Twin,
}

/// What the file engine's run gave, to compare ([`FileRun::of`]).
pub(crate) struct FileRun {
    outcome: Outcome,
    beside: Beside,
    /// The calls it made of the lock table, with their answers, for the
    /// twin's run; and what it keeps to do once stored or to take back.
    calls: Vec<(LockAsk, LockAnswer)>,
    locks: LocksState,
    /// The paths its writes changed.
    written: Vec<Vec<Vec<u8>>>,
}

/// What a transaction keeps beside its writes, and what its backing says
/// of the change.
#[derive(Debug, PartialEq, Eq)]
struct Beside {
    committing: bool,
    reserved: bool,
    wrote_member_keys: bool,
    stored_lines: Vec<String>,
    released_libraries: Vec<Vec<Vec<u8>>>,
    emptied_libraries: Vec<Vec<Vec<u8>>>,
    changed: bool,
    refused: bool,
    wrote: bool,
}

impl Beside {
    fn of(tx: &Transaction<'_>) -> Beside {
        Beside {
            committing: tx.committing,
            reserved: tx.reserved,
            wrote_member_keys: tx.wrote_member_keys,
            stored_lines: tx.stored_lines.clone(),
            released_libraries: tx.released_libraries.clone(),
            emptied_libraries: tx.emptied_libraries.clone(),
            changed: tx.backing.changed(),
            refused: tx.backing.is_refused(),
            wrote: tx.backing.wrote_tree(),
        }
    }
}

impl FileRun {
    /// What the file engine's run of an operation gave: `outcome`, what
    /// `tx` keeps, and the lock table `locks` left.
    pub(crate) fn of(tx: &Transaction<'_>, outcome: &Outcome, locks: &mut Locks<'_>) -> FileRun {
        let (calls, lists) = locks.calls_and_lists();
        FileRun {
            outcome: outcome.clone(),
            beside: Beside::of(tx),
            calls: calls.unwrap_or_default(),
            locks: lists,
            written: tx.written_paths(),
        }
    }
}

/// Paths as a difference prints them ([`shown_path`]).
fn shown_paths(paths: &[Vec<Vec<u8>>]) -> String {
    let shown: Vec<String> = paths.iter().map(|path| shown_path(path)).collect();
    format!("[{}]", shown.join(", "))
}

/// The start of `value`'s `Debug` up to its first `(`, space or `{`: an
/// enum's variant, which holds no content.
fn variant(value: &dyn std::fmt::Debug) -> String {
    use std::fmt::Write;
    struct Variant(String);
    impl Write for Variant {
        fn write_str(&mut self, text: &str) -> std::fmt::Result {
            for c in text.chars() {
                if matches!(c, '(' | ' ' | '{') {
                    return Err(std::fmt::Error);
                }
                self.0.push(c);
            }
            Ok(())
        }
    }
    let mut variant = Variant(String::new());
    let _ = write!(variant, "{value:?}");
    variant.0
}

/// A short SHA-256 of `value`'s `Debug`: tells two values apart without
/// showing either.
fn digest(value: &dyn std::fmt::Debug) -> String {
    let digest = ring::digest::digest(&ring::digest::SHA256, format!("{value:?}").as_bytes());
    digest.as_ref()[..6]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Where two outcomes differ, without their content: which parts, each
/// side's reply kind, the notices' number, a digest of each.
fn outcome_difference(ours: &Outcome, theirs: &Outcome) -> String {
    let mut parts = Vec::new();
    if ours.reply != theirs.reply {
        parts.push(format!(
            "the reply ({} {} on the store backing, {} {} on the file engine)",
            variant(&ours.reply),
            digest(&ours.reply),
            variant(&theirs.reply),
            digest(&theirs.reply)
        ));
    }
    if ours.notices != theirs.notices {
        parts.push(format!(
            "the notices ({} changes {} on the store backing, {} {} on the file engine)",
            ours.notices.changes.len(),
            digest(&ours.notices),
            theirs.notices.changes.len(),
            digest(&theirs.notices)
        ));
    }
    if ours.holds_read_only != theirs.holds_read_only {
        parts.push(format!(
            "the read-only hold ({:?} on the store backing, {:?} on the file engine)",
            ours.holds_read_only, theirs.holds_read_only
        ));
    }
    format!("the outcome differs in {}", parts.join(", "))
}

/// Where two records of what a transaction keeps beside its writes
/// differ, without the log lines' text: the flags, how many log lines,
/// the libraries' paths.
fn beside_difference(ours: &Beside, theirs: &Beside) -> String {
    let mut parts = Vec::new();
    let mut flag = |name: &str, ours: bool, theirs: bool| {
        if ours != theirs {
            parts.push(format!(
                "{name} ({ours} on the store backing, {theirs} on the file engine)"
            ));
        }
    };
    flag("a commit begun", ours.committing, theirs.committing);
    flag("ids reserved", ours.reserved, theirs.reserved);
    flag(
        "member keys written",
        ours.wrote_member_keys,
        theirs.wrote_member_keys,
    );
    flag("changed", ours.changed, theirs.changed);
    flag("refused", ours.refused, theirs.refused);
    flag("wrote the tree", ours.wrote, theirs.wrote);
    if ours.stored_lines != theirs.stored_lines {
        parts.push(format!(
            "the log lines for once stored ({} {} on the store backing, {} {} on the file engine)",
            ours.stored_lines.len(),
            digest(&ours.stored_lines),
            theirs.stored_lines.len(),
            digest(&theirs.stored_lines)
        ));
    }
    if ours.released_libraries != theirs.released_libraries {
        parts.push(format!(
            "the libraries released ({} on the store backing, {} on the file engine)",
            shown_paths(&ours.released_libraries),
            shown_paths(&theirs.released_libraries)
        ));
    }
    if ours.emptied_libraries != theirs.emptied_libraries {
        parts.push(format!(
            "the libraries emptied ({} on the store backing, {} on the file engine)",
            shown_paths(&ours.emptied_libraries),
            shown_paths(&theirs.emptied_libraries)
        ));
    }
    format!(
        "what the transaction keeps beside its writes differs in {}",
        parts.join(", ")
    )
}

/// A test's failed read of a transaction (`READ_FAULT`): the reads counted
/// and the one to fail, and, once one failed, whether the change was past
/// its first write and had changed anything beside the tree then.
#[cfg(test)]
type Fault = ((u64, u64), Option<bool>, Option<bool>);

#[cfg(test)]
fn fault_now() -> Fault {
    use super::transaction::{READ_FAULT, READ_FAULT_BESIDE, READ_FAULT_WROTE};
    (
        READ_FAULT.with(std::cell::Cell::get),
        READ_FAULT_WROTE.with(std::cell::Cell::get),
        READ_FAULT_BESIDE.with(std::cell::Cell::get),
    )
}

#[cfg(test)]
fn set_fault((read, wrote, beside): Fault) {
    use super::transaction::{READ_FAULT, READ_FAULT_BESIDE, READ_FAULT_WROTE};
    READ_FAULT.with(|f| f.set(read));
    READ_FAULT_WROTE.with(|w| w.set(wrote));
    READ_FAULT_BESIDE.with(|b| b.set(beside));
}

/// `work`, the twin's run, with the tests' hooks on this thread as the
/// file engine's run had them: the read a test fails, counted from where it
/// stood when that run began, with what a failed read noted then (`start`),
/// so that the twin's run fails the same read, and the hooks that panic
/// switched off (the file engine's run
/// did not reach them, or the twin would not run). The hooks are left as
/// the file engine's run left them, its counter of decoded accounts too;
/// what the twin's failed read found is compared with what the file
/// engine's found.
#[cfg(test)]
fn hooks_as_begun<T>(start: Fault, work: impl FnOnce() -> T) -> (T, Option<String>) {
    use super::transaction::{PANIC_RECOVERING, PANIC_STORING_INDEXES, PANIC_WRITING_RECORDS};
    let theirs = fault_now();
    set_fault(start);
    let panics = (
        PANIC_STORING_INDEXES.with(|p| p.replace(false)),
        PANIC_WRITING_RECORDS.with(|p| p.replace(false)),
        PANIC_RECOVERING.with(|p| p.replace(false)),
    );
    let decoded = crate::hosting::DECODED_ACCOUNTS.with(std::cell::Cell::get);
    let done = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work));
    let ours = fault_now();
    set_fault(theirs);
    PANIC_STORING_INDEXES.with(|p| p.set(panics.0));
    PANIC_WRITING_RECORDS.with(|p| p.set(panics.1));
    PANIC_RECOVERING.with(|p| p.set(panics.2));
    crate::hosting::DECODED_ACCOUNTS.with(|d| d.set(decoded));
    let done = done.unwrap_or_else(|panic| std::panic::resume_unwind(panic));
    let differs = (ours != theirs).then(|| {
        format!(
            "a test's failed read went otherwise: the store backing's run counted {:?} \
             (past its first write, beside the tree) {:?}, the file engine's {:?} {:?}",
            ours.0,
            (ours.1, ours.2),
            theirs.0,
            (theirs.1, theirs.2)
        )
    });
    (done, differs)
}

#[cfg(not(test))]
fn hooks_as_begun<T>(_start: (), work: impl FnOnce() -> T) -> (T, Option<String>) {
    (work(), None)
}

impl Shadowed {
    /// Run the operation on the twin, as the file engine ran it on
    /// `file`'s: over the store backing, with the lock table as the file
    /// engine's run found it and `draws` replayed, the derived state
    /// settled and the accounts followed at its end. What it gave is
    /// compared with `theirs`.
    pub(crate) fn run(self, file: &str, draws: Draws, theirs: FileRun) -> TwinRun {
        let Shadowed {
            #[cfg(test)]
            fault,
            shadow,
            key,
            name,
            kind,
            operation,
            version,
            read_only,
            twin,
        } = self;
        let mut differences = Vec::new();
        let backing = match StoreBacking::over(
            Arc::clone(&twin.beneath),
            twin.root,
            twin.entry,
            version,
            twin.state.clone(),
            read_only,
        ) {
            Ok(backing) => backing,
            Err(error) => {
                differences.push(format!(
                    "the twin's draft could not be made ({})",
                    variant(&error)
                ));
                return TwinRun {
                    shadow,
                    key,
                    name,
                    kind,
                    twin: Some(twin),
                    backing: None,
                    differences,
                    exempt: None,
                    written: theirs.written.clone(),
                };
            }
        };
        let replay = Replayer::new(draws);
        #[cfg(test)]
        let backing = {
            let mut backing = backing;
            backing.plant(TWIN_PLANT.with(std::cell::Cell::get));
            backing
        };
        let mut tx = Transaction::over(Backing::store(backing));
        #[cfg(not(test))]
        let fault = ();
        // The lock table is never touched: each call is given the file
        // engine's answer.
        let untouched = Mutex::new(LockTable::default());
        let ran = {
            let mut twin_locks = Locks::new(&untouched);
            twin_locks.replay_calls(theirs.calls.clone());
            IN_TWIN.with(|twin| twin.set(true));
            let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                hooks_as_begun(fault, || {
                    let outcome = run(
                        operation,
                        Credentials::None,
                        file,
                        Hold::Transaction(&mut tx),
                        &mut twin_locks,
                        &replay,
                    );
                    tx.settle();
                    outcome
                })
            }));
            IN_TWIN.with(|twin| twin.set(false));
            ran.map(|(outcome, faulted)| (outcome, faulted, twin_locks.calls_and_lists()))
        };
        let (outcome, faulted, our_locks) = match ran {
            Ok(ran) => ran,
            Err(panic) => {
                // Its message, which may hold what the operation read, is
                // the panic hook's to print; this says where it came from.
                drop(panic);
                differences.push(
                    "the store backing's run panicked (the panic hook printed its message)".into(),
                );
                return TwinRun {
                    shadow,
                    key,
                    name,
                    kind,
                    twin: None,
                    backing: None,
                    differences,
                    exempt: None,
                    written: theirs.written.clone(),
                };
            }
        };
        let beside = Beside::of(&tx);
        let Transaction { backing, .. } = tx;
        let Some(mut backing) = backing.into_store() else {
            unreachable!("the twin's transaction is over the store backing");
        };
        // A counted difference the run met: what the run answered is not
        // compared, and whether it is counted is decided once the file
        // engine's save ended ([`TwinRun::finish`]): a change refused on
        // content is compared with the refusal before logging as any other
        // (review of #1838, round 3).
        let exempt = if backing.beyond().is_some() {
            Some(BEYOND)
        } else if backing.holds_split() {
            Some(SPLIT)
        } else if backing.stores_empty_list_value() {
            Some(EMPTY_LIST_VALUE)
        } else {
            None
        };
        backing.follow_accounts();
        if exempt.is_some() {
            return TwinRun {
                shadow,
                key,
                name,
                kind,
                twin: Some(twin),
                backing: Some(backing),
                differences,
                exempt,
                written: theirs.written.clone(),
            };
        }
        if let Some(difference) = faulted {
            differences.push(difference);
        }
        if outcome != theirs.outcome {
            differences.push(outcome_difference(&outcome, &theirs.outcome));
        }
        if beside != theirs.beside {
            differences.push(beside_difference(&beside, &theirs.beside));
        }
        let (calls, our_locks) = our_locks;
        if let Err(difference) = calls {
            differences.push(difference);
        }
        if our_locks != theirs.locks {
            differences.push(format!(
                "what the operation keeps of its locks differs: {}",
                our_locks.difference(&theirs.locks)
            ));
        }
        if let Err(why) = replay.finish() {
            differences.push(format!("the draws differ: {why}"));
        }
        TwinRun {
            shadow,
            key,
            name,
            kind,
            twin: Some(twin),
            backing: Some(backing),
            differences,
            exempt: None,
            written: theirs.written.clone(),
        }
    }
}

/// An operation run on the twin, to finish once the file engine stored its
/// change or took it back ([`TwinRun::finish`]).
pub(crate) struct TwinRun {
    shadow: Arc<Shadow>,
    key: (u32, u64),
    /// The hosted file's name, for the log's notes.
    name: Arc<str>,
    kind: String,
    /// The twin; `None` when it is to be made again.
    twin: Option<Twin>,
    backing: Option<Box<StoreBacking>>,
    differences: Vec<String>,
    /// A counted difference the run met (a write past what the store
    /// holds, a value held in pieces, a list carrying an empty value):
    /// counted when the file engine kept the change, after which the twin
    /// is made again; a change it did not keep is compared as any other.
    exempt: Option<&'static str>,
    /// The paths the file engine's writes changed.
    written: Vec<Vec<Vec<u8>>>,
}

impl TwinRun {
    /// The file engine's change was stored (or kept without a save), when
    /// `kept`, or taken back: the twin follows, and its tree and state
    /// must be `store`'s. A difference is returned, for the engine to
    /// panic with once the operation is done.
    pub(crate) fn finish(self, store: &Store, end: FileEnd) -> Result<(), String> {
        let TwinRun {
            shadow,
            key,
            name,
            kind,
            twin,
            backing,
            mut differences,
            exempt,
            mut written,
        } = self;
        if let Some(what) = exempt.filter(|_| end.kept()) {
            shadow.count(
                |c| *c.stated.entry((kind.clone(), what)).or_default() += 1,
                &name,
                &kind,
                what,
            );
            return Ok(());
        }
        let (Some(mut twin), Some(mut backing)) = (twin, backing) else {
            return Err(differences.join("; "));
        };
        let kept = end.kept();
        // A failed save that took out an index the file cannot hold failed
        // on what the tree held before the operation, which the refusal
        // before logging does not see (it checks what the operation
        // changed): its end is not compared, and the operation is counted
        // apart below (`INDEX_DROPPED`).
        let indexes_dropped = store.dropped_indexes().len() != twin.dropped;
        // The store engine's refusal before logging agrees with how the
        // file engine's save ended: what its save failed on content, the
        // store engine refuses with the same error, whose text the reply
        // carries; what it stored, the store engine stores, but for the
        // stated differences.
        let mut refused_alike = false;
        let refusal = backing.refusal();
        let stated = match (&end, refusal) {
            _ if indexes_dropped => None,
            (_, Err(_)) => {
                differences.push("a read failed as the twin's net edits were made".into());
                None
            }
            (FileEnd::Content(theirs), Ok(Some(ours))) => match ours.stated {
                Some(why) => Some(why),
                None if *theirs == ours.error.to_string() => {
                    refused_alike = true;
                    None
                }
                None => {
                    differences.push(
                        "the file engine's save failed on content and the store engine's \
                         backing refuses with another error"
                            .into(),
                    );
                    None
                }
            },
            (FileEnd::Content(_), Ok(None)) => {
                differences.push(
                    "the file engine's save failed on content, and the store engine's backing \
                     would store the change"
                        .into(),
                );
                None
            }
            (FileEnd::Stored, Ok(Some(ours))) => match ours.stated {
                Some(why) => Some(why),
                None => {
                    differences.push(
                        "the store engine's backing refuses before logging a change the file \
                         engine stored"
                            .into(),
                    );
                    None
                }
            },
            (FileEnd::Unsaved, Ok(Some(_))) => Some(UNSAVED_REFUSED),
            _ => None,
        };
        if let Some(what) = stated.filter(|_| differences.is_empty()) {
            // A counted difference: the twin is made again.
            shadow.count(
                |c| *c.stated.entry((kind.clone(), what)).or_default() += 1,
                &name,
                &kind,
                what,
            );
            return Ok(());
        }
        if kept {
            let unbounded = Bounds {
                edits: usize::MAX,
                bytes: usize::MAX,
                pages: None,
            };
            match backing.net(&unbounded) {
                Ok(net) => {
                    let entry = Bounds::of(om_store::log::Config::default());
                    if entry.check(net.edits.len(), net.bytes).is_err() {
                        shadow.count(
                            |c| {
                                *c.stated
                                    .entry((kind.clone(), "net edits past one entry's bounds"))
                                    .or_default() += 1
                            },
                            &name,
                            &kind,
                            "net edits past one entry's bounds",
                        );
                    }
                    written.extend(net.edits.iter().map(|edit| match edit {
                        om_store::tree::Edit::Put { path, .. }
                        | om_store::tree::Edit::Delete { path } => path.clone(),
                    }));
                    if !net.edits.is_empty() {
                        match apply_unit(
                            &*twin.pages,
                            &twin.name,
                            Some(twin.root),
                            twin.entry + 1,
                            &net.edits,
                        ) {
                            Ok(root) => {
                                twin.root = root;
                                twin.entry += 1;
                            }
                            Err(error) => differences.push(format!(
                                "the twin's net edits could not be applied in one unit ({})",
                                variant(&error)
                            )),
                        }
                    }
                }
                Err(error) => differences.push(format!(
                    "the twin's net edits could not be made ({})",
                    variant(&error)
                )),
            }
            twin.state = backing.state().clone();
        } else {
            // As a roll-back leaves the store: the accounts those of the
            // tree put back.
            twin.state.generation += 1;
            twin.state.accounts_at = twin.state.generation;
        }
        // What the backing did, the batch its net edits applied included.
        let stats: Stats = backing.stats();
        drop(backing);
        twin.tree_changes = store.tree_changes();
        let dropped = store.dropped_indexes().len();
        let remade = dropped != twin.dropped;
        if !remade {
            if let Some(difference) = twin.subtrees_differ(store, written) {
                differences.push(difference);
            }
            if let Some(difference) = twin.state_differs(store) {
                differences.push(difference.into());
            }
        }
        {
            let mut counts = shadow.counts.lock().unwrap_or_else(PoisonError::into_inner);
            counts.batches += stats.batches;
            counts.batch_edits += stats.batch_edits;
            counts.forced_by_reads += stats.forced_by_reads;
            if stats.limited_reads > 0 {
                *counts.limited.entry(kind.clone()).or_default() += 1;
            }
        }
        if stats.limited_reads > 0 {
            shadow.note(&name, &kind, "read with a limit");
        }
        if !differences.is_empty() {
            shadow.note(&name, &kind, "different");
            return Err(differences.join("; "));
        }
        if remade {
            // A save that failed took out indexes the twin still holds, so
            // the tree and the state beside it were not compared: counted
            // apart, not as compared, and the twin is made again at the
            // next operation.
            shadow.count(
                |c| *c.stated.entry((kind.clone(), INDEX_DROPPED)).or_default() += 1,
                &name,
                &kind,
                INDEX_DROPPED,
            );
            return Ok(());
        }
        shadow.count(
            |c| {
                *c.compared.entry(kind.clone()).or_default() += 1;
                c.taken_back += u64::from(!kept);
                c.refused += u64::from(refused_alike);
            },
            &name,
            &kind,
            match (kept, refused_alike) {
                (true, _) => "compared",
                (false, true) => "compared, refused alike",
                (false, false) => "compared, taken back",
            },
        );
        shadow
            .twins
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(key, twin);
        Ok(())
    }
}

/// One draw of an environment ([`Environment`]).
#[derive(Clone, Debug)]
enum Draw {
    Now(jiff::Zoned),
    Random(Vec<u8>),
    TryRandom(Option<Vec<u8>>),
    /// A stopwatch, by its number among the run's.
    Stopwatch(usize),
}

impl Draw {
    /// What kind of draw `draw` is, without what it drew.
    fn kind(draw: Option<&Draw>) -> String {
        match draw {
            None => "nothing more".into(),
            Some(Draw::Now(_)) => "the time".into(),
            Some(Draw::Random(bytes)) => format!("{} random bytes", bytes.len()),
            Some(Draw::TryRandom(Some(bytes))) => {
                format!("{} random bytes that may fail", bytes.len())
            }
            Some(Draw::TryRandom(None)) => "random bytes that failed".into(),
            Some(Draw::Stopwatch(_)) => "a stopwatch".into(),
        }
    }
}

/// The draws of a run and its stopwatches' readings ([`Recorder`]).
pub(crate) struct Draws {
    draws: Vec<Draw>,
    readings: Vec<Vec<Duration>>,
}

/// The engine's environment, each draw recorded for the twin's run.
pub(crate) struct Recorder<'e> {
    inner: &'e dyn Environment,
    draws: Mutex<Vec<Draw>>,
    readings: Arc<Mutex<Vec<Vec<Duration>>>>,
}

impl<'e> Recorder<'e> {
    pub(crate) fn new(inner: &'e dyn Environment) -> Self {
        Recorder {
            inner,
            draws: Mutex::default(),
            readings: Arc::default(),
        }
    }

    fn push(&self, draw: Draw) {
        self.draws
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(draw);
    }

    /// The draws made, and the readings of each stopwatch so far.
    pub(crate) fn into_draws(self) -> Draws {
        Draws {
            draws: self
                .draws
                .into_inner()
                .unwrap_or_else(PoisonError::into_inner),
            readings: self
                .readings
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone(),
        }
    }
}

impl Environment for Recorder<'_> {
    fn now(&self) -> jiff::Zoned {
        let now = self.inner.now();
        self.push(Draw::Now(now.clone()));
        now
    }

    fn fill_random(&self, bytes: &mut [u8]) {
        self.inner.fill_random(bytes);
        self.push(Draw::Random(bytes.to_vec()));
    }

    fn try_fill_random(&self, bytes: &mut [u8]) -> Result<(), NoRandom> {
        let filled = self.inner.try_fill_random(bytes);
        self.push(Draw::TryRandom(filled.ok().map(|()| bytes.to_vec())));
        filled
    }

    fn stopwatch(&self) -> om_data::rules::Stopwatch {
        let inner = self.inner.stopwatch();
        let number = {
            let mut readings = self.readings.lock().unwrap_or_else(PoisonError::into_inner);
            readings.push(Vec::new());
            readings.len() - 1
        };
        self.push(Draw::Stopwatch(number));
        let readings = Arc::clone(&self.readings);
        Arc::new(move || {
            let reading = inner();
            readings.lock().unwrap_or_else(PoisonError::into_inner)[number].push(reading);
            reading
        })
    }
}

/// A run's draws given again, in order, to the twin's run; a draw of
/// another kind, or one more than were made, is a difference
/// ([`Replayer::finish`]).
struct Replayer {
    draws: Vec<Draw>,
    next: Mutex<usize>,
    readings: Arc<Vec<Vec<Duration>>>,
    /// Each stopwatch's next reading.
    read: Arc<Mutex<Vec<usize>>>,
    differs: Arc<Mutex<Option<String>>>,
}

impl Replayer {
    fn new(draws: Draws) -> Self {
        let read = vec![0; draws.readings.len()];
        Replayer {
            draws: draws.draws,
            next: Mutex::new(0),
            readings: Arc::new(draws.readings),
            read: Arc::new(Mutex::new(read)),
            differs: Arc::default(),
        }
    }

    fn take(&self, asked: &str) -> Option<Draw> {
        let mut next = self.next.lock().unwrap_or_else(PoisonError::into_inner);
        let draw = self.draws.get(*next).cloned();
        *next += 1;
        if draw.is_none() {
            self.differ(format!(
                "the twin drew {asked} after the file engine's last draw"
            ));
        }
        draw
    }

    fn differ(&self, why: String) {
        self.differs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get_or_insert(why);
    }

    /// Whether the twin drew what the file engine drew, all of it.
    fn finish(&self) -> Result<(), String> {
        if let Some(why) = self
            .differs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
        {
            return Err(why);
        }
        let next = *self.next.lock().unwrap_or_else(PoisonError::into_inner);
        if next != self.draws.len() {
            return Err(format!(
                "the twin made {next} draws, the file engine {}",
                self.draws.len()
            ));
        }
        let read = self.read.lock().unwrap_or_else(PoisonError::into_inner);
        for (number, (read, made)) in read.iter().zip(self.readings.iter()).enumerate() {
            if *read != made.len() {
                return Err(format!(
                    "the twin read stopwatch {number} {read} times, the file engine {}",
                    made.len()
                ));
            }
        }
        Ok(())
    }
}

impl Environment for Replayer {
    fn now(&self) -> jiff::Zoned {
        match self.take("the time") {
            Some(Draw::Now(now)) => now,
            other => {
                self.differ(format!(
                    "the twin drew the time where the file engine drew {}",
                    Draw::kind(other.as_ref())
                ));
                jiff::Zoned::now()
            }
        }
    }

    fn fill_random(&self, bytes: &mut [u8]) {
        match self.take("random bytes") {
            Some(Draw::Random(drawn)) if drawn.len() == bytes.len() => {
                bytes.copy_from_slice(&drawn)
            }
            other => {
                self.differ(format!(
                    "the twin drew {} random bytes where the file engine drew {}",
                    bytes.len(),
                    Draw::kind(other.as_ref())
                ));
                bytes.fill(0);
            }
        }
    }

    fn try_fill_random(&self, bytes: &mut [u8]) -> Result<(), NoRandom> {
        match self.take("random bytes that may fail") {
            Some(Draw::TryRandom(Some(drawn))) if drawn.len() == bytes.len() => {
                bytes.copy_from_slice(&drawn);
                Ok(())
            }
            Some(Draw::TryRandom(None)) => Err(NoRandom),
            other => {
                self.differ(format!(
                    "the twin drew {} random bytes that may fail where the file engine drew {}",
                    bytes.len(),
                    Draw::kind(other.as_ref())
                ));
                bytes.fill(0);
                Ok(())
            }
        }
    }

    fn stopwatch(&self) -> om_data::rules::Stopwatch {
        let number = match self.take("a stopwatch") {
            Some(Draw::Stopwatch(number)) => Some(number),
            other => {
                self.differ(format!(
                    "the twin drew a stopwatch where the file engine drew {}",
                    Draw::kind(other.as_ref())
                ));
                None
            }
        };
        let (readings, read, differs) = (
            Arc::clone(&self.readings),
            Arc::clone(&self.read),
            Arc::clone(&self.differs),
        );
        Arc::new(move || {
            let Some(number) = number else {
                return Duration::ZERO;
            };
            let mut read = read.lock().unwrap_or_else(PoisonError::into_inner);
            let at = read[number];
            read[number] += 1;
            match readings[number].get(at) {
                Some(reading) => *reading,
                None => {
                    differs
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .get_or_insert_with(|| {
                            format!(
                                "the twin read stopwatch {number} more often than the file engine"
                            )
                        });
                    readings[number].last().copied().unwrap_or_default()
                }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use om_hbam::OwnedNode;

    use super::{shown_path, Twin, PAST_BOUNDS, UNLISTED};
    use crate::store::tests::store_of;

    /// No twin is made of a tree with a node that has children and no list
    /// flag, nor of one with a value past what the store holds, and the
    /// shadow's count says which.
    #[test]
    fn a_tree_the_store_cannot_hold_alike_gets_no_twin_and_says_why() {
        let unlisted = OwnedNode::list(
            Vec::new(),
            vec![OwnedNode {
                segment: vec![1],
                value: None,
                push: false,
                children: vec![OwnedNode::leaf(vec![1], b"x".to_vec())],
            }],
        );
        let large = OwnedNode::list(
            Vec::new(),
            vec![OwnedNode::leaf(vec![1], vec![b'x'; 70_000])],
        );
        assert_eq!(Twin::of(&store_of(unlisted)).err(), Some(UNLISTED));
        assert_eq!(Twin::of(&store_of(large)).err(), Some(PAST_BOUNDS));
    }

    /// A difference beneath a field's index says which index, not its key:
    /// the key of a posting is the text indexed (`01` and the text as
    /// UTF-16BE, for an index that keeps it raw). Nor is a longer segment
    /// printed anywhere else.
    #[test]
    fn a_difference_in_a_posting_names_the_index_not_its_key() {
        let text: Vec<u8> = "AB".encode_utf16().flat_map(u16::to_be_bytes).collect();
        let key = [&[1][..], &text[..]].concat();
        let tree = |record: u8| {
            let mut root = OwnedNode::list(Vec::new(), Vec::new());
            root.put(
                &[&[0x80, 1], &[1], &[2], &[0], &key, &[record]],
                OwnedNode::leaf(Vec::new(), Vec::new()),
            );
            root.put(
                &[&[0x80, 1], &[5], &[1, 0, 0], &[2]],
                OwnedNode::leaf(Vec::new(), b"AB".to_vec()),
            );
            root
        };
        let twin = Twin::of(&store_of(tree(1))).unwrap();
        let index: Vec<Vec<u8>> = vec![vec![0x80, 1], vec![1], vec![2], vec![0]];
        let said = twin
            .subtrees_differ(&store_of(tree(2)), vec![index])
            .expect("the postings differ");
        assert_eq!(
            said,
            "the tree differs, first at [80 01, 01, 02, 00, <5 bytes>]"
        );
        // A record's id of three bytes is no content, and is not printed
        // either: a segment's size is all that tells it from a name.
        assert_eq!(
            shown_path(&[&[0x80, 1][..], &[5], &[1, 0, 0], &[2]]),
            "[80 01, 05, <3 bytes>, 02]"
        );
    }

    /// A difference's message says where the outcomes differ and each
    /// side's reply kind, not what the reply holds.
    #[test]
    fn a_difference_names_the_reply_not_its_content() {
        use crate::engine::{Outcome, Reply, StorageError};
        let ours = Outcome::new(Reply::UploadToCatalog(Err(StorageError::refused(
            "a value of the file",
        ))));
        let theirs = Outcome::new(Reply::UploadToCatalog(Ok(true)));
        let said = super::outcome_difference(&ours, &theirs);
        assert!(
            said.contains("the reply") && said.contains("UploadToCatalog"),
            "{said}"
        );
        assert!(!said.contains("a value of the file"), "{said}");
    }
}
