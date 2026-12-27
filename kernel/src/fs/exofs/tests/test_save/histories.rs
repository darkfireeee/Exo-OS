//! Random histories, each one cut everywhere, against a model.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use super::super::support::OrderedOp;
use super::super::test_catalog_v2_crash::{assert_store_accounting, simulate_reboot, teardown};
use crate::fs::exofs::core::BlobId;
use crate::fs::exofs::path::path_component::validate_component;
use crate::fs::exofs::syscall::object_store;
use crate::syscall::fs_bridge::{fs_link, fs_rmdir, fs_unlink};
use super::support::{
    BS, HEAP_END, PID, blob_of, bytes, check_blocks_after_boot, commit, mapped_blobs, mkdir, rename,
    start, tree, write_file,
};

/// Small deterministic generator: a failing seed can be replayed.
pub(super) struct Rng(pub(super) u64);

impl Rng {
    fn next(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 16) as usize % n
    }
}

/// The same tree kept by the simplest possible code. Files are shared by links.
#[derive(Clone, Default)]
pub(super) struct Model {
    pub(super) names: BTreeMap<String, Node>,
    pub(super) files: Vec<Vec<u8>>,
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Node {
    Dir,
    File(usize),
}

impl Model {
    pub(super) fn tree(&self) -> BTreeMap<String, Option<Vec<u8>>> {
        self.names
            .iter()
            .map(|(p, n)| match n {
                Node::Dir => (p.clone(), None),
                Node::File(i) => (p.clone(), Some(self.files[*i].clone())),
            })
            .collect()
    }

    fn pick(&self, rng: &mut Rng, dir: bool) -> Option<String> {
        let all: Vec<&String> =
            self.names.iter().filter(|(_, n)| (**n == Node::Dir) == dir).map(|(p, _)| p).collect();
        (!all.is_empty()).then(|| all[rng.next(all.len())].clone())
    }

    fn new_path(&self, rng: &mut Rng) -> String {
        let parent = if rng.next(3) == 0 { None } else { self.pick(rng, true) };
        format!("{}/n{}", parent.unwrap_or_default(), rng.next(12))
    }

    /// One random operation, applied to the model and to the kernel.
    pub(super) fn step(&mut self, rng: &mut Rng) {
        match rng.next(10) {
            0 | 1 => {
                let p = self.new_path(rng);
                if !self.names.contains_key(&p) {
                    mkdir(&p);
                    self.names.insert(p, Node::Dir);
                }
            }
            2 | 3 | 4 => {
                let p = if rng.next(2) == 0 { self.pick(rng, false) } else { None }
                    .unwrap_or_else(|| self.new_path(rng));
                if self.names.get(&p) == Some(&Node::Dir) {
                    return;
                }
                let data = bytes(rng.next(255) as u8, [0, 1, 300, BS, BS + 1, 3 * BS][rng.next(6)]);
                write_file(&p, &data);
                match self.names.get(&p) {
                    Some(Node::File(i)) => self.files[*i] = data,
                    _ => {
                        self.files.push(data);
                        self.names.insert(p, Node::File(self.files.len() - 1));
                    }
                }
            }
            5 => {
                if let Some(p) = self.pick(rng, false) {
                    fs_unlink(p.as_bytes(), PID).expect("unlink");
                    self.names.remove(&p);
                }
            }
            6 => {
                if let Some(p) = self.pick(rng, true) {
                    let empty = !self.names.keys().any(|k| k.starts_with(&format!("{p}/")));
                    assert_eq!(fs_rmdir(p.as_bytes(), PID).is_ok(), empty, "rmdir {p}");
                    if empty {
                        self.names.remove(&p);
                    }
                }
            }
            7 => {
                if let Some(p) = self.pick(rng, false) {
                    let to = self.new_path(rng);
                    if !self.names.contains_key(&to) {
                        fs_link(p.as_bytes(), to.as_bytes(), PID).expect("link");
                        let node = self.names[&p];
                        self.names.insert(to, node);
                    }
                }
            }
            _ => {
                let dir = rng.next(3) == 0;
                let Some(from) = self.pick(rng, dir) else { return };
                let to = self.new_path(rng);
                if to == from || to.starts_with(&format!("{from}/")) {
                    return;
                }
                let node = self.names[&from];
                match self.names.get(&to) {
                    None => {}
                    // Replacing a file by another file; two names of one file stay as they are.
                    Some(Node::File(i)) if !dir && node != Node::File(*i) => {}
                    _ => return,
                }
                rename(&from, &to);
                let moved: Vec<(String, Node)> = self
                    .names
                    .iter()
                    .filter(|(p, _)| **p == from || p.starts_with(&format!("{from}/")))
                    .map(|(p, n)| (p.clone(), *n))
                    .collect();
                for (p, n) in moved {
                    self.names.remove(&p);
                    self.names.insert(format!("{to}{}", &p[from.len()..]), n);
                }
            }
        }
    }
}

/// Random work, a save, and a cut after every write of that save.
fn random_history(seed: u64, rounds: usize) {
    let dev = start();
    let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let mut model = Model::default();
    let mut saved = model.tree();
    for round in 0..rounds {
        let image = dev.snapshot_storage();
        for _ in 0..1 + rng.next(8) {
            model.step(&mut rng);
        }
        assert_eq!(tree(), model.tree(), "seed {seed} round {round}: before saving");
        dev.clear_ordered_log();
        commit();
        let ops = dev.take_ordered_log();
        assert_store_accounting(HEAP_END, false);
        let end = dev.snapshot_storage();
        let target = model.tree();
        let mut img = image;
        let mut reached = false;
        for op in &ops {
            let OrderedOp::Write(lba, data) = op else { continue };
            let at = *lba as usize * BS;
            img[at..at + BS].copy_from_slice(data);
            dev.restore_storage(&img);
            simulate_reboot();
            let now = tree();
            assert!(now == target || now == saved, "seed {seed} round {round}: neither before nor after");
            // Once the new state is durable it never goes back.
            assert!(!reached || now == target, "seed {seed} round {round}: went back in time");
            reached = now == target && target != saved;
        }
        // Every other round goes on from a reboot instead of the running system.
        dev.restore_storage(&end);
        simulate_reboot();
        assert_eq!(tree(), target, "seed {seed} round {round}: after a reboot");
        check_blocks_after_boot();
        saved = target;
    }
    // Nothing is lost: what is on disk is what the tree needs, plus the epoch blobs.
    let files: BTreeSet<BlobId> = model.names.keys().map(|p| blob_of(p)).collect();
    let extra = mapped_blobs() - files.iter().filter(|b| object_store::lookup_mapping(b).unwrap().is_some()).count();
    assert!(extra <= 1 + 6, "seed {seed}: {extra} blobs on disk that nothing names");
    teardown();
}

#[test]
fn random_histories_survive_every_cut() {
    for seed in 1..=12 {
        random_history(seed, 10);
    }
}

#[test]
fn component_names_used_by_the_model_are_valid() {
    assert!(validate_component(b"n0").is_ok());
}
