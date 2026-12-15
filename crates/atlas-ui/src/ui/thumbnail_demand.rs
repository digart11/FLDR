use atlas_model::pane::TabId;
use std::{collections::{HashMap, HashSet}, path::PathBuf, sync::Mutex};

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Owner {
    Grid(TabId),
    Inspector(TabId),
    Dock,
}

#[derive(Default)]
pub(crate) struct Demand(HashMap<Owner, Vec<PathBuf>>);

impl Demand {
    pub fn replace<'a>(
        &mut self,
        shared: &Mutex<HashSet<PathBuf>>,
        owner: Owner,
        paths: impl Iterator<Item = &'a PathBuf> + Clone,
    ) -> bool {
        // The steady frame needs neither allocations nor the worker lock.
        let old = self.0.get(&owner).map(Vec::as_slice).unwrap_or_default();
        if old.iter().eq(paths.clone()) {
            return false;
        }
        let next: Vec<_> = paths.cloned().collect();
        let changed = old.iter().collect::<HashSet<_>>() != next.iter().collect();
        if next.is_empty() {
            self.0.remove(&owner);
        } else {
            self.0.insert(owner, next);
        }
        changed && self.publish(shared)
    }

    pub fn retain(&mut self, shared: &Mutex<HashSet<PathBuf>>, keep: impl Fn(Owner) -> bool) -> bool {
        let before = self.0.len();
        self.0.retain(|owner, _| keep(*owner));
        before != self.0.len() && self.publish(shared)
    }

    fn publish(&self, shared: &Mutex<HashSet<PathBuf>>) -> bool {
        let union = self.0.values().flatten().cloned().collect::<HashSet<_>>();
        let mut wanted = shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if *wanted == union {
            return false;
        }
        *wanted = union;
        true
    }
}

#[test]
fn phase1_thumbnail_owners() {
    use atlas_model::layout_tree::TileId;
    let mut demand = Demand::default();
    let shared = Mutex::default();
    let left = Owner::Grid(TileId(1));
    let right = Owner::Grid(TileId(2));
    let paths = [PathBuf::from("a"), PathBuf::from("b")];
    assert!(demand.replace(&shared, left, paths.iter()));
    assert!(!demand.replace(&shared, left, paths.iter()));
    assert!(!demand.replace(&shared, left, paths.iter().rev()));
    assert!(!demand.replace(&shared, right, paths[1..].iter()));
    assert!(!demand.replace(&shared, Owner::Dock, paths[..1].iter()));
    assert!(!demand.retain(&shared, |owner| owner != left));
    assert!(demand.retain(&shared, |owner| owner == right));
    assert_eq!(*shared.lock().unwrap(), HashSet::from([paths[1].clone()]));
    assert!(demand.retain(&shared, |_| false));
    assert!(shared.lock().unwrap().is_empty());
}
