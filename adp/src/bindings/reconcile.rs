//! Deterministic three-way decisions. The caller supplies complete trees and
//! a baseline of mutually verified pairs. Missing roots never reach this code.
use super::*;
use std::collections::{BTreeSet, HashMap};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Pair {
    pub local: Entry,
    pub remote: Entry,
}
pub(super) type Baseline = BTreeMap<String, Pair>;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Action {
    Send,
    Receive,
    TrashCloud,
    TrashLocal,
    MoveCloud(String),
    MoveLocal(String),
    Conflict,
}
impl Action {
    pub fn deletion(&self) -> bool {
        matches!(self, Self::TrashLocal | Self::TrashCloud)
    }
    fn rank(&self) -> u8 {
        match self {
            Self::Conflict => 4,
            Self::TrashLocal | Self::TrashCloud => 3,
            Self::MoveLocal(_) | Self::MoveCloud(_) => 1,
            _ => 0,
        }
    }
}
#[derive(Default)]
pub(super) struct Plan {
    pub changes: Vec<(String, Action)>,
    pub agreed: Baseline,
}

fn moved(base: &Baseline, left: &Tree, right: &Tree, swapped: bool) -> Option<(String, Action)> {
    let mut ids = HashMap::new();
    for (key, entry) in left {
        if !base.contains_key(key) {
            ids.entry(&entry.id)
                .and_modify(|v| *v = None)
                .or_insert(Some(key));
        }
    }
    for (key, pair) in base {
        if left.contains_key(key) {
            continue;
        }
        let (original, peer) = if swapped {
            (&pair.remote, &pair.local)
        } else {
            (&pair.local, &pair.remote)
        };
        let Some(Some(next)) = ids.get(&original.id) else {
            continue;
        };
        if !right.contains_key(*next)
            && right
                .get(key)
                .is_some_and(|e| e.id == peer.id && e.same(peer))
        {
            let mut prefix = String::new();
            for part in next.split('/').take(next.matches('/').count()) {
                if !prefix.is_empty() {
                    prefix.push('/');
                }
                prefix.push_str(part);
                if !right.contains_key(&prefix) && left.get(&prefix).is_some_and(|v| v.dir) {
                    return Some((
                        prefix,
                        if swapped {
                            Action::Receive
                        } else {
                            Action::Send
                        },
                    ));
                }
            }
            let action = if swapped {
                Action::MoveLocal((*next).clone())
            } else {
                Action::MoveCloud((*next).clone())
            };
            return Some((key.clone(), action));
        }
    }
    None
}

pub(super) fn plan(base: &Baseline, local: &Tree, remote: &Tree) -> Plan {
    // Complete one rename before considering the former name a deletion.
    // Directory moves invalidate the entire descendant prefix.
    if let Some(rename) =
        moved(base, local, remote, false).or_else(|| moved(base, remote, local, true))
    {
        return Plan {
            changes: vec![rename],
            agreed: base.clone(),
        };
    }
    // On a case-insensitive target two different spellings cannot be
    // created alongside one another. Adopt cloud spelling first, retaining
    // the local object's identity for the next content comparison.
    let spellings: HashMap<_, _> = remote
        .keys()
        .filter(|k| !local.contains_key(*k))
        .map(|k| (lower(k), k))
        .collect();
    for key in local.keys().filter(|k| !remote.contains_key(*k)) {
        if let Some(next) = spellings.get(&lower(key)) {
            return Plan {
                changes: vec![(key.clone(), Action::MoveLocal((*next).clone()))],
                agreed: base.clone(),
            };
        }
    }
    let mut result = Plan::default();
    let keys: BTreeSet<_> = local.keys().chain(remote.keys()).collect();
    for key in keys {
        let previous = base.get(key);
        let action = match (local.get(key), remote.get(key)) {
            (Some(a), Some(b)) if a.same(b) => {
                result.agreed.insert(
                    key.clone(),
                    Pair {
                        local: a.clone(),
                        remote: b.clone(),
                    },
                );
                continue;
            }
            (Some(a), Some(b)) => match previous {
                Some(p) if a.dir == b.dir && p.remote.same(b) && p.remote.id == b.id => {
                    Action::Send
                }
                Some(p) if a.dir == b.dir && p.local.same(a) => Action::Receive,
                _ => Action::Conflict,
            },
            (Some(a), None) => match previous {
                None => Action::Send,
                Some(p) if p.local.same(a) && p.local.id == a.id => Action::TrashLocal,
                _ => Action::Conflict,
            },
            (None, Some(b)) => match previous {
                None => Action::Receive,
                Some(p) if p.remote.same(b) && p.remote.id == b.id => Action::TrashCloud,
                _ => Action::Conflict,
            },
            _ => unreachable!(),
        };
        if let Some(pair) = previous {
            result.agreed.insert(key.clone(), pair.clone());
        }
        result.changes.push((key.clone(), action));
    }
    // A changed child makes removal of its parent ambiguous as well.
    let changed: Vec<_> = result
        .changes
        .iter()
        .filter(|(_, a)| !a.deletion())
        .map(|(k, _)| k.clone())
        .collect();
    for (key, action) in &mut result.changes {
        if action.deletion() && changed.iter().any(|path| under(path, key)) {
            *action = Action::Conflict;
        }
    }
    result.changes.sort_by(|(left, a), (right, b)| {
        a.rank().cmp(&b.rank()).then_with(|| {
            if a.deletion() {
                right.cmp(left)
            } else {
                left.cmp(right)
            }
        })
    });
    result
}

pub(super) fn rekey(base: &mut Baseline, from: &str, to: &str) {
    let keys: Vec<_> = base.keys().filter(|p| under(p, from)).cloned().collect();
    for key in keys {
        let pair = base.remove(&key).unwrap();
        base.insert(format!("{to}{}", &key[from.len()..]), pair);
    }
}
