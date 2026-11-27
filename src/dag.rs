//! Pure in-memory DAG engine over the active todos.
//!
//! It resolves dependencies, isolates cycles, layers the remaining nodes into topological waves,
//! ranks ready nodes for `pick` and renders the graph. Nothing here touches the filesystem, the
//! clock or an async runtime: the store rebuilds the graph with [`Dag::build`] whenever a todo
//! changes. Output is deterministic: nodes are indexed in id order and no hash map is iterated.
//!
//! Directions: `a -> b` in a cycle path means `a` depends on `b`; `a --> b` in Mermaid means `a`
//! is a dependency of `b`.

use std::{
    borrow::Cow,
    cmp::Ordering,
    collections::{BTreeSet, VecDeque},
    iter::once,
};

use serde::Serialize;

use crate::model::{
    Diagnostic, DiagnosticCode, RankMode, Severity, TodoMeta, TodoStatus, TodoType,
};

/// Nodes split by [`TodoType`]; every list is sorted by id.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ByType<T> {
    pub tasks: Vec<T>,
    pub decisions: Vec<T>,
    pub milestones: Vec<T>,
}

impl<T> Default for ByType<T> {
    fn default() -> Self {
        Self {
            tasks: Vec::new(),
            decisions: Vec::new(),
            milestones: Vec::new(),
        }
    }
}

impl<T> ByType<T> {
    fn push(&mut self, ty: TodoType, value: T) {
        match ty {
            TodoType::Task => self.tasks.push(value),
            TodoType::Decision => self.decisions.push(value),
            TodoType::Milestone => self.milestones.push(value),
        }
    }
}

/// A ready node in `pick` rank order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub meta: TodoMeta,
    /// Active nodes that transitively depend on this node.
    pub transitive_unblocks: usize,
}

/// Dependency graph of the active todos, the ones that are neither `done` nor `cancelled`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Dag {
    /// Active nodes sorted by id; the position is the node index used by every adjacency list.
    nodes: Vec<Node>,
    done: BTreeSet<String>,
    cancelled: BTreeSet<String>,
    /// One closed dependency walk per cycle, each starting and ending at its smallest id.
    cycles: Vec<Vec<String>>,
    /// Layer index -> ids of the nodes in that layer, sorted.
    waves: Vec<Vec<String>>,
    critical_path: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Node {
    meta: TodoMeta,
    /// Active nodes this node waits for.
    deps: Vec<usize>,
    /// Active nodes waiting for this node.
    dependents: Vec<usize>,
    /// Dependencies on cancelled todos.
    cancelled: Vec<String>,
    /// Dependencies on unknown ids.
    dangling: Vec<String>,
    /// `None` for nodes on a cycle or waiting for one.
    wave: Option<usize>,
    transitive_unblocks: usize,
    cyclic: bool,
    ready: bool,
}

impl Node {
    fn new(meta: TodoMeta) -> Self {
        Self {
            meta,
            deps: Vec::new(),
            dependents: Vec::new(),
            cancelled: Vec::new(),
            dangling: Vec::new(),
            wave: None,
            transitive_unblocks: 0,
            cyclic: false,
            ready: false,
        }
    }
}

/// Adjacency collected by [`Dag::link`] before it is sorted and deduplicated.
#[derive(Default)]
struct Links {
    deps: Vec<usize>,
    dependents: Vec<usize>,
    cancelled: Vec<String>,
    dangling: Vec<String>,
}

/// Set of node indices stored as machine words.
#[derive(Clone)]
struct Bits {
    words: Vec<u64>,
}

const BITS_PER_WORD: usize = 64;

impl Bits {
    fn new(len: usize) -> Self {
        Self {
            words: vec![0; len.div_ceil(BITS_PER_WORD)],
        }
    }

    fn insert(&mut self, index: usize) {
        self.words[index / BITS_PER_WORD] |= 1 << (index % BITS_PER_WORD);
    }

    fn union(&mut self, other: &Self) {
        for (mine, theirs) in self.words.iter_mut().zip(&other.words) {
            *mine |= *theirs;
        }
    }

    /// Indices of the set bits, ascending.
    fn ones(&self) -> impl Iterator<Item = usize> {
        self.words
            .iter()
            .enumerate()
            .flat_map(|(word, bits)| set_bits(*bits).map(move |bit| word * BITS_PER_WORD + bit))
    }
}

/// Positions of the set bits of one word, lowest first.
fn set_bits(bits: u64) -> impl Iterator<Item = usize> {
    let mut rest = bits;
    std::iter::from_fn(move || {
        if rest == 0 {
            return None;
        }
        let bit = rest.trailing_zeros() as usize;
        rest &= rest - 1;
        Some(bit)
    })
}

impl Dag {
    /// Builds the graph from every todo of a workspace: `done` and `cancelled` todos are reduced
    /// to their ids, the others become the active nodes.
    ///
    /// When the iterator yields the same id more than once, the last value wins.
    #[must_use]
    pub fn build(metas: impl IntoIterator<Item = TodoMeta>) -> (Self, Vec<Diagnostic>) {
        let (mut active, mut done, mut cancelled) = (Vec::new(), Vec::new(), Vec::new());
        for meta in metas {
            match meta.status {
                TodoStatus::Open | TodoStatus::InProgress => active.push(meta),
                TodoStatus::Done => done.push(meta.id),
                TodoStatus::Cancelled => cancelled.push(meta.id),
            }
        }
        Self::from_parts(active, done, cancelled)
    }

    /// Builds the graph from already partitioned data: the active todos and the ids of the
    /// `done` and `cancelled` ones, which a store does not need to keep in memory.
    #[must_use]
    pub fn from_parts(
        active: impl IntoIterator<Item = TodoMeta>,
        done: impl IntoIterator<Item = String>,
        cancelled: impl IntoIterator<Item = String>,
    ) -> (Self, Vec<Diagnostic>) {
        let mut dag = Self {
            nodes: active.into_iter().map(Node::new).collect(),
            done: done.into_iter().collect(),
            cancelled: cancelled.into_iter().collect(),
            cycles: Vec::new(),
            waves: Vec::new(),
            critical_path: Vec::new(),
        };
        // The sort is stable, so equal ids end up adjacent and keep their order. `dedup_by`
        // keeps the first of a run, so equal neighbours are swapped first: the last one wins.
        dag.nodes.sort_by(|a, b| a.meta.id.cmp(&b.meta.id));
        dag.nodes.dedup_by(|later, earlier| {
            let same_id = later.meta.id == earlier.meta.id;
            if same_id {
                std::mem::swap(later, earlier);
            }
            same_id
        });
        dag.link();
        let components = dag.strongly_connected();
        dag.isolate_cycles(&components);
        dag.layer_waves();
        dag.count_unblocks(&components);
        dag.mark_ready();
        let every = vec![true; dag.nodes.len()];
        dag.critical_path = dag.names(&dag.longest_chain(&every));
        let diagnostics = dag.diagnostics();
        (dag, diagnostics)
    }

    /// Resolves every dependency and builds both adjacency lists.
    fn link(&mut self) {
        let mut links: Vec<Links> = (0..self.nodes.len()).map(|_| Links::default()).collect();
        for (index, node) in self.nodes.iter().enumerate() {
            for dep in &node.meta.deps {
                match self.position(dep) {
                    // A dependency on itself is an edge like any other: it keeps the node
                    // blocked, and the cycle detection reports it.
                    Some(target) => {
                        links[index].deps.push(target);
                        links[target].dependents.push(index);
                    },
                    None if self.done.contains(dep) => {},
                    None if self.cancelled.contains(dep) => {
                        links[index].cancelled.push(dep.clone());
                    },
                    None => links[index].dangling.push(dep.clone()),
                }
            }
        }
        for (node, mut lists) in self.nodes.iter_mut().zip(links) {
            for list in [&mut lists.deps, &mut lists.dependents] {
                list.sort_unstable();
                list.dedup();
            }
            for list in [&mut lists.cancelled, &mut lists.dangling] {
                list.sort_unstable();
                list.dedup();
            }
            (node.deps, node.dependents) = (lists.deps, lists.dependents);
            (node.cancelled, node.dangling) = (lists.cancelled, lists.dangling);
        }
    }

    /// Index of the active node with this id.
    fn position(&self, id: &str) -> Option<usize> {
        self.nodes
            .binary_search_by(|node| node.meta.id.as_str().cmp(id))
            .ok()
    }

    fn node(&self, id: &str) -> Option<&Node> {
        self.position(id).map(|index| &self.nodes[index])
    }

    fn names(&self, nodes: &[usize]) -> Vec<String> {
        nodes
            .iter()
            .map(|&node| self.nodes[node].meta.id.clone())
            .collect()
    }

    /// Tarjan's algorithm with an explicit call stack. The components come back in dependency
    /// order: every component precedes the components that depend on it.
    fn strongly_connected(&self) -> Vec<Vec<usize>> {
        const UNSEEN: usize = usize::MAX;

        let mut order = vec![UNSEEN; self.nodes.len()];
        let mut low = vec![UNSEEN; self.nodes.len()];
        let mut on_stack = vec![false; self.nodes.len()];
        let mut stack: Vec<usize> = Vec::new();
        let mut frames: Vec<(usize, usize)> = Vec::new();
        let mut next = 0;
        let mut components: Vec<Vec<usize>> = Vec::new();

        for root in 0..self.nodes.len() {
            if order[root] != UNSEEN {
                continue;
            }
            order[root] = next;
            low[root] = next;
            next += 1;
            stack.push(root);
            on_stack[root] = true;
            frames.push((root, 0));
            while let Some(&mut (node, ref mut edge)) = frames.last_mut() {
                let deps = &self.nodes[node].deps;
                if *edge < deps.len() {
                    let dep = deps[*edge];
                    *edge += 1;
                    if order[dep] == UNSEEN {
                        order[dep] = next;
                        low[dep] = next;
                        next += 1;
                        stack.push(dep);
                        on_stack[dep] = true;
                        frames.push((dep, 0));
                    } else if on_stack[dep] {
                        low[node] = low[node].min(order[dep]);
                    }
                } else {
                    frames.pop();
                    if let Some(&(parent, _)) = frames.last() {
                        low[parent] = low[parent].min(low[node]);
                    }
                    if low[node] == order[node] {
                        let mut component = Vec::new();
                        while let Some(member) = stack.pop() {
                            on_stack[member] = false;
                            component.push(member);
                            if member == node {
                                break;
                            }
                        }
                        component.sort_unstable();
                        components.push(component);
                    }
                }
            }
        }
        components
    }

    /// Marks every node of a cyclic component and records one closed walk per component.
    fn isolate_cycles(&mut self, components: &[Vec<usize>]) {
        let mut cyclic = vec![false; self.nodes.len()];
        let mut cycles: Vec<Vec<usize>> = Vec::new();
        for component in components {
            let self_loop = component.iter().any(|&node| {
                let meta = &self.nodes[node].meta;
                meta.deps.contains(&meta.id)
            });
            if component.len() == 1 && !self_loop {
                continue;
            }
            for &node in component {
                cyclic[node] = true;
            }
            cycles.push(self.cycle_walk(component));
        }
        cycles.sort_unstable();
        self.cycles = cycles.into_iter().map(|walk| self.names(&walk)).collect();
        for (node, &is_cyclic) in self.nodes.iter_mut().zip(&cyclic) {
            node.cyclic = is_cyclic;
        }
    }

    /// Closed walk in dependency direction through every member of a cyclic component, starting
    /// and ending at its smallest id. Cycles through the unvisited members are spliced in one by
    /// one, so every hop is a real dependency.
    fn cycle_walk(&self, component: &[usize]) -> Vec<usize> {
        let mut within = vec![false; self.nodes.len()];
        for &node in component {
            within[node] = true;
        }
        let root = component[0];
        let mut visited = vec![false; self.nodes.len()];
        visited[root] = true;
        let mut walk = vec![root];
        let mut left = component.len() - 1;
        while left > 0 {
            let (at, segment) = self
                .cycle_splice(&walk, &within, &visited)
                .expect("a strongly connected component always offers a splice");
            left -= segment.iter().filter(|&&node| !visited[node]).count();
            for &node in &segment {
                visited[node] = true;
            }
            // Insert the segment right after `at`.
            let tail = walk.split_off(at + 1);
            walk.extend(segment);
            walk.extend(tail);
        }
        // A lone self-dependency has no other member to splice in: the walk is one hop long.
        if walk.len() == 1 {
            walk.push(root);
        }
        walk
    }

    /// Where a cycle through an unvisited member attaches to `walk`: the index of the visited
    /// node and the segment to insert right after it.
    fn cycle_splice(
        &self,
        walk: &[usize],
        within: &[bool],
        visited: &[bool],
    ) -> Option<(usize, Vec<usize>)> {
        let unvisited = |nodes: &[usize]| {
            nodes
                .iter()
                .copied()
                .find(|&node| within[node] && !visited[node])
        };
        walk.iter().enumerate().find_map(|(at, &node)| {
            if let Some(dep) = unvisited(&self.nodes[node].deps) {
                // `node` depends on `dep`: the path leads back from `dep` to `node`.
                Some((at, self.dependency_path(dep, node, within)))
            } else {
                // `dependent` depends on `node`: the path leads to it and that dependency closes
                // the loop.
                let dependent = unvisited(&self.nodes[node].dependents)?;
                let mut segment = self.dependency_path(node, dependent, within)[1..].to_vec();
                segment.push(node);
                Some((at, segment))
            }
        })
    }

    /// Shortest dependency path from `from` to `to` inside `within`, both ends included. Both
    /// ends must belong to one strongly connected component.
    fn dependency_path(&self, from: usize, to: usize, within: &[bool]) -> Vec<usize> {
        let mut previous = vec![usize::MAX; self.nodes.len()];
        previous[from] = from;
        let mut queue = VecDeque::from([from]);
        'search: while let Some(node) = queue.pop_front() {
            for &dep in &self.nodes[node].deps {
                if !within[dep] || previous[dep] != usize::MAX {
                    continue;
                }
                previous[dep] = node;
                if dep == to {
                    break 'search;
                }
                queue.push_back(dep);
            }
        }
        let mut path = vec![to];
        while *path.last().expect("path is never empty") != from {
            path.push(previous[*path.last().expect("path is never empty")]);
        }
        path.reverse();
        path
    }

    /// Kahn peeling: a node joins the next wave once every active dependency has a wave. A node
    /// on a cycle keeps waiting for another member of the cycle, or for itself.
    fn layer_waves(&mut self) {
        let mut waiting: Vec<usize> = self.nodes.iter().map(|node| node.deps.len()).collect();
        let mut current: Vec<usize> = (0..self.nodes.len())
            .filter(|&node| waiting[node] == 0)
            .collect();
        let mut waves: Vec<Vec<usize>> = Vec::new();
        while !current.is_empty() {
            let mut next = Vec::new();
            for &node in &current {
                self.nodes[node].wave = Some(waves.len());
                for &dependent in &self.nodes[node].dependents {
                    waiting[dependent] -= 1;
                    if waiting[dependent] == 0 {
                        next.push(dependent);
                    }
                }
            }
            next.sort_unstable();
            waves.push(current);
            current = next;
        }
        self.waves = waves.into_iter().map(|wave| self.names(&wave)).collect();
    }

    /// Counts, per node, the distinct active nodes that transitively depend on it.
    ///
    /// The reach of a node is the union of the reaches of its dependencies, so components are
    /// processed in dependency order. A reach is dropped once every dependent has consumed it.
    /// Costs `O(V² / 64 + E · V / 64)` word operations.
    fn count_unblocks(&mut self, components: &[Vec<usize>]) {
        let len = self.nodes.len();
        let mut reach: Vec<Option<Bits>> = self.nodes.iter().map(|_| None).collect();
        let mut consumers: Vec<usize> = self
            .nodes
            .iter()
            .map(|node| node.dependents.len())
            .collect();
        let mut unblocks = vec![0usize; len];
        let mut component_of = vec![usize::MAX; len];
        for (index, component) in components.iter().enumerate() {
            for &node in component {
                component_of[node] = index;
            }
        }
        for (index, component) in components.iter().enumerate() {
            let mut reach_of_component = Bits::new(len);
            for &node in component {
                for &dep in &self.nodes[node].deps {
                    // A dependency inside the component only adds the members, which follow.
                    if component_of[dep] != index {
                        reach_of_component.union(
                            reach[dep]
                                .as_ref()
                                .expect("dependencies are processed before their dependents"),
                        );
                    }
                }
            }
            for &node in component {
                reach_of_component.insert(node);
            }
            for &node in component {
                for other in reach_of_component.ones() {
                    if other != node {
                        unblocks[other] += 1;
                    }
                }
                reach[node] = Some(reach_of_component.clone());
            }
            for &node in component {
                for &dep in &self.nodes[node].deps {
                    consumers[dep] -= 1;
                    if consumers[dep] == 0 {
                        reach[dep] = None;
                    }
                }
            }
        }
        for (node, &count) in self.nodes.iter_mut().zip(&unblocks) {
            node.transitive_unblocks = count;
        }
    }

    fn mark_ready(&mut self) {
        for node in &mut self.nodes {
            node.ready = node.meta.status == TodoStatus::Open
                && node.wave == Some(0)
                && node.dangling.is_empty()
                && node.cancelled.is_empty();
        }
    }

    /// Wavy nodes in wave order, then id order inside a wave.
    fn nodes_in_wave_order(&self) -> impl Iterator<Item = usize> {
        self.waves
            .iter()
            .flatten()
            .filter_map(|id| self.position(id))
    }

    /// Longest chain by node count among the nodes in `member`, as node indices.
    ///
    /// Ties go to the smallest id. A dependency outside `member` is ignored.
    fn longest_chain(&self, member: &[bool]) -> Vec<usize> {
        let mut depth = vec![0usize; self.nodes.len()];
        let mut previous = vec![usize::MAX; self.nodes.len()];
        let mut best = usize::MAX;
        let mut best_depth = 0;
        for node in self.nodes_in_wave_order().filter(|&node| member[node]) {
            // Dependencies ascend, so the first maximum is the smallest id.
            let (mut chosen, mut chosen_depth) = (usize::MAX, 0);
            for &dep in &self.nodes[node].deps {
                if depth[dep] > chosen_depth {
                    chosen = dep;
                    chosen_depth = depth[dep];
                }
            }
            depth[node] = chosen_depth + 1;
            previous[node] = chosen;
            if depth[node] > best_depth {
                best = node;
                best_depth = depth[node];
            }
        }
        let mut chain = Vec::new();
        let mut node = best;
        while node != usize::MAX {
            chain.push(node);
            node = previous[node];
        }
        chain.reverse();
        chain
    }

    /// Diagnostics for dependencies that can never be satisfied and for cycles.
    fn diagnostics(&self) -> Vec<Diagnostic> {
        let mut diagnostics = Vec::new();
        for node in &self.nodes {
            let id = node.meta.id.as_str();
            let file = format!("{id}.md");
            for dep in &node.dangling {
                diagnostics.push(Diagnostic {
                    file: file.clone(),
                    severity: Severity::Error,
                    code: DiagnosticCode::DanglingDep,
                    message: format!("`{id}` depends on `{dep}`, which is not a known todo"),
                    fix_hint: format!(
                        "Create `{dep}.md` or remove `{dep}` from `deps` in `{file}`."
                    ),
                });
            }
            for dep in &node.cancelled {
                diagnostics.push(Diagnostic {
                    file: file.clone(),
                    severity: Severity::Warning,
                    code: DiagnosticCode::CancelledDep,
                    message: format!("`{id}` depends on the cancelled todo `{dep}`"),
                    fix_hint: format!(
                        "Remove `{dep}` from `deps` in `{file}` or replace it with another todo."
                    ),
                });
            }
        }
        for walk in &self.cycles {
            diagnostics.push(Diagnostic {
                file: format!("{}.md", walk[0]),
                severity: Severity::Error,
                code: DiagnosticCode::Cycle,
                message: format!("dependency cycle: {}", walk.join(" -> ")),
                fix_hint: format!(
                    "Break the cycle by removing `{}` from `deps` in `{}.md`.",
                    walk[1], walk[0]
                ),
            });
        }
        diagnostics
    }

    // ---- queries ----

    /// Number of active nodes.
    #[must_use]
    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    /// Whether the graph has no active node.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    /// Active todo with this id; `None` for done, cancelled and unknown ids.
    #[must_use]
    pub fn get(&self, id: &str) -> Option<&TodoMeta> {
        self.node(id).map(|node| &node.meta)
    }

    /// Whether an active node has this id.
    #[must_use]
    pub fn contains(&self, id: &str) -> bool {
        self.position(id).is_some()
    }

    /// Ids of the active nodes, sorted.
    pub fn ids(&self) -> impl Iterator<Item = &str> {
        self.nodes.iter().map(|node| node.meta.id.as_str())
    }

    /// Frontmatter of the active nodes, sorted by id.
    pub fn metas(&self) -> impl Iterator<Item = &TodoMeta> {
        self.nodes.iter().map(|node| &node.meta)
    }

    /// Ids of the `done` todos, sorted.
    #[must_use]
    pub fn done_ids(&self) -> &BTreeSet<String> {
        &self.done
    }

    /// Ids of the `cancelled` todos, sorted.
    #[must_use]
    pub fn cancelled_ids(&self) -> &BTreeSet<String> {
        &self.cancelled
    }

    /// Whether a todo with this id is `done`.
    #[must_use]
    pub fn is_done(&self, id: &str) -> bool {
        self.done.contains(id)
    }

    /// Whether a todo with this id is `cancelled`.
    #[must_use]
    pub fn is_cancelled(&self, id: &str) -> bool {
        self.cancelled.contains(id)
    }

    /// Layer of an active node, `Some(0)` for one without unsatisfied active dependencies.
    /// `None` for a node on a cycle, waiting for one, or unknown.
    #[must_use]
    pub fn wave(&self, id: &str) -> Option<usize> {
        self.node(id)?.wave
    }

    /// Every layer as sorted ids; nodes on a cycle or waiting for one are left out.
    #[must_use]
    pub fn waves(&self) -> Vec<Vec<&str>> {
        self.waves
            .iter()
            .map(|wave| wave.iter().map(String::as_str).collect())
            .collect()
    }

    /// Ready nodes split by type: tasks to pick, decisions waiting for a human, milestones
    /// waiting for wrap-up work.
    #[must_use]
    pub fn ready(&self) -> ByType<&TodoMeta> {
        let mut ready = ByType::default();
        for node in self.nodes.iter().filter(|node| node.ready) {
            ready.push(node.meta.ty, &node.meta);
        }
        ready
    }

    /// Whether the node is `open` and every dependency is `done`.
    #[must_use]
    pub fn is_ready(&self, id: &str) -> bool {
        self.node(id).is_some_and(|node| node.ready)
    }

    /// Whether the node is part of a cycle.
    #[must_use]
    pub fn is_cyclic(&self, id: &str) -> bool {
        self.node(id).is_some_and(|node| node.cyclic)
    }

    /// Closed dependency walks of the cycles, sorted by their smallest id.
    #[must_use]
    pub fn cycles(&self) -> &[Vec<String>] {
        &self.cycles
    }

    /// Active dependencies of the node, sorted; the node itself when it depends on itself.
    /// `None` for an unknown id.
    #[must_use]
    pub fn blocking_deps(&self, id: &str) -> Option<Vec<String>> {
        let node = self.node(id)?;
        Some(self.names(&node.deps))
    }

    /// Active nodes depending on the node, sorted; the node itself when it depends on itself.
    /// `None` for an unknown id.
    #[must_use]
    pub fn dependents(&self, id: &str) -> Option<Vec<String>> {
        let node = self.node(id)?;
        Some(self.names(&node.dependents))
    }

    /// Number of other active nodes depending on the node directly; `None` for an unknown id.
    #[must_use]
    pub fn direct_dependents(&self, id: &str) -> Option<usize> {
        self.position(id).map(|index| {
            self.nodes[index]
                .dependents
                .iter()
                .filter(|&&dependent| dependent != index)
                .count()
        })
    }

    /// Active nodes that transitively depend on the node; `None` for an unknown id.
    #[must_use]
    pub fn transitive_unblocks(&self, id: &str) -> Option<usize> {
        self.node(id).map(|node| node.transitive_unblocks)
    }

    /// Longest chain of the schedulable nodes, as ids from the first dependency to the last
    /// dependent. Ties go to the smallest id.
    #[must_use]
    pub fn critical_path(&self) -> &[String] {
        &self.critical_path
    }
}

impl Dag {
    /// Up to `n` ready nodes in rank order: tasks always, milestones when asked, decisions never.
    ///
    /// `RankMode::Priority` orders by priority, then `transitive_unblocks` descending, then
    /// `created_at`, then id. `RankMode::Dependents` starts with `transitive_unblocks` descending
    /// and uses the priority as the second key.
    #[must_use]
    pub fn pick(&self, n: usize, rank: RankMode, include_milestones: bool) -> Vec<Candidate> {
        let mut candidates: Vec<Candidate> = self
            .nodes
            .iter()
            .filter(|node| {
                node.ready
                    && (node.meta.ty == TodoType::Task
                        || (include_milestones && node.meta.ty == TodoType::Milestone))
            })
            .map(|node| Candidate {
                meta: node.meta.clone(),
                transitive_unblocks: node.transitive_unblocks,
            })
            .collect();
        candidates.sort_unstable_by(rank_order(rank));
        candidates.truncate(n);
        candidates
    }

    /// Nodes that become ready once every todo in `ids` is `done`: the `open` nodes that are not
    /// ready now and whose dependencies are all done afterwards, split by type.
    ///
    /// All ids count at the same time, so two completed todos can unlock a common dependent.
    /// Ids that are not active are ignored.
    #[must_use]
    pub fn unlocked_by(&self, ids: &[impl AsRef<str>]) -> ByType<TodoMeta> {
        let mut completing = vec![false; self.nodes.len()];
        for id in ids {
            if let Some(node) = self.position(id.as_ref()) {
                completing[node] = true;
            }
        }
        let mut unlocked = ByType::default();
        for (index, node) in self.nodes.iter().enumerate() {
            let becomes_ready = node.meta.status == TodoStatus::Open
                && !node.ready
                && !completing[index]
                && node.deps.iter().all(|&dep| completing[dep])
                && node.dangling.is_empty()
                && node.cancelled.is_empty();
            if becomes_ready {
                unlocked.push(node.meta.ty, node.meta.clone());
            }
        }
        unlocked
    }

    /// The cycle a write would create, as the dependency path `[id, …, id]`, or `None`.
    ///
    /// `id` is simulated with exactly `new_deps` in place of its current dependencies, whether
    /// it is an active node or a new one; a `done` or `cancelled` `id` sits outside the active
    /// graph and can never close a loop. A dependency on itself gives `[id, id]`. The first
    /// dependency of `new_deps` that closes a loop is the one reported.
    #[must_use]
    pub fn would_create_cycle(
        &self,
        id: &str,
        new_deps: &[impl AsRef<str>],
    ) -> Option<Vec<String>> {
        if new_deps.iter().any(|dep| dep.as_ref() == id) {
            return Some(vec![id.to_owned(), id.to_owned()]);
        }
        new_deps
            .iter()
            .find_map(|dep| self.chain_to_dependent(id, dep.as_ref()))
    }

    /// `[id, dep, …, id]`, following dependencies from `dep` until a todo that depends on `id`.
    ///
    /// Only edges of the active graph the write would produce can close a loop: a done or
    /// cancelled todo is not part of it, so its new dependencies are inert and a dependent's
    /// `deps` string pointing at it is a satisfied edge, not an active one. An unknown `id` is a
    /// node the write creates; a dependent's dangling edge to it becomes active with it.
    fn chain_to_dependent(&self, id: &str, dep: &str) -> Option<Vec<String>> {
        if self.done.contains(id) || self.cancelled.contains(id) {
            return None;
        }
        let start = self.position(dep)?;
        let mut previous = vec![usize::MAX; self.nodes.len()];
        previous[start] = start;
        let mut queue = VecDeque::from([start]);
        let mut found = None;
        while let Some(node) = queue.pop_front() {
            // The walk follows resolved active edges, so the closing edge must too.
            let closes_loop = match self.position(id) {
                Some(target) => self.nodes[node].deps.contains(&target),
                None => self.nodes[node].meta.deps.iter().any(|dep| dep == id),
            };
            if closes_loop {
                found = Some(node);
                break;
            }
            for &next in &self.nodes[node].deps {
                if previous[next] == usize::MAX {
                    previous[next] = node;
                    queue.push_back(next);
                }
            }
        }
        let mut chain = Vec::new();
        let mut node = found?;
        while node != start {
            chain.push(self.nodes[node].meta.id.clone());
            node = previous[node];
        }
        chain.push(dep.to_owned());
        chain.reverse();
        chain.insert(0, id.to_owned());
        chain.push(id.to_owned());
        Some(chain)
    }
}

/// Total order of the candidates for one rank mode.
fn rank_order(rank: RankMode) -> fn(&Candidate, &Candidate) -> Ordering {
    match rank {
        RankMode::Priority => |a, b| {
            a.meta
                .priority
                .cmp(&b.meta.priority)
                .then_with(|| b.transitive_unblocks.cmp(&a.transitive_unblocks))
                .then_with(|| tie_breaker(a, b))
        },
        RankMode::Dependents => |a, b| {
            b.transitive_unblocks
                .cmp(&a.transitive_unblocks)
                .then_with(|| a.meta.priority.cmp(&b.meta.priority))
                .then_with(|| tie_breaker(a, b))
        },
    }
}

/// Keys both rank modes share: `created_at`, then id.
fn tie_breaker(a: &Candidate, b: &Candidate) -> Ordering {
    a.meta
        .created_at
        .cmp(&b.meta.created_at)
        .then_with(|| a.meta.id.cmp(&b.meta.id))
}

impl Dag {
    /// Nodes a rendering shows when it is limited to the head of the graph.
    pub const HEAD_NODES: usize = 30;

    /// Markdown view for humans and LLMs.
    ///
    /// Sections: summary counts, critical path, in-progress items, every wave, cycles and the
    /// nodes waiting for them, unlocked decisions and milestones with their progress; an empty
    /// section is left out. A node line is `[P<n>] id - description` followed by `(key: values)`
    /// facts.
    ///
    /// `focus` keeps a node, its transitive dependencies and its transitive dependents. `max_waves`
    /// keeps the first layers and reports how many are hidden; nodes without a wave stay.
    /// `max_nodes` renders that many nodes from the head, in wave order, and counts the rest.
    /// Counts and id lists always cover the whole scope. Returns `None` when `focus` is not an
    /// active node.
    #[must_use]
    pub fn render_wave(
        &self,
        focus: Option<&str>,
        max_waves: Option<usize>,
        max_nodes: Option<usize>,
        diagnostics: &[Diagnostic],
    ) -> Option<String> {
        let view = self.view(focus, max_waves, max_nodes)?;
        Some(view.wave_text(diagnostics))
    }

    /// Mermaid `flowchart TD` for the same part of the graph as [`Self::render_wave`].
    ///
    /// Every node gets its type class (`decision`, `milestone`) and a status class
    /// (`in_progress`, `ready`, `blocked`), and every edge reads `dep --> dependent`.
    #[must_use]
    pub fn render_mermaid(
        &self,
        focus: Option<&str>,
        max_waves: Option<usize>,
        max_nodes: Option<usize>,
    ) -> Option<String> {
        let view = self.view(focus, max_waves, max_nodes)?;
        Some(view.mermaid_text())
    }

    /// Structured view of the same part of the graph as [`Self::render_wave`]: node summaries,
    /// waves, edges, ready ids by type, critical path, cycles and the summary counts.
    #[must_use]
    pub fn render_json(
        &self,
        focus: Option<&str>,
        max_waves: Option<usize>,
        max_nodes: Option<usize>,
        diagnostics: &[Diagnostic],
    ) -> Option<serde_json::Value> {
        let view = self.view(focus, max_waves, max_nodes)?;
        Some(serde_json::to_value(view.json(diagnostics)).expect("plain data always serializes"))
    }

    /// The part of the graph the renderers show; `None` when `focus` is not an active node.
    fn view(
        &self,
        focus: Option<&str>,
        max_waves: Option<usize>,
        max_nodes: Option<usize>,
    ) -> Option<View<'_>> {
        let focus = match focus {
            Some(id) => Some(self.position(id)?),
            None => None,
        };
        let mut scope = vec![false; self.nodes.len()];
        match focus {
            None => scope.fill(true),
            Some(focus) => {
                scope[focus] = true;
                self.spread(focus, |node| &node.deps, &mut scope);
                self.spread(focus, |node| &node.dependents, &mut scope);
            },
        }
        let mut hidden_waves = 0;
        if let Some(max) = max_waves {
            let beyond = |node: &Node| node.wave.is_some_and(|wave| wave >= max);
            let hidden: BTreeSet<usize> = self
                .nodes
                .iter()
                .enumerate()
                .filter(|(index, node)| scope[*index] && beyond(node))
                .filter_map(|(_, node)| node.wave)
                .collect();
            hidden_waves = hidden.len();
            for (index, node) in self.nodes.iter().enumerate() {
                if beyond(node) {
                    scope[index] = false;
                }
            }
        }
        let mut shown = vec![false; self.nodes.len()];
        let mut left = max_nodes.unwrap_or(usize::MAX);
        let mut hidden_nodes = 0;
        for node in self.in_render_order(&scope) {
            if left == 0 {
                hidden_nodes += 1;
            } else {
                left -= 1;
                shown[node] = true;
            }
        }
        let mut waves: Vec<(usize, Vec<usize>)> = Vec::new();
        for node in self.nodes_in_wave_order().filter(|&node| shown[node]) {
            let wave = self.nodes[node]
                .wave
                .expect("nodes in wave order have a wave");
            match waves.last_mut() {
                Some((index, nodes)) if *index == wave => nodes.push(node),
                _ => waves.push((wave, vec![node])),
            }
        }
        let critical_path = self.longest_chain(&scope);
        Some(View {
            dag: self,
            focus,
            scope,
            shown,
            waves,
            hidden_waves,
            hidden_nodes,
            critical_path,
        })
    }

    /// Scope nodes in render order: by wave, then the ones without a wave by id.
    fn in_render_order<'s>(&'s self, scope: &'s [bool]) -> impl Iterator<Item = usize> + 's {
        let unwaved =
            (0..self.nodes.len()).filter(|&node| scope[node] && self.nodes[node].wave.is_none());
        self.nodes_in_wave_order()
            .filter(|&node| scope[node])
            .chain(unwaved)
    }

    /// Marks every node reachable from `start` through `neighbors`.
    fn spread(&self, start: usize, neighbors: fn(&Node) -> &[usize], member: &mut [bool]) {
        member[start] = true;
        let mut queue = VecDeque::from([start]);
        while let Some(index) = queue.pop_front() {
            for &next in neighbors(&self.nodes[index]) {
                if !member[next] {
                    member[next] = true;
                    queue.push_back(next);
                }
            }
        }
    }
}

/// Mermaid node classes. Type classes carry the border, status classes the fill, so a ready
/// milestone keeps a thick border on a green fill.
const MERMAID_STYLES: [(&str, &str); 5] = [
    ("decision", "fill:#fff2cc,stroke:#d6b656,stroke-width:3px"),
    ("milestone", "fill:#e1d5e7,stroke:#9673a6,stroke-width:3px"),
    ("in_progress", "fill:#dae8fc,stroke:#6c8ebf"),
    ("ready", "fill:#d5e8d4,stroke:#82b366"),
    ("blocked", "fill:#f5f5f5,stroke:#999999"),
];

/// Words Mermaid's flowchart lexer takes as keywords before it tries a node id. An id equal to
/// one of them or written as `keyword-…` has to be replaced.
const MERMAID_KEYWORDS: [&str; 18] = [
    "end",
    "class",
    "style",
    "subgraph",
    "graph",
    "flowchart",
    "interpolate",
    "click",
    "href",
    "call",
    "default",
    "flow",
    "connector",
    "global",
    "_self",
    "_blank",
    "_parent",
    "_top",
];

/// Summary counts of a view.
#[derive(Serialize)]
struct Summary {
    open: usize,
    in_progress: usize,
    done: usize,
    cancelled: usize,
    blocked_or_cyclic: usize,
    diagnostics: usize,
}

/// One rendered layer of [`JsonGraph`].
#[derive(Serialize)]
struct JsonWave<'a> {
    wave: usize,
    nodes: Vec<&'a str>,
}

/// Node summary of [`JsonGraph`]. Timestamps are left to `show`.
#[derive(Serialize)]
struct JsonNode<'a> {
    id: &'a str,
    description: &'a str,
    #[serde(rename = "type")]
    ty: &'a str,
    status: &'a str,
    priority: u8,
    tags: &'a [String],
    assignee: Option<&'a str>,
    /// `None` on a cycle or behind one.
    wave: Option<usize>,
    ready: bool,
    cyclic: bool,
    /// Active dependencies.
    blocked_by: Vec<&'a str>,
    dangling_deps: Vec<&'a str>,
    cancelled_deps: Vec<&'a str>,
    direct_dependents: usize,
    transitive_unblocks: usize,
}

/// Edge of [`JsonGraph`], from the dependency to the dependent.
#[derive(Serialize)]
struct JsonEdge<'a> {
    dep: &'a str,
    dependent: &'a str,
}

/// Structured graph returned by [`Dag::render_json`].
#[derive(Serialize)]
struct JsonGraph<'a> {
    focus: Option<&'a str>,
    summary: Summary,
    critical_path: Vec<&'a str>,
    in_progress: Vec<&'a str>,
    waves: Vec<JsonWave<'a>>,
    /// Layers left out by `max_waves`.
    hidden_waves: usize,
    /// Scope nodes left out by `max_nodes`.
    hidden_nodes: usize,
    /// Closed dependency walks of the cycles that touch the view.
    cycles: Vec<Vec<&'a str>>,
    nodes: Vec<JsonNode<'a>>,
    edges: Vec<JsonEdge<'a>>,
    ready: ByType<&'a str>,
}

/// The part of the graph a renderer shows.
struct View<'a> {
    dag: &'a Dag,
    focus: Option<usize>,
    /// Scope membership by node index: every node the view is about.
    scope: Vec<bool>,
    /// The nodes rendered with their details: the scope in render order, up to the node limit.
    shown: Vec<bool>,
    /// `(layer index, shown nodes)` for the layers that are rendered.
    waves: Vec<(usize, Vec<usize>)>,
    hidden_waves: usize,
    hidden_nodes: usize,
    critical_path: Vec<usize>,
}

/// The line reporting the nodes a rendering left out; `None` when it shows all of them.
fn hidden_note(hidden_nodes: usize) -> Option<String> {
    (hidden_nodes > 0).then(|| format!("... and {hidden_nodes} more (`--full`)"))
}

impl<'a> View<'a> {
    fn node(&self, index: usize) -> &'a Node {
        &self.dag.nodes[index]
    }

    fn id(&self, index: usize) -> &'a str {
        self.dag.nodes[index].meta.id.as_str()
    }

    fn in_scope(&self) -> impl Iterator<Item = usize> + '_ {
        self.scope
            .iter()
            .enumerate()
            .filter_map(|(index, &set)| set.then_some(index))
    }

    fn rendered(&self) -> impl Iterator<Item = usize> + '_ {
        self.shown
            .iter()
            .enumerate()
            .filter_map(|(index, &set)| set.then_some(index))
    }

    /// Nodes in render order: by wave, then the ones without a wave by id.
    fn ordered(&self) -> impl Iterator<Item = usize> + '_ {
        self.waves
            .iter()
            .flat_map(|(_, nodes)| nodes.iter().copied())
            .chain(
                self.rendered()
                    .filter(|&node| self.node(node).wave.is_none()),
            )
    }

    /// Member nodes by priority, then id.
    fn by_priority(&self, nodes: impl IntoIterator<Item = usize>) -> Vec<usize> {
        let mut nodes: Vec<usize> = nodes.into_iter().collect();
        nodes.sort_unstable_by_key(|&node| (self.node(node).meta.priority, self.id(node)));
        nodes
    }

    fn listed(&self, nodes: &[usize]) -> String {
        nodes
            .iter()
            .map(|&node| self.id(node))
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// Cycles with at least one node in the scope.
    fn cycles(&self) -> impl Iterator<Item = &'a [String]> + '_ {
        self.dag.cycles.iter().map(Vec::as_slice).filter(|walk| {
            walk.iter()
                .any(|id| self.dag.position(id).is_some_and(|node| self.scope[node]))
        })
    }

    fn summary(&self, diagnostics: &[Diagnostic]) -> Summary {
        let mut summary = Summary {
            open: 0,
            in_progress: 0,
            done: self.dag.done.len(),
            cancelled: self.dag.cancelled.len(),
            blocked_or_cyclic: 0,
            diagnostics: 0,
        };
        // Under a focus only the closed todos the view refers to are counted.
        let mut closed: (BTreeSet<&str>, BTreeSet<&str>) = (BTreeSet::new(), BTreeSet::new());
        for index in self.in_scope() {
            let node = self.node(index);
            match node.meta.status {
                TodoStatus::Open => {
                    summary.open += 1;
                    summary.blocked_or_cyclic += usize::from(!node.ready);
                },
                TodoStatus::InProgress => summary.in_progress += 1,
                TodoStatus::Done | TodoStatus::Cancelled => {},
            }
            if self.focus.is_some() {
                for dep in &node.meta.deps {
                    if self.dag.done.contains(dep) {
                        closed.0.insert(dep.as_str());
                    } else if self.dag.cancelled.contains(dep) {
                        closed.1.insert(dep.as_str());
                    }
                }
            }
        }
        if self.focus.is_some() {
            summary.done = closed.0.len();
            summary.cancelled = closed.1.len();
            summary.diagnostics = diagnostics
                .iter()
                .filter(|diagnostic| self.is_scope_file(&diagnostic.file))
                .count();
        } else {
            summary.diagnostics = diagnostics.len();
        }
        summary
    }

    /// Whether `file` names `<id>.md` for a node in the scope.
    fn is_scope_file(&self, file: &str) -> bool {
        file.strip_suffix(".md")
            .is_some_and(|id| self.dag.position(id).is_some_and(|node| self.scope[node]))
    }

    /// `[P<n>] id - description`, then `(in_progress)` and `(key: values)` facts.
    fn node_line(&self, index: usize) -> String {
        let node = self.node(index);
        let head = format!(
            "[P{}] {} - {}",
            node.meta.priority.level(),
            node.meta.id,
            single_line(&node.meta.description)
        );
        let in_progress =
            (node.meta.status == TodoStatus::InProgress).then(|| "(in_progress)".to_owned());
        let facts: [Option<String>; 5] = [
            (!node.deps.is_empty()).then(|| format!("blocked by: {}", self.listed(&node.deps))),
            (!node.dangling.is_empty()).then(|| format!("dangling: {}", node.dangling.join(", "))),
            (!node.cancelled.is_empty())
                .then(|| format!("cancelled: {}", node.cancelled.join(", "))),
            node.meta
                .assignee
                .as_ref()
                .map(|assignee| format!("assignee: {assignee}")),
            (!node.meta.tags.is_empty()).then(|| format!("tags: {}", node.meta.tags.join(", "))),
        ];
        once(head)
            .chain(in_progress)
            .chain(facts.into_iter().flatten().map(|fact| format!("({fact})")))
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// A `# title (count)` section listing every node; nothing when empty.
    fn write_list(&self, out: &mut Vec<String>, title: &str, nodes: &[usize]) {
        if nodes.is_empty() {
            return;
        }
        out.push(format!("# {title} ({})", nodes.len()));
        for &node in nodes {
            out.push(format!("- {}", self.node_line(node)));
        }
    }

    fn write_summary(&self, out: &mut Vec<String>, diagnostics: &[Diagnostic]) {
        let summary = self.summary(diagnostics);
        let mut parts = Vec::with_capacity(7);
        if let Some(focus) = self.focus {
            parts.push(format!("focus: {}", self.id(focus)));
        }
        parts.push(format!("open: {}", summary.open));
        parts.push(format!("in_progress: {}", summary.in_progress));
        parts.push(format!("done: {}", summary.done));
        parts.push(format!("cancelled: {}", summary.cancelled));
        parts.push(format!("blocked or cyclic: {}", summary.blocked_or_cyclic));
        parts.push(format!("diagnostics: {}", summary.diagnostics));
        out.push("# Summary".to_owned());
        out.push(parts.join(" | "));
    }

    /// The rendered waves; nothing when there is no wave to show or to hide.
    fn write_waves(&self, out: &mut Vec<String>) {
        if self.waves.is_empty() && self.hidden_waves == 0 {
            return;
        }
        let title = if self.hidden_waves > 0 {
            format!(
                "# Waves ({} shown, {} hidden)",
                self.waves.len(),
                self.hidden_waves
            )
        } else {
            format!("# Waves ({})", self.waves.len())
        };
        out.push(title);
        if self.waves.is_empty() {
            out.push("- (none)".to_owned());
        }
        for (wave, nodes) in &self.waves {
            out.push(format!("## Wave {wave}"));
            for &node in nodes {
                out.push(format!("- {}", self.node_line(node)));
            }
        }
        out.extend(hidden_note(self.hidden_nodes));
    }

    /// The cycles, then the rendered nodes waiting for them.
    fn write_cycles(&self, out: &mut Vec<String>) {
        let cycles: Vec<&[String]> = self.cycles().collect();
        if !cycles.is_empty() {
            out.push(format!("# Cycles ({})", cycles.len()));
            for walk in cycles {
                out.push(format!("- {}", walk.join(" -> ")));
            }
        }
        let behind: Vec<usize> = self
            .rendered()
            .filter(|&node| self.node(node).wave.is_none() && !self.node(node).cyclic)
            .collect();
        self.write_list(out, "Blocked by cycles", &behind);
    }

    /// `done/total` over the distinct dependencies.
    fn progress(&self, index: usize) -> String {
        let deps: BTreeSet<&str> = self
            .node(index)
            .meta
            .deps
            .iter()
            .map(String::as_str)
            .collect();
        let done = deps
            .iter()
            .filter(|&&dep| self.dag.done.contains(dep))
            .count();
        format!("{done}/{} deps done", deps.len())
    }

    fn write_milestones(&self, out: &mut Vec<String>) {
        let milestones: Vec<usize> = self
            .in_scope()
            .filter(|&node| self.node(node).meta.ty == TodoType::Milestone)
            .collect();
        let milestones = self.by_priority(milestones);
        if milestones.is_empty() {
            return;
        }
        out.push(format!("# Milestones ({})", milestones.len()));
        for &node in &milestones {
            let state = if self.node(node).ready { ", ready for wrap-up" } else { "" };
            out.push(format!(
                "- {} ({}{state})",
                self.node_line(node),
                self.progress(node)
            ));
        }
    }

    fn wave_text(&self, diagnostics: &[Diagnostic]) -> String {
        let in_progress: Vec<usize> = self
            .in_scope()
            .filter(|&node| self.node(node).meta.status == TodoStatus::InProgress)
            .collect();
        let decisions: Vec<usize> = self
            .in_scope()
            .filter(|&node| self.node(node).ready && self.node(node).meta.ty == TodoType::Decision)
            .collect();
        let mut out = Vec::new();
        self.write_summary(&mut out, diagnostics);
        let path: Vec<&str> = self
            .critical_path
            .iter()
            .map(|&node| self.id(node))
            .collect();
        if !path.is_empty() {
            out.push(format!("# Critical path ({})", path.len()));
            out.push(path.join(" -> "));
        }
        self.write_list(&mut out, "In progress", &self.by_priority(in_progress));
        self.write_waves(&mut out);
        self.write_cycles(&mut out);
        self.write_list(&mut out, "Unlocked decisions", &self.by_priority(decisions));
        self.write_milestones(&mut out);
        out.join("\n")
    }

    /// The todo id whenever Mermaid can lex it, otherwise `N<index>`. The uppercase letter keeps
    /// a replacement from colliding with a todo id.
    fn mermaid_id(&self, index: usize) -> Cow<'a, str> {
        let id = self.id(index);
        if plain_mermaid_id(id) { Cow::Borrowed(id) } else { Cow::Owned(format!("N{index}")) }
    }

    fn mermaid_text(&self) -> String {
        let mut out = vec!["flowchart TD".to_owned()];
        for (class, style) in MERMAID_STYLES {
            out.push(format!("classDef {class} {style}"));
        }
        for index in self.ordered() {
            let meta = &self.node(index).meta;
            let label = mermaid_label(&format!("{}: {}", meta.id, meta.description));
            out.push(format!("{}[\"{label}\"]", self.mermaid_id(index)));
            for class in mermaid_classes(self.node(index)) {
                out.push(format!("class {} {class}", self.mermaid_id(index)));
            }
        }
        for index in self.ordered() {
            for &dependent in &self.node(index).dependents {
                if self.shown[dependent] {
                    out.push(format!(
                        "{} --> {}",
                        self.mermaid_id(index),
                        self.mermaid_id(dependent)
                    ));
                }
            }
        }
        if let Some(note) = hidden_note(self.hidden_nodes) {
            out.push(format!("%% {note}"));
        }
        out.join("\n")
    }

    /// Ready scope ids by type.
    fn ready_ids(&self) -> ByType<&'a str> {
        let mut ready = ByType::default();
        for index in self.in_scope().filter(|&node| self.node(node).ready) {
            ready.push(self.node(index).meta.ty, self.id(index));
        }
        ready
    }

    fn json(&self, diagnostics: &[Diagnostic]) -> JsonGraph<'a> {
        let node_json = |index: usize| {
            let node = self.node(index);
            let meta = &node.meta;
            JsonNode {
                id: meta.id.as_str(),
                description: meta.description.as_str(),
                ty: meta.ty.as_str(),
                status: meta.status.as_str(),
                priority: meta.priority.level(),
                tags: &meta.tags,
                assignee: meta.assignee.as_deref(),
                wave: node.wave,
                ready: node.ready,
                cyclic: node.cyclic,
                blocked_by: node.deps.iter().map(|&dep| self.id(dep)).collect(),
                dangling_deps: node.dangling.iter().map(String::as_str).collect(),
                cancelled_deps: node.cancelled.iter().map(String::as_str).collect(),
                direct_dependents: node
                    .dependents
                    .iter()
                    .filter(|&&dependent| dependent != index)
                    .count(),
                transitive_unblocks: node.transitive_unblocks,
            }
        };
        let edges = |index: usize| {
            self.node(index)
                .dependents
                .iter()
                .filter(|&&dependent| self.shown[dependent])
                .map(move |&dependent| JsonEdge {
                    dep: self.id(index),
                    dependent: self.id(dependent),
                })
        };
        JsonGraph {
            focus: self.focus.map(|node| self.id(node)),
            summary: self.summary(diagnostics),
            critical_path: self
                .critical_path
                .iter()
                .map(|&node| self.id(node))
                .collect(),
            in_progress: self
                .in_scope()
                .filter(|&node| self.node(node).meta.status == TodoStatus::InProgress)
                .map(|node| self.id(node))
                .collect(),
            waves: self
                .waves
                .iter()
                .map(|(wave, nodes)| JsonWave {
                    wave: *wave,
                    nodes: nodes.iter().map(|&node| self.id(node)).collect(),
                })
                .collect(),
            hidden_waves: self.hidden_waves,
            hidden_nodes: self.hidden_nodes,
            cycles: self
                .cycles()
                .map(|walk| walk.iter().map(String::as_str).collect())
                .collect(),
            nodes: self.rendered().map(node_json).collect(),
            edges: self.ordered().flat_map(edges).collect(),
            ready: self.ready_ids(),
        }
    }
}

/// Mermaid reads node ids as bare tokens: `--` opens an edge, and a keyword wins over the id
/// token even when the id continues as `keyword-…`. Checked against mermaid 10.9.8, 11.17.2 and
/// 12.3.0.
fn plain_mermaid_id(id: &str) -> bool {
    crate::model::validate_id(id).is_ok()
        && !id.contains("--")
        && !MERMAID_KEYWORDS.iter().any(|keyword| {
            id.strip_prefix(keyword)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('-'))
        })
}

/// The type class first, then the status class.
fn mermaid_classes(node: &Node) -> Vec<&'static str> {
    let mut classes = Vec::with_capacity(2);
    match node.meta.ty {
        TodoType::Decision => classes.push("decision"),
        TodoType::Milestone => classes.push("milestone"),
        TodoType::Task => {},
    }
    classes.push(if node.meta.status == TodoStatus::InProgress {
        "in_progress"
    } else if node.ready {
        "ready"
    } else {
        "blocked"
    });
    classes
}

/// Mermaid label text. Mermaid renders a quoted label as HTML, so markup has to arrive as
/// entities, and a raw quote would end the label. A `#\w+;` sequence is an entity reference
/// to Mermaid: its pre-parse encoding rewrites it into private-use sentinel characters, which
/// either leak into label data or render as the referenced character. Escaping the `#` of
/// such sequences keeps them literal; a plain `#12` needs no escaping. Matches the
/// `encodeEntities` regex of mermaid 10.9.8, 11.17.2 and 12.3.0.
fn mermaid_label(text: &str) -> String {
    let mut label = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(ch) = rest.chars().next() {
        match ch {
            '&' => label.push_str("&amp;"),
            '<' => label.push_str("&lt;"),
            '>' => label.push_str("&gt;"),
            '"' => label.push_str("&quot;"),
            '#' if is_mermaid_char_ref(rest) => label.push_str("&num;"),
            _ if ch.is_control() => label.push(' '),
            _ => label.push(ch),
        }
        rest = &rest[ch.len_utf8()..];
    }
    label
}

/// Whether `rest`, which starts with `#`, opens a `#\w+;` entity reference as scanned by
/// Mermaid's `encodeEntities`: one or more of `[A-Za-z0-9_]` followed by `;`.
fn is_mermaid_char_ref(rest: &str) -> bool {
    let mut word = 0;
    for ch in rest[1..].chars() {
        match ch {
            ';' => return word > 0,
            '0'..='9' | 'a'..='z' | 'A'..='Z' | '_' => word += 1,
            _ => return false,
        }
    }
    false
}

/// `text` with control characters replaced by spaces, so a node stays on one line.
fn single_line(text: &str) -> Cow<'_, str> {
    if !text.chars().any(char::is_control) {
        return Cow::Borrowed(text);
    }
    Cow::Owned(
        text.chars()
            .map(|ch| if ch.is_control() { ' ' } else { ch })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use std::{
        cell::RefCell,
        collections::{BTreeMap, BTreeSet},
    };

    use serde_json::json;

    use super::*;
    use crate::model::{Priority, Timestamp};

    fn ts(second: i64) -> Timestamp {
        Timestamp::from_second(second).expect("valid timestamp")
    }

    /// Open task created at the epoch that depends on `deps`.
    fn todo(id: &str, deps: &[&str]) -> TodoMeta {
        let mut meta = TodoMeta::new(id, format!("task {id}"), ts(0));
        meta.deps = deps.iter().map(ToString::to_string).collect();
        meta
    }

    /// Task created at `second`.
    fn created(id: &str, second: i64) -> TodoMeta {
        let mut meta = todo(id, &[]);
        meta.created_at = ts(second);
        meta
    }

    fn with_type(id: &str, deps: &[&str], ty: TodoType) -> TodoMeta {
        let mut meta = todo(id, deps);
        meta.ty = ty;
        meta
    }

    fn with_priority(mut meta: TodoMeta, priority: Priority) -> TodoMeta {
        meta.priority = priority;
        meta
    }

    fn with_status(mut meta: TodoMeta, status: TodoStatus) -> TodoMeta {
        meta.status = status;
        meta
    }

    /// The same todos with the ones in `done_ids` marked `done`.
    fn done(mut metas: Vec<TodoMeta>, done_ids: &[&str]) -> Vec<TodoMeta> {
        for meta in &mut metas {
            if done_ids.contains(&meta.id.as_str()) {
                meta.status = TodoStatus::Done;
            }
        }
        metas
    }

    fn ids(metas: &[TodoMeta]) -> Vec<&str> {
        metas.iter().map(|meta| meta.id.as_str()).collect()
    }

    fn refs<'a>(metas: &[&'a TodoMeta]) -> Vec<&'a str> {
        metas.iter().map(|meta| meta.id.as_str()).collect()
    }

    fn strs(items: &[String]) -> Vec<&str> {
        items.iter().map(String::as_str).collect()
    }

    /// Ids of an optional owned list.
    fn strs_in(list: Option<&[String]>) -> Option<Vec<&str>> {
        list.map(strs)
    }

    fn picked(candidates: &[Candidate]) -> Vec<&str> {
        candidates
            .iter()
            .map(|candidate| candidate.meta.id.as_str())
            .collect()
    }

    #[test]
    fn diamond_layers_waves_and_counts_distinct_transitive_dependents() {
        // d depends on b and c, which both depend on a. The repeated dependency is harmless.
        let metas = vec![
            todo("a", &[]),
            todo("b", &["a"]),
            todo("c", &["a"]),
            todo("d", &["b", "c", "b"]),
        ];
        let (dag, diagnostics) = Dag::build(metas);
        assert_eq!(diagnostics, []);
        assert_eq!(dag.ids().collect::<Vec<_>>(), ["a", "b", "c", "d"]);
        assert_eq!(dag.get("d").map(|meta| meta.id.as_str()), Some("d"));

        assert_eq!(dag.waves(), [vec!["a"], vec!["b", "c"], vec!["d"]]);
        // Two branches of equal length: the tie goes to the smaller id.
        assert_eq!(strs(dag.critical_path()), ["a", "b", "d"]);

        // Reachability counts nodes, not paths: a reaches b, c and d once each.
        let unblocks = |id: &str| dag.transitive_unblocks(id);
        assert_eq!(["a", "b", "c", "d"].map(unblocks), [
            Some(3),
            Some(1),
            Some(1),
            Some(0)
        ]);
        assert_eq!(unblocks("unknown"), None);
        assert_eq!(dag.direct_dependents("a"), Some(2));
        assert_eq!(
            strs_in(dag.dependents("a").as_deref()),
            Some(vec!["b", "c"])
        );
        assert_eq!(
            strs_in(dag.blocking_deps("d").as_deref()),
            Some(vec!["b", "c"])
        );
        assert_eq!(dag.wave("d"), Some(2));
        assert_eq!(refs(&dag.ready().tasks), ["a"]);
    }

    #[test]
    fn a_cycle_is_isolated_while_the_rest_keeps_its_waves() {
        // a -> b -> c -> a: each depends on the next. x waits on the cycle.
        let metas = vec![
            todo("a", &["b"]),
            todo("b", &["c"]),
            todo("c", &["a"]),
            todo("s", &[]),
            todo("x", &["a"]),
            todo("y", &["s"]),
        ];
        let (dag, diagnostics) = Dag::build(metas);

        assert_eq!(dag.cycles(), [vec!["a", "b", "c", "a"]]);
        assert_eq!(diagnostics, [Diagnostic {
            file: "a.md".to_owned(),
            severity: Severity::Error,
            code: DiagnosticCode::Cycle,
            message: "dependency cycle: a -> b -> c -> a".to_owned(),
            fix_hint: "Break the cycle by removing `b` from `deps` in `a.md`.".to_owned(),
        }]);
        assert_eq!(
            dag.ids()
                .filter(|&id| dag.is_cyclic(id))
                .collect::<Vec<_>>(),
            ["a", "b", "c"]
        );
        for id in ["a", "b", "c", "x"] {
            assert_eq!(dag.wave(id), None, "{id} has no wave");
        }
        // x is neither ready nor part of the cycle: it is blocked by it.
        assert!(!dag.is_ready("x") && !dag.is_cyclic("x"));
        assert_eq!(dag.waves(), [vec!["s"], vec!["y"]]);
        assert_eq!(picked(&dag.pick(10, RankMode::Priority, false)), ["s"]);

        // p -> q -> r -> p with the shortcut p -> r: one walk through all three members. A
        // dependency on itself is a cycle of its own.
        let (dag, diagnostics) = Dag::build(vec![
            todo("p", &["q", "r"]),
            todo("q", &["r"]),
            todo("r", &["p"]),
            todo("z", &["z"]),
        ]);
        assert_eq!(dag.cycles(), [vec!["p", "q", "r", "p"], vec!["z", "z"]]);
        assert_eq!(
            diagnostics
                .iter()
                .map(|diagnostic| diagnostic.file.as_str())
                .collect::<Vec<_>>(),
            ["p.md", "z.md"]
        );
        assert_eq!(diagnostics[1].message, "dependency cycle: z -> z");
        // A node that only depends on itself is isolated like any other cyclic node.
        assert_eq!(dag.wave("z"), None);
        assert!(!dag.is_ready("z") && dag.is_cyclic("z"));
        assert_eq!(dag.pick(10, RankMode::Priority, false), []);
        assert_eq!(dag.transitive_unblocks("z"), Some(0));

        // A member that no visited node depends on is attached through a dependent: c depends on
        // a, and b depends on a and c.
        let (dag, _) = Dag::build(vec![
            todo("a", &["b"]),
            todo("b", &["a", "c"]),
            todo("c", &["a"]),
        ]);
        assert_eq!(dag.cycles(), [vec!["a", "b", "c", "a", "b", "a"]]);
    }

    #[test]
    fn closed_and_missing_dependencies_are_reported_and_block_readiness() {
        let metas = vec![
            with_status(todo("a", &[]), TodoStatus::Done),
            with_status(todo("b", &[]), TodoStatus::Cancelled),
            todo("c", &["a"]),
            todo("d", &["b", "b"]),
            todo("e", &["ghost", "ghost"]),
        ];
        let (dag, diagnostics) = Dag::build(metas);

        // Done and cancelled todos are reduced to their ids.
        assert!(dag.get("a").is_none() && dag.get("b").is_none());
        assert_eq!(dag.ids().collect::<Vec<_>>(), ["c", "d", "e"]);
        assert_eq!(
            dag.done_ids()
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["a"]
        );
        assert!(dag.is_done("a") && dag.is_cancelled("b") && !dag.is_done("c"));

        // A done dependency satisfies; a cancelled or missing one keeps its node out of the ready
        // set even though no active dependency is left.
        assert!(dag.is_ready("c"));
        assert!(!dag.is_ready("d") && !dag.is_ready("e"));
        assert_eq!(dag.wave("d"), Some(0));
        assert_eq!(refs(&dag.ready().tasks), ["c"]);
        assert_eq!(picked(&dag.pick(10, RankMode::Priority, false)), ["c"]);

        // One diagnostic per distinct dependency, on the dependent's file.
        let found: Vec<(&str, Severity, DiagnosticCode, String)> = diagnostics
            .iter()
            .map(|diagnostic| {
                (
                    diagnostic.file.as_str(),
                    diagnostic.severity,
                    diagnostic.code,
                    diagnostic.message.clone(),
                )
            })
            .collect();
        assert_eq!(found, [
            (
                "d.md",
                Severity::Warning,
                DiagnosticCode::CancelledDep,
                "`d` depends on the cancelled todo `b`".to_owned()
            ),
            (
                "e.md",
                Severity::Error,
                DiagnosticCode::DanglingDep,
                "`e` depends on `ghost`, which is not a known todo".to_owned()
            ),
        ]);
        assert_eq!(
            diagnostics[0].fix_hint,
            "Remove `b` from `deps` in `d.md` or replace it with another todo."
        );
        assert_eq!(
            diagnostics[1].fix_hint,
            "Create `ghost.md` or remove `ghost` from `deps` in `e.md`."
        );

        // The partitioned constructor, and the last of equal ids winning in `build`.
        let (dag, diagnostics) =
            Dag::from_parts(vec![todo("c", &["a"])], ["a".to_owned()], ["b".to_owned()]);
        assert!(diagnostics.is_empty() && dag.is_ready("c") && dag.is_cancelled("b"));
        // Of equal ids the last one wins: only the second `a` waits for anything, and `c` is
        // not in this graph, so it is reported as dangling.
        let (_, diagnostics) = Dag::build(vec![todo("a", &[]), todo("a", &["c"])]);
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].code, DiagnosticCode::DanglingDep);
    }

    #[test]
    fn decisions_wait_for_a_human_and_milestones_for_wrap_up() {
        let metas = vec![
            todo("t1", &[]),
            todo("t2", &[]),
            with_type("decide", &[], TodoType::Decision),
            with_type("ship", &["t1", "t2"], TodoType::Milestone),
            with_type("approve", &["ship"], TodoType::Decision),
        ];
        let (dag, _) = Dag::build(metas.clone());

        // `ship` is not ready, so it is not picked even when asked for.
        let ready = dag.ready();
        assert_eq!(refs(&ready.tasks), ["t1", "t2"]);
        assert_eq!(refs(&ready.decisions), ["decide"]);
        assert_eq!(ready.milestones, [] as [&TodoMeta; 0]);
        assert_eq!(picked(&dag.pick(10, RankMode::Priority, true)), [
            "t1", "t2"
        ]);

        // One completion is not enough for the common dependent `ship`; both together are.
        let unlocked = dag.unlocked_by(&["t1"]);
        assert!(
            unlocked.tasks.is_empty()
                && unlocked.decisions.is_empty()
                && unlocked.milestones.is_empty()
        );
        let unlocked = dag.unlocked_by(&["t1", "t2", "t2", "unknown"]);
        assert_eq!(ids(&unlocked.milestones), ["ship"]);
        assert!(unlocked.tasks.is_empty() && unlocked.decisions.is_empty());

        // Once both are done, `decide` was ready all along and is not reported again. `ship` is
        // unlocked and pickable on request; a decision is never picked.
        let (dag, _) = Dag::build(done(metas, &["t1", "t2"]));
        let ready = dag.ready();
        assert_eq!(ready.tasks, [] as [&TodoMeta; 0]);
        assert_eq!(refs(&ready.decisions), ["decide"]);
        assert_eq!(refs(&ready.milestones), ["ship"]);
        assert_eq!(dag.pick(10, RankMode::Priority, false), []);
        assert_eq!(picked(&dag.pick(10, RankMode::Priority, true)), ["ship"]);

        let unlocked = dag.unlocked_by(&["ship"]);
        assert_eq!(ids(&unlocked.decisions), ["approve"]);
        assert_eq!(unlocked.milestones, []);
    }

    #[test]
    fn pick_breaks_ties_deterministically_in_both_rank_modes() {
        // x and y give a, f and e two transitive dependents; f1..f3 give c and d three. b has
        // the best priority and nothing behind it. w is claimed, so it is never ready.
        let mut metas = vec![
            todo("x", &["a", "f", "e"]),
            todo("y", &["a", "f", "e"]),
            todo("f1", &["c", "d"]),
            todo("f2", &["c", "d"]),
            todo("f3", &["c", "d"]),
            created("a", 180),
            created("f", 180),
            created("e", 120),
            created("d", 240),
            created("c", 300),
            created("b", 60),
            with_status(todo("w", &[]), TodoStatus::InProgress),
        ];
        for meta in &mut metas {
            match meta.id.as_str() {
                "b" => meta.priority = Priority::P1,
                "e" => meta.priority = Priority::P3,
                _ => {},
            }
        }
        let (dag, _) = Dag::build(metas);

        // Priority, then dependents, then creation time, then id: a and f tie everywhere but id.
        assert_eq!(picked(&dag.pick(10, RankMode::Priority, false)), [
            "b", "d", "c", "a", "f", "e"
        ]);
        // Dependents first: e drops below a and f on priority, b falls to the end.
        assert_eq!(picked(&dag.pick(10, RankMode::Dependents, false)), [
            "d", "c", "a", "f", "e", "b"
        ]);
        assert_eq!(picked(&dag.pick(2, RankMode::Dependents, false)), [
            "d", "c"
        ]);
        assert_eq!(dag.pick(0, RankMode::Priority, false), []);

        let candidates = dag.pick(3, RankMode::Dependents, false);
        assert_eq!(
            candidates
                .iter()
                .map(|candidate| candidate.transitive_unblocks)
                .collect::<Vec<_>>(),
            [3, 3, 2]
        );
        assert_eq!(candidates[0].meta.description, "task d");
    }

    #[test]
    fn would_create_cycle_walks_the_would_be_dependency_chain() {
        // b depends on a, c on b.
        let (dag, _) = Dag::build(vec![todo("a", &[]), todo("b", &["a"]), todo("c", &["b"])]);

        // A node that depends on itself.
        let path = dag.would_create_cycle("a", &["a"]);
        assert_eq!(strs_in(path.as_deref()), Some(vec!["a", "a"]));
        // An existing node that starts depending on one of its own dependents.
        let path = dag.would_create_cycle("a", &["c"]);
        assert_eq!(strs_in(path.as_deref()), Some(vec!["a", "c", "b", "a"]));
        // Only active dependencies close a loop; the first one that does is reported.
        let path = dag.would_create_cycle("a", &["unknown", "c"]);
        assert_eq!(strs_in(path.as_deref()), Some(vec!["a", "c", "b", "a"]));
        assert_eq!(dag.would_create_cycle("c", &["a", "unknown"]), None);
        assert_eq!(dag.would_create_cycle("a", &["unknown"]), None);
        // A new node nobody depends on.
        assert_eq!(dag.would_create_cycle("new", &["c"]), None);

        // A new node that an existing todo already waits for.
        let (dag, _) = Dag::build(vec![todo("a", &[]), todo("b", &["a", "new"])]);
        let path = dag.would_create_cycle("new", &["b"]);
        assert_eq!(strs_in(path.as_deref()), Some(vec!["new", "b", "new"]));

        // A done todo is outside the active graph: its new dependencies cannot close a loop,
        // not even through an active chain that still lists it in `deps`.
        let (dag, _) = Dag::build(vec![
            with_status(todo("a", &[]), TodoStatus::Done),
            todo("b", &["a"]),
            todo("c", &["b"]),
        ]);
        assert_eq!(dag.would_create_cycle("a", &["c"]), None);
        // A cancelled dependency target never participates either.
        let (dag, _) = Dag::build(vec![
            todo("a", &[]),
            with_status(todo("x", &["a"]), TodoStatus::Cancelled),
        ]);
        assert_eq!(dag.would_create_cycle("a", &["x"]), None);
    }

    #[test]
    fn focus_limits_every_view_to_the_related_nodes() {
        // a -> b -> c -> e, plus the unrelated u -> v and the done z.
        let metas = vec![
            todo("a", &[]),
            todo("b", &["a"]),
            todo("c", &["b"]),
            todo("e", &["c"]),
            todo("u", &[]),
            todo("v", &["u"]),
            with_status(todo("z", &[]), TodoStatus::Done),
        ];
        let (dag, _) = Dag::build(metas);

        let text = dag
            .render_wave(Some("c"), None, None, &[])
            .expect("c is active");
        assert_eq!(
            text,
            concat!(
                "# Summary\n",
                "focus: c | open: 4 | in_progress: 0 | done: 0 | cancelled: 0 | blocked or \
                 cyclic: 3 | diagnostics: 0\n",
                "# Critical path (4)\n",
                "a -> b -> c -> e\n",
                "# Waves (4)\n",
                "## Wave 0\n",
                "- [P2] a - task a\n",
                "## Wave 1\n",
                "- [P2] b - task b (blocked by: a)\n",
                "## Wave 2\n",
                "- [P2] c - task c (blocked by: b)\n",
                "## Wave 3\n",
                "- [P2] e - task e (blocked by: c)",
            )
        );

        let json = dag
            .render_json(Some("c"), None, None, &[])
            .expect("c is active");
        let node_ids: Vec<&str> = json["nodes"]
            .as_array()
            .expect("nodes is an array")
            .iter()
            .map(|node| node["id"].as_str().expect("id is a string"))
            .collect();
        assert_eq!(node_ids, ["a", "b", "c", "e"]);
        assert_eq!(json["focus"], "c");
        assert_eq!(json["summary"]["done"], 0);
        let mermaid = dag
            .render_mermaid(Some("c"), None, None)
            .expect("c is active");
        let edges: Vec<&str> = mermaid
            .lines()
            .filter(|line| line.contains("-->"))
            .collect();
        assert_eq!(edges, ["a --> b", "b --> c", "c --> e"]);

        // `max_waves` keeps the first layers and counts the hidden ones.
        let text = dag.render_wave(None, Some(1), None, &[]).expect("no focus");
        assert!(
            text.contains("# Waves (1 shown, 3 hidden)\n## Wave 0\n")
                && !text.contains("## Wave 1"),
            "{text}"
        );
        let text = dag.render_wave(None, Some(0), None, &[]).expect("no focus");
        assert!(
            text.ends_with("# Waves (0 shown, 4 hidden)\n- (none)"),
            "{text}"
        );
        let json = dag.render_json(None, Some(1), None, &[]).expect("no focus");
        assert_eq!(json["hidden_waves"], 3);
        assert_eq!(json["hidden_nodes"], 0);
        assert_eq!(json["waves"], json!([{"wave": 0, "nodes": ["a", "u"]}]));

        // Only an active node can be focused.
        assert!(dag.render_wave(Some("nope"), None, None, &[]).is_none());
        assert!(dag.render_mermaid(Some("z"), None, None).is_none());
        assert!(dag.render_json(Some("nope"), None, None, &[]).is_none());
    }

    #[test]
    fn max_nodes_renders_the_head_and_counts_the_rest() {
        // Waves [a1 a2 a3 d p], [b1 b2 b3], [c1], [m]; the cycle x -> y -> x holds z back.
        let metas = vec![
            todo("a1", &[]),
            todo("a2", &[]),
            todo("a3", &[]),
            with_type("d", &[], TodoType::Decision),
            with_status(todo("p", &[]), TodoStatus::InProgress),
            todo("b1", &["a1"]),
            todo("b2", &["a1"]),
            todo("b3", &["a1"]),
            todo("c1", &["b1", "b2", "b3"]),
            with_type("m", &["c1"], TodoType::Milestone),
            todo("x", &["y"]),
            todo("y", &["x"]),
            todo("z", &["x"]),
        ];
        let (dag, diagnostics) = Dag::build(metas);

        // The first six nodes in render order get their lines; counts, cycles, gates and the
        // critical path still cover the whole graph.
        let text = dag
            .render_wave(None, None, Some(6), &diagnostics)
            .expect("no focus");
        assert_eq!(
            text,
            concat!(
                "# Summary\n",
                "open: 12 | in_progress: 1 | done: 0 | cancelled: 0 | blocked or cyclic: 8 | \
                 diagnostics: 1\n",
                "# Critical path (4)\n",
                "a1 -> b1 -> c1 -> m\n",
                "# In progress (1)\n",
                "- [P2] p - task p (in_progress)\n",
                "# Waves (2)\n",
                "## Wave 0\n",
                "- [P2] a1 - task a1\n",
                "- [P2] a2 - task a2\n",
                "- [P2] a3 - task a3\n",
                "- [P2] d - task d\n",
                "- [P2] p - task p (in_progress)\n",
                "## Wave 1\n",
                "- [P2] b1 - task b1 (blocked by: a1)\n",
                "... and 7 more (`--full`)\n",
                "# Cycles (1)\n",
                "- x -> y -> x\n",
                "# Unlocked decisions (1)\n",
                "- [P2] d - task d\n",
                "# Milestones (1)\n",
                "- [P2] m - task m (blocked by: c1) (0/1 deps done)",
            )
        );

        let json = dag
            .render_json(None, None, Some(6), &diagnostics)
            .expect("no focus");
        assert_eq!(json["hidden_nodes"], 7);
        assert_eq!(json["hidden_waves"], 0);
        assert_eq!(json["in_progress"], json!(["p"]));
        assert_eq!(json["ready"]["decisions"], json!(["d"]));
        assert_eq!(json["nodes"].as_array().unwrap().len(), 6);
        assert_eq!(
            json["waves"],
            json!([
                {"wave": 0, "nodes": ["a1", "a2", "a3", "d", "p"]},
                {"wave": 1, "nodes": ["b1"]},
            ])
        );
        assert_eq!(json["edges"], json!([{"dep": "a1", "dependent": "b1"}]));
        let mermaid = dag.render_mermaid(None, None, Some(6)).expect("no focus");
        let edges: Vec<&str> = mermaid
            .lines()
            .filter(|line| line.contains("-->"))
            .collect();
        assert_eq!(edges, ["a1 --> b1"]);
        assert_eq!(
            mermaid.lines().last(),
            Some("%% ... and 7 more (`--full`)"),
            "{mermaid}"
        );

        // Without a limit nothing is hidden; both cuts count separately.
        let hidden = |max_waves, max_nodes| {
            let json = dag
                .render_json(None, max_waves, max_nodes, &diagnostics)
                .expect("no focus");
            let count = |key| json[key].as_u64().expect("a count");
            (count("hidden_waves"), count("hidden_nodes"))
        };
        // `max_waves` of 2 leaves the first two waves and the nodes without a wave: eleven nodes.
        assert_eq!(hidden(None, None), (0, 0));
        assert_eq!(hidden(Some(2), None), (2, 0));
        assert_eq!(hidden(None, Some(2)), (0, 11));
        assert_eq!(hidden(Some(2), Some(2)), (2, 9));

        // An empty graph is one summary line.
        let (empty, _) = Dag::build(Vec::new());
        assert_eq!(
            empty.render_wave(None, None, None, &[]).expect("no focus"),
            "# Summary\nopen: 0 | in_progress: 0 | done: 0 | cancelled: 0 | blocked or cyclic: 0 \
             | diagnostics: 0"
        );
    }

    #[test]
    fn wave_view_lists_what_a_planner_needs() {
        let mut parser = todo("parser", &[]);
        parser.status = TodoStatus::InProgress;
        parser.priority = Priority::P1;
        parser.tags = vec!["core".to_owned()];
        let mut engine = todo("dag", &["parser"]);
        engine.tags = vec!["core".to_owned()];
        let metas = vec![
            parser,
            engine,
            todo("model", &[]),
            with_priority(
                with_type("pick-yaml", &["model"], TodoType::Decision),
                Priority::P1,
            ),
            with_priority(todo("store", &["parser", "dag", "model"]), Priority::P0),
            with_priority(
                with_type("v1", &["store"], TodoType::Milestone),
                Priority::P0,
            ),
            todo("docs", &["ghost"]),
        ];
        let (dag, diagnostics) = Dag::build(metas.clone());
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(
            dag.render_wave(None, None, None, &diagnostics)
                .expect("no focus"),
            concat!(
                "# Summary\n",
                "open: 6 | in_progress: 1 | done: 0 | cancelled: 0 | blocked or cyclic: 5 | \
                 diagnostics: 1\n",
                "# Critical path (4)\n",
                "parser -> dag -> store -> v1\n",
                "# In progress (1)\n",
                "- [P1] parser - task parser (in_progress) (tags: core)\n",
                "# Waves (4)\n",
                "## Wave 0\n",
                "- [P2] docs - task docs (dangling: ghost)\n",
                "- [P2] model - task model\n",
                "- [P1] parser - task parser (in_progress) (tags: core)\n",
                "## Wave 1\n",
                "- [P2] dag - task dag (blocked by: parser) (tags: core)\n",
                "- [P1] pick-yaml - task pick-yaml (blocked by: model)\n",
                "## Wave 2\n",
                "- [P0] store - task store (blocked by: dag, model, parser)\n",
                "## Wave 3\n",
                "- [P0] v1 - task v1 (blocked by: store)\n",
                "# Milestones (1)\n",
                "- [P0] v1 - task v1 (blocked by: store) (0/1 deps done)",
            )
        );

        // Once `store` is done the milestone is ready in wave 0; the decision stays blocked.
        let (dag, diagnostics) = Dag::build(done(metas, &["store"]));
        let text = dag
            .render_wave(None, None, None, &diagnostics)
            .expect("no focus");
        assert!(
            text.contains("done: 1 | cancelled: 0 |")
                && text.contains("# Critical path (2)\nparser -> dag\n"),
            "{text}"
        );
        assert!(
            text.contains(concat!(
                "## Wave 0\n",
                "- [P2] docs - task docs (dangling: ghost)\n",
                "- [P2] model - task model\n",
                "- [P1] parser - task parser (in_progress) (tags: core)\n",
                "- [P0] v1 - task v1\n",
            )),
            "{text}"
        );
        assert!(
            text.contains("- [P0] v1 - task v1 (1/1 deps done, ready for wrap-up)"),
            "{text}"
        );
        assert_eq!(refs(&dag.ready().milestones), ["v1"]);

        // Cycles and the nodes behind them have their own sections.
        let (dag, diagnostics) = Dag::build(vec![
            todo("a", &["b"]),
            todo("b", &["a"]),
            todo("x", &["a"]),
            todo("free", &[]),
        ]);
        let text = dag
            .render_wave(None, None, None, &diagnostics)
            .expect("no focus");
        assert!(
            text.contains(concat!(
                "# Waves (1)\n",
                "## Wave 0\n",
                "- [P2] free - task free\n",
                "# Cycles (1)\n",
                "- a -> b -> a\n",
                "# Blocked by cycles (1)\n",
                "- [P2] x - task x (blocked by: a)",
            )),
            "{text}"
        );
        assert!(text.contains("blocked or cyclic: 3 |"), "{text}");
    }

    #[test]
    fn json_view_exposes_the_graph_structure() {
        let mut decide = with_type("decide", &["a"], TodoType::Decision);
        decide.tags = vec!["product".to_owned()];
        decide.assignee = Some("alice".to_owned());
        decide.priority = Priority::P0;
        let mut docs = todo("docs", &["ghost"]);
        docs.status = TodoStatus::InProgress;
        let metas = vec![
            todo("a", &[]),
            todo("b", &["a"]),
            todo("c", &["a"]),
            todo("d", &["b", "c"]),
            decide,
            docs,
            todo("loopy", &["loopy"]),
        ];
        let (dag, diagnostics) = Dag::build(metas);
        let json = dag
            .render_json(None, None, None, &diagnostics)
            .expect("no focus");

        assert_eq!(json["focus"], json!(null));
        assert_eq!(
            json["summary"],
            json!({
                "open": 6, "in_progress": 1, "done": 0, "cancelled": 0,
                "blocked_or_cyclic": 5, "diagnostics": 2,
            })
        );
        assert_eq!(
            json["waves"],
            json!([
                {"wave": 0, "nodes": ["a", "docs"]},
                {"wave": 1, "nodes": ["b", "c", "decide"]},
                {"wave": 2, "nodes": ["d"]},
            ])
        );
        assert_eq!(json["hidden_waves"], 0);
        assert_eq!(json["hidden_nodes"], 0);
        assert_eq!(json["critical_path"], json!(["a", "b", "d"]));
        assert_eq!(json["in_progress"], json!(["docs"]));
        assert_eq!(json["cycles"], json!([["loopy", "loopy"]]));
        assert_eq!(
            json["ready"],
            json!({"tasks": ["a"], "decisions": [], "milestones": []})
        );
        assert_eq!(
            json["edges"],
            json!([
                {"dep": "a", "dependent": "b"},
                {"dep": "a", "dependent": "c"},
                {"dep": "a", "dependent": "decide"},
                {"dep": "b", "dependent": "d"},
                {"dep": "c", "dependent": "d"},
                // A self-dependency is an edge like any other.
                {"dep": "loopy", "dependent": "loopy"},
            ])
        );

        let nodes: BTreeMap<&str, &serde_json::Value> = json["nodes"]
            .as_array()
            .expect("nodes is an array")
            .iter()
            .map(|node| (node["id"].as_str().expect("id is a string"), node))
            .collect();
        assert_eq!(
            nodes["a"],
            &json!({
                "id": "a",
                "description": "task a",
                "type": "task",
                "status": "open",
                "priority": 2,
                "tags": [],
                "assignee": null,
                "wave": 0,
                "ready": true,
                "cyclic": false,
                "blocked_by": [],
                "dangling_deps": [],
                "cancelled_deps": [],
                "direct_dependents": 3,
                "transitive_unblocks": 4,
            })
        );
        assert_eq!(nodes["decide"]["type"], "decision");
        assert_eq!(nodes["decide"]["priority"], 0);
        assert_eq!(nodes["decide"]["assignee"], "alice");
        assert_eq!(nodes["docs"]["dangling_deps"], json!(["ghost"]));
        assert_eq!(nodes["docs"]["ready"], false);
        assert_eq!(nodes["loopy"]["wave"], json!(null));
        assert_eq!(nodes["loopy"]["cyclic"], true);
        // It blocks itself, but it is not one of its own dependents.
        assert_eq!(nodes["loopy"]["blocked_by"], json!(["loopy"]));
        assert_eq!(nodes["loopy"]["direct_dependents"], 0);
        assert_eq!(nodes["loopy"]["transitive_unblocks"], 0);
        assert_eq!(nodes["d"]["blocked_by"], json!(["b", "c"]));
    }

    #[test]
    fn mermaid_uses_bare_ids_and_replaces_the_ones_mermaid_cannot_lex() {
        let mut quoted = todo("a-b", &[]);
        quoted.description = "say \"hi\" <b> & more\nsecond line".to_owned();
        quoted.status = TodoStatus::InProgress;
        let metas = vec![
            quoted,
            with_type("c_d", &["a-b"], TodoType::Milestone),
            todo("e--f", &["c_d"]),
            todo("graph", &["e--f"]),
            todo("free", &[]),
            todo("loop", &["loop"]),
        ];
        let (dag, _) = Dag::build(metas);
        assert_eq!(
            dag.render_mermaid(None, None, None).expect("no focus"),
            concat!(
                "flowchart TD\n",
                "classDef decision fill:#fff2cc,stroke:#d6b656,stroke-width:3px\n",
                "classDef milestone fill:#e1d5e7,stroke:#9673a6,stroke-width:3px\n",
                "classDef in_progress fill:#dae8fc,stroke:#6c8ebf\n",
                "classDef ready fill:#d5e8d4,stroke:#82b366\n",
                "classDef blocked fill:#f5f5f5,stroke:#999999\n",
                "a-b[\"a-b: say &quot;hi&quot; &lt;b&gt; &amp; more second line\"]\n",
                "class a-b in_progress\n",
                "free[\"free: task free\"]\n",
                "class free ready\n",
                "c_d[\"c_d: task c_d\"]\n",
                "class c_d milestone\n",
                "class c_d blocked\n",
                "N2[\"e--f: task e--f\"]\n",
                "class N2 blocked\n",
                "N4[\"graph: task graph\"]\n",
                "class N4 blocked\n",
                "loop[\"loop: task loop\"]\n",
                "class loop blocked\n",
                "a-b --> c_d\n",
                "c_d --> N2\n",
                "N2 --> N4\n",
                "loop --> loop",
            )
        );
    }

    #[test]
    fn mermaid_label_escapes_char_ref_sequences() {
        assert_eq!(
            mermaid_label("fix #12 and #quot; refs #9829; #a_b; #π; #; #x"),
            "fix #12 and &num;quot; refs &num;9829; &num;a_b; #π; #; #x"
        );
    }

    /// Deterministic xorshift generator: a seed always draws the same sequence.
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            x
        }

        /// A number in `0..bound`. Evenly spread enough for tests.
        fn below(&mut self, bound: usize) -> usize {
            let bound = u64::try_from(bound).expect("fits");
            usize::try_from(self.next() % bound).expect("fits")
        }

        fn chance(&mut self, percent: usize) -> bool {
            self.below(100) < percent
        }
    }

    /// A small workspace with dangling, repeated, cyclic and satisfied dependencies.
    fn random_graph(seed: u64) -> Vec<TodoMeta> {
        let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
        let ids: Vec<String> = (0..=rng.below(9))
            .map(|index| format!("n{index}"))
            .collect();
        let mut metas = Vec::new();
        for id in &ids {
            let mut meta = TodoMeta::new(id.clone(), format!("task {id}"), ts(0));
            for other in ids.iter().map(String::as_str).chain(["ghost"]) {
                let times = usize::from(rng.chance(18)) + usize::from(rng.chance(4));
                for _ in 0..times {
                    meta.deps.push(other.to_owned());
                }
            }
            meta.status = match rng.below(100) {
                0..=64 => TodoStatus::Open,
                65..=79 => TodoStatus::InProgress,
                80..=89 => TodoStatus::Done,
                _ => TodoStatus::Cancelled,
            };
            meta.ty = match rng.below(100) {
                0..=79 => TodoType::Task,
                80..=89 => TodoType::Decision,
                _ => TodoType::Milestone,
            };
            meta.priority = Priority::ALL[rng.below(4)];
            meta.created_at = Timestamp::from_second(i64::try_from(rng.below(40)).expect("fits"))
                .expect("valid timestamp");
            metas.push(meta);
        }
        metas
    }

    /// Reference answers computed from the frontmatter alone, by plain depth-first searches.
    struct Oracle {
        metas: Vec<TodoMeta>,
        waves: RefCell<BTreeMap<String, Option<usize>>>,
    }

    impl Oracle {
        fn new(metas: Vec<TodoMeta>) -> Self {
            Self {
                metas,
                waves: RefCell::new(BTreeMap::new()),
            }
        }

        fn find(&self, id: &str) -> Option<&TodoMeta> {
            self.metas.iter().find(|meta| meta.id == id)
        }

        fn is_active(&self, id: &str) -> bool {
            self.find(id).is_some_and(|meta| {
                !matches!(meta.status, TodoStatus::Done | TodoStatus::Cancelled)
            })
        }

        fn is_done(&self, id: &str) -> bool {
            self.find(id)
                .is_some_and(|meta| meta.status == TodoStatus::Done)
        }

        /// Distinct active dependencies, sorted.
        fn active_deps(&self, id: &str) -> Vec<String> {
            let mut deps: Vec<String> = self.find(id).map_or_else(Vec::new, |meta| {
                meta.deps
                    .iter()
                    .filter(|dep| self.is_active(dep))
                    .cloned()
                    .collect()
            });
            deps.sort_unstable();
            deps.dedup();
            deps
        }

        /// `open`, with every dependency `done`.
        fn ready(&self, id: &str) -> bool {
            self.find(id).is_some_and(|meta| {
                meta.status == TodoStatus::Open && meta.deps.iter().all(|dep| self.is_done(dep))
            })
        }

        /// Whether `id` reaches itself by following dependencies.
        fn on_cycle(&self, id: &str) -> bool {
            let mut seen = vec![id.to_owned()];
            let mut stack = self.active_deps(id);
            while let Some(node) = stack.pop() {
                if node == id {
                    return true;
                }
                if !seen.contains(&node) {
                    seen.push(node.clone());
                    stack.extend(self.active_deps(&node));
                }
            }
            false
        }

        /// One past the deepest wave of the active dependencies, or `None` behind a cycle.
        fn wave(&self, id: &str) -> Option<usize> {
            if let Some(wave) = self.waves.borrow().get(id) {
                return *wave;
            }
            let wave = if self.on_cycle(id) {
                None
            } else {
                self.active_deps(id)
                    .into_iter()
                    .try_fold(0, |deepest, dep| {
                        self.wave(&dep).map(|wave| deepest.max(wave + 1))
                    })
            };
            self.waves.borrow_mut().insert(id.to_owned(), wave);
            wave
        }

        /// Nodes on the longest dependency chain that ends at `id`.
        fn depth(&self, id: &str) -> usize {
            if self.wave(id).is_none() {
                return 0;
            }
            1 + self
                .active_deps(id)
                .into_iter()
                .map(|dep| self.depth(&dep))
                .max()
                .unwrap_or(0)
        }

        /// Active nodes that transitively depend on `id`.
        fn unblocks(&self, id: &str) -> usize {
            let mut seen: Vec<String> = Vec::new();
            let mut stack = vec![id.to_owned()];
            while let Some(node) = stack.pop() {
                let dependents = self
                    .metas
                    .iter()
                    .filter(|meta| self.is_active(&meta.id) && meta.deps.contains(&node));
                for meta in dependents {
                    if meta.id != id && !seen.contains(&meta.id) {
                        seen.push(meta.id.clone());
                        stack.push(meta.id.clone());
                    }
                }
            }
            seen.len()
        }
    }

    #[test]
    fn random_graphs_agree_with_reference_searches() {
        for seed in 1..=400u64 {
            let metas = random_graph(seed);
            let (dag, _) = Dag::build(metas.clone());
            let oracle = Oracle::new(metas.clone());
            let active: Vec<String> = metas
                .iter()
                .filter(|meta| oracle.is_active(&meta.id))
                .map(|meta| meta.id.clone())
                .collect();
            let context = format!("seed {seed}");

            for id in &active {
                assert_eq!(
                    dag.is_cyclic(id),
                    oracle.on_cycle(id),
                    "cyclic {id}, {context}"
                );
                assert_eq!(dag.wave(id), oracle.wave(id), "wave {id}, {context}");
                assert_eq!(dag.is_ready(id), oracle.ready(id), "ready {id}, {context}");
                assert_eq!(
                    dag.transitive_unblocks(id),
                    Some(oracle.unblocks(id)),
                    "unblocks {id}, {context}"
                );
                assert_eq!(
                    strs_in(dag.blocking_deps(id).as_deref()),
                    Some(strs(&oracle.active_deps(id))),
                    "dependencies {id}, {context}"
                );
            }

            // Every cyclic node is on exactly one closed walk of real dependencies that starts
            // at its smallest member.
            let mut cyclic: BTreeSet<String> = BTreeSet::new();
            for walk in dag.cycles() {
                let walk = strs(walk);
                let (first, last) = (walk[0], walk[walk.len() - 1]);
                assert_eq!(first, last, "closed walk, {context}");
                assert_eq!(
                    first,
                    walk.iter().min().copied().expect("non-empty"),
                    "starts at the smallest id, {context}"
                );
                for pair in walk.windows(2) {
                    assert!(
                        oracle
                            .find(pair[0])
                            .is_some_and(|meta| meta.deps.iter().any(|dep| dep == pair[1])),
                        "{pair:?} is a dependency, {context}"
                    );
                }
                cyclic.extend(walk[..walk.len() - 1].iter().map(ToString::to_string));
            }
            let expected: BTreeSet<String> = active
                .iter()
                .filter(|id| oracle.on_cycle(id))
                .cloned()
                .collect();
            assert_eq!(cyclic, expected, "cyclic nodes, {context}");

            // The critical path is a longest chain whose ties go to the smallest id.
            let path = strs(dag.critical_path());
            let longest = active.iter().map(|id| oracle.depth(id)).max().unwrap_or(0);
            assert_eq!(path.len(), longest, "critical path length, {context}");
            for pair in path.windows(2) {
                let one_below = oracle.depth(pair[1]) - 1;
                let deps = oracle.active_deps(pair[1]);
                let deepest: Vec<&str> = deps
                    .iter()
                    .map(String::as_str)
                    .filter(|dep| oracle.depth(dep) == one_below)
                    .collect();
                assert_eq!(
                    pair[0],
                    deepest
                        .iter()
                        .min()
                        .copied()
                        .expect("a dependency is one below"),
                    "critical path hop {pair:?}, {context}"
                );
            }
            if let Some(last) = path.last() {
                let deepest: Vec<&str> = active
                    .iter()
                    .map(String::as_str)
                    .filter(|id| oracle.depth(id) == longest)
                    .collect();
                assert_eq!(
                    Some(*last),
                    deepest.iter().min().copied(),
                    "critical path end, {context}"
                );
            }

            // Both rank modes.
            let ranked = |rank: RankMode| {
                let mut expected: Vec<&TodoMeta> = metas
                    .iter()
                    .filter(|meta| oracle.ready(&meta.id) && meta.ty != TodoType::Decision)
                    .collect();
                expected.sort_by(|&a, &b| {
                    let (unblocks_a, unblocks_b) = (oracle.unblocks(&a.id), oracle.unblocks(&b.id));
                    let (first, second) = match rank {
                        RankMode::Priority => (
                            a.priority.cmp(&b.priority),
                            unblocks_a.cmp(&unblocks_b).reverse(),
                        ),
                        RankMode::Dependents => (
                            unblocks_a.cmp(&unblocks_b).reverse(),
                            a.priority.cmp(&b.priority),
                        ),
                    };
                    first
                        .then(second)
                        .then_with(|| a.created_at.cmp(&b.created_at))
                        .then_with(|| a.id.cmp(&b.id))
                });
                expected
                    .iter()
                    .map(|meta| meta.id.clone())
                    .collect::<Vec<String>>()
            };
            assert_eq!(
                picked(&dag.pick(usize::MAX, RankMode::Priority, true)),
                ranked(RankMode::Priority),
                "pick by priority, {context}"
            );
            assert_eq!(
                picked(&dag.pick(usize::MAX, RankMode::Dependents, true)),
                ranked(RankMode::Dependents),
                "pick by dependents, {context}"
            );

            // Completing every third active todo unlocks what becomes ready and was not before.
            let completing: Vec<&str> = active.iter().step_by(3).map(String::as_str).collect();
            let after = Oracle::new(done(metas.clone(), &completing));
            let mut expected = ByType::default();
            for meta in metas.iter().filter(|meta| {
                after.ready(&meta.id)
                    && !oracle.ready(&meta.id)
                    && !completing.contains(&meta.id.as_str())
            }) {
                expected.push(meta.ty, meta.id.clone());
            }
            let unlocked = dag.unlocked_by(&completing);
            assert_eq!(
                (
                    ids(&unlocked.tasks),
                    ids(&unlocked.decisions),
                    ids(&unlocked.milestones)
                ),
                (
                    strs(&expected.tasks),
                    strs(&expected.decisions),
                    strs(&expected.milestones)
                ),
                "unlocked, {context}"
            );

            // A write is rejected exactly when the node sits on a cycle afterwards.
            let mut rng = Rng(seed.wrapping_mul(0xd1b5_4a32_d192_ed03) | 1);
            let id = if active.is_empty() || rng.chance(20) {
                "new".to_owned()
            } else {
                active[rng.below(active.len())].clone()
            };
            let new_deps: Vec<String> = metas
                .iter()
                .map(|meta| meta.id.clone())
                .chain(["ghost".to_owned()])
                .filter(|_| rng.chance(30))
                .collect();
            let mut modified = metas.clone();
            if let Some(meta) = modified.iter_mut().find(|meta| meta.id == id) {
                meta.deps = new_deps.clone();
            } else {
                let mut meta = todo(&id, &[]);
                meta.deps = new_deps.clone();
                modified.push(meta);
            }
            let after = Oracle::new(modified);
            let cycle = dag.would_create_cycle(&id, &new_deps);
            assert_eq!(
                cycle.is_some(),
                after.on_cycle(&id),
                "would_create_cycle {id} {new_deps:?}, {context}"
            );
            if let Some(cycle) = cycle {
                let path = strs(&cycle);
                let (first, last) = (path[0], path[path.len() - 1]);
                assert_eq!((first, last), (id.as_str(), id.as_str()), "{context}");
                assert!(
                    new_deps.iter().any(|dep| *dep == path[1]),
                    "the first hop is a new dependency, {context}"
                );
                for pair in path[1..].windows(2) {
                    assert!(
                        after
                            .find(pair[0])
                            .is_some_and(|meta| meta.deps.iter().any(|dep| dep == pair[1])),
                        "hop {pair:?}, {context}"
                    );
                }
                let middle = &path[1..path.len() - 1];
                let mut unique = middle.to_vec();
                unique.sort_unstable();
                unique.dedup();
                assert_eq!(
                    unique.len(),
                    middle.len(),
                    "a node is visited once, {context}"
                );
            }
        }
    }
}
