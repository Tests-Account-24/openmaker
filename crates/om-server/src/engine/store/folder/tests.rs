//! The store folder's tests: its claim, its open, the import as a group,
//! the source file and what a start does with an `.fmp12`, and a stop at
//! every call of `om_store::sim`'s disk.

use std::io::Cursor;

use om_store::sim::{Fault, Sim};
use om_store::tree::Node;

use super::*;
use crate::scripts::fixture;

mod boundaries;

const NAME: &str = "Tasks.fmp12";

/// A store small in memory: a page budget of a few pages, so that an
/// import checkpoints along the way, and log segments of 2 MiB.
pub(crate) fn small() -> om_store::store::Config {
    om_store::store::Config {
        log: om_store::log::Config {
            segment_size: 2 << 20,
            max_payload: 1 << 20,
        },
        pages: om_store::pagefile::Config {
            cache_bytes: 256 << 10,
            dirty_budget: 8,
            reserve: 16,
            growth: 64,
        },
    }
}

/// Imports in parts of at most 200 nodes, so that a small file is several.
const PARTS: Batch = Batch {
    nodes: 200,
    bytes: 4 << 20,
};

fn try_open(sim: &Sim) -> Result<StoreFolder, StoreError> {
    StoreFolder::open_with(Arc::new(sim.fs()), &sim.random(), small())
        .map(|folder| folder.with_batch(PARTS))
}

fn open(sim: &Sim) -> StoreFolder {
    try_open(sim).unwrap()
}

/// The fixture's file with tasks 1 to `tasks`, as bytes.
fn file(tag: &str, tasks: u64) -> Vec<u8> {
    let mut tree = fixture::tree(&[], true);
    fixture::add_tasks(&mut tree, 1..=tasks);
    let file = fixture::TempFile::from_tree(tag, &tree);
    std::fs::read(&file.0).unwrap()
}

/// What the store holds under `name`, as a digest of every item of its
/// tree in key order (its nodes, kinds and values, whatever entries wrote
/// them), and its id: none when it holds no file of that name.
fn content(folder: &StoreFolder, name: &str) -> Option<(u64, [u8; 32])> {
    let view = folder.view();
    let id = view
        .store_tree()
        .unwrap()?
        .file_named(name.as_bytes())
        .unwrap()?;
    Some((id, tree_digest(&view, id)))
}

fn tree_digest(view: &View, id: u64) -> [u8; 32] {
    let tree = view.file_tree(id).unwrap().unwrap();
    let mut context = ring::digest::Context::new(&ring::digest::SHA256);
    let empty: &[&[u8]] = &[];
    for item in tree.walk(empty) {
        let item = item.unwrap();
        let key = item.key.as_bytes();
        context.update(&(key.len() as u64).to_be_bytes());
        context.update(key);
        let (kind, value) = match &item.node {
            Node::List => (0u8, &[][..]),
            Node::Value(v) => (1, &v[..]),
            Node::Both(v) => (2, &v[..]),
        };
        context.update(&[kind]);
        context.update(&(value.len() as u64).to_be_bytes());
        context.update(value);
    }
    context.finish().as_ref().try_into().unwrap()
}

/// The groups the store holds open.
fn open_groups(folder: &StoreFolder) -> usize {
    let view = folder.view();
    view.store_tree()
        .unwrap()
        .map_or(0, |tree| tree.groups().unwrap().len())
}

/// The content of `bytes` imported into a store of their own.
fn imported(bytes: &[u8]) -> [u8; 32] {
    let sim = Sim::new(99);
    let folder = open(&sim);
    folder.hold(NAME, Cursor::new(bytes)).unwrap();
    content(&folder, NAME).unwrap().1
}

/// The import of a file, and a start, stopped by a power cut at each call
/// of the disk in turn (what was not flushed kept or lost as the seed
/// draws), leave the store holding the file whole, as a run that was not
/// stopped holds it, or as before: never part of it, and never a group
/// left open once the store is opened again. Four phases: the first start,
/// which creates the store; the first import; a start that replays it (the
/// clean stop's checkpoint left out, so that the open replays the log); and
/// a second import, of a changed `.fmp12` that no change of the store's
/// reached, which replaces the first. After each stop the next hold serves
/// the file as the source holds it.
#[test]
fn an_import_stopped_at_any_step_leaves_the_file_whole_or_as_it_was() {
    let first = file("store-stop-first", 400);
    let second = file("store-stop-second", 460);
    let (whole, replaced) = (imported(&first), imported(&second));
    // After a creation cut short the next hold imports a file of its own,
    // small: the creation is what is stopped there.
    let tiny = file("store-stop-tiny", 20);
    let small_whole = imported(&tiny);
    assert_ne!(whole, replaced);
    // A run that is not stopped: the steps of each phase.
    let sim = Sim::new(7);
    let at_start = sim.steps();
    let folder = open(&sim);
    let created = sim.steps() - at_start;
    let at_import = sim.steps();
    let entries = folder.view().position().index;
    let newest = |folder: &StoreFolder| {
        let kept = folder.lock().store.checkpoints();
        kept.iter().map(|kept| kept.number).max().unwrap_or(0)
    };
    let before = newest(&folder);
    folder.hold(NAME, Cursor::new(&first)).unwrap();
    let import = sim.steps() - at_import;
    let entries = folder.view().position().index - entries;
    // The import takes checkpoints of its own (the page budget is 8), so
    // the stops fall around them too.
    let checkpoints = newest(&folder) - before;
    assert!(checkpoints > 0);
    eprintln!(
        "the import: {entries} entries, {} bytes, {checkpoints} checkpoints of its own",
        first.len()
    );
    drop(folder);
    let at_reopen = sim.steps();
    let folder = open(&sim);
    let reopen = sim.steps() - at_reopen;
    let at_replace = sim.steps();
    assert!(folder.hold(NAME, Cursor::new(&second)).unwrap().imported);
    let replace = sim.steps() - at_replace;
    drop(folder);

    let mut seen = [0usize; 3];
    let mut runs = 0;
    for (phase, steps) in [
        ("creation", created),
        ("import", import),
        ("open", reopen),
        ("replacement", replace),
    ] {
        for k in 1..=steps {
            let sim = Sim::new(k);
            let mut before = None;
            match phase {
                "creation" => {
                    sim.place(sim.steps() + k, Fault::Crash);
                    let _ = try_open(&sim);
                }
                "import" => {
                    let folder = open(&sim);
                    sim.place(sim.steps() + k, Fault::Crash);
                    let _ = folder.hold(NAME, Cursor::new(&first));
                }
                _ => {
                    let folder = open(&sim);
                    folder.hold(NAME, Cursor::new(&first)).unwrap();
                    before = Some(whole);
                    drop(folder);
                    if phase == "open" {
                        sim.place(sim.steps() + k, Fault::Crash);
                        let _ = try_open(&sim);
                    } else {
                        let folder = open(&sim);
                        sim.place(sim.steps() + k, Fault::Crash);
                        let _ = folder.hold(NAME, Cursor::new(&second));
                    }
                }
            }
            sim.restart();
            let folder = open(&sim);
            assert_eq!(open_groups(&folder), 0, "{phase}, stopped at step {k}");
            let at = content(&folder, NAME).map(|(_, digest)| digest);
            let allowed = match phase {
                "creation" => vec![None],
                "import" => vec![None, Some(whole)],
                "open" => vec![Some(whole)],
                _ => vec![before, Some(replaced)],
            };
            assert!(
                allowed.contains(&at),
                "{phase}, stopped at step {k}: {at:?}"
            );
            seen[match at {
                None => 0,
                Some(digest) if digest == whole => 1,
                Some(_) => 2,
            }] += 1;
            // The next hold serves the source as it is.
            let (source, expected) = match phase {
                "creation" => (&tiny, small_whole),
                "replacement" => (&second, replaced),
                _ => (&first, whole),
            };
            let held = folder.hold(NAME, Cursor::new(source)).unwrap();
            // The store knows what its copy was imported from, whatever
            // the stop: a record written before its publication.
            assert_eq!(held.notice, None, "{phase}, stopped at step {k}");
            assert_eq!(
                content(&folder, NAME).map(|(_, digest)| digest),
                Some(expected),
                "{phase}, stopped at step {k}, held again"
            );
            runs += 1;
        }
    }
    assert!(seen.iter().all(|&n| n > 0), "{seen:?}");
    eprintln!(
        "stopped at each of {created} + {import} + {reopen} + {replace} steps ({runs} runs): \
         nothing, the first, the second: {seen:?}"
    );
}

/// An import stopped part way and done again leaves no page of the first
/// behind: once the next open discarded its group and checkpoints let its
/// pages go, the page file holds as many pages in use as after an import
/// that was not stopped and the same checkpoints. Three, each of an entry
/// of its own (the store takes no second checkpoint of the newest one's
/// entry, review of #1872, round 5): the last two then differ by that
/// entry alone in both runs, and a page a map on disk recorded unsettled,
/// held until every checkpoint on disk was taken after it, is gone.
#[test]
fn an_import_stopped_and_done_again_leaves_no_page_behind() {
    let source = file("store-again", 600);
    let in_use = |folder: &StoreFolder| {
        folder.checkpoint_and_reclaim();
        folder.checkpoint_and_reclaim();
        folder.checkpoint_and_reclaim();
        let space = folder.space();
        space.end - space.free
    };
    let sim = Sim::new(3);
    let folder = open(&sim);
    let at = sim.steps();
    folder.hold(NAME, Cursor::new(&source)).unwrap();
    let steps = sim.steps() - at;
    let clean = in_use(&folder);
    drop(folder);
    for k in [steps / 4, steps / 2, steps * 3 / 4] {
        let sim = Sim::new(3);
        let folder = open(&sim);
        sim.place(sim.steps() + k, Fault::Crash);
        let _ = folder.hold(NAME, Cursor::new(&source));
        drop(folder);
        sim.restart();
        let folder = open(&sim);
        assert_eq!(open_groups(&folder), 0);
        folder.hold(NAME, Cursor::new(&source)).unwrap();
        assert_eq!(in_use(&folder), clean, "stopped at step {k} of {steps}");
    }
}

/// A folder of the earlier mark, 0 (one page file of imports outside any
/// log), is refused untouched with the message an operator acts on; so are
/// a folder of another program's files and one with a marker of another
/// mark. An empty folder is marked, opens, and opens again.
#[test]
fn a_folder_this_server_did_not_make_is_refused_untouched() {
    let marked = |mark: &[u8]| {
        let sim = Sim::new(11);
        let fs = sim.fs();
        fs.create_root().unwrap();
        let file = fs
            .create(MARKER, om_store::sys::FileOptions::PLAIN)
            .unwrap();
        file.write_at(0, &[mark, b"\n"].concat()).unwrap();
        file.flush().unwrap();
        let pages = fs
            .create("pages", om_store::sys::FileOptions::PLAIN)
            .unwrap();
        pages.write_at(0, &[0x5a; 8192]).unwrap();
        pages.flush().unwrap();
        fs.flush_folder("").unwrap();
        sim
    };
    let other_program = || {
        let sim = Sim::new(12);
        let fs = sim.fs();
        fs.create_root().unwrap();
        let file = fs
            .create("pages.new", om_store::sys::FileOptions::PLAIN)
            .unwrap();
        file.write_at(0, b"someone else's").unwrap();
        file.flush().unwrap();
        fs.flush_folder("").unwrap();
        sim
    };
    let cases: Vec<(&str, Sim)> = vec![
        ("mark 0", marked(EARLIER_MARK)),
        (
            "mark 2",
            marked(b"om-server store folder 2: from a later server"),
        ),
        ("another program's", other_program()),
    ];
    for (what, sim) in cases {
        let before = sim.image();
        let refused = try_open(&sim);
        match (what, &refused) {
            ("mark 0", Err(e @ StoreError::EarlierFormat { .. })) => {
                let said = e.to_string();
                assert!(said.contains("earlier format (mark 0)"), "{said}");
                assert!(said.contains("nothing in it was changed"), "{said}");
                assert!(said.contains("imports every hosted .fmp12 again"), "{said}");
            }
            ("mark 0", _) => panic!("{what}: {:?}", refused.err()),
            (_, Err(StoreError::Foreign(_))) => {}
            _ => panic!("{what}: {:?}", refused.err()),
        }
        assert_eq!(sim.image(), before, "{what}");
    }
    let sim = Sim::new(13);
    drop(open(&sim));
    assert_eq!(sim.visible(MARKER).unwrap(), [FORMAT_MARK, b"\n"].concat());
    drop(open(&sim));
}

/// A folder whose store lost or damaged a part is refused, typed, and
/// never created or imported over: `state` without the log, the log
/// without `state`, both without the page file, both copies of `state`
/// damaged, the log's first segment damaged, the page file cut to its
/// superblocks. No case panics. What the operator reads says what happened
/// in the server's words and the one remedy that works while no file takes
/// a change (review of #1872, P2-1): move the folder aside, which imports
/// every `.fmp12` again; never a backup, a cluster, a function of the
/// store's or what giving a part up would lose (round 2, P3-1), nor a
/// remedy twice.
#[test]
fn a_store_folder_missing_a_part_does_not_open() {
    let source = file("store-parts", 20);
    let made = || {
        let sim = Sim::new(21);
        let folder = open(&sim);
        folder.hold(NAME, Cursor::new(&source)).unwrap();
        folder.close();
        drop(folder);
        sim.restart();
        sim
    };
    let remove = |sim: &Sim, path: &str| {
        let fs = sim.fs();
        match fs.list(path) {
            Ok(names) => {
                for name in names {
                    fs.remove(&format!("{path}/{name}")).unwrap();
                }
                fs.remove(path).unwrap();
            }
            Err(_) => fs.remove(path).unwrap(),
        }
        fs.flush_folder("").unwrap();
    };
    // The page file cut to its superblocks, as a copy cut short leaves it.
    let cut = |sim: &Sim, path: &str| {
        let kept = sim.durable(path).unwrap()[..16 << 10].to_vec();
        let fs = sim.fs();
        fs.remove(path).unwrap();
        let file = fs.create(path, om_store::sys::FileOptions::PLAIN).unwrap();
        file.write_at(0, &kept).unwrap();
        file.flush().unwrap();
        fs.flush_folder("").unwrap();
    };
    for (what, gone, damaged, cut_short) in [
        ("state without the log", &["log"][..], &[][..], None),
        ("the log without state", &["state"][..], &[][..], None),
        ("no page file", &["pages"][..], &[][..], None),
        (
            "both copies of state damaged",
            &[][..],
            &["state"][..],
            None,
        ),
        (
            "the log's first segment damaged",
            &[][..],
            &["log/0000000000000001"][..],
            None,
        ),
        ("the page file cut short", &[][..], &[][..], Some("pages")),
    ] {
        let sim = made();
        for path in gone {
            remove(&sim, path);
        }
        for path in damaged {
            let len = sim.durable(path).unwrap().len() as u64;
            sim.damage(path, 0, len).unwrap();
        }
        if let Some(path) = cut_short {
            cut(&sim, path);
        }
        let refused = try_open(&sim);
        let Err(error @ StoreError::Open { .. }) = &refused else {
            panic!("{what}: {:?}", refused.as_ref().err());
        };
        let said = error.to_string();
        eprintln!("{what}: {said}");
        for not in [
            "backup",
            "cluster",
            "Store::",
            "Stop the server",
            "giving it up",
            "give up",
        ] {
            assert!(!said.contains(not), "{what}: {not:?} in {said}");
        }
        assert_eq!(
            said.matches("move that folder aside").count(),
            1,
            "{what}: {said}"
        );
        assert!(sim.visible("state").is_some() || what.contains("without state"));
    }
}

/// A part of the store folder the system refuses to open (its mode 000 on
/// a real disk: the page file, `state`, the log's segment, the incident
/// journal, the lock file, the source file, the marker) is named as such,
/// with the system's error, and its owner and mode come before "move that
/// folder aside"; with the mode set back the store opens, the file held,
/// not imported again (review of #1872, round 2, P3-1: they read "missing,
/// damaged, or of a newer format", and "the disk failed", where a chmod
/// corrects it; round 3, P3-2: the lock file still read "the disk failed,
/// or the server was stopped", and the source file and the marker gave the
/// system's error alone). The superuser reads whatever the mode, so the
/// test says so and stops there.
#[cfg(unix)]
#[test]
fn a_part_the_system_refuses_to_read_is_named_with_its_owner_and_mode() {
    use std::os::unix::fs::PermissionsExt;
    if rustix::process::geteuid().is_root() {
        eprintln!("not run: the superuser reads a file whatever its mode");
        return;
    }
    let dir = std::env::temp_dir().join(format!("om-store-modes-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let open = || StoreFolder::open_dir(&dir, &[], 1 << 20);
    let source = file("store-modes", 20);
    let folder = open().unwrap();
    assert!(folder.hold(NAME, Cursor::new(&source)).unwrap().imported);
    folder.close();
    drop(folder);
    for (part, named) in [
        ("pages", "its page file"),
        ("state", "its state file"),
        ("log/0000000000000001", "its log"),
        ("incidents", "its incident journal"),
        ("lock", "its lock file"),
        (sources::FILE, "its source file om-server-sources"),
        (MARKER, "its marker file om-server-store"),
    ] {
        let path = dir.join(part);
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
        let said = open().map(drop).unwrap_err().to_string();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        eprintln!("{part}: {said}");
        let refused = format!("{named} could not be opened or read");
        assert!(said.contains(&refused), "{part}: {said}");
        assert!(said.contains("Permission denied"), "{part}: {said}");
        let owner = said.find("owner and mode").unwrap_or(usize::MAX);
        assert!(
            owner < said.find("move that folder aside").unwrap(),
            "{part}: {said}"
        );
        let folder = open().unwrap();
        assert!(!folder.hold(NAME, Cursor::new(&source)).unwrap().imported);
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Another process that makes the store between this open's look, which
/// found none, and its creation (another server started on the same new
/// folder: `Store::create` lets the folder's lock go between making
/// `state` and opening the store): the store it made is opened, not
/// refused; and while that process holds the store, this start is refused
/// as in use, never told to move the folder (review of #1872, round 3,
/// P3-2: `OpenError::Exists` read "it refused to open ... move that folder
/// aside or remove it"). The other process is a creation of `om-store`'s
/// on the same simulated disk, run in that moment.
#[test]
fn a_store_another_process_makes_while_this_one_creates_it_is_opened_or_left_to_it() {
    for holds in [false, true] {
        let sim = Sim::new(25);
        let held = std::rc::Rc::new(std::cell::RefCell::new(None));
        let (fs, random, keep) = (Arc::new(sim.fs()), sim.random(), held.clone());
        BEFORE_CREATE.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || {
                let made = Store::create(fs, &random, small()).unwrap();
                if holds {
                    *keep.borrow_mut() = Some(made);
                }
            }))
        });
        let opened = try_open(&sim);
        assert!(
            BEFORE_CREATE.with(|hook| hook.borrow().is_none()),
            "{holds}"
        );
        if !holds {
            let folder = opened.unwrap();
            assert!(folder.files().is_empty());
            assert!(
                folder
                    .hold(NAME, Cursor::new(file("store-race", 20)))
                    .unwrap()
                    .imported
            );
            continue;
        }
        let said = match opened {
            Err(error @ StoreError::Open { .. }) => error.at(Path::new("/srv/store")).to_string(),
            other => panic!("{:?}", other.err()),
        };
        eprintln!("{said}");
        assert!(said.contains("is in use by another process"), "{said}");
        assert!(!said.contains("move") && !said.contains("remove"), "{said}");
        drop(held.borrow_mut().take());
        drop(open(&sim));
    }
}

/// A store folder another process holds (here its lock taken as another
/// server's open takes it) is refused, untouched, in words that name that
/// process and send the operator to it or to another folder, never to move
/// or remove the folder another server is using (review of #1872, round 2,
/// P2-2: it said "the disk failed ... move that folder aside or remove it").
#[test]
fn a_store_folder_another_process_holds_is_left_to_it() {
    let sim = Sim::new(23);
    let folder = open(&sim);
    folder.close();
    drop(folder);
    let other = sim.fs().lock().unwrap();
    let before = sim.image();
    let said = match try_open(&sim) {
        Err(error @ StoreError::Open { .. }) => error.at(Path::new("/srv/store")).to_string(),
        other => panic!("{:?}", other.err()),
    };
    eprintln!("{said}");
    for wanted in [
        "another process",
        "--store-dir",
        "/srv/store",
        "nothing in it was changed",
    ] {
        assert!(said.contains(wanted), "{wanted:?} not in {said}");
    }
    for not in ["move", "remove", "disk", "backup"] {
        assert!(!said.contains(not), "{not:?} in {said}");
    }
    assert_eq!(sim.image(), before);
    drop(other);
    drop(open(&sim));
}

/// What a start does with an `.fmp12`, by what the store holds under its
/// name and what the source file says (docs/server-storage.md 11, "Moving
/// to the store engine"): the same bytes are served, not imported; other
/// bytes, no change having reached the store's copy, are imported again
/// as a new file in place of the old; once a change reached it, the store's
/// copy is served whatever the `.fmp12` holds, with a notice when it
/// differs; and with the source file missing or damaged, the store's copy
/// is served, never imported over.
#[test]
fn the_source_file_decides_what_a_start_does() {
    let first = file("store-source-first", 30);
    let second = file("store-source-second", 40);
    let sim = Sim::new(31);
    let folder = open(&sim);
    let held = folder.hold(NAME, Cursor::new(&first)).unwrap();
    assert!(held.imported);
    let id = held.id;
    // The same bytes: served.
    let again = folder.hold(NAME, Cursor::new(&first)).unwrap();
    assert_eq!((again.id, again.imported, again.notice), (id, false, None));
    // Other bytes, no change since the import: imported again, in place.
    let replaced = folder.hold(NAME, Cursor::new(&second)).unwrap();
    assert!(replaced.imported);
    assert_ne!(replaced.id, id);
    assert_eq!(folder.files(), vec![(NAME.to_owned(), replaced.id)]);
    assert_eq!(content(&folder, NAME).unwrap().1, imported(&second));
    match folder.sources() {
        sources::Read::Known(records) => {
            assert_eq!(records.keys().copied().collect::<Vec<_>>(), [replaced.id])
        }
        other => panic!("{other:?}"),
    }
    // A change reaches the store's copy: from now on it is served whatever
    // the `.fmp12` holds.
    let id = replaced.id;
    folder.change(
        id,
        vec![Edit::Put {
            path: vec![vec![0x7f], vec![1]],
            node: Node::Value(b"changed".to_vec()),
        }],
    );
    let changed = content(&folder, NAME).unwrap();
    for (source, notice) in [(&second, None), (&first, Some(Notice::ChangedAfterImport))] {
        let held = folder.hold(NAME, Cursor::new(source)).unwrap();
        assert_eq!((held.id, held.imported, held.notice), (id, false, notice));
        assert_eq!(content(&folder, NAME).unwrap(), changed);
    }
    // A source that moves while it is read is not compared.
    let moving = Changes {
        bytes: first.clone(),
        at: 10,
        change: Some(Box::new(|_: &mut Vec<u8>| {})),
        stamp_moves: true,
        moved: false,
        read: 0,
        pos: 0,
    };
    let held = folder.hold(NAME, moving).unwrap();
    assert_eq!((held.id, held.notice), (id, Some(Notice::NotCompared)));
    drop(folder);
    // The source file missing, cut short, damaged or another store's: no
    // record counts, and the store's copy is served, never imported over,
    // even from other bytes on a copy no change reached. Another store that
    // imported the same file gave it the same id, and holds the same
    // record for it.
    let fresh = |tag: u64| {
        let sim = Sim::new(tag);
        let folder = open(&sim);
        let id = folder.hold(NAME, Cursor::new(&first)).unwrap().id;
        folder.close();
        drop(folder);
        (sim, id)
    };
    type Spoil = fn(&Sim);
    let spoilers: [(&str, Spoil); 4] = [
        ("missing", |sim| {
            sim.fs().remove(sources::FILE).unwrap();
        }),
        ("cut short", |sim| {
            let bytes = sim.visible(sources::FILE).unwrap();
            let file = sim
                .fs()
                .create("short", om_store::sys::FileOptions::PLAIN)
                .unwrap();
            file.write_at(0, &bytes[..bytes.len() - 7]).unwrap();
            file.flush().unwrap();
            sim.fs().rename("short", sources::FILE).unwrap();
        }),
        ("damaged", |sim| {
            let file = sim
                .fs()
                .open(sources::FILE, om_store::sys::FileOptions::PLAIN)
                .unwrap();
            // A byte of the first record's digest, past the line, the
            // store's id and the count: only the file's hash finds it.
            let at = (sources::FIRST_LINE.len() + 16 + 4 + 16 + 3) as u64;
            let mut byte = [0];
            file.read_at(at, &mut byte).unwrap();
            file.write_at(at, &[byte[0] ^ 1]).unwrap();
            file.flush().unwrap();
        }),
        ("another store's", |sim| {
            let other = Sim::new(1_000 + sim.steps());
            let folder = open(&other);
            folder
                .hold(NAME, Cursor::new(file("store-source-first", 30)))
                .unwrap();
            drop(folder);
            let bytes = other.visible(sources::FILE).unwrap();
            let file = sim
                .fs()
                .create("other", om_store::sys::FileOptions::PLAIN)
                .unwrap();
            file.write_at(0, &bytes).unwrap();
            file.flush().unwrap();
            sim.fs().rename("other", sources::FILE).unwrap();
        }),
    ];
    for (n, (what, spoil)) in spoilers.into_iter().enumerate() {
        let (sim, id) = fresh(40 + n as u64);
        spoil(&sim);
        sim.fs().flush_folder("").unwrap();
        let folder = open(&sim);
        assert!(
            matches!(folder.sources(), sources::Read::Unknown(_)),
            "{what}: {:?}",
            folder.sources()
        );
        for source in [&first, &second] {
            let held = folder.hold(NAME, Cursor::new(source)).unwrap();
            assert_eq!(
                (held.id, held.imported, held.notice),
                (id, false, Some(Notice::SourceUnknown)),
                "{what}"
            );
        }
        assert_eq!(
            content(&folder, NAME).unwrap().1,
            imported(&first),
            "{what}"
        );
    }
}

/// The source file's record of an import is written before its
/// publication and completed after it. A completion that fails fails the
/// hold, and the next hold completes it before the file is served: it
/// then counts as a copy no change reached, so other bytes are imported
/// again. A record that fails to be written before the publication
/// discards the import's group: nothing is published.
#[test]
fn a_record_not_completed_is_completed_before_the_file_is_served() {
    let first = file("store-record-first", 30);
    let second = file("store-record-second", 35);
    let sim = Sim::new(51);
    let folder = open(&sim);
    // The record before the publication fails: nothing published.
    FAIL_SOURCES.with(|fail| fail.set(Some(1)));
    let refused = folder.hold(NAME, Cursor::new(&first));
    assert!(
        matches!(refused, Err(StoreError::Sources(_))),
        "{refused:?}"
    );
    assert_eq!(content(&folder, NAME), None);
    assert_eq!(open_groups(&folder), 0);
    // The completion fails: published, and the hold fails.
    FAIL_SOURCES.with(|fail| fail.set(Some(2)));
    let refused = folder.hold(NAME, Cursor::new(&first));
    FAIL_SOURCES.with(|fail| fail.set(None));
    assert!(
        matches!(refused, Err(StoreError::Sources(_))),
        "{refused:?}"
    );
    let held = content(&folder, NAME).unwrap();
    match folder.sources() {
        sources::Read::Known(records) => {
            assert_eq!(records.get(&held.0).map(|r| r.entry), Some(None))
        }
        other => panic!("{other:?}"),
    }
    drop(folder);
    sim.restart();
    let folder = open(&sim);
    // The next hold completes it, and serves the file.
    let served = folder.hold(NAME, Cursor::new(&first)).unwrap();
    assert_eq!((served.id, served.imported), (held.0, false));
    match folder.sources() {
        sources::Read::Known(records) => {
            assert_eq!(records[&held.0].entry, Some(served.changed))
        }
        other => panic!("{other:?}"),
    }
    // No change reached it: other bytes are imported again.
    assert!(folder.hold(NAME, Cursor::new(&second)).unwrap().imported);
}

/// A source that changes as it is read, between two versions: once
/// `switch` bytes were read in all, over every reading, it reads as the
/// second, its stamp moved.
struct Changing {
    versions: [Vec<u8>; 2],
    read: u64,
    switch: u64,
    pos: u64,
}

impl Changing {
    fn now(&self) -> &[u8] {
        &self.versions[usize::from(self.read >= self.switch)]
    }
}

impl IoRead for Changing {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let bytes = self.now();
        let at = (self.pos as usize).min(bytes.len());
        let n = buf.len().min(bytes.len() - at);
        buf[..n].copy_from_slice(&bytes[at..at + n]);
        self.pos += n as u64;
        self.read += n as u64;
        Ok(n)
    }
}

impl Seek for Changing {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let len = self.now().len() as u64;
        self.pos = match to {
            SeekFrom::Start(at) => at,
            SeekFrom::Current(by) => self.pos.saturating_add_signed(by),
            SeekFrom::End(by) => len.saturating_add_signed(by),
        };
        Ok(self.pos)
    }
}

impl Stamped for Changing {
    fn stamp(&self) -> io::Result<Option<Stamp>> {
        let switched = self.read >= self.switch;
        Ok(Some(Stamp {
            len: self.now().len() as u64,
            modified: None,
            changed: (i64::from(switched), 0),
            inode: 1,
        }))
    }
}

/// A change made to a source's bytes.
type Change = Box<dyn FnOnce(&mut Vec<u8>)>;

/// A source that changes as it is read: once `at` bytes were read in
/// all, over every reading, `change` is made to its bytes; its stamp
/// gives their length, and moves otherwise only when `stamp_moves`.
struct Changes {
    bytes: Vec<u8>,
    at: u64,
    change: Option<Change>,
    stamp_moves: bool,
    moved: bool,
    read: u64,
    pos: u64,
}

impl IoRead for Changes {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.read >= self.at {
            if let Some(change) = self.change.take() {
                change(&mut self.bytes);
                self.moved |= self.stamp_moves;
            }
        }
        let room = match self.change {
            Some(_) => usize::try_from(self.at - self.read).unwrap_or(usize::MAX),
            None => usize::MAX,
        };
        let at = (self.pos as usize).min(self.bytes.len());
        let n = buf.len().min(self.bytes.len() - at).min(room);
        buf[..n].copy_from_slice(&self.bytes[at..at + n]);
        self.pos += n as u64;
        self.read += n as u64;
        Ok(n)
    }
}

impl Seek for Changes {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        self.pos = match to {
            SeekFrom::Start(at) => at,
            SeekFrom::Current(by) => self.pos.saturating_add_signed(by),
            SeekFrom::End(by) => (self.bytes.len() as u64).saturating_add_signed(by),
        };
        Ok(self.pos)
    }
}

impl Stamped for Changes {
    fn stamp(&self) -> io::Result<Option<Stamp>> {
        Ok(Some(Stamp {
            len: self.bytes.len() as u64,
            modified: None,
            changed: (i64::from(self.moved), 0),
            inode: 1,
        }))
    }
}

/// A source is imported only when it held the same bytes, its stamp
/// unmoved, through two whole readings around the import
/// ([`StoreFolder::hold`]). Each case changes the source once, at a point
/// of the reading, and is refused as a source that changed: nothing is
/// published, and no group is left open. (a) A page changes after the
/// first reading read it and before the import does. (b) After the import
/// read the file's first 64 KiB, a page there and the last page change:
/// the import holds the first page old and the last new, bytes the file
/// never held together. (c) A page the import read changes and stays
/// changed (what the import would have read again). (d) The store holds
/// the file; its stamp moves during the reading that would serve it, its
/// bytes as they were: refused, the file held as it was. (e) The file
/// grows during the first reading. The same bytes standing still are
/// imported.
#[test]
fn a_source_that_changes_around_its_import_is_refused() {
    let source = file("store-changes", 10_000);
    let len = source.len() as u64;
    assert!(len > 3 * (64 << 10), "{len}");
    let flip =
        |offset: u64| Box::new(move |bytes: &mut Vec<u8>| bytes[offset as usize] ^= 0xff) as Change;
    let last = len - 100;
    type Case = (&'static str, u64, Change, bool, bool);
    let cases: Vec<Case> = vec![
        (
            "a: after the first reading",
            len,
            flip(4096 + 100),
            false,
            false,
        ),
        (
            "b: a page the import read and one it had not",
            len + (64 << 10),
            Box::new(move |bytes: &mut Vec<u8>| {
                bytes[4096 + 100] ^= 0xff;
                bytes[last as usize] ^= 0xff;
            }),
            false,
            false,
        ),
        (
            "c: a page the import read",
            len + (64 << 10),
            flip(4096 + 100),
            false,
            false,
        ),
        (
            "d: the stamp, while the file held is checked",
            len / 2,
            Box::new(|_: &mut Vec<u8>| {}),
            true,
            true,
        ),
        (
            "e: the file grows",
            len / 2,
            Box::new(|bytes: &mut Vec<u8>| bytes.extend([0; 4096])),
            false,
            false,
        ),
    ];
    for (what, at, change, stamp_moves, held_first) in cases {
        let sim = Sim::new(17);
        let folder = open(&sim);
        let before = held_first.then(|| {
            folder.hold(NAME, Cursor::new(source.clone())).unwrap();
            content(&folder, NAME).unwrap()
        });
        let changes = Changes {
            bytes: source.clone(),
            at,
            change: Some(change),
            stamp_moves,
            moved: false,
            read: 0,
            pos: 0,
        };
        let refused = folder.hold(NAME, changes);
        assert!(
            matches!(refused, Err(StoreError::SourceChanged)),
            "{what}: {:?}",
            refused.err()
        );
        assert_eq!(content(&folder, NAME), before, "{what}");
        assert_eq!(open_groups(&folder), 0, "{what}");
    }
    let sim = Sim::new(17);
    let folder = open(&sim);
    assert!(folder.hold(NAME, Cursor::new(source)).unwrap().imported);
}

/// The SHA-256 the store records is of the bytes it imported: a source
/// replaced in place while the import reads it is not published, and is
/// imported once it stands still; the bytes read first are then not taken
/// for it either.
#[test]
fn a_source_that_changes_while_it_is_imported_is_not_published() {
    let first = file("store-changing-first", 50);
    let second = file("store-changing-second", 60);
    let sim = Sim::new(5);
    let folder = open(&sim);
    let changing = Changing {
        switch: first.len() as u64 / 2,
        versions: [first.clone(), second.clone()],
        read: 0,
        pos: 0,
    };
    let refused = folder.hold(NAME, changing);
    assert!(
        matches!(refused, Err(StoreError::SourceChanged)),
        "{:?}",
        refused.err()
    );
    assert_eq!(content(&folder, NAME), None);
    assert!(folder.hold(NAME, Cursor::new(&second)).unwrap().imported);
    assert!(!folder.hold(NAME, Cursor::new(&second)).unwrap().imported);
    assert!(folder.hold(NAME, Cursor::new(&first)).unwrap().imported);
}

/// A store that stopped (a flush the disk failed, at each flush of an
/// import in turn) fails every later hold with its reason, and a restart
/// opens it again from what is durable and imports the file whole.
#[test]
fn a_store_that_stopped_holds_nothing_until_a_restart() {
    let source = file("store-stopped", 30);
    let whole = imported(&source);
    let steps = {
        let sim = Sim::new(61);
        let folder = open(&sim);
        let at = sim.steps();
        folder.hold(NAME, Cursor::new(&source)).unwrap();
        sim.steps() - at
    };
    let mut stopped = 0;
    for k in 1..=steps {
        let sim = Sim::new(61);
        let folder = open(&sim);
        sim.place(sim.steps() + k, Fault::FailFlush);
        let fired = |sim: &Sim| sim.fired().get(&Fault::FailFlush).copied().unwrap_or(0);
        let before = fired(&sim);
        let held = folder.hold(NAME, Cursor::new(&source));
        // Past the import's last flush the fault would fail a later one:
        // the steps after it are no import's.
        if held.is_ok() && fired(&sim) == before {
            break;
        }
        match held {
            Err(StoreError::Stopped(_)) => {
                stopped += 1;
                let again = folder.hold(NAME, Cursor::new(&source));
                assert!(matches!(again, Err(StoreError::Stopped(_))), "{again:?}");
            }
            // The source file's own flush, or none after step k.
            Err(StoreError::Sources(_)) | Ok(_) => {}
            Err(other) => panic!("step {k}: {other:?}"),
        }
        drop(folder);
        sim.restart();
        let folder = open(&sim);
        folder.hold(NAME, Cursor::new(&source)).unwrap();
        assert_eq!(content(&folder, NAME).unwrap().1, whole, "step {k}");
    }
    assert!(stopped > 0);
}

/// A clean stop's checkpoint leaves the next start nothing to replay, and
/// an import leaves no more pages waiting for a checkpoint than half the
/// budget (docs/server-storage.md 11, "Checkpoints").
#[test]
fn a_clean_stop_leaves_nothing_to_replay() {
    let source = file("store-clean", 400);
    let sim = Sim::new(81);
    let folder = open(&sim);
    folder.hold(NAME, Cursor::new(&source)).unwrap();
    assert!(
        folder.space().dirty <= small().pages.dirty_budget / 2,
        "{:?}",
        folder.space()
    );
    // A change after the import's checkpoint, stopped without one: the
    // open replays it.
    let id = folder.files()[0].1;
    folder.change(
        id,
        vec![Edit::Put {
            path: vec![vec![0x7f]],
            node: Node::Value(b"after".to_vec()),
        }],
    );
    drop(folder);
    sim.restart();
    let folder = open(&sim);
    assert!(folder.opened.replayed > 0, "{:?}", folder.opened.replayed);
    folder.close();
    drop(folder);
    sim.restart();
    let folder = open(&sim);
    assert_eq!(folder.opened.replayed, 0);
    assert_eq!(content(&folder, NAME).unwrap().0, id);
}

/// A store whose page budget no import here reaches, so that an import
/// takes no checkpoint of its own, as an import of less than half the
/// budget on a server; log segments of 256 KiB, so that an import spans
/// several.
fn unhurried() -> om_store::store::Config {
    let mut config = small();
    config.pages.dirty_budget = 1 << 20;
    config.log.segment_size = 256 << 10;
    config.log.max_payload = 128 << 10;
    config
}

/// Starts killed during an import, again and again (review of #1872, P1-1
/// and rounds 2 and 3, P0-1). Each open after a kill discards the group the
/// kill left open and takes a checkpoint of what it replayed and discarded
/// before the first hold, so it replays at most what the stop before it
/// cut, one attempt, never the attempts before it. The log keeps what the
/// older of the two kept checkpoints needs, the entries since the open
/// before, so it holds the segments of the last two attempts at a kill and
/// of the last one after an open, whatever the number of kills: at most two
/// whole imports' segments and one more, and one import's and one more.
/// After a clean start, its clean stop and one more start, that start
/// replays nothing and takes no checkpoint, so the log still holds the
/// clean start's import, until that start's own clean stop lets it go to
/// its last segment alone. After every open and stop the two kept
/// checkpoints are at different entries. The parts are flushed every 32
/// KiB, so that what an import cut half way wrote is durable. Run with two
/// kills and with ten.
#[test]
fn a_start_killed_during_an_import_again_and_again_replays_one_attempt_at_most() {
    let source = file("store-killed", 6_000);
    let open = |sim: &Sim| {
        StoreFolder::open_with(Arc::new(sim.fs()), &sim.random(), unhurried())
            .unwrap()
            .with_batch(PARTS)
            .with_flush_parts(32 << 10)
    };
    let segments = |folder: &StoreFolder| folder.segments().count;
    // An import not cut: its disk calls, its entries, and the segments the
    // log holds after it on a new store, the open's included.
    let (steps, entries, import) = {
        let sim = Sim::new(5);
        let folder = open(&sim);
        let (at, first) = (sim.steps(), folder.view().position().index);
        folder.hold(NAME, Cursor::new(&source)).unwrap();
        let entries = folder.view().position().index - first;
        (sim.steps() - at, entries, segments(&folder))
    };
    assert!(import >= 2, "an import spans segments: {import}");
    for kills in [2u64, 10] {
        let sim = Sim::new(50 + kills);
        // Each start's entries replayed and log segments after its open,
        // and the log's segments at its kill.
        let mut starts = Vec::new();
        let mut at_kills = Vec::new();
        for kill in 0..kills {
            let folder = open(&sim);
            folder.kept_apart();
            // The first opens a new store; every later one discards the
            // attempt the kill before it cut, and checkpoints.
            let discarded = folder.opened.discarded.is_some();
            assert_eq!(discarded, kill > 0, "{kills} kills: start {kill}");
            assert_eq!(folder.compacted.checkpoints, u64::from(discarded));
            starts.push((folder.opened.replayed, segments(&folder)));
            sim.place(sim.steps() + steps / 2, Fault::Crash);
            assert!(
                folder.hold(NAME, Cursor::new(&source)).is_err(),
                "kill {kill}"
            );
            at_kills.push(segments(&folder));
            drop(folder);
            sim.restart();
        }
        let folder = open(&sim);
        folder.kept_apart();
        starts.push((folder.opened.replayed, segments(&folder)));
        assert!(starts[1].0 > 0, "{kills} kills: {starts:?}");
        for (start, (replayed, held)) in starts.iter().enumerate() {
            assert!(
                *replayed <= entries && *held <= import + 1,
                "{kills} kills: start {start} replayed {replayed} entries (an import is \
                 {entries}), the log {held} segments (an import's {import}): {starts:?}"
            );
        }
        assert!(
            at_kills.iter().all(|&held| held <= 2 * import + 1),
            "{kills} kills: the log at each kill {at_kills:?} (an import's {import})"
        );
        // The clean start that follows, its clean stop, one more start and
        // its clean stop.
        assert!(folder.hold(NAME, Cursor::new(&source)).unwrap().imported);
        folder.close();
        folder.kept_apart();
        let stopped = segments(&folder);
        assert!(stopped <= import + 1, "{kills} kills: after the clean stop");
        drop(folder);
        sim.restart();
        let folder = open(&sim);
        folder.kept_apart();
        assert_eq!(
            folder.opened.replayed, 0,
            "{kills} kills: after the clean stop"
        );
        assert_eq!(folder.compacted.checkpoints, 0);
        assert_eq!(segments(&folder), stopped, "{kills} kills: one more start");
        assert!(!folder.hold(NAME, Cursor::new(&source)).unwrap().imported);
        assert_eq!(content(&folder, NAME).unwrap().1, imported(&source));
        folder.close();
        folder.kept_apart();
        assert_eq!(segments(&folder), 1, "{kills} kills: its clean stop");
        drop(folder);
        sim.restart();
        assert_eq!(open(&sim).opened.replayed, 0, "{kills} kills");
        eprintln!(
            "{kills} kills, an import of {entries} entries, {steps} disk calls and {import} \
             segments: each start's entries replayed and log segments {starts:?}; the log at \
             each kill {at_kills:?}; after the clean stop {stopped}"
        );
    }
}

/// How a run of a history ends.
#[derive(Clone, Copy, Debug)]
enum End {
    Clean,
    Killed,
}

/// The page a history damages once its last run ended: the root page of a
/// file's tree or of the store's own tree, as the store's view names it at
/// that end, or the store's tree's root as the last clean stop's checkpoint
/// names it.
#[derive(Clone, Copy, Debug)]
enum Damaged {
    File(&'static str),
    Store,
    StoreAtLastStop,
}

/// What the open after the damage does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Outcome {
    /// It falls back to the older kept checkpoint, replays the log from it
    /// and records an incident; every file is equal to its source.
    FallsBack,
    /// It opens on the newest checkpoint, which does not name the page.
    Opens,
    /// It is refused: both kept checkpoints name the page.
    Refused,
}

/// The store keeps two checkpoints so that a root page of the newest
/// version that does not check falls back to the older one and the log
/// from it (review of #1872, round 2, P0-1), and an open checkpoints only
/// when it discarded a group a stop left open, so that a start does not
/// move that window (round 3, P0-1). The review's histories, on a store
/// whose page budget no import reaches, as a server's: A and B imported in
/// the first run, C in the second where a history imports it; 8 bytes of
/// one root page damaged after the last run; then an open. Each ends as
/// before round 1 (`198862c4a`): where the older kept checkpoint has an
/// earlier copy of the page, a fallback to it, a replay from it, an
/// incident, every file equal to its source and held without an import,
/// and after the run's clean stop a start that replays nothing; where no
/// kept checkpoint names the page (the store's root a killed start's own
/// entry made), an open; where both name it (A's root after two clean
/// stops), a refusal: a page older than the window has one copy. With a
/// checkpoint at every open (round 2), every history with a start opened
/// and killed after the last clean stop that damages a file's root was
/// refused, and the store's root the killed start made fell back.
#[test]
fn a_damaged_root_page_falls_back_wherever_the_older_checkpoint_has_an_earlier_copy() {
    use om_store::apply::TreeId;
    use {Damaged::*, End::*, Outcome::*};
    let try_open = |sim: &Sim| {
        StoreFolder::open_with(Arc::new(sim.fs()), &sim.random(), unhurried())
            .map(|folder| folder.with_batch(PARTS))
    };
    let sources = [
        ("A.fmp12", file("store-fallback-a", 300)),
        ("B.fmp12", file("store-fallback-b", 320)),
        ("C.fmp12", file("store-fallback-c", 340)),
    ];
    let bytes_of = |name: &str| &sources.iter().find(|(n, _)| *n == name).unwrap().1;
    let digests: BTreeMap<&str, [u8; 32]> = sources
        .iter()
        .map(|(name, bytes)| (*name, imported(bytes)))
        .collect();
    const AB: &[&str] = &["A.fmp12", "B.fmp12"];
    const ABC: &[&str] = &["A.fmp12", "B.fmp12", "C.fmp12"];
    const NONE: &[&str] = &[];
    type Runs = &'static [(&'static [&'static str], End)];
    let histories: [(&str, Runs, Damaged, Outcome); 9] = [
        (
            "1: C's root, after two clean stops",
            &[(AB, Clean), (ABC, Clean)],
            File("C.fmp12"),
            FallsBack,
        ),
        (
            "2: C's root, after a third start opened and killed",
            &[(AB, Clean), (ABC, Clean), (NONE, Killed)],
            File("C.fmp12"),
            FallsBack,
        ),
        (
            "3: the store's root the killed third start made",
            &[(AB, Clean), (ABC, Clean), (NONE, Killed)],
            Store,
            Opens,
        ),
        (
            "3: the store's root of the last clean stop, after the third start killed",
            &[(AB, Clean), (ABC, Clean), (NONE, Killed)],
            StoreAtLastStop,
            FallsBack,
        ),
        (
            "4: A's root, after a second start opened and killed",
            &[(AB, Clean), (NONE, Killed)],
            File("A.fmp12"),
            FallsBack,
        ),
        (
            "5: A's root, after a second start held A and B and was killed",
            &[(AB, Clean), (AB, Killed)],
            File("A.fmp12"),
            FallsBack,
        ),
        (
            "6: A's root, after two starts opened and killed",
            &[(AB, Clean), (NONE, Killed), (NONE, Killed)],
            File("A.fmp12"),
            FallsBack,
        ),
        (
            "7: B's root, after a second start opened and killed",
            &[(AB, Clean), (NONE, Killed)],
            File("B.fmp12"),
            FallsBack,
        ),
        (
            "8: A's root, after a second clean stop",
            &[(AB, Clean), (NONE, Clean)],
            File("A.fmp12"),
            Refused,
        ),
    ];
    let mut wrong = Vec::new();
    for (what, runs, damaged, outcome) in histories {
        let sim = Sim::new(41);
        let mut held = std::collections::BTreeSet::new();
        let (mut kept, mut at_stop, mut root) = (Vec::new(), None, None);
        for (run, (names, end)) in runs.iter().enumerate() {
            let folder = try_open(&sim).unwrap();
            for name in *names {
                let file = folder.hold(name, Cursor::new(bytes_of(name))).unwrap();
                assert_eq!(
                    file.imported,
                    held.insert(*name),
                    "{what}: run {run}, {name}"
                );
            }
            if let Clean = end {
                folder.close();
                at_stop = folder.view().root(TreeId::Store);
            }
            kept = folder.kept_apart();
            if run + 1 == runs.len() {
                let id = |name: &str| folder.files().into_iter().find(|(n, _)| n == name);
                root = match damaged {
                    File(name) => folder.view().root(TreeId::File(id(name).unwrap().1)),
                    Store => folder.view().root(TreeId::Store),
                    StoreAtLastStop => at_stop,
                };
            }
            drop(folder);
            sim.restart();
        }
        let page = root.unwrap().page;
        let at = page * om_store::page::PAGE_SIZE as u64;
        sim.damage(om_store::pagefile::FILE, at + 100, 8).unwrap();
        let (observed, folder) = match try_open(&sim) {
            Err(e) => {
                let said = e.to_string();
                assert!(
                    said.contains("no checkpoint in it can be used"),
                    "{what}: {said}"
                );
                eprintln!("{what}: page {page} damaged, kept {kept:?}: refused");
                (Refused, None)
            }
            Ok(folder) => {
                let opened = &folder.opened;
                eprintln!(
                    "{what}: page {page} damaged, kept {kept:?}; opened on the checkpoint of \
                     entry {}, {} entries replayed, {} incident(s)",
                    opened.checkpoint.entry.index,
                    opened.replayed,
                    opened.incidents.len()
                );
                match opened.incidents.is_empty() {
                    true => (Opens, Some(folder)),
                    false => (FallsBack, Some(folder)),
                }
            }
        };
        if observed != outcome {
            wrong.push(format!("{what}: {observed:?}, kept {kept:?}"));
            continue;
        }
        let Some(folder) = folder else { continue };
        if outcome == FallsBack {
            assert_eq!(folder.opened.checkpoint.entry.index, kept[1], "{what}");
            assert!(folder.opened.replayed > 0, "{what}");
        }
        for name in &held {
            let file = folder.hold(name, Cursor::new(bytes_of(name))).unwrap();
            assert!(!file.imported, "{what}: {name}");
            assert_eq!(
                content(&folder, name).unwrap().1,
                digests[name],
                "{what}: {name}"
            );
        }
        // The run that fell back stops cleanly; the next start replays
        // nothing, every file still equal.
        folder.close();
        folder.kept_apart();
        drop(folder);
        sim.restart();
        let folder = try_open(&sim).unwrap();
        assert_eq!(folder.opened.replayed, 0, "{what}");
        for name in &held {
            assert!(
                !folder
                    .hold(name, Cursor::new(bytes_of(name)))
                    .unwrap()
                    .imported
            );
            assert_eq!(
                content(&folder, name).unwrap().1,
                digests[name],
                "{what}: {name}"
            );
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// What an open that discarded a group keeps of the fallback (review of
/// #1872, round 3, P0-1): its checkpoint replaces the older kept one, so
/// the older is then the checkpoint before it, and a page written before
/// that one has no earlier copy on disk any more, where before round 1 (no
/// checkpoint at an open, and a log that grew with every kill) the
/// checkpoint before that one kept it. Run 1 imports A and stops cleanly;
/// run 2 imports B, then is killed during C's import; run 3 opens, discards
/// C's group, checkpoints, and is killed. The root pages written since the
/// older kept checkpoint, the store's own tree's and B's, fall back to it,
/// the log replayed from it and every file equal; A's root, which both
/// kept checkpoints name, is refused, as after two clean stops: a page
/// older than the window has one copy, which is what a backup is for.
///
/// And with two starts in a row killed during C's import (round 4, P1-1):
/// run 3 opens, discards and checkpoints, and is killed during C's import
/// again; run 4 opens, discards, checkpoints, and is killed. Each such open
/// moves the window, so the older kept checkpoint is now run 3's, which
/// names B's root too: B, published in the first killed run, has no
/// fallback any more and its root damaged is refused, as A's is; the
/// store's own tree still falls back.
#[test]
fn an_open_that_discarded_an_import_keeps_a_fallback_for_what_was_written_since_the_checkpoint_before_its_own(
) {
    use om_store::apply::TreeId;
    let try_open = |sim: &Sim| {
        StoreFolder::open_with(Arc::new(sim.fs()), &sim.random(), unhurried())
            .map(|folder| folder.with_batch(PARTS).with_flush_parts(32 << 10))
    };
    let (a, b, c) = (
        file("store-cover-a", 300),
        file("store-cover-b", 320),
        file("store-cover-c", 3_000),
    );
    let (whole_a, whole_b) = (imported(&a), imported(&b));
    // C's import alone: its disk calls.
    let steps = {
        let sim = Sim::new(5);
        let folder = try_open(&sim).unwrap();
        let at = sim.steps();
        folder.hold("C.fmp12", Cursor::new(&c)).unwrap();
        sim.steps() - at
    };
    let cases = [1, 2].into_iter().flat_map(|kills| {
        ["the store's tree", "B, imported by the killed run", "A"].map(|damaged| (kills, damaged))
    });
    for (kills, damaged) in cases {
        let sim = Sim::new(43);
        let folder = try_open(&sim).unwrap();
        assert!(folder.hold("A.fmp12", Cursor::new(&a)).unwrap().imported);
        folder.close();
        drop(folder);
        sim.restart();
        let folder = try_open(&sim).unwrap();
        assert!(folder.hold("B.fmp12", Cursor::new(&b)).unwrap().imported);
        sim.place(sim.steps() + steps / 2, Fault::Crash);
        assert!(folder.hold("C.fmp12", Cursor::new(&c)).is_err());
        drop(folder);
        sim.restart();
        let mut folder = try_open(&sim).unwrap();
        assert!(folder.opened.discarded.is_some());
        assert_eq!(folder.compacted.checkpoints, 1);
        if kills == 2 {
            // The second start killed during C's import: it holds A and B,
            // neither imported again, and is cut 30 % into C's.
            for (name, bytes) in [("A.fmp12", &a), ("B.fmp12", &b)] {
                assert!(!folder.hold(name, Cursor::new(bytes)).unwrap().imported);
            }
            sim.place(sim.steps() + steps * 3 / 10, Fault::Crash);
            assert!(folder.hold("C.fmp12", Cursor::new(&c)).is_err());
            drop(folder);
            sim.restart();
            folder = try_open(&sim).unwrap();
            assert!(folder.opened.discarded.is_some());
            assert_eq!(folder.compacted.checkpoints, 1);
        }
        let damaged = match (kills, damaged) {
            // After two such starts both kept checkpoints name B's root.
            (2, "B, imported by the killed run") => "B, after two killed runs",
            (_, damaged) => damaged,
        };
        let kept = folder.kept_apart();
        let tree = match damaged {
            "the store's tree" => TreeId::Store,
            "A" => TreeId::File(folder.files()[0].1),
            _ => TreeId::File(folder.files()[1].1),
        };
        let refused = matches!(damaged, "A" | "B, after two killed runs");
        let page = folder.view().root(tree).unwrap().page;
        drop(folder);
        sim.restart();
        let at = page * om_store::page::PAGE_SIZE as u64;
        sim.damage(om_store::pagefile::FILE, at + 100, 8).unwrap();
        let opened = try_open(&sim);
        if refused {
            let said = opened.map(drop).unwrap_err().to_string();
            assert!(said.contains("no checkpoint in it can be used"), "{said}");
            eprintln!("{kills} kill(s), {damaged}: page {page} damaged, kept {kept:?}: refused");
            continue;
        }
        let folder = opened.unwrap();
        eprintln!(
            "{kills} kill(s), {damaged}: page {page} damaged, kept {kept:?}; opened on the \
             checkpoint of entry {}, {} entries replayed",
            folder.opened.checkpoint.entry.index, folder.opened.replayed
        );
        assert_eq!(folder.opened.checkpoint.entry.index, kept[1], "{damaged}");
        assert!(!folder.opened.incidents.is_empty(), "{damaged}");
        for (name, bytes, whole) in [("A.fmp12", &a, whole_a), ("B.fmp12", &b, whole_b)] {
            assert!(!folder.hold(name, Cursor::new(bytes)).unwrap().imported);
            assert_eq!(content(&folder, name).unwrap().1, whole, "{damaged}");
        }
        assert!(content(&folder, "C.fmp12").is_none(), "{damaged}");
    }
}

/// Starts killed with no import in flight, again and again (review of
/// #1872, round 3, P0-1): an open that replayed only published entries
/// takes no checkpoint, so each start replays what was published since the
/// newest kept checkpoint: one `session` entry for each start since it, and
/// what those starts imported. A clean stop's checkpoint ends that, and so
/// does an import's own once the pages waiting pass half the budget. After
/// a clean stop, ten starts each hold A and are killed; the eleventh
/// imports B, and it and two more are killed after holding it; then a
/// clean start, its stop, and a start that replays nothing. On a store
/// whose budget no import reaches, as a server's, where the eleventh
/// start's replay is its ten predecessors' `session` entries and B's import
/// is replayed by every later start; and on one whose budget B's import
/// passes, whose own checkpoint ends the replay at its publication.
#[test]
fn starts_killed_with_no_import_in_flight_replay_what_was_published_since_the_newest_checkpoint() {
    let a = file("store-idle-a", 300);
    let b = file("store-idle-b", 2_000);
    for config in [unhurried(), small()] {
        let hurried = config.pages.dirty_budget == small().pages.dirty_budget;
        let open = |sim: &Sim| {
            StoreFolder::open_with(Arc::new(sim.fs()), &sim.random(), config)
                .unwrap()
                .with_batch(PARTS)
        };
        // B's import alone: its entries.
        let entries = {
            let sim = Sim::new(7);
            let folder = open(&sim);
            let first = folder.view().position().index;
            folder.hold("B.fmp12", Cursor::new(&b)).unwrap();
            folder.view().position().index - first
        };
        let sim = Sim::new(61);
        let folder = open(&sim);
        assert!(folder.hold(NAME, Cursor::new(&a)).unwrap().imported);
        folder.close();
        drop(folder);
        sim.restart();
        let mut replays = Vec::new();
        for start in 0..14u64 {
            let folder = open(&sim);
            folder.kept_apart();
            assert!(folder.opened.discarded.is_none(), "start {start}");
            assert_eq!(folder.compacted.checkpoints, 0, "start {start}");
            replays.push(folder.opened.replayed);
            assert!(!folder.hold(NAME, Cursor::new(&a)).unwrap().imported);
            if start >= 10 {
                let held = folder.hold("B.fmp12", Cursor::new(&b)).unwrap();
                assert_eq!(held.imported, start == 10, "start {start}");
            }
            drop(folder);
            sim.restart();
        }
        eprintln!(
            "the budget {}: B's import {entries} entries; each start's entries replayed \
             {replays:?}",
            config.pages.dirty_budget
        );
        // One `session` entry for each start since the clean stop.
        assert_eq!(
            replays[..=10],
            (0..=10).collect::<Vec<_>>()[..],
            "{replays:?}"
        );
        for start in 11..14 {
            let expected = match hurried {
                false => start + entries,
                // From B's own checkpoint, at or just before its
                // publication: the starts after it.
                true => replays[11] + (start - 11),
            };
            assert_eq!(replays[start as usize], expected, "{replays:?}");
        }
        assert!(!hurried || replays[11] < 11, "{replays:?}");
        let folder = open(&sim);
        assert!(!folder.hold(NAME, Cursor::new(&a)).unwrap().imported);
        assert!(!folder.hold("B.fmp12", Cursor::new(&b)).unwrap().imported);
        folder.close();
        folder.kept_apart();
        drop(folder);
        sim.restart();
        let folder = open(&sim);
        assert_eq!(folder.opened.replayed, 0);
        assert_eq!(content(&folder, "B.fmp12").unwrap().1, imported(&b));
    }
}

/// A file whose `.fmp12` changes before every start, no change reaching the
/// store's copy, is imported again at each, in place of the copy before
/// (review of #1872, P2-3, and rounds 2 and 3). A start that follows a
/// clean stop takes no checkpoint (round 3, P0-1), so the older kept
/// checkpoint, the stop's before last, still reaches the copy replaced in
/// the run before, and the import needs room beside it: the page file
/// holds the live copy, the new one and that one, three at its peak, which
/// is what the fallback costs. Each clean stop's compaction settles the
/// copy its run replaced before its checkpoint, which replaces the
/// checkpoint that reached the copy replaced in the run before and frees
/// it; the map on disk records it free only at the next checkpoint, so the
/// next open finds it waiting again and frees it before the import, which
/// reuses it (round 3: an open that freed nothing left it to the stop's
/// checkpoint, which grew the page file for what it wrote, to 809.6 MB for
/// a 99 MB file). After every open from the fourth only the copy the run
/// before replaced waits; the page file stops growing from the fifth start.
/// Seven starts on a store whose budget no import reaches, as a server's,
/// the source alternating between two versions of 20,000 and 20,100 tasks,
/// each stopped cleanly: a tree whose leaves a second pass reads; and again
/// on a budget each import passes half of, so that it checkpoints at its
/// publication, the copy it replaced settled before that checkpoint (round
/// 3: settled only at the stop, it was held one checkpoint more and the
/// page file grew a fourth copy). Settled after the checkpoint instead, or
/// by a single pass, the copy's pages were held for a map on disk that
/// recorded them unsettled (server-storage-format.md 4.5, "Holds", round 2,
/// P2-1), and the page file grew a copy more.
#[test]
fn a_file_imported_again_at_every_start_keeps_its_page_file_level() {
    let sources = [file("store-again-a", 20_000), file("store-again-b", 20_100)];
    for budget in [unhurried().pages.dirty_budget, 250] {
        imported_again_at_every_start(&sources, budget);
    }
}

fn imported_again_at_every_start(sources: &[Vec<u8>; 2], budget: u64) {
    let mut config = unhurried();
    config.pages.dirty_budget = budget;
    let sim = Sim::new(31);
    let open = |sim: &Sim| {
        StoreFolder::open_with(Arc::new(sim.fs()), &sim.random(), config)
            .unwrap()
            .with_batch(PARTS)
    };
    let newest = |folder: &StoreFolder| {
        let kept = folder.lock().store.checkpoints();
        kept.iter().map(|kept| kept.number).max().unwrap_or(0)
    };
    let mut own = 0;
    // After each open, the pages it freed and those still dying; after
    // each stop, those its compaction freed, those still dying, those in
    // use by the newest version (the live copy and the store's own tree),
    // and the page file's pages.
    let mut starts = Vec::new();
    for start in 0..7 {
        let folder = open(&sim);
        folder.kept_apart();
        assert_eq!(folder.compacted.checkpoints, 0, "start {start}");
        let opened = (folder.compacted.freed, folder.space().dying);
        let before = newest(&folder);
        let held = folder.hold(NAME, Cursor::new(&sources[start % 2])).unwrap();
        assert!(held.imported, "start {start}");
        own += newest(&folder) - before;
        drop(held);
        let freed = folder.compact_at_stop().freed;
        folder.kept_apart();
        let space = folder.space();
        let live = space.end - 1 - space.free - space.dying;
        starts.push((opened, (freed, space.dying, live, space.end)));
        drop(folder);
        sim.restart();
    }
    // One copy: what the run replaced, settled and waiting after its stop.
    let copy = starts[1].1 .1;
    let level = starts[4].1 .3;
    eprintln!(
        "budget {budget}, {own} checkpoints of the imports' own: ((freed, dying) after each \
         open, (freed, dying, live, pages) after its stop): {starts:?}; a copy {copy} pages, the \
         page file {level} pages from the fifth start"
    );
    assert_eq!(own > 0, budget < 1000, "budget {budget}: {own}");
    for (start, &((freed, dying), (_, waiting, _, _))) in starts.iter().enumerate() {
        // From the fourth open, the copy replaced two runs before is
        // freed and only the run before's waits; after each stop, the
        // run's own.
        if start >= 3 {
            assert!(
                freed + 8 >= copy && dying <= copy + 8,
                "open {start}: {starts:?}"
            );
        }
        assert!(waiting <= copy + 8, "stop {start}: {starts:?}");
    }
    assert!(
        starts[4..].iter().all(|&(_, (.., end))| end == level),
        "{starts:?}"
    );
}

/// A compaction frees every page its checkpoint lets go, also past the
/// 4,096 dying pages the checkpoint's own freeing examines (review of
/// #1872, round 3, P3-1: without the passes after the checkpoint those
/// waited, and the next checkpoint, which takes free pages for what it
/// writes and grows the page file when they fall short, grew it instead of
/// reusing them). 4,400 values of 15,000 bytes, a page each, are written to
/// a file's tree and checkpointed by a clean stop, then removed and
/// settled by the next; the stop after that, whose checkpoint replaces the
/// last one to reach them, frees them all.
#[test]
fn a_compaction_frees_every_page_its_checkpoint_lets_go() {
    const PAGES: u32 = 4_400;
    let mut config = unhurried();
    config.log.segment_size = 8 << 20;
    config.log.max_payload = 2 << 20;
    let open = |sim: &Sim| {
        StoreFolder::open_with(Arc::new(sim.fs()), &sim.random(), config)
            .unwrap()
            .with_batch(PARTS)
    };
    let key = |i: u32| vec![[&[0x7e_u8][..], &i.to_be_bytes()].concat()];
    let all: Vec<u32> = (0..PAGES).collect();
    let sim = Sim::new(37);
    let folder = open(&sim);
    let id = folder
        .hold(NAME, Cursor::new(file("store-many-pages", 20)))
        .unwrap()
        .id;
    for chunk in all.chunks(100) {
        let puts = chunk.iter().map(|&i| Edit::Put {
            path: key(i),
            node: Node::Value(vec![i as u8; 15_000]),
        });
        folder.change(id, puts.collect());
    }
    folder.close();
    for chunk in all.chunks(500) {
        folder.change(id, chunk.iter().map(|&i| Edit::delete(key(i))).collect());
    }
    folder.close();
    let waiting = folder.space().dying;
    drop(folder);
    sim.restart();
    let folder = open(&sim);
    let freed = folder.compact_at_stop().freed;
    let space = folder.space();
    eprintln!(
        "{waiting} pages waiting; the stop freed {freed}, {} wait after it",
        space.dying
    );
    assert!(waiting >= u64::from(PAGES), "{waiting}");
    assert!(
        freed >= u64::from(PAGES) && space.dying < 64,
        "{freed} {space:?}"
    );
}

/// A compaction that fails at an open (a full disk, or a write or a flush
/// the disk fails, at each disk call of the open's compaction in turn)
/// refuses the start in the server's words for an open: the folder named,
/// that the store opened and the checkpoint after it failed, why, and what
/// to do, making room for a full disk, else starting again and what to do
/// if it fails the same way; never the hold's "nothing of the file was
/// published". The next start without the fault opens, the file whole and
/// held without an import (review of #1872, round 2, P2-3 and P3-2: a
/// compaction whose failure the open ignored was found by no test, and its
/// failure spoke of a hold). The open compacts because it discards the
/// group of an import the stop before it cut (round 3, P0-1).
#[test]
fn a_compaction_that_fails_at_an_open_refuses_the_start() {
    let source = file("store-compaction", 300);
    let whole = imported(&source);
    let other = file("store-compaction-cut", 1_000);
    let run = |sim: &Sim| {
        let folder = open(sim).with_flush_parts(4 << 10);
        folder.hold(NAME, Cursor::new(&source)).unwrap();
        folder.close();
        folder
    };
    // The other file's import alone, after the first's: its disk calls.
    let steps = {
        let sim = Sim::new(27);
        let folder = run(&sim);
        let at = sim.steps();
        folder.hold("Other.fmp12", Cursor::new(&other)).unwrap();
        sim.steps() - at
    };
    let made = || {
        let sim = Sim::new(27);
        let folder = run(&sim);
        // Its import cut half way, its group left open for the next open
        // to discard.
        sim.place(sim.steps() + steps / 2, Fault::Crash);
        assert!(folder.hold("Other.fmp12", Cursor::new(&other)).is_err());
        drop(folder);
        sim.restart();
        sim
    };
    // The open's disk calls before its compaction, and with it.
    let calls = |compacting: bool| {
        let sim = made();
        let at = sim.steps();
        let opened = match compacting {
            true => try_open(&sim),
            false => StoreFolder::open_uncompacted(Arc::new(sim.fs()), &sim.random(), small()),
        };
        let calls = sim.steps() - at;
        drop(opened.unwrap());
        calls
    };
    let (before, all) = (calls(false), calls(true));
    assert!(all > before, "{before} {all}");
    let mut refused = BTreeMap::new();
    for fault in [Fault::NoSpace, Fault::FailWrite, Fault::FailFlush] {
        for k in before + 1..=all {
            let sim = made();
            sim.place(sim.steps() + k, fault);
            let opened = try_open(&sim);
            // Past the compaction's last call the fault applies to.
            if !sim.fired().contains_key(&fault) {
                assert!(opened.is_ok(), "{fault:?} at call {k}: {:?}", opened.err());
                continue;
            }
            let said = match opened {
                Err(e @ StoreError::NotCompacted { .. }) => {
                    e.at(Path::new("/srv/store")).to_string()
                }
                Ok(_) => panic!("{fault:?} at call {k} of {all}: the open went on"),
                Err(e) => panic!("{fault:?} at call {k} of {all}: {e}"),
            };
            let opened_words = "/srv/store opened, but the checkpoint after its open failed";
            assert!(said.contains(opened_words), "{said}");
            assert!(
                !said.contains("published") && !said.contains("is held"),
                "{said}"
            );
            let full = fault == Fault::NoSpace;
            assert_eq!(said.contains("make room on that disk"), full, "{said}");
            assert_eq!(said.contains("if it fails the same way"), !full, "{said}");
            if !refused.contains_key(&fault) {
                eprintln!("{fault:?} at call {k} of {all}: {said}");
            }
            *refused.entry(fault).or_insert(0) += 1;
            sim.restart();
            let folder = open(&sim);
            assert!(!folder.hold(NAME, Cursor::new(&source)).unwrap().imported);
            assert_eq!(content(&folder, NAME).unwrap().1, whole);
        }
    }
    eprintln!(
        "refused starts: {refused:?}, the compaction's calls {}..={all}",
        before + 1
    );
    assert_eq!(refused.len(), 3, "{refused:?}");
}

/// An open that reports incidents no administrator acknowledged (here the
/// incident journal lost, which the store records; then, at the third
/// start, the newest copy of `state` damaged, which the store records as a
/// last batch that may be lost) writes them and raises one alert for the
/// store, at every start until they are acknowledged, counting each
/// incident once: the open's note that the last batch may be lost is the
/// incident's, not one more (before round 1 of #1872 the alert said "3
/// incident(s)" for these two). Each start stops cleanly, so that no batch
/// follows the checkpoint the third start opens on.
#[test]
fn incidents_are_alerted_at_each_start() {
    let sim = Sim::new(91);
    open(&sim).close();
    sim.fs().remove("incidents").unwrap();
    sim.fs().flush_folder("").unwrap();
    for start in 0..3 {
        sim.restart();
        if start == 2 {
            damage_newest_state(&sim);
        }
        let folder = open(&sim);
        let incidents = folder.opened.incidents.len();
        assert!(incidents > 0, "start {start}");
        assert_eq!(folder.opened.last_batch_may_be_lost, start == 2);
        let events = EventLog::new("test".into());
        folder.report(&events);
        let alerts = events.alerts();
        assert_eq!(alerts.len(), 1, "start {start}: {alerts:?}");
        let counted = format!("{incidents} incident(s) no administrator has acknowledged");
        assert!(alerts[0].message.contains(&counted), "{alerts:?}");
        assert!(
            !alerts[0].message.contains("And the last batch"),
            "{alerts:?}"
        );
        folder.close();
    }
}

/// Damage the newest of `state`'s two copies, as a disk might: the next
/// open passes it over.
fn damage_newest_state(sim: &Sim) {
    use om_store::state::{FILE, SLOT};
    let state = sim.durable(FILE).unwrap();
    let number = |slot: usize| {
        let at = slot * SLOT + 16;
        u64::from_le_bytes(state[at..at + 8].try_into().unwrap())
    };
    let newest = usize::from(number(1) > number(0));
    sim.damage(FILE, (newest * SLOT + 40) as u64, 4).unwrap();
}

/// A disk that fills while a file is imported is reported as a full disk
/// at whatever write it fills, never as the file's fault, and the next
/// start with room holds the file whole: disks of 25 sizes between what
/// the folder takes empty and what it takes with the file, and a full disk
/// at each disk call of an import whose page budget (`small`) makes it
/// checkpoint, so that the disk fills at checkpoints too. Before round 1 of
/// #1872 a disk that filled during the parts gave "the import refused the
/// file", which hosting logged and alerted as a file the import refuses;
/// a checkpoint's full disk reported as the store's refusal was found by
/// no test (round 2, P2-3).
#[test]
fn a_disk_that_fills_during_an_import_says_so() {
    let source = file("store-full", 2_000);
    let whole = imported(&source);
    let used = |sim: &Sim| -> u64 {
        sim.image()
            .iter()
            .filter_map(|(_, bytes)| bytes.as_ref())
            .map(|bytes| bytes.len() as u64)
            .sum()
    };
    let (base, grown) = {
        let sim = Sim::new(71);
        let folder = open(&sim);
        let base = used(&sim);
        folder.hold(NAME, Cursor::new(&source)).unwrap();
        folder.close();
        (base, used(&sim))
    };
    // Disks between what the folder takes empty and what it takes with
    // the file: the pages fill at the parts, the last at the source file.
    // A hold that says "nothing of the file was published" is held to it:
    // the next start imports the file again (the narrow review of round 5,
    // P2-1).
    let mut in_parts = 0;
    let mut said_nothing = 0;
    for k in 0..=24 {
        let sim = Sim::new(71);
        let folder = open(&sim);
        sim.set_capacity(base + (grown - base) * k / 24);
        let mut nothing = false;
        match folder.hold(NAME, Cursor::new(&source)) {
            Ok(_) => {}
            Err(e @ StoreError::DiskFull { .. }) => {
                let said = e.to_string();
                assert!(said.contains("the disk is full"), "{k}: {said}");
                nothing = said.contains("nothing of the file was published");
                assert!(nothing, "{k}: {said}");
                in_parts += 1;
            }
            Err(e @ StoreError::Sources(_)) => {
                assert!(e.to_string().contains("the disk is full"), "{k}: {e}")
            }
            Err(e) => panic!("{k}: {e}"),
        }
        drop(folder);
        sim.set_capacity(om_store::sim::DEFAULT_CAPACITY);
        sim.restart();
        let folder = open(&sim);
        let again = folder.hold(NAME, Cursor::new(&source)).unwrap();
        assert!(
            !nothing || again.imported,
            "{k}: the hold said nothing was published, and this start holds the file"
        );
        said_nothing += usize::from(nothing);
        assert_eq!(content(&folder, NAME).unwrap().1, whole, "{k}");
    }
    assert!(in_parts > 0 && said_nothing > 0);
    // A full disk at each call of a smaller import, its checkpoints'
    // writes among them.
    let source = file("store-full-calls", 300);
    let whole = imported(&source);
    let calls = {
        let sim = Sim::new(72);
        let folder = open(&sim);
        let at = sim.steps();
        folder.hold(NAME, Cursor::new(&source)).unwrap();
        sim.steps() - at
    };
    // A full disk at the checkpoint after the publication fails the hold
    // with words of its own: the file is the store's, and the next start
    // serves it without importing it again (review of #1872, round 5,
    // note). One at the publication's own flush says the import is not
    // settled: its batch can be whole on the disk, and the next start then
    // holds the file. Whatever the hold says is held against what the next
    // start does: "nothing of the file was published" only where that
    // start imports the file again (the narrow review of round 5, P2-1),
    // and each error's clause on the store's stop against the store
    // (P2-3).
    let (mut at_checkpoints, mut after_publication) = (0, 0);
    let (mut unsettled, mut unsettled_held) = (0, 0);
    let (mut stopped_said, mut going_said) = (0, 0);
    const STOPPED: &str =
        "and the store has stopped, so no other file is held at this start either";
    for k in 1..=calls {
        let sim = Sim::new(72);
        let folder = open(&sim);
        sim.place(sim.steps() + k, Fault::NoSpace);
        let held = folder.hold(NAME, Cursor::new(&source));
        if !sim.fired().contains_key(&Fault::NoSpace) {
            continue;
        }
        let mut published = false;
        let (mut nothing, mut open_outcome) = (false, false);
        let stopped = folder.lock().store.stopped().is_some();
        match held {
            // A full disk the store went on past: the log's next segment,
            // made ahead of need, is made again at the next call.
            Ok(_) => {}
            Err(e @ (StoreError::DiskFull { .. } | StoreError::Sources(_))) => {
                let said = e.to_string();
                assert!(said.contains("the disk is full"), "call {k}: {said}");
                at_checkpoints += usize::from(said.contains("a checkpoint failed"));
                nothing = said.contains("nothing of the file was published");
            }
            Err(e @ StoreError::PublicationUnsettled { .. }) => {
                let said = e.to_string();
                for words in [
                    "filled as the file's import was made durable",
                    "the disk is full",
                    "the file is not hosted at this start",
                    "serves the file as imported if its publication reached the disk",
                    "and imports it again if not",
                ] {
                    assert!(said.contains(words), "call {k}: {said}");
                }
                assert!(!said.contains("nothing of the file"), "call {k}: {said}");
                assert_eq!(said.contains(STOPPED), stopped, "call {k}: {said}");
                (unsettled, open_outcome) = (unsettled + 1, true);
            }
            Err(e @ StoreError::ImportedUncheckpointed { .. }) => {
                let said = e.to_string();
                assert_eq!(said.contains(STOPPED), stopped, "call {k}: {said}");
                assert_eq!(
                    said.contains("; the file is not hosted at this start"),
                    !stopped,
                    "call {k}: {said}"
                );
                stopped_said += usize::from(stopped);
                going_said += usize::from(!stopped);
                for words in [
                    "the file was imported and the store holds it",
                    "the checkpoint after its import failed",
                    "the disk is full",
                    "make room on that disk",
                    "which serves the file as imported, without importing it again",
                ] {
                    assert!(said.contains(words), "call {k}: {said}");
                }
                assert!(!said.contains("nothing of the file"), "call {k}: {said}");
                (published, at_checkpoints) = (true, at_checkpoints + 1);
                after_publication += 1;
            }
            Err(e) => panic!("call {k}: {e}"),
        }
        drop(folder);
        sim.restart();
        let folder = open(&sim);
        let again = folder.hold(NAME, Cursor::new(&source)).unwrap();
        assert!(!(published && again.imported), "call {k}: imported again");
        // What the hold said, against what this start found.
        assert!(
            !nothing || again.imported,
            "call {k}: the hold said nothing was published, and this start holds the file"
        );
        said_nothing += usize::from(nothing);
        unsettled_held += usize::from(open_outcome && !again.imported);
        assert_eq!(content(&folder, NAME).unwrap().1, whole, "call {k}");
    }
    eprintln!(
        "a full disk at each of {calls} calls: {at_checkpoints} at a checkpoint, \
         {after_publication} after the publication ({stopped_said} with the store stopped, \
         {going_said} with it going on); {said_nothing} holds in all said nothing was published, \
         and the next start imported again each time; {unsettled} at the publication's flush, {unsettled_held} of them \
         held by the next start without an import"
    );
    assert!(at_checkpoints > 0 && after_publication > 0);
    // The case the words exist for: a publication whose flush failed and
    // which the next start holds all the same.
    assert!(unsettled_held > 0, "no unsettled publication was on disk");
}
