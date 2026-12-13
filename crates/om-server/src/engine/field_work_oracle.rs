//! An oracle of what op73's field work (`UpdateTable`) and the deferred
//! field work a file is opened with (`FinishDeferredWork`) do, not a test: a
//! seeded mix of schema changes, op73s, commits, failed saves and reloads
//! run through the file engine, printing for each seed a digest of every
//! reply and of what each operation left, so that two builds can be shown
//! to do the same (docs/server-storage.md 5, "Moving the other readers",
//! item 5; #808). Run it in a debug build (failed saves are a debug switch),
//! on each build to compare, and compare the lines:
//!
//! ```sh
//! cargo test -p om-server --lib -- --ignored --exact \
//!   engine::tests::field_work_oracle::field_work_oracle --nocapture
//! ```
//!
//! `OM_ORACLE_FIRST` sets the first seed (0), `OM_ORACLE_SEEDS` the number
//! of seeds (96), `OM_ORACLE_VERBOSE` prints the start of each reply,
//! and `OM_ORACLE_CHECK` runs every operation under the checking
//! transaction (`FileEngine::check_writes`).
//!
//! Each seed hosts a file of its own. Its tree is, by the seed's remainder
//! by 5, one of #751's shaped trees (4: `shaped_tree`, records, record list,
//! indexes, library and catalogs in every shape a file admits), or the Tasks
//! fixture with 3 to 16 records (the rest), drawn: the photo in record 1's
//! library, with or without the stored calculations that read it
//! (`fixture::add_photo_calculations`) and a global container field naming
//! it; a text field of three repetitions; Due dates, some that do not
//! parse; Code values that a change to date or timestamp rewrites or keeps;
//! a Name over 1,000 characters (a value in pieces once saved); a record
//! whose modification count is the largest a serial key holds; a global
//! value; with the photo, a text field whose values name library members
//! in a container's reference form (the photo's, the next one a store
//! makes, and one only Notes' library holds) and a stored container
//! calculation whose cells count two more references to the photo. Some of Name's, Count's, Due's, Doubled's, the repeating field's
//! and Code's indexes are stored (`StoreIndexes`). Then one or two shapes
//! are given to the stored tree and the file hosted again: the shapes of the
//! commit oracle (`commit_oracle::reshaped`: drifted counts and another
//! rule's entry, an entry not in OpenMaker's form, emptied entries, one of
//! nine sites of the photo's library in one of #751's shapes, an index or
//! record list in another shape an upload can leave, length headers beside
//! the children of indexes and records, the Notes table without a node of
//! its own), and those particular to field work: a record that holds a
//! value, a record in pieces, a cell that is a list (a styled value), a
//! record whose key does not decode, a record list that disagrees with the
//! records, the records node in another shape, and deferred work pending
//! when the file is opened (work that can be done, and work that cannot),
//! with or without a copy in the way of its save.
//!
//! Then ten steps drawn from the seed: a change of Tasks' field catalog
//! uploaded as FileMaker Pro uploads it (op13 of `[T, 03]` with its work
//! list `[T, 03, 01, fd]`, schema-path.md 7.2) of one or two of: a stored
//! calculation added (reading text, a number, another calculation, the
//! photo's name, length or data, the photo itself, data a formula makes,
//! `Get ( UUID )`, `Random`, the date or the account), indexed or not; a
//! formula changed; a calculation made unstored, or stored again; an index
//! dropped or built; a field deleted (normal, global, container, global
//! container, calculation); a type changed (to date, timestamp, number or
//! text, from container, a calculation's result to container); repetitions
//! reduced; a rename; work that cannot be done (an unknown bit, a key that
//! does not decode, an entry that is not a leaf, a work list that is not a
//! list); then op73, whose save may fail (before its rename, or, rarely,
//! with an unknown outcome); the change alone, its work left pending; op73
//! alone; op73 of Notes or of a table the catalog does not name;
//! `FinishDeferredWork` submitted; op70 edits, new records and deletions
//! (the commit oracle's); a server script's commit that releases, takes or
//! stores container data; the table's node uploaded whole (which forgets its
//! basis); and a reload of the file from disk, which finishes deferred work
//! left pending, its save failing when a copy is in the way.
//!
//! Each seed also queues some of six aimed steps, run among its first:
//! Photo deleted while its member's modification count is the largest (a
//! release the library refuses); a field catalog uploaded with a value the
//! wire form cannot carry and a formula change (calculation inputs that do
//! not read); a stored container calculation's results emptied, or given
//! new data, while a calculation over the text field reads that member in
//! a later record (what each record reads of the library while the
//! recomputed results are stored only after the walk); a calculation that
//! reads container data and draws a UUID per record; and op73 alone, its
//! save failing (field work that may write nothing).
//!
//! Each reply is the operation's whole outcome (reply and notices), or the
//! panic it ended with. The server's log lines at info and above are
//! folded into the seed's digest in order, the paths of this process's
//! files taken out: what is logged, and when, is compared too. After each
//! step the state is folded into the seed's digest: the tree (every node
//! in key order with its depth, key, kind and value), the verified-index
//! marks, the kept counts, the bases of stored calculations, whether the
//! tree counts as changed since its save, why the file is read-only and
//! whether it takes no more changes, the file on disk, and how many bytes
//! the seeded environment has drawn. The line of a seed holds the digests
//! of its replies, states and log lines, and its marks and read-only cause
//! at the end. Then a reach line for each branch of the work, by the log
//! line or reply that marks it, and each aimed step: how many seeds
//! reached it, so that a branch no seed reached shows. The last line is
//! the digest of the seeds' lines.

use om_formula::NameTable;

use super::commit_oracle::{
    client_commit, digest_tree, edited, hex, key_string, library_commit, new_record, records,
    reshaped,
};
use super::*;
use crate::store::SaveFault;

/// Tasks' global container field, naming the photo's member.
const GLOBAL_PHOTO: u64 = 30;
/// Tasks' text field of three repetitions.
const REPS: u64 = 40;
/// Tasks' text field whose values name library members in the form of a
/// container's reference (containers.md 1.4): the photo's member, the
/// member the next store makes, and a member of Notes' library alone.
const REF_TEXT: u64 = 41;
/// Tasks' stored container calculation `Photo`, its cells naming the
/// photo's member in records 1 and 2.
const COPY_PHOTO: u64 = 42;
/// The member of Notes' library a Tasks value names, which Tasks' library
/// does not hold.
const NOTES_MEMBER: u64 = 7;
/// The first id a stored calculation added by a step takes.
const FIRST_ADDED: u64 = 50;

/// Field option bits (schema-path.md 5.5).
const VALUE_INDEX: u32 = 0x8000_0000;
const WORD_INDEX: u32 = 0x2000_0000;
const GLOBAL: u32 = 0x1_0000;
const UNSTORED: u32 = 0x2_0000;

/// Data types of a field definition's byte 1.
const TEXT: u8 = 1;
const NUMBER: u8 = 2;
const DATE: u8 = 3;
const TIMESTAMP: u8 = 5;
const CONTAINER: u8 = 6;

/// The formulas a stored calculation a step adds or changes is given: its
/// text, its result type, and the names of the fields it reads, which the
/// catalog must hold for it to be drawn.
const FORMULAS: [(&str, u8, &[&str]); 24] = [
    ("Length ( Name )", NUMBER, &["Name"]),
    ("Count * 3", NUMBER, &["Count"]),
    ("Name & \"!\"", TEXT, &["Name"]),
    ("Get ( UUID )", TEXT, &[]),
    ("Random", NUMBER, &[]),
    ("Get ( CurrentDate )", DATE, &[]),
    ("Get ( AccountName )", TEXT, &[]),
    ("Doubled + 1", NUMBER, &["Doubled"]),
    (
        "GetContainerAttribute ( Photo ; \"filename\" )",
        TEXT,
        &["Photo"],
    ),
    ("Length ( Photo )", NUMBER, &["Photo"]),
    ("Base64Encode ( Photo )", TEXT, &["Photo"]),
    ("Photo", CONTAINER, &["Photo"]),
    (
        "Base64Decode ( \"aGVsbG8gd29ybGQ=\" ; \"hello.txt\" )",
        CONTAINER,
        &[],
    ),
    ("Code & Due", TEXT, &["Code", "Due"]),
    ("GetRepetition ( Reps ; 2 ) & Name", TEXT, &["Reps", "Name"]),
    // Container data a global, a text value and a text a formula builds
    // name, and data read with a draw of the environment.
    ("Length ( GlobalPhoto )", NUMBER, &["GlobalPhoto"]),
    ("Base64Encode ( GlobalPhoto )", TEXT, &["GlobalPhoto"]),
    ("RefText", CONTAINER, &["RefText"]),
    (
        "GetContainerAttribute ( RefText ; \"filename\" )",
        TEXT,
        &["RefText"],
    ),
    ("\"01\" & Char ( 57344 )", CONTAINER, &[]),
    ("Get ( UUID ) & Base64Encode ( Photo )", TEXT, &["Photo"]),
    ("Length ( Photo ) & \" \" & Random", TEXT, &["Photo"]),
    (
        "If ( Count > 4 ; Photo ; \"\" )",
        CONTAINER,
        &["Count", "Photo"],
    ),
    ("CopyPhoto", CONTAINER, &["CopyPhoto"]),
];

/// A field of Tasks as its definition reads now.
#[derive(Clone, Debug)]
struct Defined {
    id: u64,
    name: String,
    kind: u8,
    data_type: u8,
    options: u32,
    repetitions: u16,
}

impl Defined {
    fn indexed(&self) -> bool {
        self.options & (VALUE_INDEX | WORD_INDEX) != 0
    }

    fn global(&self) -> bool {
        self.options & GLOBAL != 0
    }

    fn stored_calculation(&self) -> bool {
        self.kind == 2 && self.options & (UNSTORED | GLOBAL) == 0
    }
}

/// Tasks' fields as `root`'s field catalog defines them, in id order.
fn defined(root: &OwnedNode) -> Vec<Defined> {
    let t = uint_segment(fixture::TABLE);
    let Some(members) = root.at(&[&t, &[3], &[5]]) else {
        return Vec::new();
    };
    members
        .children
        .iter()
        .filter_map(|member| {
            let id = serial::decode(&member.segment)?;
            let bytes = member.child(&[2])?.value.clone()?;
            if bytes.len() < 26 {
                return None;
            }
            let name = member
                .child(&[16])
                .and_then(crate::derived::cell_text)
                .unwrap_or_default();
            Some(Defined {
                id,
                name,
                kind: bytes[0],
                data_type: bytes[1],
                options: u32::from_be_bytes(bytes[8..12].try_into().unwrap()),
                repetitions: u16::from_be_bytes(bytes[24..26].try_into().unwrap()),
            })
        })
        .collect()
}

/// The names a formula of Tasks is compiled with: its occurrences and the
/// fields `fields`.
fn names_of(fields: &[Defined]) -> NameTable {
    let mut names = NameTable::default();
    names.add_occurrence(fixture::OCCURRENCE, "Tasks", fixture::TABLE);
    names.add_occurrence(fixture::NOTES_OCCURRENCE, "Notes", fixture::NOTES);
    for field in fields {
        names.add_field(fixture::TABLE, field.id, &field.name);
    }
    names.add_field(fixture::NOTES, fixture::BODY, "Body");
    names
}

/// Replace `len` bytes of field `field`'s definition at `at`.
fn set_definition(root: &mut OwnedNode, field: u64, at: usize, bytes: &[u8]) {
    let (t, f) = (uint_segment(fixture::TABLE), uint_segment(field));
    let path: [&[u8]; 5] = [&t, &[3], &[5], &f, &[2]];
    let Some(mut value) = root.at(&path).and_then(|n| n.value.clone()) else {
        return;
    };
    if value.len() < at + bytes.len() {
        return;
    }
    value[at..at + bytes.len()].copy_from_slice(bytes);
    root.put(&path, OwnedNode::leaf(Vec::new(), value));
}

fn set_options(root: &mut OwnedNode, field: u64, options: u32) {
    set_definition(root, field, 8, &options.to_be_bytes());
}

/// One of `items`, drawn.
fn one<'a, T>(items: &'a [T], draws: &mut Draws64) -> Option<&'a T> {
    (!items.is_empty()).then(|| &items[(draws.next() % items.len() as u64) as usize])
}

/// The seed's tree before its indexes are stored, when it is not one of
/// #751's: the Tasks fixture with the fields and values the module doc
/// lists.
fn fixture_tree(draws: &mut Draws64) -> OwnedNode {
    let t = uint_segment(fixture::TABLE);
    let count = 3 + draws.next() % 14;
    let mut tree = fixture::tree(&[], true);
    fixture::add_tasks(&mut tree, 1..=count);
    if draws.next() % 4 != 0 {
        fixture::add_photo(&mut tree);
        if draws.next() % 2 == 0 {
            fixture::add_photo_calculations(&mut tree);
        }
        if draws.next() % 2 == 0 {
            fixture::add_field(
                &mut tree,
                fixture::TABLE,
                GLOBAL_PHOTO,
                "GlobalPhoto",
                1,
                CONTAINER,
                0,
                GLOBAL,
                0,
            );
            let member = serial::encode(fixture::PHOTO_MEMBER);
            tree.put(
                &[&t, &[8], &uint_segment(GLOBAL_PHOTO)],
                text_node(&[], &om_data::containers::reference_text(&member)),
            );
        }
        if draws.next() % 2 == 0 {
            referring_fields(&mut tree, count);
        }
    }
    fixture::add_field(&mut tree, fixture::TABLE, REPS, "Reps", 1, TEXT, 0, 0, 0);
    set_definition(&mut tree, REPS, 24, &3u16.to_be_bytes());
    if draws.next() % 6 == 0 {
        // An index language whose keys OpenMaker does not build (#1279).
        fixture::set_field_language(&mut tree, fixture::TABLE, fixture::CODE, 31);
        set_options(&mut tree, fixture::CODE, VALUE_INDEX);
    }
    tree.put(
        &[&t, &[8], &uint_segment(fixture::SETTING)],
        text_node(&[], "a global value"),
    );
    let long = draws.next() % 3 == 0;
    let exhausted = draws.next() % 4 == 0;
    for id in 1..=count {
        let record = serial::encode(id);
        let at = |field: &[u8]| -> Vec<Vec<u8>> {
            vec![t.clone(), vec![5], record.clone(), field.to_vec()]
        };
        let mut cells: Vec<(Vec<Vec<u8>>, String)> = Vec::new();
        match draws.next() % 4 {
            0 => {}
            1 => cells.push((at(&uint_segment(fixture::DUE)), "99/99/2026".into())),
            _ => cells.push((
                at(&uint_segment(fixture::DUE)),
                format!("{}/{}/2026", 1 + draws.next() % 12, 1 + draws.next() % 28),
            )),
        }
        let code = [
            "1/2/03",
            "  1/2/03  ",
            "abc",
            "1/2/2003 13:00",
            "12",
            "1/2/03 1:30 PM",
        ];
        if draws.next() % 2 == 0 {
            let text = one(&code, draws).copied().unwrap_or_default();
            cells.push((at(&uint_segment(fixture::CODE)), text.into()));
        }
        let reps = uint_segment(REPS);
        for n in 1..=3u8 {
            if draws.next() % 3 != 0 {
                let mut cell = reps.clone();
                if n > 1 {
                    cell.push(n);
                }
                cells.push((at(&cell), format!("rep {n} of {id}")));
            }
        }
        if long && id == 2 {
            cells.push((at(&uint_segment(fixture::NAME)), "long name ".repeat(150)));
        }
        for (path, text) in cells {
            let segments: Vec<&[u8]> = path.iter().map(Vec::as_slice).collect();
            tree.put(&segments, text_node(&[], &text));
        }
        let modified = if exhausted && id == count {
            u64::MAX
        } else {
            1 + id % 3
        };
        tree.put(
            &[&t, &[5], &record, &[MOD_COUNT]],
            serial_leaf(MOD_COUNT, modified),
        );
    }
    tree.put(
        &[&t, &[0]],
        OwnedNode::leaf(Vec::new(), key_string(count + 40)),
    );
    index_fields(&mut tree, fixture::TABLE);
    tree
}

/// The fields that tell apart where a recalculation reads container data
/// from: [`REF_TEXT`], its values naming the photo's member (record 2), the
/// member the next store of new data makes (the last record) and a member
/// of Notes' library alone (record 3); and [`COPY_PHOTO`], whose cells in
/// records 1 and 2 count two more references to the photo's member.
fn referring_fields(tree: &mut OwnedNode, count: u64) {
    let t = uint_segment(fixture::TABLE);
    let reference = |member: u64| om_data::containers::reference_text(&serial::encode(member));
    fixture::add_field(tree, fixture::TABLE, REF_TEXT, "RefText", 1, TEXT, 0, 0, 0);
    fixture::add_field(
        tree,
        fixture::TABLE,
        COPY_PHOTO,
        "CopyPhoto",
        2,
        CONTAINER,
        0,
        0,
        0,
    );
    let mut names = fixture::photo_names();
    names.add_field(fixture::TABLE, COPY_PHOTO, "CopyPhoto");
    fixture::add_formula(
        tree,
        &names,
        (fixture::TABLE, fixture::OCCURRENCE),
        COPY_PHOTO,
        5,
        "Photo",
    );
    let cell = |tree: &mut OwnedNode, id: u64, field: u64, text: &str| {
        tree.put(
            &[&t, &[5], &serial::encode(id), &uint_segment(field)],
            text_node(&[], text),
        );
    };
    for id in 1..=count {
        let text = match id {
            2 => reference(fixture::PHOTO_MEMBER),
            3 => reference(NOTES_MEMBER),
            _ if id == count => reference(fixture::PHOTO_MEMBER + 1),
            _ => "plain text".into(),
        };
        cell(tree, id, REF_TEXT, &text);
    }
    for id in [1, 2].into_iter().filter(|id| *id <= count) {
        cell(tree, id, COPY_PHOTO, &reference(fixture::PHOTO_MEMBER));
    }
    let member = serial::encode(fixture::PHOTO_MEMBER);
    tree.put(
        &[&t, &[0x1f], &[5], &member, &[0x12]],
        OwnedNode::leaf(Vec::new(), 3u32.to_be_bytes().to_vec()),
    );
    // A member of Notes' library alone.
    let data = file_data(b"a note's attachment");
    let notes = uint_segment(fixture::NOTES);
    let key = serial::encode(NOTES_MEMBER);
    let mut keys = data.keys;
    keys.push(OwnedNode::leaf(vec![0x12], 1u32.to_be_bytes().to_vec()));
    keys.sort_by(|a, b| a.segment.cmp(&b.segment));
    tree.put(
        &[&notes, &[0x1f], &[5], &key],
        OwnedNode::list(key.clone(), keys),
    );
}

/// A step aimed at a path of `main`'s or at what tells designs apart,
/// queued for a seed and run at one of its first steps ([`aimed`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Aim {
    /// Photo deleted while its member's modification count is the largest:
    /// the library refuses the release.
    ReleaseRefused,
    /// A field catalog holding a value the wire form cannot carry, uploaded
    /// with a formula change: the calculation inputs do not read.
    CatalogUnread,
    /// CopyPhoto's results emptied, releasing the photo's member, with a
    /// calculation over RefText reading that member in a later record.
    ReleaseThenRead,
    /// CopyPhoto given new data, stored as a new member, with a
    /// calculation over RefText naming that member in a later record.
    StoreThenRead,
    /// A calculation that reads container data and draws a UUID per record.
    DrawsAndData,
    /// op73 alone, its save failing (field work that may write nothing).
    LoneFailingSave,
}

const AIMS: [Aim; 6] = [
    Aim::ReleaseRefused,
    Aim::CatalogUnread,
    Aim::ReleaseThenRead,
    Aim::StoreThenRead,
    Aim::DrawsAndData,
    Aim::LoneFailingSave,
];

/// An upload of Tasks' field catalog as `change` changes it, with the work
/// it lists.
fn catalog_change(
    file: &Hosted,
    change: impl FnOnce(&mut OwnedNode, &[Defined], &mut Vec<(Vec<u8>, u32)>),
) -> Option<Operation> {
    let t = uint_segment(fixture::TABLE);
    let mut root = node_at(file, &[])?;
    root.at(&[&t, &[3]])?;
    let fields = defined(&root);
    let mut work = Vec::new();
    change(&mut root, &fields, &mut work);
    for (field, bits) in work {
        root.put(
            &[&t, &[3], &[1], &[0xfd], &field],
            OwnedNode::leaf(Vec::new(), bits.to_be_bytes().to_vec()),
        );
    }
    let catalog = root.at(&[&t, &[3]])?.clone();
    Some(Operation::UploadToCatalog(UploadToCatalog {
        path: vec![t, vec![3]],
        node: catalog,
    }))
}

/// The steps of `aim` on `file` as it is now; none when its fields are
/// gone.
fn aimed(file: &Hosted, aim: Aim, added: &mut u64) -> Vec<(Operation, Option<SaveFault>)> {
    let t = uint_segment(fixture::TABLE);
    let op73 = |fault| (update(t.clone()), fault);
    let has = |fields: &[Defined], name: &str| fields.iter().any(|f| f.name == name);
    let mut new_calculation = |root: &mut OwnedNode, fields: &[Defined], text: &str, data_type| {
        let id = FIRST_ADDED + *added;
        *added += 1;
        fixture::add_field(
            root,
            fixture::TABLE,
            id,
            &format!("Added{id}"),
            2,
            data_type,
            0,
            0,
            0,
        );
        fixture::add_formula(
            root,
            &names_of(fields),
            (fixture::TABLE, fixture::OCCURRENCE),
            id,
            5,
            text,
        );
    };
    let change = match aim {
        Aim::ReleaseRefused => catalog_change(file, |root, fields, work| {
            if has(fields, "Photo") {
                root.remove(&[&t, &[3], &[5], &uint_segment(fixture::PHOTO)]);
                work.push((uint_segment(fixture::PHOTO), 0x1e9));
            }
        }),
        Aim::CatalogUnread => catalog_change(file, |root, fields, work| {
            if has(fields, "Count") && fields.iter().any(|f| f.id == fixture::DOUBLED) {
                let names = names_of(fields);
                fixture::add_formula(
                    root,
                    &names,
                    (fixture::TABLE, fixture::OCCURRENCE),
                    fixture::DOUBLED,
                    5,
                    "Count * 7",
                );
                work.push((uint_segment(fixture::DOUBLED), 0xc0));
            }
            // A value of 70,000 bytes: the writer stores it in pieces, but
            // until a save and a load it is one value in memory.
            root.put(
                &[&t, &[3], &[5], &uint_segment(fixture::CODE), &[0x40]],
                OwnedNode::leaf(Vec::new(), vec![b'x'; 70_000]),
            );
        }),
        Aim::ReleaseThenRead | Aim::StoreThenRead => catalog_change(file, |root, fields, work| {
            if !has(fields, "CopyPhoto") || !has(fields, "RefText") {
                return;
            }
            let names = names_of(fields);
            let text = match aim {
                Aim::ReleaseThenRead => "\"\"",
                _ => "Base64Decode ( \"aGVsbG8gd29ybGQ=\" ; \"hello.txt\" )",
            };
            fixture::add_formula(
                root,
                &names,
                (fixture::TABLE, fixture::OCCURRENCE),
                COPY_PHOTO,
                5,
                text,
            );
            work.push((uint_segment(COPY_PHOTO), 0xc0));
            new_calculation(root, fields, "RefText", CONTAINER);
        }),
        Aim::DrawsAndData => catalog_change(file, |root, fields, _| {
            if has(fields, "Photo") {
                new_calculation(root, fields, "Get ( UUID ) & Base64Encode ( Photo )", TEXT);
            }
        }),
        Aim::LoneFailingSave => return vec![op73(Some(SaveFault::BeforeRename))],
    };
    change
        .into_iter()
        .map(|change| (change, None))
        .chain([op73(None)])
        .collect()
}

/// One shape particular to field work given to `tree`, a stored Tasks tree,
/// drawn (the module doc lists them); the commit oracle's shapes by
/// `commit_oracle::reshaped`.
fn field_shape(tree: &mut OwnedNode, draws: &mut Draws64) -> &'static str {
    let t = uint_segment(fixture::TABLE);
    let held: Vec<Vec<u8>> = tree
        .at(&[&t, &[5]])
        .map(|records| records.children.iter().map(|r| r.segment.clone()).collect())
        .unwrap_or_default();
    let record = one(&held, draws).cloned();
    match draws.next() % 14 {
        0 => {
            // Emptied entries need a record to empty them of, one whose key
            // decodes as a record id.
            let decoding = held.iter().any(|key| serial::decode(key).is_some());
            let kinds: &[u64] = if !decoding {
                &[0, 1, 2, 5, 6]
            } else {
                &[0, 1, 2, 4, 5, 6]
            };
            let k = *one(kinds, draws).unwrap();
            reshaped(k, tree, draws);
            "a shape of the commit oracle's"
        }
        1 | 2 => {
            reshaped(5, tree, draws);
            "the photo's library in another shape"
        }
        3 => {
            let Some(record) = record else { return "none" };
            tree.put(
                &[&t, &[5], &record],
                OwnedNode::leaf(Vec::new(), b"a record held as a value".to_vec()),
            );
            "a record holding a value"
        }
        4 => {
            let Some(record) = record else { return "none" };
            Shape::Chunked.give(tree, &[t.clone(), vec![5], record]);
            "a record in pieces"
        }
        5 => {
            let Some(record) = record else { return "none" };
            let name = uint_segment(fixture::NAME);
            tree.put(
                &[&t, &[5], &record, &name],
                OwnedNode::list(
                    Vec::new(),
                    vec![text_node(&[1], "a styled"), text_node(&[2], " value")],
                ),
            );
            "a cell that is a list"
        }
        6 => {
            let record = OwnedNode::list(
                Vec::new(),
                vec![
                    text_node(&uint_segment(fixture::NAME), "under a key not a record id"),
                    serial_leaf(MOD_COUNT, 1),
                ],
            );
            tree.put(&[&t, &[5], &[0xff, 0xff, 0xff]], record);
            "a record whose key does not decode"
        }
        7 => {
            let ids: [&[u8]; 2] = [&t, &[0x0d]];
            let mut list = tree
                .at(&ids)
                .and_then(|n| RidList::from_owned(n).ok())
                .unwrap_or_default();
            match draws.next() % 2 {
                0 => {
                    let first = list.iter().next();
                    if let Some(first) = first {
                        list = list.iter().filter(|id| *id != first).collect();
                    }
                }
                _ => {
                    list.insert(500);
                }
            }
            tree.put(&ids, list.to_node(Vec::new()));
            "a record list that disagrees with the records"
        }
        8 => {
            let shape = *one(&SHAPES[1..], draws).unwrap();
            shape.give(tree, &[t.clone(), vec![5]]);
            "the records node in another shape"
        }
        9 => {
            let Some(record) = record else { return "none" };
            let name = uint_segment(fixture::NAME);
            tree.put(
                &[&t, &[5], &record, &name],
                text_node(&[], &"x".repeat(1_500)),
            );
            "a cell over 1,000 bytes"
        }
        _ => {
            let fields = defined(tree);
            let work = pending_work(tree, &fields, draws);
            if work {
                "deferred work pending"
            } else {
                "none"
            }
        }
    }
}

/// Deferred work put in `tree` as op13 leaves it when op73 never came:
/// Doubled's formula changed and its stored values left, and a work list
/// drawn, which may hold work that can be done or not. Whether it did.
fn pending_work(tree: &mut OwnedNode, fields: &[Defined], draws: &mut Draws64) -> bool {
    let t = uint_segment(fixture::TABLE);
    let doubled = fields
        .iter()
        .any(|f| f.id == fixture::DOUBLED && f.kind == 2);
    if !doubled || !fields.iter().any(|f| f.name == "Count") {
        return false;
    }
    let names = names_of(fields);
    fixture::add_formula(
        tree,
        &names,
        (fixture::TABLE, fixture::OCCURRENCE),
        fixture::DOUBLED,
        5,
        "Count * 5",
    );
    let bits = *one(
        &[
            0xc0u32, 0x40, 0xd0, 0xc0, 0x40, 0x10, 0xc0, 0x40, 0xd0, 0x10, 0x1e1, 0x2000,
        ],
        draws,
    )
    .unwrap();
    let field = match bits {
        0x1e1 => fixture::CODE,
        0x10 => fixture::COUNT,
        _ => fixture::DOUBLED,
    };
    tree.put(
        &[&t, &[3], &[1], &[0xfd], &uint_segment(field)],
        OwnedNode::leaf(Vec::new(), bits.to_be_bytes().to_vec()),
    );
    true
}

/// One change of Tasks' field catalog, drawn, made to `root` (the whole
/// tree), with the deferred work FileMaker Pro lists for it added to
/// `work`. `added` counts the calculations steps added.
fn change_one(
    root: &mut OwnedNode,
    fields: &[Defined],
    draws: &mut Draws64,
    added: &mut u64,
    work: &mut Vec<(Vec<u8>, u32)>,
) {
    let t = uint_segment(fixture::TABLE);
    let names = names_of(fields);
    let has = |name: &str| fields.iter().any(|f| f.name == name);
    let formulas: Vec<&(&str, u8, &[&str])> = FORMULAS
        .iter()
        .filter(|(_, _, reads)| reads.iter().all(|name| has(name)))
        .collect();
    let formula = |root: &mut OwnedNode, field: u64, text: &str| {
        fixture::add_formula(
            root,
            &names,
            (fixture::TABLE, fixture::OCCURRENCE),
            field,
            5,
            text,
        );
    };
    let index_bit = |field: &Defined| if field.indexed() { 0x10u32 } else { 0 };
    let mut listed: Vec<(u64, u32)> = Vec::new();
    let mut list = |field: u64, bits: u32| listed.push((field, bits));
    match draws.next() % 40 {
        0..=7 => {
            let Some(&&(text, data_type, _)) = one(&formulas, draws) else {
                return;
            };
            let id = FIRST_ADDED + *added;
            *added += 1;
            let indexed = data_type != CONTAINER && draws.next() % 3 == 0;
            let mut options = 0;
            if indexed {
                options |= VALUE_INDEX;
                if data_type == TEXT && draws.next() % 2 == 0 {
                    options |= WORD_INDEX;
                }
            }
            let name = format!("Added{id}");
            fixture::add_field(root, fixture::TABLE, id, &name, 2, data_type, 0, options, 0);
            formula(root, id, text);
            if indexed && draws.next() % 2 == 0 {
                list(id, 0x10);
            }
        }
        8..=12 => {
            let calculations: Vec<&Defined> =
                fields.iter().filter(|f| f.stored_calculation()).collect();
            let Some(field) = one(&calculations, draws).copied() else {
                return;
            };
            let same: Vec<&&(&str, u8, &[&str])> = formulas
                .iter()
                .filter(|(_, data_type, reads)| {
                    *data_type == field.data_type && !reads.contains(&field.name.as_str())
                })
                .collect();
            let Some(&&&(text, _, _)) = one(&same, draws) else {
                return;
            };
            formula(root, field.id, text);
            list(field.id, 0xc0 | index_bit(field));
        }
        13 | 14 => {
            let calculations: Vec<&Defined> =
                fields.iter().filter(|f| f.stored_calculation()).collect();
            let Some(field) = one(&calculations, draws).copied() else {
                return;
            };
            set_options(root, field.id, field.options | UNSTORED);
            list(field.id, 0xc1);
        }
        15 | 16 => {
            let unstored: Vec<&Defined> = fields
                .iter()
                .filter(|f| f.kind == 2 && f.options & UNSTORED != 0)
                .collect();
            let Some(field) = one(&unstored, draws).copied() else {
                return;
            };
            set_options(root, field.id, field.options & !UNSTORED);
            list(field.id, 0x80);
        }
        17 | 18 => {
            let indexed: Vec<&Defined> = fields.iter().filter(|f| f.indexed()).collect();
            let Some(field) = one(&indexed, draws).copied() else {
                return;
            };
            set_options(root, field.id, field.options & !(VALUE_INDEX | WORD_INDEX));
            list(field.id, 0x20);
        }
        19..=21 => {
            let plain: Vec<&Defined> = fields
                .iter()
                .filter(|f| !f.indexed() && !f.global() && f.data_type != CONTAINER && f.kind != 3)
                .collect();
            let Some(field) = one(&plain, draws).copied() else {
                return;
            };
            let mut options = field.options | VALUE_INDEX;
            if field.data_type == TEXT && draws.next() % 2 == 0 {
                options |= WORD_INDEX;
            }
            set_options(root, field.id, options);
            list(field.id, 0x10);
        }
        22..=26 => {
            let Some(field) = one(fields, draws) else {
                return;
            };
            root.remove(&[&t, &[3], &[5], &uint_segment(field.id)]);
            let mut bits = 0x1e1;
            if field.global() {
                bits |= 0x2;
            }
            if field.data_type == CONTAINER {
                bits |= 0x8;
            }
            list(field.id, bits);
        }
        27..=30 => {
            // Code most often, whose values a change to date or timestamp
            // rewrites.
            let code = fields.iter().find(|f| f.name == "Code");
            let drawn = match code {
                Some(code) if draws.next() % 2 == 0 => Some(code),
                _ => one(fields, draws),
            };
            let Some(field) = drawn else {
                return;
            };
            let (to, mut bits) = match (field.kind, field.data_type) {
                (1, TEXT) => *one(
                    &[(DATE, 0x4c0u32), (TIMESTAMP, 0x8c0), (NUMBER, 0xc0)],
                    draws,
                )
                .unwrap(),
                (1, CONTAINER) => (TEXT, 0xc8),
                (1, _) => (TEXT, 0xc0),
                (2, CONTAINER) => (TEXT, 0xc0),
                (2, _) => (CONTAINER, 0xc0),
                _ => return,
            };
            if field.global() && bits & 0x8 != 0 {
                bits |= 0x2;
            }
            set_definition(root, field.id, 1, &[to]);
            list(field.id, bits | index_bit(field));
        }
        31 | 32 => {
            let repeating: Vec<&Defined> = fields.iter().filter(|f| f.repetitions > 1).collect();
            let Some(field) = one(&repeating, draws).copied() else {
                return;
            };
            let to = 1 + (draws.next() % u64::from(field.repetitions - 1)) as u16;
            set_definition(root, field.id, 24, &to.to_be_bytes());
            list(field.id, 0x10c4 | index_bit(field));
        }
        33 | 34 => {
            let Some(field) = one(fields, draws) else {
                return;
            };
            root.put(
                &[&t, &[3], &[5], &uint_segment(field.id), &[16]],
                text_node(&[], &format!("{} renamed", field.name)),
            );
            list(field.id, 0x200);
        }
        35 => {
            // Work that cannot be done.
            match draws.next() % 9 {
                0 => {
                    if let Some(field) = one(fields, draws) {
                        list(field.id, 0x2000);
                    }
                }
                1 => work.push((vec![0x00], 0x10)),
                2 => work.push((vec![0x00, 0x07], 0x10)),
                _ => {
                    if let Some(field) = one(fields, draws) {
                        list(field.id, 0x40);
                    }
                }
            }
        }
        _ => {
            // Nothing but the work FileMaker Pro lists for a field whose
            // data a stored calculation reads.
            if let Some(field) = one(fields, draws) {
                list(field.id, 0x40);
            }
        }
    }
    work.extend(
        listed
            .into_iter()
            .map(|(field, bits)| (uint_segment(field), bits)),
    );
}

/// A change of Tasks' field catalog drawn from `draws`, as FileMaker Pro
/// uploads it: op13 of `[T, 03]`, its work list `[T, 03, 01, fd]` among it
/// (schema-path.md 7.2). Pending work an earlier change left stays listed.
fn schema_change(file: &Hosted, draws: &mut Draws64, added: &mut u64) -> Option<Operation> {
    let t = uint_segment(fixture::TABLE);
    let mut root = node_at(file, &[])?;
    root.at(&[&t, &[3]])?;
    let mut work = Vec::new();
    for _ in 0..1 + draws.next() % 2 {
        let fields = defined(&root);
        change_one(&mut root, &fields, draws, added, &mut work);
    }
    let list: [&[u8]; 4] = [&t, &[3], &[1], &[0xfd]];
    if draws.next() % 120 == 0 {
        root.put(&list, OwnedNode::leaf(Vec::new(), b"not a list".to_vec()));
    } else {
        for (field, bits) in work {
            let mut at = list.to_vec();
            at.push(&field);
            let entry = if draws.next() % 300 == 0 {
                OwnedNode::list(
                    Vec::new(),
                    vec![OwnedNode::leaf(vec![1], bits.to_be_bytes().to_vec())],
                )
            } else {
                OwnedNode::leaf(Vec::new(), bits.to_be_bytes().to_vec())
            };
            root.put(&at, entry);
        }
    }
    let catalog = root.at(&[&t, &[3]])?.clone();
    Some(Operation::UploadToCatalog(UploadToCatalog {
        path: vec![t, vec![3]],
        node: catalog,
    }))
}

/// The log lines the server writes at info and above while the oracle
/// runs, in order: folded into the seed's digest (what is logged once a
/// change is stored, and when, is part of what must be the same), and
/// counted by the kinds of [`COUNTED`] for the reach line.
struct Logged(std::sync::Mutex<Vec<String>>);

/// The log lines that mark a branch of `main`'s field work, each by a text
/// it holds, and the branch.
const COUNTED: [(&str, &str); 18] = [
    ("recomputed [", "a recalculation ran"),
    (
        "keeps its container calculation values",
        "a record's container results refused and taken back",
    ),
    ("not released", "a release the library refused"),
    ("container release(s)", "a release held for surviving names"),
    ("built the indexes", "an index built"),
    ("left without an index", "an index not built: its language"),
    ("cannot be stored", "an index the file cannot hold"),
    (
        "keep their old stored calculation values",
        "a record at the largest count kept its calculations",
    ),
    ("failed on", "a calculation failed on records"),
    ("was not recomputed", "a calculation not evaluated here"),
    ("rewritten as", "values converted"),
    ("deferred work kept", "work that cannot be done"),
    ("finished the deferred field work", "deferred work finished"),
    (
        "lost the old values of a field changed to container",
        "retyped cells dropped at the largest count",
    ),
    (
        "keep the deleted values",
        "deleted values kept at the largest count",
    ),
    (
        "the field catalog could not be read",
        "a field catalog that does not read",
    ),
    ("stored values not converted", "a conversion without a date"),
    ("keep field", "converted values kept at the largest count"),
];

/// The replies that mark a branch, each by a text it holds, and the branch.
const ANSWERED: [(&str, &str); 7] = [
    (
        "UpdateTable(Err(\"the file could not be saved",
        "op73 not stored (its save failed)",
    ),
    ("FinishDeferredWork(Err(", "deferred work not stored"),
    (
        "holds_read_only: Some",
        "the file held read-only for its work",
    ),
    (
        "UpdateTable(Err(\"the file is hosted read-only",
        "op73 on a file hosted read-only",
    ),
    (
        "could not be confirmed on disk",
        "a save whose outcome is unknown",
    ),
    ("UpdateTable(Ok(false))", "op73 that changed nothing"),
    (
        "FinishDeferredWork(Ok(true))",
        "deferred work finished by its operation",
    ),
];

impl log::Log for Logged {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        metadata.level() <= log::Level::Info && metadata.target().starts_with("om_server")
    }

    fn log(&self, record: &log::Record<'_>) {
        if self.enabled(record.metadata()) {
            let line = format!("{} {}", record.level(), record.args());
            self.0.lock().unwrap().push(line);
        }
    }

    fn flush(&self) {}
}

fn update(table: Vec<u8>) -> Operation {
    Operation::UpdateTable(UpdateTable {
        table,
        account: fixture::ACCOUNT.into(),
    })
}

/// What a step left, folded into `digest`: the module doc's list.
fn fold_state(digest: &mut ring::digest::Context, file: &Hosted, disk: &fixture::TempFile) {
    let store = file.read_store();
    digest_tree(digest, store.node(&[]).unwrap(), 0);
    let derived = store.derived();
    digest.update(format!("{:?}", derived.marks()).as_bytes());
    digest.update(format!("{:?}", derived.counts()).as_bytes());
    digest.update(format!("{:?}", store.basis_for_tests()).as_bytes());
    // Why the file takes no more changes names its folder, which is the
    // process's own.
    let flags = format!(
        "{} {:?} {:?} {:?}",
        store.has_unsaved_changes(),
        store.read_only_cause(),
        store.writes_refused(),
        file.writes_refused()
    );
    digest.update(normalised(&flags, disk).as_bytes());
    drop(store);
    digest.update(&std::fs::read(&disk.0).unwrap());
}

/// `text` without what names this process's files: the hosted file's path,
/// the temporary folder, and the process id an earlier file of the seed
/// carried in its name.
fn normalised(text: &str, disk: &fixture::TempFile) -> String {
    text.replace(&disk.0.display().to_string(), "<file>")
        .replace(&std::env::temp_dir().display().to_string(), "<temp>")
        .replace(&format!("-{}-", std::process::id()), "-<pid>-")
}

/// The log lines written since the last fold, folded into `digest` with the
/// file's path and the temporary folder taken out, and the branches they
/// mark into `reached`.
fn fold_logs(
    digest: &mut ring::digest::Context,
    logged: &Logged,
    disk: &fixture::TempFile,
    reached: &mut std::collections::BTreeSet<&'static str>,
) {
    let lines = std::mem::take(&mut *logged.0.lock().unwrap());
    for line in lines {
        let line = normalised(&line, disk);
        for (holds, kind) in COUNTED {
            if line.contains(holds) {
                reached.insert(kind);
            }
        }
        if std::env::var_os("OM_ORACLE_VERBOSE").is_some() {
            println!("  log: {}", line.chars().take(200).collect::<String>());
        }
        digest.update(line.as_bytes());
        digest.update(b"\n");
    }
}

fn aim_name(aim: Aim) -> &'static str {
    match aim {
        Aim::ReleaseRefused => "aimed: Photo deleted, its member at the largest count",
        Aim::CatalogUnread => "aimed: a field catalog value the wire form cannot carry",
        Aim::ReleaseThenRead => "aimed: a release of a member a later record reads",
        Aim::StoreThenRead => "aimed: a store of a member a later record names",
        Aim::DrawsAndData => "aimed: container data read with a UUID drawn per record",
        Aim::LoneFailingSave => "aimed: op73 alone, its save failing",
    }
}

/// `file` hosted from `disk` by `engine`, which finishes and saves the
/// deferred work it records as pending; with `in_the_way`, its save fails
/// on a copy left beside the file, removed afterwards.
fn reload(disk: &fixture::TempFile, engine: &FileEngine, in_the_way: bool) -> Arc<Hosted> {
    let copy = crate::store::save_copy_path(&disk.0);
    if in_the_way {
        std::fs::write(&copy, b"half a save").unwrap();
    }
    let file = load_with(disk, engine);
    if in_the_way {
        std::fs::remove_file(&copy).unwrap();
    }
    file
}

#[test]
#[ignore = "an oracle to compare two builds by; run it on each and compare the lines"]
fn field_work_oracle() {
    let first: u64 = std::env::var("OM_ORACLE_FIRST")
        .ok()
        .map_or(0, |first| first.parse().unwrap());
    let seeds: u64 = std::env::var("OM_ORACLE_SEEDS")
        .ok()
        .map_or(96, |seeds| seeds.parse().unwrap());
    let verbose = std::env::var_os("OM_ORACLE_VERBOSE").is_some();
    let check = std::env::var_os("OM_ORACLE_CHECK").is_some();
    let logged: &'static Logged = Box::leak(Box::new(Logged(Default::default())));
    log::set_logger(logged).expect("no logger yet");
    log::set_max_level(log::LevelFilter::Info);
    let mut reach: BTreeMap<&'static str, u64> = COUNTED
        .iter()
        .chain(&ANSWERED)
        .map(|(_, kind)| (*kind, 0))
        .chain(AIMS.iter().map(|aim| (aim_name(*aim), 0)))
        .collect();
    let mut all = ring::digest::Context::new(&ring::digest::SHA256);
    let t = uint_segment(fixture::TABLE);
    let script = LockUser {
        connection: 0x4000_0001,
        txn: 1,
    };
    for seed in first..first + seeds {
        let mut draws = Draws64::new(seed ^ 0xf1e1_d000);
        // The seeded environment, its counter shared, so that how much each
        // step drew is part of the digest.
        let drawn = Arc::new(AtomicU64::new(0));
        let engine = FileEngine::new(Box::new(Rewound(Arc::clone(&drawn))));
        if check {
            engine.check_writes();
        }
        let mut tree = match seed % 5 {
            4 => shaped_tree(Shaping::Seeded(seed)).0,
            _ => fixture_tree(&mut draws),
        };
        let mut aims: std::collections::VecDeque<Aim> = AIMS
            .iter()
            .copied()
            .filter(|_| draws.next() % 6 == 0)
            .collect();
        if aims.contains(&Aim::ReleaseRefused) {
            // The photo's member can count no further change.
            let member = [
                t.as_slice(),
                &[0x1f],
                &[5],
                &serial::encode(fixture::PHOTO_MEMBER),
            ];
            // Beneath a list only, as a file holds it.
            if tree
                .at(&member)
                .is_some_and(|member| member.push && member.value.is_none())
            {
                let mut count = member.to_vec();
                count.push(&[MOD_COUNT]);
                tree.put(&count, serial_leaf(MOD_COUNT, u64::MAX));
            }
        }
        let mut reached: std::collections::BTreeSet<&'static str> = Default::default();
        let mut logs = ring::digest::Context::new(&ring::digest::SHA256);
        let tag = format!("field-work-oracle-{seed}");
        let mut disk = fixture::TempFile::from_tree(&tag, &tree);
        let mut file = load_with(&disk, &engine);
        let indexes: Vec<crate::store::IndexId> = [
            (fixture::NAME, 0),
            (fixture::NAME, 1),
            (fixture::COUNT, 0),
            (fixture::DUE, 0),
            (fixture::DOUBLED, 0),
            (REPS, 0),
            (fixture::CODE, 0),
        ]
        .into_iter()
        .filter(|_| draws.next() % 3 != 0)
        .map(|(field, kind)| (t.clone(), uint_segment(field), kind))
        .collect();
        engine.submit(&file, Operation::StoreIndexes(StoreIndexes { indexes }));
        let mut shapes = Vec::new();
        for _ in 0..draws.next() % 3 {
            let mut stored = node_at(&file, &[]).unwrap();
            let shape = field_shape(&mut stored, &mut draws);
            let in_the_way = draws.next() % 4 == 0;
            // A shape the writer cannot write is no file to host.
            let tag = format!("{tag}-{}", shapes.len() + 1);
            let written = std::panic::catch_unwind(|| fixture::TempFile::from_tree(&tag, &stored));
            let Ok(shaped) = written else {
                shapes.push("one the writer cannot write");
                continue;
            };
            shapes.push(shape);
            drop(file);
            disk = shaped;
            file = reload(&disk, &engine, in_the_way);
        }
        let mut replies = ring::digest::Context::new(&ring::digest::SHA256);
        let mut states = ring::digest::Context::new(&ring::digest::SHA256);
        fold_state(&mut states, &file, &disk);
        fold_logs(&mut logs, logged, &disk, &mut reached);
        let mut next_new = records(&file).iter().max().copied().unwrap_or(0) + 1;
        let mut emptied = false;
        let mut added = 0;
        for _ in 0..10 {
            let held = records(&file);
            let mut operations: Vec<(Operation, Option<SaveFault>)> = Vec::new();
            let aim = (!aims.is_empty() && draws.next() % 2 == 0)
                .then(|| aims.pop_front())
                .flatten();
            if let Some(aim) = aim {
                reached.insert(aim_name(aim));
                operations = aimed(&file, aim, &mut added);
            }
            match if aim.is_some() { 99 } else { draws.next() % 16 } {
                99 => {}
                0..=6 => {
                    if let Some(change) = schema_change(&file, &mut draws, &mut added) {
                        operations.push((change, None));
                    }
                    let fault = match draws.next() % 60 {
                        0..=6 => Some(SaveFault::BeforeRename),
                        7 => Some(SaveFault::FolderFlush),
                        _ => None,
                    };
                    operations.push((update(t.clone()), fault));
                }
                7 => {
                    if let Some(change) = schema_change(&file, &mut draws, &mut added) {
                        operations.push((change, None));
                    }
                }
                8 => operations.push((update(t.clone()), None)),
                9 => {
                    let table = match draws.next() % 3 {
                        0 => uint_segment(fixture::NOTES),
                        1 => uint_segment(0x8009),
                        _ => vec![0x80],
                    };
                    operations.push((update(table), None));
                }
                10 | 11 => {
                    let mut entries = Vec::new();
                    for _ in 0..1 + draws.next() % 3 {
                        match draws.next() % 3 {
                            0 => {
                                entries.push((
                                    next_new,
                                    Some((new_record(next_new, &mut draws), true)),
                                ));
                                next_new += 1;
                            }
                            1 => {
                                if let Some(&id) = one(&held, &mut draws) {
                                    if !entries.iter().any(|(e, _)| *e == id) {
                                        entries.push((id, None));
                                    }
                                }
                            }
                            _ => {
                                if let Some(&id) = one(&held, &mut draws) {
                                    if entries.iter().any(|(e, _)| *e == id) {
                                        continue;
                                    }
                                    if let Some(record) = edited(&file, id, &mut draws) {
                                        entries.push((id, Some((record, false))));
                                    }
                                }
                            }
                        }
                    }
                    operations.push((client_commit(&file, entries), None));
                }
                12 => {
                    let commit = library_commit(
                        &file,
                        script,
                        held.as_slice(),
                        &mut next_new,
                        &mut emptied,
                        &mut draws,
                    );
                    operations.extend(commit.map(|commit| (commit, None)));
                }
                13 => operations.push((Operation::FinishDeferredWork, None)),
                14 => {
                    // The table's node uploaded whole, as it is: a table an
                    // upload makes has no basis until op73 or a load.
                    if let Some(node) = node_at(&file, std::slice::from_ref(&t)) {
                        operations.push((
                            Operation::UploadToCatalog(UploadToCatalog {
                                path: vec![t.clone()],
                                node,
                            }),
                            None,
                        ));
                    }
                }
                _ => {}
            }
            if operations.is_empty() && aim.is_none() {
                // A reload from disk, finishing deferred work left pending.
                drop(file);
                file = reload(&disk, &engine, draws.next() % 4 == 0);
                replies.update(b"reloaded");
                if verbose {
                    println!("  reloaded");
                }
            }
            for (operation, fault) in operations {
                #[cfg(debug_assertions)]
                file.fail_saves(fault);
                #[cfg(not(debug_assertions))]
                let _ = fault;
                let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    engine.submit(&file, operation)
                }));
                #[cfg(debug_assertions)]
                file.fail_saves(None);
                let reply = match ran {
                    Ok(outcome) => normalised(&format!("{outcome:?}"), &disk),
                    Err(panic) => format!(
                        "panic: {}",
                        panic
                            .downcast_ref::<String>()
                            .map(String::as_str)
                            .or_else(|| panic.downcast_ref::<&str>().copied())
                            .unwrap_or("?")
                    ),
                };
                if verbose {
                    println!("  {}", reply.chars().take(200).collect::<String>());
                }
                for (holds, kind) in ANSWERED {
                    if reply.contains(holds) {
                        reached.insert(kind);
                    }
                }
                replies.update(reply.as_bytes());
            }
            fold_state(&mut states, &file, &disk);
            states.update(&drawn.load(Ordering::Relaxed).to_be_bytes());
            fold_logs(&mut logs, logged, &disk, &mut reached);
        }
        let store = file.read_store();
        let marks: Vec<String> = store
            .derived()
            .marks()
            .iter()
            .map(|((table, f, kind), agrees)| {
                format!("{table:02x?}{f:02x?}{kind}:{}", u8::from(*agrees))
            })
            .collect();
        let read_only = store.read_only_cause();
        drop(store);
        let line = format!(
            "seed {seed}: replies {} states {} logs {} marks [{}] read-only {read_only:?} shapes \
             {shapes:?}",
            hex(replies.finish()),
            hex(states.finish()),
            hex(logs.finish()),
            marks.join(" "),
        );
        for kind in reached {
            *reach.entry(kind).or_default() += 1;
        }
        println!("{line}");
        all.update(line.as_bytes());
        drop(file);
        drop(disk);
    }
    // How many seeds reached each branch, so that one none reached shows.
    for (kind, seeds) in reach {
        println!("reach: {kind}: {seeds} seeds");
    }
    println!("all seeds: {}", hex(all.finish()));
}
