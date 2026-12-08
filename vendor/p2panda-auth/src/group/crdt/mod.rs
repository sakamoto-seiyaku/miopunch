// SPDX-License-Identifier: MIT OR Apache-2.0

mod members;
pub(crate) mod state;

use std::borrow::Cow;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt::Debug;
use std::marker::PhantomData;

use p2panda_core::traits::{Author, OperationId};
use petgraph::algo::toposort;
use petgraph::prelude::DiGraphMap;
use petgraph::visit::{Bfs, DfsPostOrder, IntoNodeIdentifiers, Reversed};
#[cfg(any(test, feature = "serde"))]
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::access::Access;
use crate::group::{GroupAction, GroupMember, GroupMembersState, GroupMembershipError};
use crate::traits::{Conditions, Operation, Resolver};

/// Max depth of group nesting allowed.
///
/// Depth is checked during group state queries and if the depth is exceeded further additions are
/// ignored. The main reason for this check is to protect against accidental group nesting cycles
/// which may occur as a result of concurrent operations.
const MAX_NESTED_DEPTH: u32 = 1000;

/// Inner error types for GroupCrdt.
#[derive(Debug, Error)]
pub enum GroupCrdtInnerError<OP> {
    #[error("states {0:?} not found")]
    StatesNotFound(Vec<OP>),
}

/// Error types for GroupCrdt.
#[derive(Debug, Error)]
pub enum GroupCrdtError<ID, OP, M, C, RS>
where
    ID: Author,
    OP: OperationId + Ord,
    RS: Resolver<ID, OP, M, C>,
{
    #[error(transparent)]
    Inner(#[from] GroupCrdtInnerError<OP>),

    #[error("duplicate operation {0} processed in group {1}")]
    DuplicateOperation(OP, ID),

    #[error("group cycle detected adding {0} to {1} operation={2}")]
    GroupCycle(ID, ID, OP),

    #[error("state change error processing operation {0}: {1:?}")]
    StateChangeError(OP, GroupMembershipError<GroupMember<ID>>),

    #[error("attempted to add group {0} with manage access")]
    ManagerGroupsNotAllowed(ID),

    #[error("resolver error: {0}")]
    Resolver(RS::Error),
}

/// Errors returned by application-policy-checked group processing.
///
/// A checked caller can distinguish group errors from rejection by its own policy.
#[derive(Debug, Error)]
pub enum CheckedGroupCrdtError<ID, OP, M, C, RS>
where
    ID: Author,
    OP: OperationId + Ord,
    RS: Resolver<ID, OP, M, C>,
{
    #[error(transparent)]
    Group(#[from] GroupCrdtError<ID, OP, M, C, RS>),

    #[error("application policy rejected operation {0}")]
    PolicyRejected(OP),
}

pub(crate) type GroupStates<ID, C> = HashMap<ID, GroupMembersState<GroupMember<ID>, C>>;

/// Inner state object for `GroupCrdt` which contains the actual groups state, including operation
/// graph and membership snapshots.
///
/// TODO: We no longer need a separation between the inner and outer state objects, they can be
/// merged into one.
#[derive(Clone, Debug)]
#[cfg_attr(
    any(test, feature = "serde"),
    derive(Deserialize, Serialize),
    serde(bound(
        deserialize = "
            OP: Deserialize<'de>,
            M: Deserialize<'de>,
            C: Deserialize<'de>,
        ",
        serialize = "
            OP: Serialize,
            M: Serialize,
            C: Serialize,
        "
    ))
)]
pub struct GroupCrdtInnerState<ID, OP, M, C>
where
    ID: Author,
    OP: OperationId + Ord,
{
    /// All operations processed by this group.
    pub operations: HashMap<OP, M>,

    /// All operations who's actions should be ignored.
    pub ignore: HashSet<OP>,

    /// All operations which are part of a mutual remove cycle.
    pub mutual_removes: HashSet<OP>,

    /// All resolved states.
    pub states: HashMap<OP, GroupStates<ID, C>>,

    /// Operation graph of all auth operations.
    pub graph: DiGraphMap<OP, ()>,
}

impl<ID, OP, M, C> Default for GroupCrdtInnerState<ID, OP, M, C>
where
    ID: Author,
    OP: OperationId + Ord,
{
    fn default() -> Self {
        Self {
            operations: Default::default(),
            ignore: Default::default(),
            mutual_removes: Default::default(),
            states: Default::default(),
            graph: Default::default(),
        }
    }
}

impl<ID, OP, M, C> GroupCrdtInnerState<ID, OP, M, C>
where
    ID: Author,
    OP: OperationId + Ord,
    M: Operation<ID, OP, C>,
    C: Conditions,
{
    /// Current tips for all groups in the operation graph.
    pub fn heads(&self) -> HashSet<OP> {
        self.graph
            .nodes()
            .filter(|id| {
                self.graph
                    .neighbors_directed(*id, petgraph::Direction::Outgoing)
                    .next()
                    .is_none()
            })
            .collect()
    }

    /// Global tips whose causal history includes a create operation for one of the groups.
    pub fn heads_filtered(&self, groups: &[ID]) -> HashSet<OP> {
        self.heads()
            .into_iter()
            .filter(|id| {
                let reversed = Reversed(&self.graph);
                let mut bfs = Bfs::new(&reversed, *id);
                while let Some(inner_id) = bfs.next(&reversed) {
                    let operation = self
                        .operations
                        .get(&inner_id)
                        .expect("operation is present in map");
                    if operation.action().is_create() && groups.contains(&operation.group_id()) {
                        return true;
                    }
                }
                false
            })
            .collect()
    }

    /// Returns graph tips for a section of the operation graph covering only the passed groups
    /// (and their dependencies).
    pub fn heads_for_groups(&self, groups: &[ID]) -> HashSet<OP> {
        let group_dependencies = self.group_dependencies(groups);
        // A node survives the filtered graph unless its known operation belongs
        // to an unrelated group. Test outgoing neighbours directly instead of
        // cloning and converting the whole history for every append.
        let included = |id: OP| {
            self.operations
                .get(&id)
                .is_none_or(|operation| group_dependencies.contains(&operation.group_id()))
        };
        self.graph
            .nodes()
            .filter(|id| {
                included(*id)
                    && !self
                        .graph
                        .neighbors_directed(*id, petgraph::Direction::Outgoing)
                        .any(included)
            })
            .collect()
    }

    /// Returns a vector of operation ids in their topologically sorted order where only
    /// operations relating to the passed groups (and their dependencies) are included.
    pub fn toposort(&self, groups: &[ID]) -> Vec<OP> {
        let graph = self.filtered_graph(groups);
        toposort(&graph, None).expect("graph has a cycle")
    }

    /// Returns a graph filtered to only the operations which contain actions effecting the passed
    /// groups (and their dependencies). This is required when selectively merging changes from
    /// one groups graph into another.
    pub(crate) fn filtered_graph(&self, groups: &[ID]) -> DiGraphMap<OP, ()> {
        let group_dependencies = self.group_dependencies(groups);
        let mut graph = self.graph.clone();
        for (id, operation) in self.operations.iter() {
            if !group_dependencies.contains(&operation.group_id()) {
                graph.remove_node(*id);
            }
        }
        graph
    }

    /// Gather nested group ids without cloning every individual membership.
    /// Breadth-first traversal preserves the upstream nesting-depth limit even
    /// when a group can be reached by paths of different lengths.
    fn group_dependencies(&self, groups: &[ID]) -> HashSet<ID> {
        let mut dependencies: HashSet<ID> = groups.iter().copied().collect();
        if dependencies.is_empty() {
            return dependencies;
        }
        let states = self.current_state();
        let mut pending: VecDeque<(ID, u32)> = dependencies.iter().map(|id| (*id, 0)).collect();
        while let Some((group_id, depth)) = pending.pop_front() {
            let Some(group) = states.get(&group_id) else {
                continue;
            };
            for (member, state) in group.members.iter() {
                if let GroupMember::Group(child) = member
                    && state.is_member()
                    && dependencies.insert(*child)
                    && depth + 1 < MAX_NESTED_DEPTH
                {
                    pending.push_back((*child, depth + 1));
                }
            }
        }
        dependencies
    }

    /// Return a graph with only predecessor nodes of the passed heads included. This is required
    /// when wanting to validate an operation against a specific point in the groups graph
    /// history.
    pub(crate) fn trimmed_graph(&self, heads: &HashSet<OP>) -> DiGraphMap<OP, ()> {
        // Collect predecessors of the given heads.
        let mut graph = self.graph.clone();
        let mut predecessors = HashSet::new();
        for dependency in heads {
            let reversed = Reversed(&graph);
            let mut dfs_rev = DfsPostOrder::new(&reversed, *dependency);
            while let Some(id) = dfs_rev.next(&reversed) {
                predecessors.insert(id);
            }
        }

        // Remove all other nodes from the graph.
        let to_remove: Vec<_> = graph
            .node_identifiers()
            .filter(|n| !predecessors.contains(n))
            .collect();

        for node in &to_remove {
            graph.remove_node(*node);
        }

        graph
    }

    /// Current group states.
    ///
    /// This method gets the state at all graph tips and then merges them together into one new
    /// state which represents the current membership of all groups.
    pub fn current_state(&self) -> GroupStates<ID, C> {
        self.merge_states(&self.heads())
            .expect("states exist for processed operations")
    }

    /// Get the state at a certain point in history.
    pub fn state_at(
        &self,
        dependencies: &HashSet<OP>,
    ) -> Result<GroupStates<ID, C>, GroupCrdtInnerError<OP>> {
        self.merge_states(dependencies)
    }

    /// Merge multiple states together.
    fn merge_states(
        &self,
        ids: &HashSet<OP>,
    ) -> Result<GroupStates<ID, C>, GroupCrdtInnerError<OP>> {
        let mut current_state = HashMap::new();
        for id in ids {
            // Unwrap as this method is only used internally where all requested states should exist.
            let group_states = match self.states.get(id) {
                Some(group_states) => group_states.clone(),
                None => {
                    return Err(GroupCrdtInnerError::StatesNotFound(
                        ids.iter().cloned().collect(),
                    ));
                }
            };
            for (id, state) in group_states.into_iter() {
                current_state
                    .entry(id)
                    .and_modify(
                        |current_state: &mut GroupMembersState<GroupMember<ID>, C>| {
                            *current_state = state::merge(state.clone(), current_state.clone())
                        },
                    )
                    .or_insert(state);
            }
        }
        Ok(current_state)
    }

    fn members_inner(
        &self,
        group_id: ID,
        members: &mut HashMap<GroupMember<ID>, Access<C>>,
        root_access: Option<Access<C>>,
        mut depth: u32,
    ) {
        // If we reached max nesting depth exit from the traversal.
        if depth == MAX_NESTED_DEPTH {
            return;
        }
        depth += 1;

        let current_states = self.current_state();
        let Some(group_state) = current_states.get(&group_id) else {
            return;
        };

        for (member, access) in group_state.access_levels() {
            // As we recurse into sub-groups we must assure that the newly assignable access level
            // is never higher than the previous root access level. To do this we take whichever is
            // less.
            let next_access = match root_access.clone() {
                Some(root_access) => {
                    if access <= root_access {
                        access.clone()
                    } else {
                        root_access
                    }
                }
                None => access.clone(),
            };

            members
                .entry(member)
                .and_modify(|current_access| {
                    // If the transitive access level this member holds (the access level
                    // the member has in it's sub-group) is greater than it's current access
                    // level, but not greater than the root access level (the access level
                    // initially assigned from the parent group) then update the access
                    // level.

                    // @TODO: we need to combine access levels here, which requires adding a
                    // trait bound to conditions which allows combining them as well. Or we
                    // return an array of access levels for each peer.
                    if *current_access < next_access {
                        *current_access = next_access.clone();
                    }
                })
                .or_insert_with(|| next_access.clone());

            if let GroupMember::Group(id) = member {
                self.members_inner(id, members, Some(next_access), depth)
            }
        }
    }

    /// Get all ancestor groups of the passed target group.
    ///
    /// A ancestor group is any group that the target group is a transitive child of. Said another
    /// way, if the membership of the target group changed, a ancestor is any group which would be
    /// effected by this change.
    pub fn ancestors(&self, target: ID) -> Vec<ID> {
        let mut ancestors = vec![];
        for (id, _) in self.current_state() {
            let children = self.groups(id);
            if children.iter().any(|(id, _)| id == &target) {
                ancestors.push(id)
            }
        }
        ancestors
    }

    /// Get all current individual members of a group.
    pub fn members(&self, group_id: ID) -> Vec<(ID, Access<C>)> {
        self.traverse_members(group_id, 0)
            .into_iter()
            .filter_map(|(member, access)| {
                if member.is_individual() {
                    Some((member.id(), access))
                } else {
                    None
                }
            })
            .collect()
    }

    /// Get all current transitive groups inside a group.
    pub fn groups(&self, group_id: ID) -> Vec<(ID, Access<C>)> {
        self.traverse_members(group_id, 0)
            .into_iter()
            .filter_map(|(member, access)| {
                if member.is_group() {
                    Some((member.id(), access))
                } else {
                    None
                }
            })
            .collect()
    }

    /// Traverse membership graph with a specified max. depth and return all visited members
    /// (individuals and transitive groups) of a group.
    ///
    /// Set depth to 0 to traverse the full graph.
    pub fn traverse_members(&self, group_id: ID, depth: u32) -> Vec<(GroupMember<ID>, Access<C>)> {
        let mut members = HashMap::new();
        self.members_inner(group_id, &mut members, None, depth);
        members.into_iter().collect()
    }

    pub(crate) fn would_create_cycle(&self, operation: &M) -> bool {
        let parent_group_id = operation.group_id();

        if let GroupAction::Add {
            member: GroupMember::Group(child_group_id),
            ..
        } = &operation.action()
        {
            let states = self.current_state();
            let mut stack = vec![*child_group_id];
            let mut visited = HashSet::new();

            while let Some(child_group_id) = stack.pop() {
                if !visited.insert(child_group_id) {
                    continue;
                }
                if child_group_id == parent_group_id {
                    // Found a path from child group to parent.
                    return true;
                }
                if let Some(group_state) = states.get(&child_group_id) {
                    for (member, _) in group_state.access_levels() {
                        if let GroupMember::Group(id) = member {
                            stack.push(id);
                        }
                    }
                }
            }
        }

        false
    }
}

/// A checked change which can be published after an external transaction commits.
/// Apply it only to the unchanged state from which it was prepared.
pub struct PreparedGroupOperation<ID: Author, OP: OperationId + Ord, M, C> {
    operation: M,
    next: GroupCrdtState<ID, OP, M, C>,
    incremental: bool,
}

impl<ID, OP, M, C> PreparedGroupOperation<ID, OP, M, C>
where
    ID: Author,
    OP: OperationId + Ord,
    M: Operation<ID, OP, C>,
    C: Conditions,
{
    pub fn members(&self, group_id: ID) -> Vec<(ID, Access<C>)> {
        self.next.members(group_id)
    }
}

/// State object for `GroupCrdt` containing an orderer state and the inner
/// state.
#[derive(Clone, Debug)]
#[cfg_attr(
    any(test, feature = "serde"),
    derive(Deserialize, Serialize),
    serde(bound(
        deserialize = "
            OP: Deserialize<'de>,
            M: Deserialize<'de>,
            C: Deserialize<'de>,
        ",
        serialize = "
            OP: Serialize,
            M: Serialize,
            C: Serialize,
        "
    ))
)]
pub struct GroupCrdtState<ID, OP, M, C>
where
    ID: Author,
    OP: OperationId + Ord,
{
    /// Inner groups state.
    pub inner: GroupCrdtInnerState<ID, OP, M, C>,
}

impl<ID, OP, M, C> Default for GroupCrdtState<ID, OP, M, C>
where
    ID: Author,
    OP: OperationId + Ord,
    M: Operation<ID, OP, C>,
    C: Conditions,
{
    fn default() -> Self {
        Self {
            inner: Default::default(),
        }
    }
}

impl<ID, OP, M, C> GroupCrdtState<ID, OP, M, C>
where
    ID: Author,
    OP: OperationId + Ord,
    M: Operation<ID, OP, C>,
    C: Conditions,
{
    /// Instantiate a new state.
    pub fn new() -> Self {
        Self::default()
    }

    /// Get all direct members of a group.
    ///
    /// This method does not recurse into sub-groups, but rather returns only
    /// the direct group members and their access levels.
    pub fn root_members(&self, group_id: ID) -> Vec<(GroupMember<ID>, Access<C>)> {
        match self.inner.current_state().get(&group_id) {
            Some(group_y) => group_y.access_levels(),
            None => vec![],
        }
    }

    /// Get all individuals of a group.
    ///
    /// This method recurses into all sub-groups and returns a resolved list of individual group
    /// members and their access levels.
    pub fn members(&self, group_id: ID) -> Vec<(ID, Access<C>)> {
        self.inner.members(group_id)
    }

    /// All groups which exist in the groups context.
    ///
    /// This includes groups which have no parent -> child relation to each other, as opposed to
    /// the groups() method which traverses all sub-groups of a single parent.
    pub fn groups_global(&self) -> Vec<ID> {
        self.inner
            .operations
            .values()
            .filter_map(|message| {
                if let GroupAction::Create { .. } = message.action() {
                    Some(message.group_id())
                } else {
                    None
                }
            })
            .collect()
    }

    /// Get all transitive groups inside a group.
    ///
    /// This method recurses into all sub-groups and returns a resolved list of nested group members
    /// and their access levels.
    pub fn groups(&self, group_id: ID) -> Vec<(ID, Access<C>)> {
        self.inner.groups(group_id)
    }

    /// Traverse membership graph with a specified max. depth and return all visited members
    /// (individuals and transitive groups) of a group.
    ///
    /// Set depth to 0 to traverse the full graph.
    pub fn traverse_members(&self, group_id: ID, depth: u32) -> Vec<(GroupMember<ID>, Access<C>)> {
        self.inner.traverse_members(group_id, depth)
    }

    /// Returns `true` if the passed group exists in the current state.
    pub fn has_group(&self, group_id: ID) -> bool {
        self.inner.current_state().contains_key(&group_id)
    }

    /// Current tips for all groups in the operation graph.
    pub fn heads(&self) -> Vec<OP> {
        self.inner.heads().into_iter().collect()
    }

    /// Global tips whose causal history includes a create operation for one of the groups.
    pub fn heads_filtered(&self, groups: &[ID]) -> Vec<OP> {
        self.inner.heads_filtered(groups).into_iter().collect()
    }

    /// Tips in the graph restricted to the passed groups and their dependencies.
    pub fn heads_for_groups(&self, groups: &[ID]) -> Vec<OP> {
        self.inner.heads_for_groups(groups).into_iter().collect()
    }
}

/// Core group CRDT for maintaining group membership state in a decentralized
/// system.
///
/// Group members can be assigned different access levels, where only a sub-set
/// of members can mutate the state of the group itself. Group members can be
/// (immutable) individuals or (mutable) sub-groups.
///
/// The core data type is a Directed Acyclic Graph of all operations containing
/// group management actions. Operations refer to the previous global state (set
/// of graph tips) in their "dependencies" field, this is the local state when
/// an actor creates a new auth action; these references make up the edges in
/// the graph.
///
/// A requirement of the protocol is that all messages are processed in
/// partial-order. When using a dependency graph structure (as is the case in
/// this implementation) it is possible to achieve partial-ordering by only
/// processing a message once all it's dependencies have themselves been
/// processed.
///
/// Group state is maintained using the state object `GroupMembersState`. Every
/// time an action is processed, a new state is generated and added to the map
/// of all states. When a new operation is received, it's previous state is
/// calculated and then the message applied, resulting in a new state.
///
/// Group membership rules are checked when an action is applied to the previous
/// state, read more in the `crdt::state` module.
///
/// The struct has several generic parameters which allow users to specify their
/// own core types and to customise behavior when handling concurrent changes
/// when resolving a graph to it's final state.
///
/// - ID : identifier for both an individual actor and group.
/// - OP : identifier for an operation.
/// - C  : conditions which restrict an access level.
/// - RS : generic resolver which contains logic for deciding when group state
///   rebuilds are required, and how concurrent actions are handled. See the
///   `resolver` module for different implementations.
#[derive(Clone, Debug, Default)]
pub struct GroupCrdt<ID, OP, M, C, RS> {
    _phantom: PhantomData<(ID, OP, M, C, RS)>,
}

impl<ID, OP, M, C, RS> GroupCrdt<ID, OP, M, C, RS>
where
    ID: Author,
    OP: OperationId + Ord,
    M: Operation<ID, OP, C> + Clone,
    C: Conditions,
    RS: Resolver<ID, OP, M, C, State = GroupCrdtInnerState<ID, OP, M, C>>,
{
    pub fn init() -> GroupCrdtState<ID, OP, M, C> {
        GroupCrdtState {
            inner: GroupCrdtInnerState::default(),
        }
    }

    /// Calculate the graph heads which are required dependencies of a group action.
    ///
    /// This looks at the groups which are effected by the passed action, filters the global graph
    /// to only operations for these groups, and then calculates the heads. This is required when
    /// constructing a new operation to be processed and appended to the graph.
    pub fn heads(
        y: &GroupCrdtState<ID, OP, M, C>,
        group_id: ID,
        action: &GroupAction<ID, C>,
    ) -> Vec<OP> {
        // Compute the auth graph heads to include as dependencies based on the groups included in
        // this action. This means any groups being added / removed in the action, plus the id of
        // the parent group itself.
        let mut include = action.required_groups();
        include.push(group_id);
        y.inner.heads_for_groups(&include).into_iter().collect()
    }

    /// Process an operation created locally or received from a remote peer.
    #[allow(clippy::type_complexity)]
    pub fn process(
        y: GroupCrdtState<ID, OP, M, C>,
        operation: &M,
    ) -> Result<GroupCrdtState<ID, OP, M, C>, GroupCrdtError<ID, OP, M, C, RS>> {
        Self::process_inner(y, operation, |_, _| Ok(()))
    }

    /// Process an operation after checking application policy against the same causal
    /// predecessor state used by the group CRDT's own access validation. The callback
    /// runs before the operation enters the graph, including when its dependencies
    /// require a temporary StrongRemove rebuild.
    #[allow(clippy::type_complexity)]
    pub fn process_checked(
        y: GroupCrdtState<ID, OP, M, C>,
        operation: &M,
        check: impl FnOnce(Option<&GroupMembersState<GroupMember<ID>, C>>, &M) -> bool,
    ) -> Result<GroupCrdtState<ID, OP, M, C>, CheckedGroupCrdtError<ID, OP, M, C, RS>> {
        Self::process_inner(y, operation, |causal, operation| {
            if check(causal, operation) {
                Ok(())
            } else {
                Err(CheckedGroupCrdtError::PolicyRejected(operation.id()))
            }
        })
    }

    /// Check and apply an operation without replacing the caller's state on error.
    /// Ordered appends validate by borrowing the existing graph. Only resolver
    /// rebuilds need an isolated copy before committing their result.
    #[allow(clippy::type_complexity)]
    pub fn process_checked_mut(
        y: &mut GroupCrdtState<ID, OP, M, C>,
        operation: &M,
        check: impl FnOnce(Option<&GroupMembersState<GroupMember<ID>, C>>, &M) -> bool,
    ) -> Result<(), CheckedGroupCrdtError<ID, OP, M, C, RS>> {
        let prepared = Self::prepare_operation(y, operation, |causal, operation| {
            if check(causal, operation) {
                Ok(())
            } else {
                Err(CheckedGroupCrdtError::PolicyRejected(operation.id()))
            }
        })?;
        if let Some(groups_y) = prepared {
            Self::add_operation(y, operation);
            y.inner.states.insert(operation.id(), groups_y);
        } else {
            // A resolver may fail after changing its owned state. Keep these
            // changes isolated until it has returned a complete successful view.
            let mut next = y.clone();
            Self::add_operation(&mut next, operation);
            next.inner = RS::process(next.inner).map_err(GroupCrdtError::Resolver)?;
            *y = next;
        }
        Ok(())
    }

    /// Prepare a checked append without changing the supplied state. The ordered
    /// case retains only the new membership snapshot. Concurrent rebuilds keep
    /// their isolated complete result until publication.
    #[allow(clippy::type_complexity)]
    pub fn prepare_checked(
        y: &GroupCrdtState<ID, OP, M, C>,
        operation: &M,
        check: impl FnOnce(Option<&GroupMembersState<GroupMember<ID>, C>>, &M) -> bool,
    ) -> Result<PreparedGroupOperation<ID, OP, M, C>, CheckedGroupCrdtError<ID, OP, M, C, RS>> {
        let snapshot = Self::prepare_operation(y, operation, |causal, operation| {
            if check(causal, operation) {
                Ok(())
            } else {
                Err(CheckedGroupCrdtError::PolicyRejected(operation.id()))
            }
        })?;
        let incremental = snapshot.is_some();
        let mut next = if incremental { Self::init() } else { y.clone() };
        if incremental {
            // Other heads can remain with a resolver that accepts concurrent
            // appends without rebuilding. Include them in the preview only.
            let dependencies: HashSet<_> = operation.dependencies().into_iter().collect();
            for head in y.inner.heads().difference(&dependencies) {
                next.inner.graph.add_node(*head);
                if let Some(state) = y.inner.states.get(head) {
                    next.inner.states.insert(*head, state.clone());
                }
            }
        }
        Self::add_operation(&mut next, operation);
        if let Some(snapshot) = snapshot {
            next.inner.states.insert(operation.id(), snapshot);
        } else {
            next.inner = RS::process(next.inner).map_err(GroupCrdtError::Resolver)?;
        }
        Ok(PreparedGroupOperation {
            operation: operation.clone(),
            next,
            incremental,
        })
    }

    /// Publish a previously checked change into its unchanged source state.
    pub fn apply_prepared(
        y: &mut GroupCrdtState<ID, OP, M, C>,
        mut prepared: PreparedGroupOperation<ID, OP, M, C>,
    ) {
        if prepared.incremental {
            Self::add_operation(y, &prepared.operation);
            let snapshot = prepared
                .next
                .inner
                .states
                .remove(&prepared.operation.id())
                .expect("prepared membership snapshot");
            y.inner.states.insert(prepared.operation.id(), snapshot);
        } else {
            *y = prepared.next;
        }
    }

    #[allow(clippy::type_complexity)]
    fn process_inner<E>(
        mut y: GroupCrdtState<ID, OP, M, C>,
        operation: &M,
        check: impl FnOnce(Option<&GroupMembersState<GroupMember<ID>, C>>, &M) -> Result<(), E>,
    ) -> Result<GroupCrdtState<ID, OP, M, C>, E>
    where
        E: From<GroupCrdtError<ID, OP, M, C, RS>>,
    {
        let prepared = Self::prepare_operation(&y, operation, check)?;
        Self::add_operation(&mut y, operation);
        if let Some(groups_y) = prepared {
            y.inner.states.insert(operation.id(), groups_y);
        } else {
            // The consuming API already owns its isolated state.
            y.inner = RS::process(y.inner).map_err(GroupCrdtError::Resolver)?;
        }
        Ok(y)
    }

    #[allow(clippy::type_complexity)]
    // A prepared snapshot can be committed without another fallible step.
    // None means the resolver must rebuild the graph including the new operation.
    fn prepare_operation<E>(
        y: &GroupCrdtState<ID, OP, M, C>,
        operation: &M,
        check: impl FnOnce(Option<&GroupMembersState<GroupMember<ID>, C>>, &M) -> Result<(), E>,
    ) -> Result<Option<GroupStates<ID, C>>, E>
    where
        E: From<GroupCrdtError<ID, OP, M, C, RS>>,
    {
        if y.inner.operations.contains_key(&operation.id()) {
            return Err(GroupCrdtError::<ID, OP, M, C, RS>::DuplicateOperation(
                operation.id(),
                operation.group_id(),
            )
            .into());
        }
        for dependency in operation.dependencies() {
            if !y.inner.operations.contains_key(&dependency) {
                return Err(GroupCrdtError::<ID, OP, M, C, RS>::Inner(
                    GroupCrdtInnerError::StatesNotFound(vec![dependency]),
                )
                .into());
            }
        }
        let rebuild_required =
            RS::rebuild_required(&y.inner, operation).map_err(GroupCrdtError::Resolver)?;

        // Use the actual causal predecessor, even when concurrent changes have
        // revoked the author's rights in our current view.
        Self::validate(y, operation, check)?;

        if rebuild_required {
            return Ok(None);
        }

        let dependencies = HashSet::from_iter(operation.dependencies());
        let groups_y = y
            .inner
            .state_at(&dependencies)
            .map_err(GroupCrdtError::<ID, OP, M, C, RS>::Inner)?;
        if !operation.action().is_create() && !groups_y.contains_key(&operation.group_id()) {
            return Err(GroupCrdtError::<ID, OP, M, C, RS>::StateChangeError(
                operation.id(),
                GroupMembershipError::UnrecognisedActor(GroupMember::Individual(
                    operation.author(),
                )),
            )
            .into());
        }
        let groups_y = match apply_action(
            groups_y,
            operation.group_id(),
            operation.id(),
            operation.author(),
            &operation.action(),
            &y.inner.ignore,
        ) {
            StateChangeResult::Ok { state }
            | StateChangeResult::Error { state, .. }
            | StateChangeResult::Filtered { state } => state,
        };

        Ok(Some(groups_y))
    }

    /// Validate an action by applying it to the group state built to it's previous pointers if
    /// they don't match the current heads.
    ///
    /// When processing a new operation we need to validate that the contained action is valid
    /// before including it in the graph. By valid we mean that the author who composed the action
    /// had authority to perform the claimed action, and that the action fulfils all group change
    /// requirements. To check this we need to re-build the group state to the operations claimed
    /// previous state. This process involves pruning any operations which are not predecessors of
    /// the new operation resolving the group state again.
    #[allow(clippy::type_complexity)]
    fn validate<E>(
        y: &GroupCrdtState<ID, OP, M, C>,
        operation: &M,
        check: impl FnOnce(Option<&GroupMembersState<GroupMember<ID>, C>>, &M) -> Result<(), E>,
    ) -> Result<(), E>
    where
        E: From<GroupCrdtError<ID, OP, M, C, RS>>,
    {
        // Adding a group as a manager of another group is currently not
        // supported.
        //
        // @TODO: To support this behavior updates in the StrongRemove resolver
        // so that cross-group concurrent remove cycles are detected. Related to
        // issue: https://github.com/p2panda/p2panda/issues/779
        match &operation.action() {
            GroupAction::Add { member, access } | GroupAction::Promote { member, access }
                if member.is_group() && access.is_manage() =>
            {
                return Err(GroupCrdtError::<ID, OP, M, C, RS>::ManagerGroupsNotAllowed(
                    member.id(),
                )
                .into());
            }
            _ => (),
        };

        let heads = HashSet::from_iter(operation.dependencies());

        // Validate against the same causal predecessor for cycle detection,
        // membership and application policy, regardless of delivery order.
        let inner = if y.inner.heads_for_groups(&operation.required_groups()) != heads {
            Cow::Owned(Self::rebuild_at(y.inner.clone(), heads)?)
        } else {
            Cow::Borrowed(&y.inner)
        };

        // Detect if this operation would cause a nested group cycle.
        if inner.would_create_cycle(operation) {
            let parent_group = operation.group_id();

            // Only adds cause a cycle, we just access the member id here.
            let GroupAction::Add {
                member: sub_group, ..
            } = operation.action()
            else {
                unreachable!()
            };

            return Err(GroupCrdtError::<ID, OP, M, C, RS>::GroupCycle(
                parent_group,
                sub_group.id(),
                operation.id(),
            )
            .into());
        }

        let groups_y = inner.current_state();

        if !operation.action().is_create() && !groups_y.contains_key(&operation.group_id()) {
            return Err(GroupCrdtError::<ID, OP, M, C, RS>::StateChangeError(
                operation.id(),
                GroupMembershipError::UnrecognisedActor(GroupMember::Individual(
                    operation.author(),
                )),
            )
            .into());
        }

        // The policy sees exactly the predecessor state used by CRDT validation.
        check(groups_y.get(&operation.group_id()), operation)?;
        let result = apply_action(
            groups_y,
            operation.group_id(),
            operation.id(),
            operation.author(),
            &operation.action(),
            &inner.ignore,
        );

        match result {
            StateChangeResult::Ok { state } => state,
            StateChangeResult::Error { error, .. } => {
                // Noop shouldn't happen when processing new operations as the
                // rebuild logic should have occurred instead.
                return Err(GroupCrdtError::<ID, OP, M, C, RS>::StateChangeError(
                    operation.id(),
                    error,
                )
                .into());
            }
            StateChangeResult::Filtered { .. } => {
                // Operations can't be filtered out before they were processed.
                unreachable!();
            }
        };

        Ok(())
    }

    /// Rebuild the auth groups graph to a specific point in it's history.
    ///
    /// This is required for validating an operation which doesn't point at the current graph
    /// heads. This method is optimized to only actually perform the rebuild if the request
    /// rebuild point (heads) is not equal to the current graph heads.
    pub(crate) fn rebuild_at(
        mut y: GroupCrdtInnerState<ID, OP, M, C>,
        heads: HashSet<OP>,
    ) -> Result<GroupCrdtInnerState<ID, OP, M, C>, GroupCrdtError<ID, OP, M, C, RS>> {
        y.graph = y.trimmed_graph(&heads);
        RS::process(y).map_err(GroupCrdtError::Resolver)
    }

    /// Get group members and access levels at a specific point in a groups history.
    #[allow(clippy::type_complexity)]
    pub fn members_at(
        y: &GroupCrdtState<ID, OP, M, C>,
        heads: HashSet<OP>,
        group_id: ID,
    ) -> Result<Vec<(ID, Access<C>)>, GroupCrdtError<ID, OP, M, C, RS>> {
        if y.inner.heads_for_groups(&[group_id]) != heads {
            let inner = Self::rebuild_at(y.inner.clone(), heads)?;
            Ok(inner.members(group_id))
        } else {
            Ok(y.members(group_id))
        }
    }

    /// Add an operation to the auth graph and operation map.
    ///
    /// NOTE: this method _does not_ process the operation so no new state is derived.
    fn add_operation(y: &mut GroupCrdtState<ID, OP, M, C>, operation: &M) {
        let operation_id = operation.id();
        let dependencies = operation.dependencies();

        // Add operation to the global auth graph.
        y.inner.graph.add_node(operation_id);
        for dependency in &dependencies {
            y.inner.graph.add_edge(*dependency, operation_id, ());
        }

        // Insert operation into all operations map.
        y.inner.operations.insert(operation_id, operation.clone());
    }
}

/// Apply an action to a single group state.
pub(crate) fn apply_action<ID, OP, C>(
    mut groups_y: GroupStates<ID, C>,
    group_id: ID,
    id: OP,
    actor: ID,
    action: &GroupAction<ID, C>,
    filter: &HashSet<OP>,
) -> StateChangeResult<ID, C>
where
    ID: Author,
    OP: OperationId + Ord,
    C: Conditions,
{
    let members_y = if action.is_create() {
        GroupMembersState::default()
    } else {
        groups_y
            .remove(&group_id)
            .expect("group already present in states map")
    };

    if filter.contains(&id) {
        groups_y.insert(group_id, members_y);
        return StateChangeResult::Filtered { state: groups_y };
    }

    let result = match action.clone() {
        GroupAction::Add { member, access, .. } => state::add(
            members_y.clone(),
            GroupMember::Individual(actor),
            member,
            access,
        ),
        GroupAction::Remove { member, .. } => {
            state::remove(members_y.clone(), GroupMember::Individual(actor), member)
        }
        GroupAction::Promote { member, access } => state::promote(
            members_y.clone(),
            GroupMember::Individual(actor),
            member,
            access,
        ),
        GroupAction::Demote { member, access } => state::demote(
            members_y.clone(),
            GroupMember::Individual(actor),
            member,
            access,
        ),
        GroupAction::Create { initial_members } => Ok(state::create(&initial_members)),
    };

    match result {
        Ok(members_y_i) => {
            groups_y.insert(group_id, members_y_i);
            StateChangeResult::Ok { state: groups_y }
        }
        Err(err) => {
            // Errors occur here because the member attempting to perform an action
            // doesn't have a suitable access level, or that the action itself is invalid
            // (eg. promoting a non-existent member).
            //
            // 1) We expect some errors to occur when when intentionally filtered out
            //    actions cause later operations to become invalid.
            //
            // 2) Operations which other peers accepted into their graph _before_
            //    receiving some concurrent operation which caused them to be invalid.
            //
            // In both cases it's critical that the action does not cause any state
            // change, however we do want to accept them into our graph so as to ensure
            // consistency consistency across peers.
            groups_y.insert(group_id, members_y);
            StateChangeResult::Error {
                state: groups_y,
                error: err,
            }
        }
    }
}

/// Apply a remove operation without validating it against state change rules. This is required
/// when retaining mutual-remove operations which may have lost their delegated access rights.
pub(crate) fn apply_remove_unsafe<ID, C>(
    mut groups_y: GroupStates<ID, C>,
    group_id: ID,
    removed: GroupMember<ID>,
) -> GroupStates<ID, C>
where
    ID: Author,
    C: Conditions,
{
    let mut members_y = groups_y
        .remove(&group_id)
        .expect("group already present in states map");

    if let Some(state) = members_y.members.get_mut(&removed) {
        if state.member_counter % 2 != 0 {
            state.member_counter += 1
        }
    }
    groups_y.insert(group_id, members_y);
    groups_y
}

/// Return types expected from applying an action to group state.
pub enum StateChangeResult<ID, C>
where
    ID: Author,
    C: Conditions,
{
    /// Action was applied and no error occurred.
    Ok { state: GroupStates<ID, C> },

    /// Action was not applied because it failed internal validation.
    Error {
        state: GroupStates<ID, C>,
        #[allow(unused)]
        error: GroupMembershipError<GroupMember<ID>>,
    },

    /// Action was not applied because it has been filtered out.
    Filtered { state: GroupStates<ID, C> },
}

impl<ID, C> StateChangeResult<ID, C>
where
    ID: Author,
    C: Conditions,
{
    pub fn state(&self) -> &GroupStates<ID, C> {
        match self {
            StateChangeResult::Ok { state }
            | StateChangeResult::Error { state, .. }
            | StateChangeResult::Filtered { state } => state,
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    pub use p2panda_core::cbor::{decode_cbor, encode_cbor};

    use crate::Access;
    use crate::group::{
        CheckedGroupCrdtError, GroupCrdtError, GroupCrdtInnerError, GroupMember,
        GroupMembershipError,
    };
    use crate::test_utils::{
        TestGroup, TestGroupState, add_member, create_group, demote_member, promote_member,
        remove_member,
    };
    use crate::traits::Operation;

    const G1: char = '1';
    const G2: char = '2';
    const G3: char = '3';
    const G4: char = '4';

    const ALICE: char = 'A';
    const BOB: char = 'B';
    const CLAIRE: char = 'C';
    const DAN: char = 'D';
    const EVE: char = 'E';

    #[test]
    fn checked_errors_preserve_state_and_ordinary_duplicates_are_rejected() {
        let create = create_group(
            ALICE,
            0,
            G1,
            vec![(GroupMember::Individual(ALICE), Access::manage())],
            vec![],
        );
        let mut state = TestGroup::process(TestGroupState::new(), &create).unwrap();
        let duplicate = TestGroup::process(state.clone(), &create).unwrap_err();
        assert_eq!(
            duplicate.to_string(),
            "duplicate operation 0 processed in group 1"
        );
        assert!(matches!(
            duplicate,
            GroupCrdtError::DuplicateOperation(0, G1)
        ));
        assert!(matches!(
            TestGroup::process_checked_mut(&mut state, &create, |_, _| true),
            Err(CheckedGroupCrdtError::Group(
                GroupCrdtError::DuplicateOperation(0, G1)
            ))
        ));

        let missing = add_member(
            ALICE,
            1,
            G1,
            GroupMember::Individual(BOB),
            Access::read(),
            vec![42],
        );
        assert!(matches!(
            TestGroup::process_checked_mut(&mut state, &missing, |_, _| true),
            Err(CheckedGroupCrdtError::Group(
                GroupCrdtError::Inner(GroupCrdtInnerError::StatesNotFound(ids))
            )) if ids == vec![42]
        ));
        let unknown = add_member(
            ALICE,
            2,
            G2,
            GroupMember::Individual(BOB),
            Access::read(),
            vec![],
        );
        assert!(matches!(
            TestGroup::process_checked_mut(&mut state, &unknown, |_, _| true),
            Err(CheckedGroupCrdtError::Group(
                GroupCrdtError::StateChangeError(
                    2,
                    GroupMembershipError::UnrecognisedActor(GroupMember::Individual(ALICE))
                )
            ))
        ));
        assert_eq!(state.members(G1), vec![(ALICE, Access::manage())]);
        assert_eq!(state.inner.operations.len(), 1);
    }

    #[test]
    fn checked_policy_observes_causal_predecessor_after_concurrent_removal() {
        let create = create_group(
            ALICE,
            0,
            G1,
            vec![
                (GroupMember::Individual(ALICE), Access::manage()),
                (GroupMember::Individual(BOB), Access::manage()),
            ],
            vec![],
        );
        let mut state = TestGroup::process(TestGroupState::new(), &create).unwrap();
        let remove = remove_member(
            ALICE,
            1,
            G1,
            GroupMember::Individual(BOB),
            vec![create.id()],
        );
        state = TestGroup::process(state, &remove).unwrap();
        let concurrent = add_member(
            BOB,
            2,
            G1,
            GroupMember::Individual(CLAIRE),
            Access::read(),
            vec![create.id()],
        );
        let rejected = TestGroup::process_checked_mut(&mut state, &concurrent, |causal, _| {
            assert!(
                causal
                    .unwrap()
                    .members()
                    .contains(&GroupMember::Individual(BOB))
            );
            false
        });
        assert!(matches!(
            rejected,
            Err(CheckedGroupCrdtError::PolicyRejected(2))
        ));
        assert_eq!(state.inner.operations.len(), 2);

        TestGroup::process_checked_mut(&mut state, &concurrent, |causal, _| {
            causal
                .unwrap()
                .members()
                .contains(&GroupMember::Individual(BOB))
        })
        .unwrap();
        assert_eq!(state.members(G1), vec![(ALICE, Access::manage())]);
        assert_eq!(state.inner.operations.len(), 3);
    }

    #[test]
    fn group_operations() {
        let y = TestGroupState::new();

        let op1 = create_group(
            ALICE,
            0,
            G1,
            vec![(GroupMember::Individual(ALICE), Access::manage())],
            vec![],
        );

        let y_i = TestGroup::process(y, &op1).unwrap();
        let mut members = y_i.members(G1);
        members.sort();
        assert_eq!(members, vec![(ALICE, Access::manage())]);

        let op2 = add_member(
            ALICE,
            1,
            G1,
            GroupMember::Individual(BOB),
            Access::read(),
            vec![op1.id()],
        );

        let y_ii = TestGroup::process(y_i, &op2).unwrap();
        let mut members = y_ii.members(G1);
        members.sort();
        assert_eq!(
            members,
            vec![(ALICE, Access::manage()), (BOB, Access::read())]
        );

        let op3 = add_member(
            ALICE,
            2,
            G1,
            GroupMember::Individual(CLAIRE),
            Access::write(),
            vec![op2.id()],
        );

        let y_iii = TestGroup::process(y_ii, &op3).unwrap();
        let mut members = y_iii.members(G1);
        members.sort();
        assert_eq!(
            members,
            vec![
                (ALICE, Access::manage()),
                (BOB, Access::read()),
                (CLAIRE, Access::write())
            ]
        );

        let op4 = remove_member(ALICE, 3, G1, GroupMember::Individual(BOB), vec![op3.id()]);

        let y_iv = TestGroup::process(y_iii, &op4).unwrap();
        let mut members = y_iv.members(G1);
        members.sort();
        assert_eq!(
            members,
            vec![(ALICE, Access::manage()), (CLAIRE, Access::write())]
        );
    }

    #[test]
    fn self_remove() {
        let y = TestGroupState::new();

        let op1 = create_group(
            ALICE,
            0,
            G1,
            vec![(GroupMember::Individual(ALICE), Access::manage())],
            vec![],
        );

        let y_i = TestGroup::process(y, &op1).unwrap();
        let mut members = y_i.members(G1);
        members.sort();
        assert_eq!(members, vec![(ALICE, Access::manage())]);

        let op2 = remove_member(ALICE, 1, G1, GroupMember::Individual(ALICE), vec![op1.id()]);

        let y_i = TestGroup::process(y_i, &op2).unwrap();
        let mut members = y_i.members(G1);
        members.sort();
        assert_eq!(members, vec![]);
    }

    #[test]
    fn concurrent_removal() {
        let y = TestGroupState::new();

        let op1 = create_group(
            ALICE,
            0,
            G1,
            vec![(GroupMember::Individual(ALICE), Access::manage())],
            vec![],
        );

        let y_i = TestGroup::process(y, &op1).unwrap();
        let mut members = y_i.members(G1);
        members.sort();
        assert_eq!(members, vec![(ALICE, Access::manage())]);

        let op2 = add_member(
            ALICE,
            1,
            G1,
            GroupMember::Individual(BOB),
            Access::manage(),
            vec![op1.id()],
        );

        let y_ii = TestGroup::process(y_i, &op2).unwrap();
        let mut members = y_ii.members(G1);
        members.sort();
        assert_eq!(
            members,
            vec![(ALICE, Access::manage()), (BOB, Access::manage())]
        );

        let op3 = add_member(
            BOB,
            2,
            G1,
            GroupMember::Individual(CLAIRE),
            Access::write(),
            vec![op2.id()],
        );

        let y_iii = TestGroup::process(y_ii, &op3).unwrap();
        let mut members = y_iii.members(G1);
        members.sort();
        assert_eq!(
            members,
            vec![
                (ALICE, Access::manage()),
                (BOB, Access::manage()),
                (CLAIRE, Access::write())
            ]
        );

        let op4 = remove_member(ALICE, 3, G1, GroupMember::Individual(BOB), vec![op2.id()]);

        let y_iv = TestGroup::process(y_iii, &op4).unwrap();
        let mut members = y_iv.members(G1);
        members.sort();
        assert_eq!(members, vec![(ALICE, Access::manage())]);
    }

    #[test]
    fn mutual_concurrent_removal() {
        let y = TestGroupState::new();

        let op1 = create_group(
            ALICE,
            0,
            G1,
            vec![(GroupMember::Individual(ALICE), Access::manage())],
            vec![],
        );

        let y_i = TestGroup::process(y, &op1).unwrap();
        let mut members = y_i.members(G1);
        members.sort();
        assert_eq!(members, vec![(ALICE, Access::manage())]);

        let op2 = add_member(
            ALICE,
            1,
            G1,
            GroupMember::Individual(BOB),
            Access::manage(),
            vec![op1.id()],
        );

        let y_ii = TestGroup::process(y_i, &op2).unwrap();
        let mut members = y_ii.members(G1);
        members.sort();
        assert_eq!(
            members,
            vec![(ALICE, Access::manage()), (BOB, Access::manage())]
        );

        let op3 = add_member(
            BOB,
            2,
            G1,
            GroupMember::Individual(CLAIRE),
            Access::manage(),
            vec![op2.id()],
        );

        let y_iii = TestGroup::process(y_ii, &op3).unwrap();
        let mut members = y_iii.members(G1);
        members.sort();
        assert_eq!(
            members,
            vec![
                (ALICE, Access::manage()),
                (BOB, Access::manage()),
                (CLAIRE, Access::manage())
            ]
        );

        let op4 = remove_member(BOB, 3, G1, GroupMember::Individual(CLAIRE), vec![op3.id()]);

        let y_iv = TestGroup::process(y_iii, &op4).unwrap();
        let mut members = y_iv.members(G1);
        members.sort();
        assert_eq!(
            members,
            vec![(ALICE, Access::manage()), (BOB, Access::manage())]
        );

        let op5 = remove_member(CLAIRE, 4, G1, GroupMember::Individual(BOB), vec![op3.id()]);

        let y_v = TestGroup::process(y_iv, &op5).unwrap();
        let mut members = y_v.members(G1);
        members.sort();
        assert_eq!(members, vec![(ALICE, Access::manage())]);
    }

    #[test]
    fn nested_groups() {
        let y = TestGroupState::new();

        let op1 = create_group(
            ALICE,
            0,
            G1,
            vec![(GroupMember::Individual(ALICE), Access::manage())],
            vec![],
        );

        let y_i = TestGroup::process(y, &op1).unwrap();
        let mut members = y_i.members(G1);
        members.sort();
        assert_eq!(members, vec![(ALICE, Access::manage())]);

        let op2 = create_group(
            BOB,
            1,
            G2,
            vec![(GroupMember::Individual(BOB), Access::manage())],
            vec![op1.id()],
        );

        let y_ii = TestGroup::process(y_i, &op2).unwrap();
        let mut members = y_ii.members(G2);
        members.sort();
        assert_eq!(members, vec![(BOB, Access::manage())]);

        let op3 = add_member(
            ALICE,
            2,
            G1,
            GroupMember::Group(G2),
            Access::read(),
            vec![op2.id()],
        );

        let y_iii = TestGroup::process(y_ii, &op3).unwrap();
        let mut individuals = y_iii.members(G1);
        individuals.sort();
        assert_eq!(
            individuals,
            vec![(ALICE, Access::manage()), (BOB, Access::read())]
        );

        let mut groups = y_iii.groups(G1);
        groups.sort();
        assert_eq!(groups, vec![(G2, Access::read())]);
    }

    #[test]
    fn error_on_unauthorized_add() {
        let y = TestGroupState::new();

        let op1 = create_group(
            ALICE,
            0,
            G1,
            vec![(GroupMember::Individual(ALICE), Access::manage())],
            vec![],
        );

        let y_i = TestGroup::process(y, &op1).unwrap();

        let op2 = add_member(
            ALICE,
            1,
            G1,
            GroupMember::Individual(BOB),
            Access::read(),
            vec![op1.id()],
        );

        let y_ii = TestGroup::process(y_i, &op2).unwrap();

        let op3 = add_member(
            BOB,
            2,
            G1,
            GroupMember::Individual(CLAIRE),
            Access::read(),
            vec![op2.id()],
        );

        assert!(TestGroup::process(y_ii, &op3).is_err());
    }

    #[test]
    fn error_on_remove_non_member() {
        let y = TestGroupState::new();

        let op1 = create_group(
            ALICE,
            0,
            G1,
            vec![(GroupMember::Individual(ALICE), Access::manage())],
            vec![],
        );

        let y_i = TestGroup::process(y, &op1).unwrap();

        let op2 = remove_member(ALICE, 1, G1, GroupMember::Individual(BOB), vec![op1.id()]);

        assert!(TestGroup::process(y_i, &op2).is_err());
    }

    #[test]
    fn error_on_promote_non_member() {
        let y = TestGroupState::new();

        let op1 = create_group(
            ALICE,
            0,
            G1,
            vec![(GroupMember::Individual(ALICE), Access::manage())],
            vec![],
        );

        let y_i = TestGroup::process(y, &op1).unwrap();

        let op2 = promote_member(
            ALICE,
            1,
            G1,
            GroupMember::Individual(BOB),
            Access::manage(),
            vec![op1.id()],
        );

        assert!(TestGroup::process(y_i, &op2).is_err());
    }

    #[test]
    fn error_on_add_manager_group() {
        let y = TestGroupState::new();

        let op1 = create_group(
            ALICE,
            0,
            G1,
            vec![(GroupMember::Individual(ALICE), Access::manage())],
            vec![],
        );

        let y_i = TestGroup::process(y, &op1).unwrap();

        let op2 = add_member(
            ALICE,
            1,
            G1,
            GroupMember::Group(BOB),
            Access::manage(),
            vec![op1.id()],
        );

        assert!(TestGroup::process(y_i, &op2).is_err());
    }

    #[test]
    fn error_on_demote_non_member() {
        let y = TestGroupState::new();

        let op1 = create_group(
            ALICE,
            0,
            G1,
            vec![(GroupMember::Individual(ALICE), Access::manage())],
            vec![],
        );

        let y_i = TestGroup::process(y, &op1).unwrap();

        let op2 = demote_member(
            ALICE,
            1,
            G1,
            GroupMember::Individual(BOB),
            Access::read(),
            vec![op1.id()],
        );

        assert!(TestGroup::process(y_i, &op2).is_err());
    }

    #[test]
    fn error_on_add_existing_member() {
        let y = TestGroupState::new();

        let op1 = create_group(
            ALICE,
            0,
            G1,
            vec![(GroupMember::Individual(ALICE), Access::manage())],
            vec![],
        );

        let y_i = TestGroup::process(y, &op1).unwrap();

        let op2 = add_member(
            ALICE,
            1,
            G1,
            GroupMember::Individual(ALICE),
            Access::manage(),
            vec![op1.id()],
        );

        assert!(TestGroup::process(y_i, &op2).is_err());
    }

    #[test]
    fn error_on_remove_nonexistent_subgroup() {
        let y = TestGroupState::new();

        let op1 = create_group(
            ALICE,
            0,
            G1,
            vec![(GroupMember::Individual(ALICE), Access::manage())],
            vec![],
        );
        let y_i = TestGroup::process(y, &op1).unwrap();

        // Attempt to remove a subgroup that was never added
        let op2 = remove_member(ALICE, 1, G1, GroupMember::Group(G2), vec![op1.id()]);

        assert!(TestGroup::process(y_i, &op2).is_err());
    }

    #[test]
    fn deeply_nested_groups_with_removals() {
        let y = TestGroupState::new();

        // Create G1
        let op1 = create_group(
            ALICE,
            0,
            G1,
            vec![(GroupMember::Individual(ALICE), Access::manage())],
            vec![],
        );
        let y_i = TestGroup::process(y, &op1).unwrap();

        // Create G2
        let op2 = create_group(
            BOB,
            1,
            G2,
            vec![(GroupMember::Individual(BOB), Access::manage())],
            vec![op1.id()],
        );
        let y_ii = TestGroup::process(y_i, &op2).unwrap();

        // Create G3
        let op3 = create_group(
            CLAIRE,
            2,
            G3,
            vec![(GroupMember::Individual(CLAIRE), Access::manage())],
            vec![op2.id()],
        );
        let y_iii = TestGroup::process(y_ii, &op3).unwrap();

        // Create G4
        let op4 = create_group(
            DAN,
            3,
            G4,
            vec![(GroupMember::Individual(DAN), Access::write())],
            vec![op3.id()],
        );
        let y_iv = TestGroup::process(y_iii, &op4).unwrap();

        // Nest G4 into G3
        let op5 = add_member(
            CLAIRE,
            4,
            G3,
            GroupMember::Group(G4),
            Access::read(),
            vec![op4.id()],
        );
        let y_v = TestGroup::process(y_iv, &op5).unwrap();

        // Nest G3 into G2
        let op6 = add_member(
            BOB,
            5,
            G2,
            GroupMember::Group(G3),
            Access::write(),
            vec![op5.id()],
        );
        let y_vi = TestGroup::process(y_v, &op6).unwrap();

        // Nest G2 into G1
        let op7 = add_member(
            ALICE,
            6,
            G1,
            GroupMember::Group(G2),
            Access::read(),
            vec![op6.id()],
        );
        let y_vii = TestGroup::process(y_vi, &op7).unwrap();

        let mut members = y_vii.members(G1);
        members.sort();
        assert_eq!(
            members,
            vec![
                (ALICE, Access::manage()),
                (BOB, Access::read()),
                (CLAIRE, Access::read()),
                (DAN, Access::read()),
            ]
        );

        // Remove G3 from G2
        let op8 = remove_member(BOB, 7, G2, GroupMember::Group(G3), vec![op7.id()]);
        let y_viii = TestGroup::process(y_vii, &op8).unwrap();

        let mut members_after_removal = y_viii.members(G1);
        members_after_removal.sort();
        assert_eq!(
            members_after_removal,
            vec![(ALICE, Access::manage()), (BOB, Access::read()),]
        );
    }

    #[test]
    fn nested_groups_with_concurrent_removal_and_promotion() {
        let y = TestGroupState::new();

        // Create G1
        let op1 = create_group(
            ALICE,
            0,
            G1,
            vec![(GroupMember::Individual(ALICE), Access::manage())],
            vec![],
        );
        let y_i = TestGroup::process(y, &op1).unwrap();

        // Create G2
        let op2 = create_group(
            BOB,
            1,
            G2,
            vec![(GroupMember::Individual(BOB), Access::manage())],
            vec![op1.id()],
        );
        let y_ii = TestGroup::process(y_i, &op2).unwrap();

        // Create G3
        let op3 = create_group(
            CLAIRE,
            2,
            G3,
            vec![(GroupMember::Individual(CLAIRE), Access::manage())],
            vec![op2.id()],
        );
        let y_iii = TestGroup::process(y_ii, &op3).unwrap();

        // G3 includes Dan
        let op4 = add_member(
            CLAIRE,
            3,
            G3,
            GroupMember::Individual(DAN),
            Access::write(),
            vec![op3.id()],
        );
        let y_iv = TestGroup::process(y_iii, &op4).unwrap();

        // G2 includes G3
        let op5 = add_member(
            BOB,
            4,
            G2,
            GroupMember::Group(G3),
            Access::write(),
            vec![op4.id()],
        );
        let y_v = TestGroup::process(y_iv, &op5).unwrap();

        // G2 includes Claire
        let op6 = add_member(
            BOB,
            5,
            G2,
            GroupMember::Individual(CLAIRE),
            Access::read(),
            vec![op5.id()],
        );
        let y_vi = TestGroup::process(y_v, &op6).unwrap();

        // G1 includes G2
        let op7 = add_member(
            ALICE,
            6,
            G1,
            GroupMember::Group(G2),
            Access::read(),
            vec![op6.id()],
        );
        let y_vii = TestGroup::process(y_vi, &op7).unwrap();

        let mut members = y_vii.members(G1);
        members.sort();
        assert_eq!(
            members,
            vec![
                (ALICE, Access::manage()),
                (BOB, Access::read()),
                (CLAIRE, Access::read()),
                (DAN, Access::read()),
            ]
        );

        // Concurrent ops from same parent state
        let op8_remove_g2 = remove_member(ALICE, 7, G1, GroupMember::Group(G2), vec![op7.id()]);
        let op9_promote_claire = promote_member(
            BOB,
            8,
            G2,
            GroupMember::Individual(CLAIRE),
            Access::manage(),
            vec![op7.id()],
        );

        // Remove first
        let y_after_remove = TestGroup::process(y_vii.clone(), &op8_remove_g2).unwrap();
        let mut members = y_after_remove.members(G1);
        members.sort();
        assert_eq!(members, vec![(ALICE, Access::manage())]);

        // Then promote
        let y_after_both = TestGroup::process(y_after_remove, &op9_promote_claire).unwrap();
        let mut g1_members = y_after_both.members(G1);
        g1_members.sort();
        assert_eq!(g1_members, vec![(ALICE, Access::manage())]);

        let mut g2_members = y_after_both.members(G2);
        g2_members.sort();
        assert_eq!(
            g2_members,
            vec![
                (BOB, Access::manage()),
                (CLAIRE, Access::manage()),
                (DAN, Access::write()),
            ]
        );
    }

    #[test]
    fn concurrent_removal_ooo_processing() {
        let y = TestGroupState::new();

        // Alice creates group
        let op1 = create_group(
            ALICE,
            0,
            G1,
            vec![(GroupMember::Individual(ALICE), Access::manage())],
            vec![],
        );
        let y_i = TestGroup::process(y, &op1).unwrap();

        // Alice adds Bob as manager
        let op2 = add_member(
            ALICE,
            1,
            G1,
            GroupMember::Individual(BOB),
            Access::manage(),
            vec![op1.id()],
        );
        let y_ii = TestGroup::process(y_i, &op2).unwrap();

        // Bob adds Claire (Read)
        let op3 = add_member(
            BOB,
            2,
            G1,
            GroupMember::Individual(CLAIRE),
            Access::read(),
            vec![op2.id()],
        );

        // Alice removes Bob
        let op4 = remove_member(ALICE, 3, G1, GroupMember::Individual(BOB), vec![op2.id()]);

        // Apply in Order A: Add Claire, then Remove Bob
        let y_iii_a = TestGroup::process(y_ii.clone(), &op3).unwrap();
        let y_iv_a = TestGroup::process(y_iii_a, &op4).unwrap();

        // Apply in Order B: Remove Bob, then Add Claire
        let y_iii_b = TestGroup::process(y_ii.clone(), &op4).unwrap();
        let y_iv_b = TestGroup::process(y_iii_b, &op3).unwrap();

        for (_, y) in [y_iv_a, y_iv_b].into_iter().enumerate() {
            let mut members = y.members(G1);
            members.sort();
            assert_eq!(members, vec![(ALICE, Access::manage())],);
        }
    }

    #[test]
    fn concurrent_add_with_insufficient_access() {
        let y0 = TestGroupState::new();

        // Alice creates the group
        let op1 = create_group(
            ALICE,
            0,
            G1,
            vec![(GroupMember::Individual(ALICE), Access::manage())],
            vec![],
        );
        let y1 = TestGroup::process(y0, &op1).unwrap();

        // Alice adds Bob as manager
        let op2 = add_member(
            ALICE,
            1,
            G1,
            GroupMember::Individual(BOB),
            Access::manage(),
            vec![op1.id()],
        );

        // Bob concurrently tries to add Eve
        let op3 = add_member(
            BOB,
            2,
            G1,
            GroupMember::Individual(EVE),
            Access::read(),
            vec![op1.id()],
        );

        // Case 1: Apply Bob's operation first - should fail
        let result = TestGroup::process(y1.clone(), &op3);
        std::assert_matches!(
            result,
            Err(GroupCrdtError::StateChangeError(
                _,
                GroupMembershipError::UnrecognisedActor(_)
            ))
        );

        // Case 2: Apply Alice’s op first, then Bob's - still must fail
        let y1_alt = TestGroup::process(y1, &op2).unwrap();
        let result = TestGroup::process(y1_alt.clone(), &op3);
        std::assert_matches!(
            result,
            Err(GroupCrdtError::StateChangeError(
                _,
                GroupMembershipError::UnrecognisedActor(_)
            ))
        );

        // Confirm final state: Bob is a member, Eve is not
        let mut members = y1_alt.members(G1);
        members.sort();
        assert_eq!(
            members,
            vec![(ALICE, Access::manage()), (BOB, Access::manage())]
        );
    }

    #[test]
    fn add_group_with_concurrent_change() {
        let y = TestGroupState::new();

        // Create Group 1 with Alice as manager
        let op1 = create_group(
            ALICE,
            0,
            G1,
            vec![(GroupMember::Individual(ALICE), Access::manage())],
            vec![],
        );
        let y_i = TestGroup::process(y, &op1).unwrap();

        // Create Group 2 with Bob as manager
        let op2 = create_group(
            BOB,
            1,
            G2,
            vec![(GroupMember::Individual(BOB), Access::manage())],
            vec![op1.id()],
        );
        let y_ii = TestGroup::process(y_i, &op2).unwrap();

        // Alice adds Group 2 to Group 1
        let op3a = add_member(
            ALICE,
            2,
            G1,
            GroupMember::Group(G2),
            Access::read(),
            vec![op2.id()],
        );

        // Concurrently, Bob adds Claire to Group 2
        let op3b = add_member(
            BOB,
            3,
            G2,
            GroupMember::Individual(CLAIRE),
            Access::write(),
            vec![op2.id()],
        );

        // Order 1: Add group, then add member
        let y_iii = TestGroup::process(y_ii.clone(), &op3a).unwrap();
        let y_iv = TestGroup::process(y_iii, &op3b).unwrap();

        let mut members_1 = y_iv.members(G1);
        members_1.sort();
        assert_eq!(
            members_1,
            vec![
                (ALICE, Access::manage()),
                (BOB, Access::read()),
                (CLAIRE, Access::read())
            ]
        );

        // Order 2: Add member, then add group
        let y_iii_alt = TestGroup::process(y_ii.clone(), &op3b).unwrap();
        let y_iv_alt = TestGroup::process(y_iii_alt, &op3a).unwrap();

        let mut members_1 = y_iv_alt.members(G1);
        members_1.sort();
        assert_eq!(
            members_1,
            vec![
                (ALICE, Access::manage()),
                (BOB, Access::read()),
                (CLAIRE, Access::read())
            ]
        );
    }

    #[test]
    fn nested_group_cycle_error() {
        let y = TestGroupState::new();

        // Create group G1 with ALICE as manager
        let op1 = create_group(
            ALICE,
            0,
            G1,
            vec![(GroupMember::Individual(ALICE), Access::manage())],
            vec![],
        );
        let y_i = TestGroup::process(y, &op1).unwrap();

        // Create group G2 with BOB as manager, with G1 as a member
        let op2 = create_group(
            BOB,
            1,
            G2,
            vec![
                (GroupMember::Individual(BOB), Access::manage()),
                (GroupMember::Group(G1), Access::read()),
            ],
            vec![op1.id()],
        );
        let y_ii = TestGroup::process(y_i, &op2).unwrap();

        // Attempt to add G2 as a member of G1, which creates a cycle (G1 -> G2 -> G1)
        let op3 = add_member(
            ALICE,
            2,
            G1,
            GroupMember::Group(G2),
            Access::read(),
            vec![op2.id()],
        );

        // This should fail due to cycle detection
        let result = TestGroup::process(y_ii, &op3);
        assert!(
            result.is_err(),
            "Creating a group cycle should cause an error"
        );
    }

    #[test]
    fn concurrent_nested_adds_validate_against_their_causal_predecessors() {
        let create_a = create_group(
            ALICE,
            0,
            G1,
            vec![(GroupMember::Individual(ALICE), Access::manage())],
            vec![],
        );
        let create_b = create_group(
            BOB,
            1,
            G2,
            vec![(GroupMember::Individual(BOB), Access::manage())],
            vec![],
        );
        let initial = TestGroup::process(TestGroupState::new(), &create_a).unwrap();
        let initial = TestGroup::process(initial, &create_b).unwrap();
        let add_b = add_member(
            ALICE,
            2,
            G1,
            GroupMember::Group(G2),
            Access::read(),
            vec![0, 1],
        );
        let add_a = add_member(
            BOB,
            3,
            G2,
            GroupMember::Group(G1),
            Access::read(),
            vec![0, 1],
        );

        let first = TestGroup::process(initial.clone(), &add_b).unwrap();
        let first = TestGroup::process(first, &add_a).unwrap();
        let second = TestGroup::process(initial, &add_a).unwrap();
        let second = TestGroup::process(second, &add_b).unwrap();
        let first_groups = first.inner.current_state();
        let second_groups = second.inner.current_state();
        for group in [G1, G2] {
            assert_eq!(
                first_groups[&group].members(),
                second_groups[&group].members()
            );
        }
        assert!(
            first_groups[&G1]
                .members()
                .contains(&GroupMember::Group(G2))
        );
        assert!(
            first_groups[&G2]
                .members()
                .contains(&GroupMember::Group(G1))
        );
    }

    #[test]
    fn serde_to_from_bytes() {
        let y = TestGroupState::new();
        let op1 = create_group(
            ALICE,
            0,
            G1,
            vec![(GroupMember::Individual(ALICE), Access::manage())],
            vec![],
        );
        let y_i = TestGroup::process(y, &op1).unwrap();
        let members = y_i.members(G1);
        assert_eq!(members, vec![(ALICE, Access::manage())]);

        // Serialize auth state to cbor bytes.
        let bytes = encode_cbor(&y_i).unwrap();

        // Deserialize auth state from cbor bytes.
        let y_i_de: TestGroupState = decode_cbor(&bytes[..]).unwrap();

        // Assert members are the same.
        let members = y_i_de.members(G1);
        assert_eq!(members, vec![(ALICE, Access::manage())]);
    }

    #[test]
    fn partitioned_group_graphs() {
        let y = TestGroupState::new();

        let op1 = create_group(
            ALICE,
            0,
            G1,
            vec![(GroupMember::Individual(ALICE), Access::manage())],
            vec![],
        );

        let y_i = TestGroup::process(y, &op1).unwrap();
        let mut members = y_i.members(G1);
        members.sort();
        assert_eq!(members, vec![(ALICE, Access::manage())]);

        let op2 = create_group(
            BOB,
            1,
            G2,
            vec![(GroupMember::Individual(BOB), Access::manage())],
            vec![],
        );

        let y_ii = TestGroup::process(y_i, &op2).unwrap();
        let mut members = y_ii.members(G2);
        members.sort();
        assert_eq!(members, vec![(BOB, Access::manage())]);

        let op3 = add_member(
            ALICE,
            2,
            G1,
            GroupMember::Group(G2),
            Access::read(),
            vec![op1.id(), op2.id()],
        );

        let y_iii = TestGroup::process(y_ii, &op3).unwrap();
        let mut individuals = y_iii.members(G1);
        individuals.sort();
        assert_eq!(
            individuals,
            vec![(ALICE, Access::manage()), (BOB, Access::read())]
        );

        let mut groups = y_iii.groups(G1);
        groups.sort();
        assert_eq!(groups, vec![(G2, Access::read())]);

        let heads = y_iii.heads_for_groups(&[G1, G2]);
        assert_eq!(heads, vec![op3.id()]);

        let op4 = create_group(
            BOB,
            3,
            G3,
            vec![(GroupMember::Individual(BOB), Access::manage())],
            vec![],
        );

        // Heads and sorted operations for group 1 & 2
        let y_iv = TestGroup::process(y_iii, &op4).unwrap();
        let mut global_heads = y_iv.heads();
        global_heads.sort();
        assert_eq!(global_heads, vec![op3.id(), op4.id()]);
        assert_eq!(y_iv.heads_filtered(&[G2]), vec![op3.id()]);
        assert_eq!(y_iv.heads_for_groups(&[G2]), vec![op2.id()]);
        let heads = y_iv.heads_for_groups(&[G1, G2]);
        assert_eq!(heads, vec![op3.id()]);
        let mut sorted = y_iv.inner.toposort(&[G1, G2]);
        sorted.sort();
        assert_eq!(sorted, vec![0, 1, 2]);

        // Heads and sorted operations for group 1 & 2
        let heads = y_iv.heads_for_groups(&[G3]);
        assert_eq!(heads, vec![op4.id()]);
        let mut sorted = y_iv.inner.toposort(&[G3]);
        sorted.sort();
        assert_eq!(sorted, vec![3]);

        let mut heads = y_iv.heads_for_groups(&[G1, G2, G3]);
        heads.sort();
        assert_eq!(heads, vec![op3.id(), op4.id()]);
        let mut sorted = y_iv.inner.toposort(&[G1, G2, G3]);
        sorted.sort();
        assert_eq!(sorted, vec![0, 1, 2, 3]);

        // The direct heads calculation must agree with the original filtered
        // graph and its transitive group membership for each partition.
        for groups in [&[][..], &[G1], &[G2], &[G3], &[G1, G3]] {
            let mut dependencies: std::collections::HashSet<_> = groups.iter().copied().collect();
            for group in groups {
                dependencies.extend(y_iv.inner.groups(*group).into_iter().map(|(id, _)| id));
            }
            assert_eq!(y_iv.inner.group_dependencies(groups), dependencies);
            let mut filtered = y_iv.inner.graph.clone();
            for (id, operation) in &y_iv.inner.operations {
                if !dependencies.contains(&operation.group_id()) {
                    filtered.remove_node(*id);
                }
            }
            let expected: std::collections::HashSet<_> = filtered
                .nodes()
                .filter(|id| {
                    filtered
                        .neighbors_directed(*id, petgraph::Direction::Outgoing)
                        .next()
                        .is_none()
                })
                .collect();
            assert_eq!(y_iv.inner.heads_for_groups(groups), expected);
        }

        let next = add_member(
            BOB,
            4,
            G3,
            GroupMember::Individual(EVE),
            Access::read(),
            vec![op4.id()],
        );
        let prepared = TestGroup::prepare_checked(&y_iv, &next, |_, _| true).unwrap();
        assert_eq!(prepared.members(G1).len(), 2);
        assert_eq!(prepared.members(G3).len(), 2);
        let mut applied = y_iv;
        TestGroup::apply_prepared(&mut applied, prepared);
        assert_eq!(applied.members(G1).len(), 2);
        assert_eq!(applied.members(G3).len(), 2);
    }

    #[test]
    fn promote_demote_group() {
        let y = TestGroupState::new();

        let op1 = create_group(
            ALICE,
            0,
            G1,
            vec![
                (GroupMember::Individual(ALICE), Access::manage()),
                (GroupMember::Individual(BOB), Access::write()),
                (GroupMember::Individual(CLAIRE), Access::read()),
            ],
            vec![],
        );

        let y_i = TestGroup::process(y, &op1).unwrap();
        let mut members = y_i.members(G1);
        members.sort();
        assert_eq!(
            members,
            vec![
                (ALICE, Access::manage()),
                (BOB, Access::write()),
                (CLAIRE, Access::read()),
            ]
        );

        let op2 = create_group(
            DAN,
            1,
            G2,
            vec![
                (GroupMember::Individual(DAN), Access::manage()),
                (GroupMember::Group(G1), Access::read()),
            ],
            vec![op1.id()],
        );

        let y_ii = TestGroup::process(y_i, &op2).unwrap();
        let mut members = y_ii.members(G2);
        members.sort();
        assert_eq!(
            members,
            vec![
                (ALICE, Access::read()),
                (BOB, Access::read()),
                (CLAIRE, Access::read()),
                (DAN, Access::manage())
            ]
        );

        let op3 = promote_member(
            DAN,
            2,
            G2,
            GroupMember::Group(G1),
            Access::write(),
            vec![op2.id()],
        );

        let y_iii = TestGroup::process(y_ii, &op3).unwrap();
        let mut members = y_iii.members(G2);
        members.sort();
        assert_eq!(
            members,
            vec![
                (ALICE, Access::write()),
                (BOB, Access::write()),
                (CLAIRE, Access::read()),
                (DAN, Access::manage())
            ]
        );

        let op4 = demote_member(
            DAN,
            3,
            G2,
            GroupMember::Group(G1),
            Access::pull(),
            vec![op3.id()],
        );

        let y_iv = TestGroup::process(y_iii, &op4).unwrap();
        let mut members = y_iv.members(G2);
        members.sort();
        assert_eq!(
            members,
            vec![
                (ALICE, Access::pull()),
                (BOB, Access::pull()),
                (CLAIRE, Access::pull()),
                (DAN, Access::manage())
            ]
        );
    }
}
