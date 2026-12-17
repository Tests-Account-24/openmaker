//! A delete through `Store::append` on a store whose page file holds a
//! file tree whose pages disagree (format section 2.6, "What a write
//! sees"). The store applies each entry with `tree::apply` alone, in its
//! one unit, before it logs it (`Store::append`), and again at an open's
//! replay. On the version the review of #2282 by experiment found (its
//! finding 1, (a)), a delete of `q` that emptied the page holding `q` in
//! its range left the copy of `q` that a page holds outside its range,
//! and the entry was logged as made. Now the store refuses the entry as
//! malformed, naming that leaf, logs nothing, and it and its next open
//! hold what they held.
//!
//! The version is put into a store's page file as a forged entry: the
//! store is closed after an entry that changes nothing in the file's
//! tree, and that entry is applied again to the page file alone with the
//! version given as the file's tree in the same unit, then checkpointed,
//! so that the store opens on it without applying anything again.

use std::sync::Arc;

use crate::apply::{self, Position, TreeId};
use crate::entry::{Change, Entry, FileEvent, Payload};
use crate::page::{EntryPages, Fault, Hash, Page, PageFault, PageNo, PageStore, Release};
use crate::page::{Root, StoreError, TreeName};
use crate::pagefile::{self, EntryId, PageFile, Purpose};
use crate::sim::Sim;
use crate::store::{self, Store, WriteError};
use crate::sys::Fs;
use crate::tree::built::{shaped_into, Shape, KIND_VALUE};
use crate::tree::{self, key, Edit, Error};

const CONFIG: store::Config = store::Config {
    log: crate::log::Config {
        segment_size: 8 << 20,
        max_payload: 2 << 20,
    },
    pages: pagefile::Config {
        cache_bytes: 4 << 20,
        dirty_budget: 4096,
        reserve: 32,
        growth: 32,
    },
};

/// A page store through which an entry is applied with one change more at
/// its commit: the tree `name` given the root of `forged`, written into
/// the entry's unit and stamped with it, its old root released whole.
struct Forging<'s, S> {
    store: &'s S,
    name: TreeName,
    forged: &'s Shape,
    entry: u64,
}

struct ForgingUnit<'s, U> {
    unit: U,
    name: TreeName,
    forged: &'s Shape,
    entry: u64,
    old: Option<Root>,
}

impl<'s, S: PageStore> PageStore for Forging<'s, S> {
    type Entry<'a>
        = ForgingUnit<'a, S::Entry<'a>>
    where
        Self: 'a;

    fn read(&self, number: PageNo, hash: &Hash) -> Result<Arc<Page>, Fault> {
        self.store.read(number, hash)
    }

    fn trees(&self) -> Vec<(TreeName, Root)> {
        self.store.trees()
    }

    fn root(&self, name: &TreeName) -> Option<Root> {
        self.store.root(name)
    }

    fn begin(&self) -> Result<Self::Entry<'_>, StoreError> {
        Ok(ForgingUnit {
            unit: self.store.begin()?,
            name: self.name.clone(),
            forged: self.forged,
            entry: self.entry,
            old: self.store.root(&self.name),
        })
    }
}

impl<U: EntryPages> EntryPages for ForgingUnit<'_, U> {
    fn allocate(&mut self) -> Result<PageNo, StoreError> {
        self.unit.allocate()
    }

    fn write(&mut self, page: Arc<Page>) -> Result<(), StoreError> {
        self.unit.write(page)
    }

    fn release(&mut self, number: PageNo, hash: &Hash, how: Release) -> Result<(), StoreError> {
        self.unit.release(number, hash, how)
    }

    fn add_tree(&mut self, name: &TreeName, root: Root) {
        self.unit.add_tree(name, root)
    }

    fn drop_tree(&mut self, name: &TreeName) {
        self.unit.drop_tree(name)
    }

    fn rename_tree(&mut self, from: &TreeName, to: &TreeName) {
        self.unit.rename_tree(from, to)
    }

    fn set_root(&mut self, name: &TreeName, root: Root) {
        self.unit.set_root(name, root)
    }

    fn commit(mut self) -> Result<(), StoreError> {
        let root = shaped_into(&mut self.unit, self.entry, self.forged);
        let old = self.old.expect("the file's tree");
        self.unit.release(old.page, &old.hash, Release::Dropped)?;
        self.unit.set_root(&self.name, root);
        self.unit.commit()
    }
}

/// The review's version (a): the root [A | B] under `q`. A = [`a`] |
/// [`q`, `q/m`] under `q`: its second leaf lies outside the range the root
/// gives A. B = [`q`, `q/m`] | [`q/x`] under `q/x`, in its range.
fn version() -> Shape {
    let leaf = |keys: &[&[&[u8]]]| {
        let items = keys.iter().map(|k| (KIND_VALUE, key::encode(k), vec![7]));
        Shape::Leaf(items.collect())
    };
    let sep = |path: &[&[u8]]| key::encode(path);
    type Path<'a> = &'a [&'a [u8]];
    let (q, qm, qx): (Path, Path, Path) = (&[b"q"], &[b"q", b"m"], &[b"q", b"x"]);
    Shape::Index(
        vec![
            Shape::Index(vec![leaf(&[&[b"a"]]), leaf(&[q, qm])], vec![sep(q)]),
            Shape::Index(vec![leaf(&[q, qm]), leaf(&[qx])], vec![sep(qx)]),
        ],
        vec![sep(q)],
    )
}

fn change(edits: Vec<Edit>) -> Payload {
    Payload::Change(Change {
        edits,
        ..Change::default()
    })
}

/// The root of file `id`'s tree in `store`'s published version.
fn file_root(store: &Store, id: u64) -> Root {
    store
        .view()
        .unwrap()
        .root(TreeId::File(id))
        .expect("the file")
}

/// A store on `fs` whose file, its id returned, holds [`version`]: made
/// with an entry that puts `a`, checkpointed, then an entry that puts `a`
/// again (it changes nothing in the file's tree) applied a second time to
/// the page file alone, the version given as the file's tree in its unit,
/// and checkpointed there.
fn store_holding_the_version(fs: &Arc<dyn Fs>, sim: &Sim) -> u64 {
    let (mut store, _) = Store::create(Arc::clone(fs), &sim.random(), CONFIG).unwrap();
    let added = Payload::File(FileEvent::Added {
        name: b"f".to_vec(),
        flags: 0,
        page0: Vec::new(),
    });
    // A file's id is the index of the entry that adds it.
    let id = store.next_index();
    store.append(id, &added).unwrap();
    let put_a = change(vec![Edit::leaf(vec![b"a".to_vec()], vec![7])]);
    store.append(id, &put_a).unwrap();
    store.flush().unwrap();
    store.checkpoint(None).unwrap();
    let Position { index, term, hash } = store.append(id, &put_a).unwrap().position;
    store.flush().unwrap();
    drop(store);

    let lock = fs.lock().unwrap();
    let (pages, opened) = PageFile::open(&**fs, &lock, CONFIG.pages).unwrap();
    assert_eq!(opened.entry.index + 1, index, "the checkpoint before it");
    let bytes = put_a.encode().unwrap();
    let entry = Entry {
        index,
        term,
        kind: put_a.kind().code(),
        file: id,
        payload: &bytes,
        hash,
    };
    {
        let reserved = pages.reserve(index, 64, Purpose::Entry).unwrap();
        let shape = version();
        let forging = Forging {
            store: &reserved,
            name: TreeId::File(id).name(),
            forged: &shape,
            entry: index,
        };
        apply::apply(&forging, &entry).unwrap();
    }
    pages
        .checkpoint(EntryId { index, term, hash }, None)
        .unwrap();
    id
}

/// The leaf `q q/m` under A, the root's first child.
fn the_leaf(store: &Store, id: u64) -> (PageNo, Hash) {
    let root = file_root(store, id);
    let view = store.view().unwrap();
    let pages = view.page_file();
    let top = pages.read(root.page, &root.hash).unwrap();
    let a = top.child(0);
    let a = pages.read(a.number, &a.hash).unwrap();
    let leaf = a.child(1);
    (leaf.number, leaf.hash)
}

/// Through `Store::append`, the delete of `q` on the version is refused as
/// malformed, naming the leaf `q q/m` under A; nothing is logged or
/// published, the file's tree is as it was, and so it is after the store
/// opens again. With the write side's checks left out, as before #1656,
/// the store logged the delete, and the file kept `q` and `q/m`.
#[test]
fn a_store_refuses_a_delete_that_would_keep_what_it_deletes() {
    let delete_q = change(vec![Edit::delete(vec![b"q".to_vec()])]);
    for left_out in [true, false] {
        let sim = Sim::new(31);
        let fs: Arc<dyn Fs> = Arc::new(sim.fs());
        let id = store_holding_the_version(&fs, &sim);
        let (mut store, _) = Store::open(Arc::clone(&fs), CONFIG).unwrap();
        let root = file_root(&store, id);
        assert!(tree::check(&**store.view().unwrap().page_file(), root).is_err());
        let published = |store: &Store| (store.published(), store.view().unwrap().roots());
        let before = (store.appended(), published(&store));
        let checks = [tree::Check::WriteRange, tree::Check::WriteEdge];
        let checks: &[tree::Check] = if left_out { &checks } else { &[] };
        let result = tree::leaving_out(checks, || store.append(id, &delete_q));
        if left_out {
            let logged = result.unwrap().position;
            assert_eq!(logged.index, before.0.index + 1);
            store.flush().unwrap();
            let view = store.view().unwrap();
            let tree = view.file_tree(id).unwrap().unwrap();
            let keys: Vec<_> = tree
                .walk::<&[u8]>(&[])
                .map(|i| i.unwrap().key.path())
                .collect();
            let path = |p: &[&[u8]]| p.iter().map(|s| s.to_vec()).collect::<Vec<_>>();
            assert_eq!(keys, [path(&[b"a"]), path(&[b"q"]), path(&[b"q", b"m"])]);
            continue;
        }
        let (page, hash) = the_leaf(&store, id);
        let outside = Fault::Malformed("a key outside its separators");
        let want = Error::Page(PageFault {
            page,
            hash,
            fault: outside,
        });
        match result {
            Err(WriteError::Apply(apply::Error::Tree(e))) if e == want => {}
            other => panic!("{other:?}"),
        }
        assert_eq!((store.appended(), published(&store)), before);
        drop(store);
        let (store, _) = Store::open(Arc::clone(&fs), CONFIG).unwrap();
        assert_eq!(file_root(&store, id), root);
        // The open appended its own start entry, and nothing else.
        assert_eq!(store.appended().index, before.0.index + 1);
    }
}
