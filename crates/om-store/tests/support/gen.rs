//! The seeded generator of trees and edits the page trees are tested with
//! (`tests/trees.rs`, and the drafts' own tests, `src/draft/tests.rs`,
//! which include this file): paths of every size class sharing prefixes,
//! long segments that spill keys and separators, values around the spill
//! boundary and up to the largest, empty lists and deep paths; and the
//! reference model of what edits leave. The file that includes it brings
//! the names it uses into scope (`Edit`, `Node`, `key`, `MAX_DEPTH`,
//! `MAX_KEY`, `MAX_VALUE`, `BTreeMap`).

use super::*;

pub(crate) type Path = Vec<Vec<u8>>;

/// SplitMix64.
pub(crate) struct Rng(pub(crate) u64);

impl Rng {
    pub(crate) fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    pub(crate) fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    pub(crate) fn range(&mut self, lo: usize, hi: usize) -> usize {
        lo + self.below(hi - lo + 1)
    }

    pub(crate) fn percent(&mut self, p: usize) -> bool {
        self.below(100) < p
    }

    pub(crate) fn bytes(&mut self, n: usize) -> Vec<u8> {
        (0..n).map(|_| self.next() as u8).collect()
    }
}

pub(crate) fn env(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

pub(crate) fn seeds() -> Vec<u64> {
    if let Ok(seed) = std::env::var("OM_STORE_SEED") {
        return vec![seed.parse().expect("OM_STORE_SEED is a number")];
    }
    (1..=env("OM_STORE_SEEDS", 2)).collect()
}

/// The reference: a map of paths, and the last entry that changed each path
/// (deleted paths included).
#[derive(Clone, Default)]
pub(crate) struct Model {
    pub(crate) nodes: BTreeMap<Path, Node>,
    pub(crate) changed: BTreeMap<Path, u64>,
}

impl Model {
    pub(crate) fn under<'a>(
        &'a self,
        path: &'a Path,
    ) -> impl Iterator<Item = (&'a Path, &'a Node)> + 'a {
        self.nodes
            .range(path.clone()..)
            .take_while(move |(p, _)| p.starts_with(path))
    }

    pub(crate) fn apply(&mut self, entry: u64, edit: &Edit) {
        match edit {
            Edit::Put { path, node } => {
                for depth in 1..path.len() {
                    let ancestor = path[..depth].to_vec();
                    match self.nodes.get(&ancestor) {
                        None => {
                            self.nodes.insert(ancestor.clone(), Node::List);
                            self.changed.insert(ancestor, entry);
                        }
                        Some(Node::Value(v)) if v.is_empty() => {
                            self.nodes.insert(ancestor.clone(), Node::List);
                            self.changed.insert(ancestor, entry);
                        }
                        Some(Node::Value(v)) => {
                            let both = Node::Both(v.clone());
                            self.nodes.insert(ancestor.clone(), both);
                            self.changed.insert(ancestor, entry);
                        }
                        Some(_) => {}
                    }
                }
                let below: Vec<Path> = self
                    .under(path)
                    .map(|(p, _)| p.clone())
                    .filter(|p| p != path)
                    .collect();
                for p in below {
                    self.nodes.remove(&p);
                    self.changed.insert(p, entry);
                }
                if self.nodes.get(path) != Some(node) {
                    self.nodes.insert(path.clone(), node.clone());
                    self.changed.insert(path.clone(), entry);
                }
            }
            Edit::Delete { path } => {
                let gone: Vec<Path> = self.under(path).map(|(p, _)| p.clone()).collect();
                for p in gone {
                    self.nodes.remove(&p);
                    self.changed.insert(p, entry);
                }
            }
        }
    }

    pub(crate) fn changed_since(&self, path: &Path, entry: u64) -> bool {
        self.changed
            .range(path.clone()..)
            .take_while(|(p, _)| p.starts_with(path))
            .any(|(_, &e)| e > entry)
    }

    pub(crate) fn last_change(&self) -> u64 {
        self.changed.values().copied().max().unwrap_or(0)
    }

    /// Every node, in key order.
    pub(crate) fn listing(&self) -> Vec<(Path, Node)> {
        self.nodes
            .iter()
            .map(|(p, n)| (p.clone(), n.clone()))
            .collect()
    }
}

/// Draws paths and values of every size class from a pool that makes
/// paths share prefixes.
pub(crate) struct Gen {
    rng: Rng,
    /// Paths used so far, to reuse.
    pool: Vec<Path>,
    /// Long segment bases: keys sharing them give long separators, some
    /// spilled.
    bases: Vec<Vec<u8>>,
    /// A path appended to in key order, for bulk entries.
    counter: u32,
}

impl Gen {
    pub(crate) fn new(seed: u64) -> Gen {
        let mut rng = Rng(seed);
        let bases = vec![rng.bytes(1500), rng.bytes(4300), vec![0; 2400]];
        Gen {
            rng,
            pool: Vec::new(),
            bases,
            counter: 0,
        }
    }

    pub(crate) fn segment(&mut self) -> Vec<u8> {
        const ALPHABET: [u8; 7] = [0x00, 0x01, 0x02, 0x41, 0x42, 0xfe, 0xff];
        let r = self.rng.below(100);
        if r < 3 {
            Vec::new()
        } else if r < 70 {
            let n = self.rng.range(1, 3);
            (0..n)
                .map(|_| ALPHABET[self.rng.below(ALPHABET.len())])
                .collect()
        } else if r < 92 {
            let n = self.rng.range(4, 40);
            self.rng.bytes(n)
        } else if r < 98 {
            let base = self.bases[self.rng.below(self.bases.len())].clone();
            let mut s = base;
            let n = self.rng.range(1, 3);
            s.extend(self.rng.bytes(n));
            s
        } else {
            let n = self.rng.range(200, 3000);
            self.rng.bytes(n)
        }
    }

    pub(crate) fn path(&mut self, model: &Model) -> Path {
        let mut path: Path = if !self.pool.is_empty() && self.rng.percent(75) {
            let p = self.pool[self.rng.below(self.pool.len())].clone();
            let keep = self.rng.range(0, p.len());
            p[..keep].to_vec()
        } else if !model.nodes.is_empty() && self.rng.percent(50) {
            let n = self.rng.below(model.nodes.len());
            model.nodes.keys().nth(n).cloned().unwrap_or_default()
        } else {
            Vec::new()
        };
        let depth = if self.rng.percent(2) {
            self.rng.range(10, MAX_DEPTH)
        } else {
            self.rng.range(1, 4)
        };
        while path.len() < depth.max(1) {
            path.push(self.segment());
        }
        path.truncate(MAX_DEPTH);
        while key::encoded_len(&path) > MAX_KEY {
            path.pop();
        }
        if path.is_empty() {
            path.push(vec![1]);
        }
        if self.pool.len() < 400 {
            self.pool.push(path.clone());
        } else {
            let i = self.rng.below(self.pool.len());
            self.pool[i] = path.clone();
        }
        path
    }

    pub(crate) fn value(&mut self) -> Vec<u8> {
        let r = self.rng.below(1000);
        let n = if r < 100 {
            0
        } else if r < 600 {
            self.rng.range(1, 8)
        } else if r < 880 {
            self.rng.range(9, 300)
        } else if r < 960 {
            self.rng.range(300, 1500)
        } else if r < 985 {
            // Around the spill boundary.
            self.rng.range(4000, 4100)
        } else if r < 997 {
            self.rng.range(4100, 20_000)
        } else {
            self.rng.range(60_000, MAX_VALUE)
        };
        self.rng.bytes(n)
    }

    pub(crate) fn node(&mut self) -> Node {
        match self.rng.below(100) {
            0..=69 => Node::Value(self.value()),
            70..=93 => Node::List,
            _ => Node::Both(self.value()),
        }
    }

    pub(crate) fn edit(&mut self, model: &Model) -> Edit {
        let r = self.rng.below(1000);
        if r < 2 {
            return Edit::delete(Vec::new());
        }
        if r < 260 {
            let path = if !model.nodes.is_empty() && self.rng.percent(85) {
                let n = self.rng.below(model.nodes.len());
                let p = model.nodes.keys().nth(n).cloned().unwrap_or_default();
                let keep = self.rng.range(1, p.len().max(1));
                p[..keep.min(p.len())].to_vec()
            } else {
                self.path(model)
            };
            return Edit::delete(path);
        }
        let path = self.path(model);
        let node = self.node();
        Edit::Put { path, node }
    }

    /// The edits of one entry: mostly a few, sometimes many, sometimes a
    /// bulk append in key order.
    pub(crate) fn entry(&mut self, model: &Model) -> Vec<Edit> {
        let r = self.rng.below(100);
        if r < 4 {
            let n = self.rng.range(100, 400);
            let parent = vec![b"bulk".to_vec(), vec![self.rng.below(3) as u8]];
            return (0..n)
                .map(|_| {
                    self.counter += 1;
                    let mut path = parent.clone();
                    path.push(self.counter.to_be_bytes().to_vec());
                    let size = self.rng.range(10, 120);
                    Edit::leaf(path, self.rng.bytes(size))
                })
                .collect();
        }
        let n = if r < 45 {
            1
        } else if r < 85 {
            self.rng.range(2, 6)
        } else {
            self.rng.range(7, 40)
        };
        let mut scratch = model.clone();
        (0..n)
            .map(|_| {
                let edit = self.edit(&scratch);
                scratch.apply(0, &edit);
                edit
            })
            .collect()
    }
}
