// SPDX-License-Identifier: MIT OR Apache-2.0

//! Structurally shared member snapshots. Only the hash path of an updated member
//! is copied; historical states retain their own unchanged roots.
use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hash};
use std::sync::Arc;

use super::state::MemberState;

#[derive(Debug)]
pub(crate) struct Members<ID, C> {
    root: Option<Arc<Node<ID, C>>>,
    hasher: RandomState,
}

#[derive(Debug)]
enum Node<ID, C> {
    Leaf {
        hash: u64,
        entries: Vec<Arc<Entry<ID, C>>>,
    },
    Branch {
        hash: u64,
        bit: u32,
        children: [Arc<Node<ID, C>>; 2],
    },
}

#[derive(Debug)]
struct Entry<ID, C> {
    id: Arc<ID>,
    state: MemberState<C>,
}

impl<ID, C> Clone for Members<ID, C> {
    fn clone(&self) -> Self {
        Self {
            root: self.root.clone(),
            hasher: self.hasher.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Access;

    #[derive(Debug, PartialEq, Eq)]
    struct Colliding(u32);
    impl Hash for Colliding {
        fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
            0u8.hash(state);
        }
    }

    #[test]
    fn colliding_keys_and_non_clone_ids_keep_independent_snapshots() {
        let mut members = Members::default();
        for id in 0..3 {
            members.insert(
                Colliding(id),
                MemberState {
                    member_counter: 1,
                    access: Access::<()>::read(),
                    access_counter: 0,
                },
            );
        }
        let previous = members.clone();
        members.get_mut(&Colliding(1)).unwrap().member_counter = 2;
        members.insert(
            Colliding(2),
            MemberState {
                member_counter: 3,
                access: Access::write(),
                access_counter: 0,
            },
        );
        assert_eq!(previous.get(&Colliding(1)).unwrap().member_counter, 1);
        assert_eq!(members.get(&Colliding(1)).unwrap().member_counter, 2);
        assert_eq!(previous.get(&Colliding(2)).unwrap().member_counter, 1);
        assert_eq!(members.get(&Colliding(2)).unwrap().member_counter, 3);
        assert_eq!(members.iter().count(), 3);
        assert!(members.get_mut(&Colliding(9)).is_none());
    }
}

impl<ID, C> Clone for Node<ID, C> {
    fn clone(&self) -> Self {
        match self {
            Self::Leaf { hash, entries } => Self::Leaf {
                hash: *hash,
                entries: entries.clone(),
            },
            Self::Branch {
                hash,
                bit,
                children,
            } => Self::Branch {
                hash: *hash,
                bit: *bit,
                children: children.clone(),
            },
        }
    }
}

impl<ID, C: Clone> Clone for Entry<ID, C> {
    fn clone(&self) -> Self {
        Self {
            id: self.id.clone(),
            state: self.state.clone(),
        }
    }
}

impl<ID, C> Default for Members<ID, C> {
    fn default() -> Self {
        Self {
            root: None,
            hasher: RandomState::new(),
        }
    }
}

impl<ID, C> Node<ID, C> {
    fn hash(&self) -> u64 {
        match self {
            Self::Leaf { hash, .. } | Self::Branch { hash, .. } => *hash,
        }
    }
}

fn side(hash: u64, bit: u32) -> usize {
    ((hash >> (63 - bit)) & 1) as usize
}

impl<ID: Hash + Eq, C> Members<ID, C> {
    pub(crate) fn same_snapshot(&self, other: &Self) -> bool {
        match (&self.root, &other.root) {
            (Some(left), Some(right)) => Arc::ptr_eq(left, right),
            (None, None) => true,
            _ => false,
        }
    }

    pub(crate) fn get(&self, id: &ID) -> Option<&MemberState<C>> {
        let hash = self.hasher.hash_one(id);
        let mut node = self.root.as_deref()?;
        loop {
            match node {
                Node::Leaf { entries, .. } => {
                    return entries
                        .iter()
                        .find(|entry| entry.id.as_ref() == id)
                        .map(|entry| &entry.state);
                }
                Node::Branch { bit, children, .. } => node = &children[side(hash, *bit)],
            }
        }
    }

    pub(crate) fn contains_key(&self, id: &ID) -> bool {
        self.get(id).is_some()
    }

    pub(crate) fn get_mut(&mut self, id: &ID) -> Option<&mut MemberState<C>>
    where
        C: Clone,
    {
        // Missing lookups must not copy a historical path.
        self.get(id)?;
        let hash = self.hasher.hash_one(id);
        let mut node = self.root.as_mut()?;
        loop {
            match Arc::make_mut(node) {
                Node::Leaf { entries, .. } => {
                    return entries
                        .iter_mut()
                        .find(|entry| entry.id.as_ref() == id)
                        .map(|entry| &mut Arc::make_mut(entry).state);
                }
                Node::Branch { bit, children, .. } => node = &mut children[side(hash, *bit)],
            }
        }
    }

    pub(crate) fn insert(&mut self, id: ID, state: MemberState<C>) {
        fn insert<ID: Eq, C>(node: &mut Arc<Node<ID, C>>, hash: u64, entry: Arc<Entry<ID, C>>) {
            let differing_bit = (node.hash() ^ hash).leading_zeros();
            let branch_bit = match node.as_ref() {
                Node::Branch { bit, .. } => *bit,
                Node::Leaf { .. } => 64,
            };
            if differing_bit < branch_bit {
                let leaf = Arc::new(Node::Leaf {
                    hash,
                    entries: vec![entry],
                });
                let children = if side(hash, differing_bit) == 0 {
                    [leaf, node.clone()]
                } else {
                    [node.clone(), leaf]
                };
                *node = Arc::new(Node::Branch {
                    hash,
                    bit: differing_bit,
                    children,
                });
                return;
            }
            match Arc::make_mut(node) {
                Node::Leaf { entries, .. } => {
                    if let Some(old) = entries.iter_mut().find(|old| old.id == entry.id) {
                        *old = entry;
                    } else {
                        entries.push(entry);
                    }
                }
                Node::Branch { bit, children, .. } => {
                    insert(&mut children[side(hash, *bit)], hash, entry)
                }
            }
        }
        let hash = self.hasher.hash_one(&id);
        let entry = Arc::new(Entry {
            id: Arc::new(id),
            state,
        });
        if let Some(root) = &mut self.root {
            insert(root, hash, entry);
        } else {
            self.root = Some(Arc::new(Node::Leaf {
                hash,
                entries: vec![entry],
            }));
        }
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = (&ID, &MemberState<C>)> {
        let mut pending = self.root.as_deref().into_iter().collect::<Vec<_>>();
        std::iter::from_fn(move || {
            while let Some(node) = pending.pop() {
                match node {
                    Node::Leaf { entries, .. } => return Some(entries.iter()),
                    Node::Branch { children, .. } => {
                        pending.push(&children[1]);
                        pending.push(&children[0]);
                    }
                }
            }
            None
        })
        .flatten()
        .map(|entry| (entry.id.as_ref(), &entry.state))
    }
}

#[cfg(any(test, feature = "serde"))]
impl<ID: Hash + Eq + serde::Serialize, C: serde::Serialize> serde::Serialize for Members<ID, C> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        // Preserve HashMap's known-length map contract, including serializers
        // which cannot encode an indefinite-length collection.
        let mut map = serializer.serialize_map(Some(self.iter().count()))?;
        for (id, state) in self.iter() {
            map.serialize_entry(id, state)?;
        }
        map.end()
    }
}

#[cfg(any(test, feature = "serde"))]
impl<'de, ID: Hash + Eq + serde::Deserialize<'de>, C: serde::Deserialize<'de>>
    serde::Deserialize<'de> for Members<ID, C>
{
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let entries =
            <std::collections::HashMap<ID, MemberState<C>> as serde::Deserialize>::deserialize(
                deserializer,
            )?;
        let mut members = Self::default();
        for (id, state) in entries {
            members.insert(id, state);
        }
        Ok(members)
    }
}
