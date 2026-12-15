//! An oracle of the refusal before logging (docs/server-storage.md 5, "The
//! refusal before logging"; the plan of
//! [#1600](https://github.com/OpenMaker-Dev/openmaker/issues/1600), 2.3),
//! not a test: for each seed a tree of the shapes of
//! [#751](https://github.com/OpenMaker-Dev/openmaker/pull/751)
//! ([`shaped_tree`]) is hosted from a folder of the worktree's `target/`,
//! with the shadow on, and a seeded run of operations goes through the file
//! engine, each saved for real: every kind of operation the engine has
//! ([`seeded_step`]), and op13 uploads of what the file writer may refuse
//! or write in another shape (keys long and deep, children out of order or
//! repeated, values over 1,000 and over 65,535 bytes, a list with an empty
//! value, a value under a value, a length header beside entries). For each,
//! the shadow compares how the file engine's change ended with the store
//! engine's refusal before logging (`shadow::FileEnd`): a save that failed
//! on content must be refused with the same error, a change stored must be
//! stored, a difference outside the stated ones panics. Every version both
//! store is exported from the twin as the store engine's export would write
//! it, from the change number the file engine's save started from, and
//! compared with the file that save wrote, byte for byte. Run it in a debug
//! build:
//!
//! ```sh
//! cargo test -p om-server --lib -- --ignored --exact \
//!   engine::tests::export_refusal_oracle::export_refusal_oracle --nocapture
//! ```
//!
//! `OM_ORACLE_FIRST` sets the first seed (0), `OM_ORACLE_SEEDS` the number
//! of seeds (96). Each seed prints `seed N: ...`, the ends of its
//! operations by kind and a digest of its replies; at the end, the ends by
//! kind over every seed and `all seeds: <digest>`.

use std::collections::BTreeMap;
use std::path::PathBuf;

use om_hbam::slot::uint_segment;
use om_hbam::OwnedNode;

use super::*;

/// A small random source (splitmix64), the same on every machine.
struct Draws(u64);

impl Draws {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }

    fn percent(&mut self, p: u64) -> bool {
        self.below(100) < p
    }
}

/// The oracle's folder, in the worktree's `target/`.
fn folder() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/export-refusal-oracle")
}

/// A key: mostly one byte, now and then empty or long.
fn key(draws: &mut Draws) -> Vec<u8> {
    match draws.below(40) {
        0 => Vec::new(),
        1..=2 => vec![b'k'; 200 + draws.below(30) as usize],
        _ => vec![draws.below(6) as u8],
    }
}

/// A value: mostly short, now and then over 1,000 or over 65,535 bytes, at
/// a boundary of either (1,000, 1,001, 65,535, 65,536, and one long), or
/// empty.
fn value(draws: &mut Draws) -> Vec<u8> {
    match draws.below(40) {
        0 => vec![b'w'; 65_536 + draws.below(4_000) as usize],
        1..=3 => vec![b'v'; 1_001 + draws.below(2_000) as usize],
        4..=6 => Vec::new(),
        7 => vec![b'b'; [1_000, 1_001, 65_535, 65_536, 131_073][draws.below(5) as usize]],
        _ => (0..draws.below(6)).map(|i| i as u8).collect(),
    }
}

/// A node the file writer may refuse or write in another shape.
fn node(draws: &mut Draws, depth: u64) -> OwnedNode {
    if depth == 0 || draws.percent(40) {
        return OwnedNode::leaf(Vec::new(), value(draws));
    }
    let mut node = OwnedNode::list(Vec::new(), Vec::new());
    match draws.below(10) {
        // A list holding an empty value
        // ([#754](https://github.com/OpenMaker-Dev/openmaker/issues/754)),
        // or a value under a value.
        0 => node.value = Some(Vec::new()),
        1 => node.value = Some(vec![1, 2]),
        // A length header beside entries: a list whose first child is `00`.
        2 => node
            .children
            .push(OwnedNode::leaf(vec![0], 3u32.to_be_bytes().to_vec())),
        _ => {}
    }
    for _ in 0..draws.below(4) {
        let mut child = self::node(draws, depth - 1);
        child.segment = key(draws);
        node.set_child(child);
    }
    if node.children.len() > 1 && draws.percent(15) {
        node.children.reverse();
    } else if !node.children.is_empty() && draws.percent(8) {
        let twin = node.children[0].clone();
        node.children.push(twin);
    }
    node
}

/// An op13 upload of what the file writer may refuse or write in another
/// shape, at a destination drawn from `file`.
fn hostile_upload(draws: &mut Draws, file: &Hosted) -> Operation {
    let t = uint_segment(fixture::TABLE);
    let (path, node) = match draws.below(4) {
        // Tasks' field catalog, its definitions out of order, a value over
        // 1,000 or 65,535 bytes in one, or a list given an empty value.
        0 => {
            let catalog = file.read_store().node(&[&t, &[3]]).cloned();
            let mut catalog = catalog.unwrap_or_else(|| OwnedNode::list(Vec::new(), Vec::new()));
            match draws.below(3) {
                0 => {
                    if let Some(definitions) = catalog.at_mut(&[&[5]]) {
                        definitions.children.reverse();
                    }
                }
                1 => catalog.put(
                    &[&[5], &uint_segment(fixture::CODE), &[0x40]],
                    OwnedNode::leaf(Vec::new(), value(draws)),
                ),
                _ => {
                    if let Some(definitions) = catalog.at_mut(&[&[5]]) {
                        definitions.value = Some(Vec::new());
                    }
                }
            }
            (vec![t, vec![3]], catalog)
        }
        // A key of the file's own, holding a node drawn.
        1 => (vec![vec![0x7e], key(draws)], node(draws, 3)),
        // Five or six keys of up to 219 bytes: past an export's index bound.
        2 => {
            let path = (0..5 + draws.below(2))
                .map(|i| vec![b'a' + i as u8; 190 + draws.below(30) as usize])
                .collect();
            (path, OwnedNode::leaf(Vec::new(), value(draws)))
        }
        // Deep: near and past the 16 levels a file holds.
        _ => {
            let path = (0..14 + draws.below(4)).map(|_| key(draws)).collect();
            (path, node(draws, 1))
        }
    };
    Operation::UploadToCatalog(UploadToCatalog { path, node })
}

/// How an operation ended, from what the shadow counted of it.
fn ended(before: &ShadowCounts, after: &ShadowCounts) -> String {
    let grew = |a: &BTreeMap<_, u64>, b: &BTreeMap<_, u64>| {
        b.values().sum::<u64>() > a.values().sum::<u64>()
    };
    let new_key = |a: &BTreeMap<(String, &'static str), u64>,
                   b: &BTreeMap<(String, &'static str), u64>| {
        b.iter()
            .find(|(k, n)| a.get(*k).copied().unwrap_or(0) < **n)
            .map(|((_, why), _)| *why)
    };
    if after.refused > before.refused {
        "refused alike, as the file engine's save failed on content".into()
    } else if let Some(why) = new_key(&before.stated, &after.stated) {
        format!("stated: {why}")
    } else if let Some(why) = new_key(&before.skipped, &after.skipped) {
        format!("not run: {why}")
    } else if after.taken_back > before.taken_back {
        "not stored, compared".into()
    } else if grew(&before.compared, &after.compared) {
        "stored, compared".into()
    } else {
        "no twin run".into()
    }
}

/// One seed: its line and the ends of its operations by kind.
fn run_seed(seed: u64) -> (String, BTreeMap<String, u64>) {
    let mut draws = Draws(seed ^ 0x0e0f_7e5e);
    let (tree, _) = shaped_tree(match seed % 3 {
        0 => Shaping::Plain,
        1 => Shaping::Each((seed / 3) as usize % SHAPES.len()),
        _ => Shaping::Seeded(seed),
    });
    let path = folder().join(format!("oracle-{seed}.fmp12"));
    let copy = crate::store::save_copy_path(&path);
    let export = folder().join(format!("oracle-{seed}-export.fmp12"));
    fixture::write_tree(&path, &tree);
    let engine = engine();
    engine.shadow_writes();
    let hosted = HostedFile {
        name: fixture::FILE.into(),
        path: path.clone(),
    };
    let hosting = Hosting::load(&[hosted], false, &EventLog::default(), &engine).unwrap();
    let file = hosting.by_name(fixture::FILE).unwrap();
    let mut ends: BTreeMap<String, u64> = BTreeMap::new();
    let mut replies = ring::digest::Context::new(&ring::digest::SHA256);
    let mut reserved: Option<Vec<u8>> = None;
    let mut exports = 0;
    for _ in 0..12 {
        let (step, given) = match draws.percent(40) {
            true => (
                Step::Operation(hostile_upload(&mut draws, &file)),
                Given::Nothing,
            ),
            false => {
                let kind = draws.below(SEEDED_STEPS as u64) as usize;
                match seeded_step(kind, &file, reserved.as_deref()) {
                    Some(step) => step,
                    None => continue,
                }
            }
        };
        let before = engine.shadow_counts().unwrap();
        let saves = file.read_store().saves();
        let outcome = match step {
            Step::Operation(operation) => engine.submit_with(&file, operation, given.credentials()),
            Step::Draft(draft) => engine.submit_draft(&file, draft),
        };
        let after = engine.shadow_counts().unwrap();
        let mut end = ended(&before, &after);
        if end == "no twin run" {
            // An operation over no transaction (a lock's, a view's): the
            // shadow runs none of it.
            let reply = format!("{:?}", outcome.reply);
            let kind = reply.split(['(', ' ']).next().unwrap_or_default();
            end = format!("no transaction: {kind}");
        }
        replies.update(format!("{:?}", outcome.reply).as_bytes());
        if let Reply::ReserveRecordIds(reply) = &outcome.reply {
            reserved = reply.record.first().cloned();
        }
        // Both stored, and the file engine saved: the store engine's export
        // of the version is the file that save wrote.
        if end == "stored, compared" && file.read_store().saves() > saves {
            let mut target = std::fs::File::options()
                .read(true)
                .write(true)
                .create(true)
                .truncate(true)
                .open(&export)
                .unwrap();
            let written = engine.shadow_export(&file, &mut target).expect("a twin");
            assert!(written.is_ok(), "seed {seed}: the twin's export failed");
            let ours = std::fs::read(&export).unwrap();
            let theirs = std::fs::read(&path).unwrap();
            if ours != theirs {
                let at = ours.iter().zip(&theirs).position(|(a, b)| a != b);
                panic!(
                    "seed {seed}: the store engine's export differs from the saved file at \
                     byte {at:?} ({} against {} bytes)",
                    ours.len(),
                    theirs.len()
                );
            }
            exports += 1;
        }
        *ends.entry(end).or_default() += 1;
    }
    drop(file);
    drop(hosting);
    for leftover in [&path, &copy, &export] {
        let _ = std::fs::remove_file(leftover);
    }
    *ends
        .entry("exports compared, byte for byte".into())
        .or_default() += exports;
    let shown: Vec<String> = ends.iter().map(|(end, n)| format!("{end} {n}")).collect();
    let line = format!(
        "seed {seed}: {}; replies {}",
        shown.join(", "),
        hex(replies.finish())
    );
    (line, ends)
}

fn hex(digest: ring::digest::Digest) -> String {
    digest.as_ref()[..12]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

#[test]
#[ignore = "an oracle of the refusal before logging; prints what it compared"]
fn export_refusal_oracle() {
    let first: u64 = std::env::var("OM_ORACLE_FIRST")
        .ok()
        .map_or(0, |first| first.parse().unwrap());
    let seeds: u64 = std::env::var("OM_ORACLE_SEEDS")
        .ok()
        .map_or(96, |seeds| seeds.parse().unwrap());
    std::fs::create_dir_all(folder()).unwrap();
    let mut all = ring::digest::Context::new(&ring::digest::SHA256);
    let mut total: BTreeMap<String, u64> = BTreeMap::new();
    for seed in first..first + seeds {
        let (line, ends) = run_seed(seed);
        println!("{line}");
        all.update(line.as_bytes());
        for (end, n) in ends {
            *total.entry(end).or_default() += n;
        }
    }
    for (end, n) in &total {
        println!("ends: {end}: {n}");
    }
    println!("all seeds: {}", hex(all.finish()));
}
