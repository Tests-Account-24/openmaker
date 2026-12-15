//! An oracle of what commits do, not a test: a seeded mix of commits run
//! through the file engine, printing for each seed a digest of every
//! reply, the tree and the file they leave, so that two builds can be shown
//! to do the same (docs/server-storage.md 5, "Moving the other readers",
//! item 5). Run it in a debug build (failed saves are a debug switch), on
//! each build to compare, and compare the lines:
//!
//! ```sh
//! cargo test -p om-server --lib -- --ignored --exact \
//!   engine::tests::commit_oracle::commit_oracle --nocapture
//! ```
//!
//! `OM_ORACLE_FIRST` sets the first seed (0), `OM_ORACLE_SEEDS` the number
//! of seeds (96), `OM_ORACLE_VERBOSE` prints the start of each reply, and
//! `OM_STORE_SHADOW` runs every operation again on the store engine's
//! backing and compares (`engine::shadow`).
//! Each seed hosts a file
//! of its own: the Tasks fixture with 6 to 21 records, a photo in record
//! 1's library and record ids issued past them, its value indexes of Name,
//! Count and Due and Name's word index stored (`StoreIndexes`), in one of
//! seven shapes (by the seed's remainder by 8): as stored (0); with drifted
//! counts and a membership another rule wrote in Name's value index, so
//! that it disagrees and commits sweep it (1); with an entry of Count's
//! index whose record list is not in the form OpenMaker writes, so that a
//! commit touching it is refused (2); one of #751's shaped trees
//! (`shaped_tree`), records, record list, indexes and library in every
//! shape a file admits (3, 7); with the index entries that hold one record
//! alone emptied, as an upload (op13) can leave them, and a record taken
//! out of another entry, then commits that sweep those keys or move records
//! into them (4); with one of nine sites of the photo's library (the
//! library, its header, the header's member list, MD5 index, glyphs and
//! count, its members, the photo's member and its reference count) in one
//! of #751's shapes, then server scripts' commits that release, take and
//! store container data (5); or with an index in another shape an upload
//! can leave (a list holding an empty value, its counts of another shape,
//! an entry with an empty value of its own, a run with a node below it),
//! or a record list in another form (6); and half of the seeds of shape 0
//! (by the seed's remainder by 16, 8) with a length header `[00]`, as a
//! value split into pieces begins, put beside the children of a node the
//! commits write beneath, so that the node reads as a value once the
//! commits took out its other children ([`length_header`]), and the Notes
//! table without a node of its own, then commits aimed at them
//! ([`header_commit`]). Then twelve operations drawn from
//! the seed: op70 edits of one to three records (a Name moved to another
//! key, Count or Due changed, Due set to a date that does not parse, a field
//! without an index changed, Name's case changed so that its keys stay, or
//! the record uploaded as it is stored), new
//! records, deletions (of records that are there and one that is not),
//! mixed batches, a commit whose save fails, a server script's commit of an
//! edit or a new record with container data or of the deletion of record 1
//! with its photo, and, once, a server script's Delete All Records, which
//! empties every index and drops the library. Each reply is the
//! operation's whole outcome (reply and notices). The line of a seed holds
//! the digest of its replies, of its tree (every node in key order with its
//! depth, key, kind and value), its verified-index marks, whether the tree
//! counts as changed since its save, and the digest of the file on disk;
//! the last line, the digest of all the lines.

use super::*;

/// `node` and everything under it, in key order, into `digest`.
pub(super) fn digest_tree(digest: &mut ring::digest::Context, node: &OwnedNode, depth: u32) {
    digest.update(&depth.to_be_bytes());
    digest.update(&(node.segment.len() as u64).to_be_bytes());
    digest.update(&node.segment);
    digest.update(&[u8::from(node.push)]);
    match &node.value {
        None => digest.update(&[0]),
        Some(value) => {
            digest.update(&[1]);
            digest.update(&(value.len() as u64).to_be_bytes());
            digest.update(value);
        }
    }
    digest.update(&(node.children.len() as u64).to_be_bytes());
    for child in &node.children {
        digest_tree(digest, child, depth + 1);
    }
}

pub(super) fn hex(digest: ring::digest::Digest) -> String {
    digest.as_ref()[..12]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

pub(super) fn key_string(id: u64) -> Vec<u8> {
    let mut key = serial::encode(id);
    key.insert(0, key.len() as u8);
    key
}

/// The seed's file before it is hosted, and how many records it has.
fn oracle_tree(seed: u64, draws: &mut Draws64) -> OwnedNode {
    if seed % 4 == 3 {
        return shaped_tree(Shaping::Seeded(seed)).0;
    }
    let count = 6 + draws.next() % 16;
    let mut tree = fixture::tree(&[], true);
    fixture::add_tasks(&mut tree, 1..=count);
    fixture::add_photo(&mut tree);
    let t = uint_segment(fixture::TABLE);
    let due = uint_segment(fixture::DUE);
    for id in 1..=count {
        if draws.next() % 3 == 0 {
            let date = format!("{}/{}/2026", 1 + draws.next() % 12, 1 + draws.next() % 28);
            tree.put(
                &[&t, &[5], &serial::encode(id), &due],
                text_node(&[], &date),
            );
        }
    }
    tree.put(
        &[&t, &[0]],
        OwnedNode::leaf(Vec::new(), key_string(count + 40)),
    );
    tree
}

/// The shapes of [`oracle_tree`] that need the indexes stored first: the
/// tree as the engine stored them, changed. Returns the record whose
/// entries were emptied, for the commits that aim at their keys.
pub(super) fn reshaped(seed: u64, tree: &mut OwnedNode, draws: &mut Draws64) -> Option<u64> {
    let t = uint_segment(fixture::TABLE);
    let name = uint_segment(fixture::NAME);
    let count = uint_segment(fixture::COUNT);
    match seed % 8 {
        4 => return Some(emptied_entries(tree, draws)),
        5 => {
            let library = |rest: &[&[u8]]| -> Vec<Vec<u8>> {
                let mut path = vec![t.clone(), vec![0x1f]];
                path.extend(rest.iter().map(|s| s.to_vec()));
                path
            };
            let member = serial::encode(fixture::PHOTO_MEMBER);
            let sites = [
                library(&[]),
                library(&[&[1]]),
                library(&[&[1], &[7]]),
                library(&[&[1], &[8]]),
                library(&[&[1], &[6]]),
                library(&[&[1], &[4]]),
                library(&[&[5]]),
                library(&[&[5], &member]),
                library(&[&[5], &member, &[0x12]]),
            ];
            let site = &sites[(draws.next() % sites.len() as u64) as usize];
            let shape = SHAPES[1 + (draws.next() % (SHAPES.len() as u64 - 1)) as usize];
            shape.give(tree, site);
            return None;
        }
        6 => {
            other_index_shape(tree, draws);
            return None;
        }
        0 => {
            let first = length_header(tree, draws);
            let second = (draws.next() % 2 == 0)
                .then(|| length_header(tree, draws))
                .flatten();
            // The Notes table named by the catalog without a node of its
            // own, which a commit of its record 0 makes ([`header_commit`]).
            tree.remove(&[&uint_segment(fixture::NOTES)]);
            return first.or(second);
        }
        _ => {}
    }
    match seed % 4 {
        1 => {
            // FileMaker's counts drift (write-path.md 5.5), and another
            // rule keyed record 1 under a key OpenMaker's rules do not give.
            let drifted = [0u8, 0, 0, 0, 0, 0, 0, 9, 0, 0, 0, 0, 0, 0, 0, 3];
            for field in [&name, &count] {
                tree.put(
                    &[t.as_slice(), &[1], field.as_slice(), &[0x10]],
                    OwnedNode::leaf(Vec::new(), drifted),
                );
            }
            tree.put(
                &[
                    t.as_slice(),
                    &[1],
                    name.as_slice(),
                    &[0],
                    &b"zzz another rule"[..],
                ],
                OwnedNode::list(
                    Vec::new(),
                    vec![OwnedNode::leaf(serial::encode(1), Vec::new())],
                ),
            );
        }
        2 => {
            // The first entry of Count's value index as a bitmap run of
            // its first record, which OpenMaker writes as a single id.
            let path: [&[u8]; 4] = [&t, &[1], &count, &[0]];
            let first = tree
                .at(&path)
                .and_then(|index| index.children.first().cloned());
            if let Some(entry) = first {
                let ids: Vec<u64> = RidList::from_owned(&entry).unwrap().iter().collect();
                if let Some(&id) = ids.first() {
                    let base = id / 32 * 32;
                    let word = 1u32 << (id - base);
                    let mut runs = vec![OwnedNode::leaf(serial::encode(base), word.to_be_bytes())];
                    runs.extend(
                        ids[1..]
                            .iter()
                            .map(|&other| OwnedNode::leaf(serial::encode(other), Vec::new())),
                    );
                    runs.sort_by(|a, b| a.segment.cmp(&b.segment));
                    let at: [&[u8]; 5] = [&t, &[1], &count, &[0], &entry.segment];
                    tree.put(&at, OwnedNode::list(Vec::new(), runs));
                }
            }
        }
        _ => {}
    }
    None
}

/// The entries of Name's value and word indexes and of Count's index that
/// hold one record alone, made empty lists (a plain entry with no record),
/// as an op13 upload of an entry with its last record taken out leaves
/// them, and that record taken out of every other entry of Name's word
/// index that holds it, as an upload of each can. Returns the record.
fn emptied_entries(tree: &mut OwnedNode, draws: &mut Draws64) -> u64 {
    let t = uint_segment(fixture::TABLE);
    let ids: Vec<u64> = tree
        .at(&[&t, &[5]])
        .map(|records| {
            records
                .children
                .iter()
                .filter_map(|r| serial::decode(&r.segment))
                .collect()
        })
        .unwrap_or_default();
    let record = ids[(draws.next() % ids.len() as u64) as usize];
    for (field, kind) in [(fixture::NAME, 0), (fixture::NAME, 1), (fixture::COUNT, 0)] {
        let field = uint_segment(field);
        let path: [&[u8]; 4] = [&t, &[1], &field, &[kind]];
        let Some(index) = tree.at(&path).cloned() else {
            continue;
        };
        for entry in &index.children {
            let held: Vec<u64> = RidList::from_owned(entry)
                .map(|ids| ids.iter().collect())
                .unwrap_or_default();
            let at: [&[u8]; 5] = [&t, &[1], &field, &[kind], &entry.segment];
            if held == [record] {
                tree.put(&at, OwnedNode::list(Vec::new(), Vec::new()));
            } else if kind == 1 && held.contains(&record) {
                let kept: RidList = held.into_iter().filter(|id| *id != record).collect();
                tree.put(&at, kept.to_node(Vec::new()));
            }
        }
    }
    record
}

/// One index or record-list shape an upload can leave, drawn: Name's value
/// index a list holding an empty value of its own (#754); its counts a list
/// or a leaf of eight bytes; its first entry with an empty value of its
/// own; a run of its first entry with a node below it; or the table's
/// record list in bitmap runs, or one that does not decode (#1240).
fn other_index_shape(tree: &mut OwnedNode, draws: &mut Draws64) {
    let t = uint_segment(fixture::TABLE);
    let name = uint_segment(fixture::NAME);
    let index: [&[u8]; 4] = [&t, &[1], &name, &[0]];
    let counts: [&[u8]; 4] = [&t, &[1], &name, &[0x10]];
    match draws.next() % 6 {
        0 => {
            if let Some(node) = tree.at_mut(&index) {
                node.value = Some(Vec::new());
            }
        }
        1 => tree.put(&counts, OwnedNode::list(Vec::new(), Vec::new())),
        2 => tree.put(
            &counts,
            OwnedNode::leaf(Vec::new(), vec![0, 0, 0, 0, 0, 0, 0, 3]),
        ),
        3 => {
            if let Some(entry) = tree.at_mut(&index).and_then(|n| n.children.first_mut()) {
                entry.value = Some(Vec::new());
            }
        }
        4 => {
            let first = tree
                .at_mut(&index)
                .and_then(|n| n.children.first_mut())
                .and_then(|entry| entry.children.first_mut());
            if let Some(run) = first {
                run.push = true;
                run.children
                    .push(OwnedNode::leaf(vec![1], b"below a run".to_vec()));
            }
        }
        _ => {
            let ids: [&[u8]; 2] = [&t, &[0x0d]];
            let decodes = draws.next() % 2 == 0;
            if let Some(list) = tree.at_mut(&ids) {
                if decodes {
                    // Each record a run of one word, as a bitmap.
                    let runs: Vec<OwnedNode> = RidList::from_owned(list)
                        .map(|held| held.iter().collect::<Vec<_>>())
                        .unwrap_or_default()
                        .into_iter()
                        .map(|id| {
                            let base = id / 32 * 32;
                            (base, 1u32 << (id - base))
                        })
                        .fold(BTreeMap::<u64, u32>::new(), |mut words, (base, bit)| {
                            *words.entry(base).or_default() |= bit;
                            words
                        })
                        .into_iter()
                        .map(|(base, word)| {
                            OwnedNode::leaf(serial::encode(base), word.to_be_bytes())
                        })
                        .collect();
                    list.children = runs;
                } else {
                    list.children.push(OwnedNode::leaf(
                        vec![0xff, 0xff],
                        b"not a record id".to_vec(),
                    ));
                }
            }
        }
    }
}

/// A length header `[00]` (a value of 4, 8 or 12 bytes whose first four
/// give a total, as a value split into pieces begins, file-format.md 4.3)
/// put beside the children of a node the commits write beneath, drawn: in
/// Due's value index with one entry left, the Due of the records of the
/// others taken out, of total 0, or of total 3 with a piece `[01]` of 3
/// bytes, so that taking the last record out of that entry leaves the
/// index node reading as a value; in Name's word index or value index,
/// which a Delete All Records empties; in the table's records node
/// `[T, 05]`; beside the fields of `[T, 01]`; in Name's field node, its
/// value index replaced by the header and its counts taken out, so that
/// the node reads as a value once its word index goes; or Count's value
/// index with a header of 8 bytes and the table's last issued id `[T, 00]`
/// four bytes long, as a header is. Returns the record of Due's entry left
/// beside the header, for the commits that aim at it.
fn length_header(tree: &mut OwnedNode, draws: &mut Draws64) -> Option<u64> {
    let t = uint_segment(fixture::TABLE);
    let name = uint_segment(fixture::NAME);
    let count = uint_segment(fixture::COUNT);
    let due = uint_segment(fixture::DUE);
    let header = |total: u32, len: usize| {
        let mut value = total.to_be_bytes().to_vec();
        value.resize(len, 0);
        OwnedNode::leaf(Vec::new(), value)
    };
    // Put beneath a list (or where nothing is) only, as a file holds it:
    // an earlier draw may have made the parent a value.
    let beside = |tree: &mut OwnedNode, at: &[&[u8]], node: OwnedNode| {
        let parent = &at[..at.len() - 1];
        if tree
            .at(parent)
            .is_none_or(|parent| parent.push && parent.value.is_none())
        {
            tree.put(at, node);
        }
    };
    match draws.next() % 8 {
        variant @ (0 | 1) => {
            let index: [&[u8]; 4] = [&t, &[1], &due, &[0]];
            let entries = tree
                .at(&index)
                .map(|n| n.children.clone())
                .unwrap_or_default();
            for entry in entries.iter().skip(1) {
                for id in RidList::from_owned(entry)
                    .map(|ids| ids.iter().collect::<Vec<_>>())
                    .unwrap_or_default()
                {
                    tree.remove(&[&t, &[5], &serial::encode(id), &due]);
                }
                tree.remove(&[&t, &[1], &due, &[0], &entry.segment]);
            }
            let left = entries
                .first()
                .and_then(|entry| RidList::from_owned(entry).ok())
                .and_then(|ids| ids.iter().next());
            let at: [&[u8]; 5] = [&t, &[1], &due, &[0], &[0]];
            if variant == 0 {
                beside(tree, &at, header(0, 4));
            } else {
                beside(tree, &at, header(3, 4));
                beside(
                    tree,
                    &[&t, &[1], &due, &[0], &[1]],
                    OwnedNode::leaf(Vec::new(), b"abc".to_vec()),
                );
            }
            return left;
        }
        2 => beside(tree, &[&t, &[1], &name, &[1], &[0]], header(0, 4)),
        3 => beside(tree, &[&t, &[1], &name, &[0], &[0]], header(0, 12)),
        4 => beside(tree, &[&t, &[5], &[0]], header(0, 4)),
        5 => beside(tree, &[&t, &[1], &[0]], header(0, 4)),
        6 => {
            beside(tree, &[&t, &[1], &name, &[0]], header(0, 4));
            tree.remove(&[&t, &[1], &name, &[0x10]]);
            tree.remove(&[&t, &[1], &name, &[0x11]]);
        }
        _ => {
            beside(tree, &[&t, &[1], &count, &[0], &[0]], header(0, 8));
            tree.put(
                &[&t, &[0]],
                OwnedNode::leaf(Vec::new(), key_string(0x0001_0000)),
            );
        }
    }
    None
}

/// A commit aimed at the nodes [`length_header`] put a header beside:
/// `record`, which holds Due's entry left beside the header (or another
/// record), given another Due and Name, which takes it out of that entry
/// and puts it under another; every record but that one deleted, with its
/// Due and Name changed in the same commit or not, which leaves each index
/// holding a header with one entry or with none; a new record with a
/// Due, which joins an entry beside the header; or, in the Notes table,
/// which has no node `[T]`, a new record 0 (the only id one passes with no
/// last issued id), which makes the table's node.
fn header_commit(
    file: &Hosted,
    record: Option<u64>,
    held: &[u64],
    next_new: &mut u64,
    draws: &mut Draws64,
) -> Option<Operation> {
    let t = uint_segment(fixture::TABLE);
    let name = uint_segment(fixture::NAME);
    let due = uint_segment(fixture::DUE);
    let kind = draws.next() % 5;
    if kind == 4 {
        let note = OwnedNode::list(
            serial::encode(0),
            vec![
                text_node(&uint_segment(fixture::BODY), "a note"),
                serial_leaf(MOD_COUNT, 1),
            ],
        );
        return Some(client_commit_in(
            file,
            fixture::NOTES,
            vec![(0, Some((note, true)))],
        ));
    }
    let kept = record
        .filter(|id| held.contains(id))
        .or_else(|| held.first().copied())?;
    let date =
        |draws: &mut Draws64| format!("{}/{}/2026", 1 + draws.next() % 12, 1 + draws.next() % 28);
    let moved = |draws: &mut Draws64| -> Option<OwnedNode> {
        let mut edit = node_at(file, &[t.clone(), vec![5], serial::encode(kept)])?;
        edit.set_child(text_node(&due, &date(draws)));
        let text = NAMES[(draws.next() % NAMES.len() as u64) as usize];
        edit.set_child(text_node(&name, text));
        let count = crate::modcount::serial_value(edit.child(&[MOD_COUNT]));
        edit.set_child(serial_leaf(MOD_COUNT, count + 1));
        Some(edit)
    };
    let entries = match kind {
        0 => vec![(kept, Some((moved(draws)?, false)))],
        kind @ (1 | 2) => {
            let mut entries: Vec<_> = held
                .iter()
                .filter(|id| **id != kept)
                .map(|&id| (id, None))
                .collect();
            if kind == 1 {
                entries.push((kept, Some((moved(draws)?, false))));
            }
            entries
        }
        _ => {
            let id = *next_new;
            *next_new += 1;
            let mut new = new_record(id, draws);
            new.set_child(text_node(&due, &date(draws)));
            vec![(id, Some((new, true)))]
        }
    };
    Some(client_commit(file, entries))
}

/// The records of Tasks `file` holds, by id.
pub(super) fn records(file: &Hosted) -> Vec<u64> {
    let t = uint_segment(fixture::TABLE);
    node_at(file, &[t, vec![5]])
        .map(|records| {
            records
                .children
                .iter()
                .filter_map(|r| serial::decode(&r.segment))
                .collect()
        })
        .unwrap_or_default()
}

/// One op70 of `entries`, each a record id and the change: `None` deletes
/// it, `Some((record, new))` uploads `record`.
pub(super) fn client_commit(
    file: &Hosted,
    entries: Vec<(u64, Option<(OwnedNode, bool)>)>,
) -> Operation {
    client_commit_in(file, fixture::TABLE, entries)
}

/// [`client_commit`] of records of `table`.
fn client_commit_in(
    file: &Hosted,
    table: u64,
    entries: Vec<(u64, Option<(OwnedNode, bool)>)>,
) -> Operation {
    let t = uint_segment(table);
    let access = file
        .account(fixture::ACCOUNT)
        .and_then(|account| account.access.clone())
        .expect("Admin's privilege set");
    let mut staged = Staged::new();
    let mut list = Vec::new();
    for (id, change) in entries {
        let segment = serial::encode(id);
        match change {
            None => list.push(OwnedNode::leaf(segment, vec![COMMIT_DELETED])),
            Some((record, new)) => {
                staged.insert(vec![t.clone(), vec![5], segment.clone()], record);
                list.push(match new {
                    true => OwnedNode::leaf(segment, vec![COMMIT_NEW]),
                    false => OwnedNode::list(segment, Vec::new()),
                });
            }
        }
    }
    Operation::CommitRecords(CommitRecords {
        user: LockUser {
            connection: 1,
            txn: 7,
        },
        account: fixture::ACCOUNT.into(),
        access,
        list: OwnedNode::list(
            Vec::new(),
            vec![OwnedNode::list(t, vec![OwnedNode::list(vec![5], list)])],
        ),
        staged,
        lost: Default::default(),
        withheld: Withheld::default(),
    })
}

const NAMES: [&str; 6] = [
    "alpha",
    "beta gamma",
    "",
    "Task 1",
    "delta 2 epsilon",
    "Zeta",
];

/// Record `id` as `file` holds it, changed as `draws` decides; whether it
/// still equals the stored one.
pub(super) fn edited(file: &Hosted, id: u64, draws: &mut Draws64) -> Option<OwnedNode> {
    let t = uint_segment(fixture::TABLE);
    let mut record = node_at(file, &[t, vec![5], serial::encode(id)])?;
    let field = |f: u64| uint_segment(f);
    match draws.next() % 7 {
        0 => {
            let name = NAMES[(draws.next() % NAMES.len() as u64) as usize];
            record.set_child(text_node(&field(fixture::NAME), name));
        }
        1 => record.set_child(text_node(
            &field(fixture::COUNT),
            &(draws.next() % 5).to_string(),
        )),
        2 => record.set_child(text_node(&field(fixture::DUE), "3/4/2026")),
        3 => record.set_child(text_node(&field(fixture::DUE), "99/99/2026")),
        4 => record.set_child(text_node(&field(fixture::CODE), "no index")),
        // Another case: the same keys, another text.
        5 => {
            let name = record
                .child(&field(fixture::NAME))
                .and_then(crate::derived::cell_text)
                .unwrap_or_default();
            record.set_child(text_node(&field(fixture::NAME), &name.to_uppercase()));
        }
        // Uploaded as it is stored.
        _ => return Some(record),
    }
    let count = crate::modcount::serial_value(record.child(&[MOD_COUNT]));
    record.set_child(serial_leaf(MOD_COUNT, count.saturating_add(1)));
    Some(record)
}

pub(super) fn new_record(id: u64, draws: &mut Draws64) -> OwnedNode {
    let name = NAMES[(draws.next() % NAMES.len() as u64) as usize];
    OwnedNode::list(
        serial::encode(id),
        vec![
            text_node(&uint_segment(fixture::NAME), name),
            text_node(
                &uint_segment(fixture::COUNT),
                &(draws.next() % 5).to_string(),
            ),
            serial_leaf(MOD_COUNT, 1),
        ],
    )
}

/// A commit aimed at the keys whose entries [`emptied_entries`] emptied:
/// `record` with its Name in another case (the same keys, which the
/// disagreeing indexes sweep), another record given `record`'s Name (moved
/// into those keys), or a new record with it.
fn aimed_commit(
    file: &Hosted,
    record: u64,
    held: &[u64],
    next_new: &mut u64,
    draws: &mut Draws64,
) -> Option<Operation> {
    let t = uint_segment(fixture::TABLE);
    let name = uint_segment(fixture::NAME);
    let stored = |id: u64| node_at(file, &[t.clone(), vec![5], serial::encode(id)]);
    let aimed = stored(record)?;
    let text = aimed
        .child(&name)
        .and_then(crate::derived::cell_text)
        .unwrap_or_default();
    let bump = |mut node: OwnedNode| {
        let count = crate::modcount::serial_value(node.child(&[MOD_COUNT]));
        node.set_child(serial_leaf(MOD_COUNT, count + 1));
        node
    };
    let entries = match draws.next() % 3 {
        0 => {
            let mut edit = aimed;
            edit.set_child(text_node(&name, &text.to_uppercase()));
            vec![(record, Some((bump(edit), false)))]
        }
        1 => {
            let other = *held.iter().find(|id| **id != record)?;
            let mut edit = stored(other)?;
            edit.set_child(text_node(&name, &text));
            vec![(other, Some((bump(edit), false)))]
        }
        _ => {
            let id = *next_new;
            *next_new += 1;
            let mut new = new_record(id, draws);
            new.set_child(text_node(&name, &text));
            vec![(id, Some((new, true)))]
        }
    };
    Some(client_commit(file, entries))
}

/// A server script's commit that releases, takes or stores container data
/// in the photo's library: record 1, which holds the photo, deleted; its
/// photo replaced by an upload; a new record given record 1's photo (a
/// duplicate, which takes a reference); or every record deleted at once
/// (Delete All Records, which drops the library), once.
pub(super) fn library_commit(
    file: &Hosted,
    script: LockUser,
    held: &[u64],
    next_new: &mut u64,
    emptied: &mut bool,
    draws: &mut Draws64,
) -> Option<Operation> {
    use crate::writes::RecordWrite;
    let t = uint_segment(fixture::TABLE);
    let photo = uint_segment(fixture::PHOTO);
    let first = node_at(file, &[t.clone(), vec![5], serial::encode(1)]);
    let write = |id: u64, record: Option<OwnedNode>, new: bool, uploads| RecordWrite {
        table: fixture::TABLE,
        id,
        record,
        new,
        uploads,
    };
    let (records, bulk_delete) = match draws.next() % 4 {
        0 => {
            first.as_ref()?;
            (vec![write(1, None, false, Vec::new())], false)
        }
        1 => {
            let mut edit = first?;
            let count = crate::modcount::serial_value(edit.child(&[MOD_COUNT]));
            edit.set_child(serial_leaf(MOD_COUNT, count + 1));
            let upload = vec![(fixture::PHOTO, file_data(b"a replacing photo"))];
            (vec![write(1, Some(edit), false, upload)], false)
        }
        2 => {
            let cell = first?.child(&photo)?.clone();
            let id = *next_new;
            *next_new += 1;
            let mut new = new_record(id, draws);
            new.set_child(cell);
            (vec![write(id, Some(new), true, Vec::new())], false)
        }
        _ => {
            if *emptied || held.is_empty() {
                return None;
            }
            *emptied = true;
            let all = held
                .iter()
                .map(|&id| write(id, None, false, Vec::new()))
                .collect();
            (all, true)
        }
    };
    Some(Operation::CommitScriptRecords(CommitScriptRecords {
        user: script,
        records,
        bulk_delete,
    }))
}

#[test]
#[ignore = "an oracle to compare two builds by; run it on each and compare the lines"]
fn commit_oracle() {
    use crate::writes::RecordWrite;
    let first: u64 = std::env::var("OM_ORACLE_FIRST")
        .ok()
        .map_or(0, |first| first.parse().unwrap());
    let seeds: u64 = std::env::var("OM_ORACLE_SEEDS")
        .ok()
        .map_or(96, |seeds| seeds.parse().unwrap());
    let verbose = std::env::var_os("OM_ORACLE_VERBOSE").is_some();
    let temp = std::env::temp_dir().display().to_string();
    let mut all = ring::digest::Context::new(&ring::digest::SHA256);
    let t = uint_segment(fixture::TABLE);
    let script = LockUser {
        connection: 0x4000_0001,
        txn: 1,
    };
    let mut shadowed = super::super::ShadowCounts::default();
    for seed in first..first + seeds {
        let mut draws = Draws64::new(seed);
        let tree = oracle_tree(seed, &mut draws);
        let engine = engine();
        // The store engine's backing run as a shadow, when asked.
        if super::super::shadow::asked() {
            engine.shadow_writes();
        }
        let tag = format!("commit-oracle-{seed}");
        let (mut disk, mut file) = host(&tag, &tree);
        let indexes = [
            (fixture::NAME, 0),
            (fixture::NAME, 1),
            (fixture::COUNT, 0),
            (fixture::DUE, 0),
        ]
        .map(|(field, kind)| (t.clone(), uint_segment(field), kind))
        .to_vec();
        engine.submit(&file, Operation::StoreIndexes(StoreIndexes { indexes }));
        let mut aimed = None;
        if matches!(seed % 8, 1 | 2 | 4 | 5 | 6) || seed % 16 == 8 {
            let mut stored = node_at(&file, &[]).unwrap();
            aimed = reshaped(seed, &mut stored, &mut draws);
            drop(file);
            (disk, file) = host(&format!("{tag}-reshaped"), &stored);
        }
        let mut replies = ring::digest::Context::new(&ring::digest::SHA256);
        let mut next_new = records(&file).iter().max().copied().unwrap_or(0) + 1;
        let mut emptied = false;
        for _ in 0..12 {
            let held = records(&file);
            let pick = |draws: &mut Draws64| -> Option<u64> {
                (!held.is_empty()).then(|| held[(draws.next() % held.len() as u64) as usize])
            };
            let mut failing = false;
            let aimed_at = match (seed % 8, aimed) {
                (4, Some(record)) if draws.next() % 2 == 0 => {
                    aimed_commit(&file, record, held.as_slice(), &mut next_new, &mut draws)
                }
                (0, aimed) if seed % 16 == 8 && draws.next() % 2 == 0 => {
                    header_commit(&file, aimed, held.as_slice(), &mut next_new, &mut draws)
                }
                (5, _) if draws.next() % 2 == 0 => library_commit(
                    &file,
                    script,
                    held.as_slice(),
                    &mut next_new,
                    &mut emptied,
                    &mut draws,
                ),
                _ => None,
            };
            let operation = if let Some(operation) = aimed_at {
                operation
            } else {
                match draws.next() % 11 {
                    0..=2 => {
                        let mut entries = Vec::new();
                        for _ in 0..1 + draws.next() % 3 {
                            if let Some(id) = pick(&mut draws) {
                                if entries.iter().any(|(e, _)| *e == id) {
                                    continue;
                                }
                                if let Some(record) = edited(&file, id, &mut draws) {
                                    entries.push((id, Some((record, false))));
                                }
                            }
                        }
                        client_commit(&file, entries)
                    }
                    3 => {
                        let mut entries = Vec::new();
                        for _ in 0..1 + draws.next() % 2 {
                            entries
                                .push((next_new, Some((new_record(next_new, &mut draws), true))));
                            next_new += 1;
                        }
                        client_commit(&file, entries)
                    }
                    4 => {
                        let mut entries = vec![(next_new + 500, None)];
                        for _ in 0..1 + draws.next() % 2 {
                            if let Some(id) = pick(&mut draws) {
                                if !entries.iter().any(|(e, _)| *e == id) {
                                    entries.push((id, None));
                                }
                            }
                        }
                        client_commit(&file, entries)
                    }
                    5 => {
                        let mut entries =
                            vec![(next_new, Some((new_record(next_new, &mut draws), true)))];
                        next_new += 1;
                        let edit = pick(&mut draws);
                        if let Some(id) = edit {
                            if let Some(record) = edited(&file, id, &mut draws) {
                                entries.push((id, Some((record, false))));
                            }
                        }
                        if let Some(id) = pick(&mut draws).filter(|id| Some(*id) != edit) {
                            entries.push((id, None));
                        }
                        client_commit(&file, entries)
                    }
                    6 => {
                        failing = cfg!(debug_assertions);
                        let entries = pick(&mut draws)
                            .and_then(|id| {
                                Some((id, Some((edited(&file, id, &mut draws)?, false))))
                            })
                            .into_iter()
                            .collect();
                        client_commit(&file, entries)
                    }
                    7 | 8 => {
                        let record = match draws.next() % 3 {
                            0 => pick(&mut draws).and_then(|id| {
                                let record = edited(&file, id, &mut draws)?;
                                Some(RecordWrite {
                                    table: fixture::TABLE,
                                    id,
                                    record: Some(record),
                                    new: false,
                                    uploads: vec![(fixture::PHOTO, file_data(b"an edit's photo"))],
                                })
                            }),
                            1 => {
                                let id = next_new;
                                next_new += 1;
                                Some(RecordWrite {
                                    table: fixture::TABLE,
                                    id,
                                    record: Some(new_record(id, &mut draws)),
                                    new: true,
                                    uploads: vec![(fixture::PHOTO, file_data(&seed.to_be_bytes()))],
                                })
                            }
                            _ => held.contains(&1).then(|| RecordWrite {
                                table: fixture::TABLE,
                                id: 1,
                                record: None,
                                new: false,
                                uploads: Vec::new(),
                            }),
                        };
                        Operation::CommitScriptRecords(CommitScriptRecords {
                            user: script,
                            records: record.into_iter().collect(),
                            bulk_delete: false,
                        })
                    }
                    9 if !emptied && !held.is_empty() => {
                        emptied = true;
                        Operation::CommitScriptRecords(CommitScriptRecords {
                            user: script,
                            records: held
                                .iter()
                                .map(|&id| RecordWrite {
                                    table: fixture::TABLE,
                                    id,
                                    record: None,
                                    new: false,
                                    uploads: Vec::new(),
                                })
                                .collect(),
                            bulk_delete: true,
                        })
                    }
                    _ => {
                        let entries = pick(&mut draws)
                            .and_then(|id| {
                                Some((id, Some((edited(&file, id, &mut draws)?, false))))
                            })
                            .into_iter()
                            .collect();
                        client_commit(&file, entries)
                    }
                }
            };
            #[cfg(debug_assertions)]
            file.fail_commit_saves(failing);
            #[cfg(not(debug_assertions))]
            let _ = failing;
            let outcome = engine.submit(&file, operation);
            #[cfg(debug_assertions)]
            file.fail_commit_saves(false);
            let reply = format!("{outcome:?}").replace(&temp, "<temp>");
            if verbose {
                println!("  {}", reply.chars().take(160).collect::<String>());
            }
            replies.update(reply.as_bytes());
        }
        let store = file.read_store();
        let mut tree = ring::digest::Context::new(&ring::digest::SHA256);
        digest_tree(&mut tree, store.node(&[]).unwrap(), 0);
        let marks: Vec<String> = store
            .derived()
            .marks()
            .iter()
            .map(|((_, f, kind), agrees)| format!("{f:02x?}{kind}:{}", u8::from(*agrees)))
            .collect();
        let unsaved = store.has_unsaved_changes();
        drop(store);
        let on_disk = ring::digest::digest(&ring::digest::SHA256, &std::fs::read(&disk.0).unwrap());
        let line = format!(
            "seed {seed}: replies {} tree {} marks [{}] unsaved {unsaved} file {}",
            hex(replies.finish()),
            hex(tree.finish()),
            marks.join(" "),
            hex(on_disk)
        );
        println!("{line}");
        all.update(line.as_bytes());
        if let Some(counts) = engine.shadow_counts() {
            shadowed.add(&counts);
        }
        drop(file);
        drop(disk);
    }
    println!("all seeds: {}", hex(all.finish()));
    // What the shadow compared and did not, over every seed, when it is on.
    if super::super::shadow::asked() {
        println!("{}", shadowed.line());
    }
}
