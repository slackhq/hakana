//! The graph of a whole program in the form that the search reads: each node has a number, and
//! the edges of a node are next to each other.
//!
//! The search keeps the first path to each state. If two paths have one length, the order of the
//! sources, of the edges of a node and of the calls of a function decides which one that is. So
//! each of these has an order by names (`stable_order`), which is the same on each run. The
//! numbers of the nodes and the order in which the files are done can change from run to run, and
//! nothing here may depend on them.

use super::workers::Workers;
use hakana_code_info::code_location::FilePath;
use hakana_code_info::data_flow::node::{DataFlowNode, DataFlowNodeId, DataFlowNodeKind};
use hakana_code_info::data_flow::path::{DataFlowPath, PathKind};
use hakana_code_info::data_flow::program_graph::{GraphPart, ProgramGraph};
use hakana_code_info::data_flow::stable_order::{id_key, path_key};
use hakana_code_info::taint::{SinkType, get_sinks_for_sources};
use hakana_str::Interner;
use rustc_hash::{FxHashMap, FxHashSet, FxHasher};
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicU8, AtomicU32, Ordering};

/// No node: the end of a list.
pub(super) const NONE: u32 = u32::MAX;
/// The distance of a node from which no path reaches a sink.
pub(super) const UNREACHED: u8 = u8::MAX;

/// The node numbers are given out in this many independent ranges.
const SHARDS: usize = 256;
/// The edges are kept in blocks, each with those of `1 << BLOCK_BITS` nodes.
const BLOCK_BITS: u32 = 16;

/// What the search does with the kind of an edge, so that it need not read the kind of each.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Step {
    /// No rule looks at this kind.
    Plain,
    /// No path takes this edge.
    Aggregate,
    /// The program has no node for the end of the edge: a fault of the code that made the graph.
    NoNode,
    ArrayFetch,
    PropertyFetch,
    RemoveDictKey,
    ScalarTypeGuard,
    RefineSymbol,
    MethodReturn,
    ResourceContent,
    ReadResource,
    StringTransform,
    /// String composition and URI suffixes.
    Composition,
    Serialize,
    Encode,
}

#[derive(Clone, Copy)]
pub(super) struct Edge<'g> {
    pub path: &'g DataFlowPath,
    pub to: u32,
    pub step: Step,
    /// The kind is part of the state of a path (`is_in_state`).
    pub is_in_state: bool,
    pub is_to_sink: bool,
    /// See `distances_to_sinks`. 0 if the graph has all edges.
    pub distance: u8,
    /// The path adds, removes or transforms taints.
    pub changes_taints: bool,
}

pub(super) struct SearchGraph<'g> {
    /// For each number, the node: its vertex if it has one, or else its sink. `None` for a source,
    /// and for a number that only stands for its specialized nodes.
    nodes: Vec<Option<&'g DataFlowNode>>,
    /// By their ids.
    pub sources: Vec<(u32, &'g DataFlowNode)>,
    sinks: FxHashMap<u32, &'g DataFlowNode>,
    /// For a node in the context of one call (specialized), the number of the node without the
    /// call. For each other node, its own number.
    general: Vec<u32>,
    /// The nodes in the context of a call, by the number of the general node (`calls_shard`).
    calls: Vec<FxHashMap<u32, Calls>>,
    /// For each file of a call, its position in the order of their names.
    file_positions: FxHashMap<FilePath, u32>,
    blocks: Vec<Block<'g>>,
    /// For each general node, see `distances_to_sinks`. `None` if the graph has all edges.
    distances: Option<Vec<u8>>,
}

/// A call: the position of its file in the order of their names, and its offset in the file.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub(super) struct Call(pub u32, pub u32);

/// The nodes of one general node in the context of each call.
#[derive(Default)]
struct Calls {
    /// The program has a vertex for the node in the context of a call.
    has_specializations: bool,
    /// Those with edges, by call.
    nodes: Vec<CallNode>,
}

struct CallNode {
    call: Call,
    node: u32,
    /// The node was added as a vertex in the context of a call.
    is_specialized: bool,
}

struct Block<'g> {
    /// For each node of the block and one more, the position of its first edge.
    starts: Vec<u32>,
    /// The edges of a node have the order of the ids of their ends.
    edges: Vec<Edge<'g>>,
    /// The sink kinds that an edge of the program can add to a path, also one that is not here.
    added_sinks: FxHashSet<SinkType>,
}

/// An id, or the id without its call.
#[derive(Clone, Copy)]
enum IdRef<'g> {
    Id(&'g DataFlowNodeId),
    General(&'g DataFlowNodeId),
}

impl IdRef<'_> {
    fn hash(self) -> u64 {
        let mut hasher = FxHasher::default();
        match self {
            IdRef::Id(id) => id.hash(&mut hasher),
            IdRef::General(id) => id.unspecialize().0.hash(&mut hasher),
        }
        // `shard_of` and `mentions` read the high bits. On a target with 32 bits, an Fx hash has
        // none: this product fills them.
        hasher.finish().wrapping_mul(0x9e37_79b9_7f4a_7c15)
    }

    fn is_same(self, other: IdRef) -> bool {
        match (self, other) {
            (IdRef::Id(a), IdRef::Id(b)) => a == b,
            (IdRef::General(a), IdRef::Id(b)) | (IdRef::Id(b), IdRef::General(a)) => {
                a.unspecialize().0 == *b
            }
            (IdRef::General(a), IdRef::General(b)) => a.unspecialize().0 == b.unspecialize().0,
        }
    }
}

/// A place in the program that names a node.
struct Mention<'g> {
    hash: u32,
    id: IdRef<'g>,
    node: Option<&'g DataFlowNode>,
}

/// The numbers of one shard.
struct Shard<'g> {
    ids: Vec<(u32, IdRef<'g>)>,
    nodes: Vec<Option<&'g DataFlowNode>>,
    sources: Vec<(u32, &'g DataFlowNode)>,
    sinks: Vec<(u32, &'g DataFlowNode)>,
    /// For each list of mentions, the number of each mention.
    numbers: Vec<Vec<u32>>,
}

struct RawEdge<'g> {
    from: u32,
    to: u32,
    path: &'g DataFlowPath,
}

impl<'g> SearchGraph<'g> {
    /// With `to_sinks`, the graph has only the edges to nodes that reach a sink.
    pub fn new(
        program: &'g ProgramGraph,
        to_sinks: bool,
        interner: &Interner,
        workers: &Workers,
    ) -> Self {
        // Two functions can declare one node in different ways. The last one counts, in the order
        // of the file names. (A stable sort: the functions of a file keep their order.)
        let mut parts: Vec<&GraphPart> = program.parts.iter().collect();
        parts.sort_by_key(|part| interner.lookup(&part.file_path.0));
        let tasks = split_parts(&parts, workers.count() * 16);

        // Give each id a number.
        let mentions = workers.map(tasks.clone(), |_, parts| mentions(parts));
        let shards: Vec<Vec<Vec<Mention>>> = transpose(mentions);
        let mut shards = workers.map(shards, |_, lists| Shard::new(lists));
        let mut first_numbers = Vec::with_capacity(SHARDS);
        let mut count = 0usize;
        for shard in &shards {
            first_numbers.push(count as u32);
            count += shard.ids.len();
        }
        assert!(
            count < NONE as usize,
            "too many nodes in the data-flow graph"
        );

        let mut nodes = Vec::with_capacity(count);
        let mut sources = vec![];
        let mut sinks = FxHashMap::default();
        for (shard, first) in shards.iter_mut().zip(&first_numbers) {
            nodes.append(&mut shard.nodes);
            sources.extend(
                shard
                    .sources
                    .iter()
                    .map(|(number, node)| (first + number, *node)),
            );
            sinks.extend(
                shard
                    .sinks
                    .iter()
                    .map(|(number, node)| (first + number, *node)),
            );
        }

        sources.sort_by_cached_key(|(_, source)| id_key(&source.id, interner));

        let call_files = workers.map(tasks.clone(), |_, parts| files_of_calls(parts));
        let call_files: FxHashSet<FilePath> = call_files.into_iter().flatten().collect();
        let mut call_files: Vec<_> = call_files.into_iter().collect();
        call_files.sort_by_key(|file| interner.lookup(&file.0));
        let positions = call_files.iter().enumerate();
        let file_positions: FxHashMap<_, _> = positions
            .map(|(position, file)| (*file, position as u32))
            .collect();

        // Read each edge with the numbers of its ends.
        let general: Vec<AtomicU32> = (0..count as u32).map(AtomicU32::new).collect();
        let read = workers.map(tasks, |task, parts| {
            read_task(
                parts,
                task,
                &shards,
                &first_numbers,
                &general,
                &file_positions,
            )
        });
        drop(shards);
        let general: Vec<u32> = general.into_iter().map(AtomicU32::into_inner).collect();
        let (calls, edges): (Vec<_>, Vec<_>) = read.into_iter().unzip();

        let distances =
            to_sinks.then(|| distances_to_sinks(&edges, &general, sinks.keys().copied(), workers));
        let blocks = workers.map(transpose(edges), |block, lists| {
            Block::new(
                block,
                lists,
                &nodes,
                &sinks,
                &general,
                distances.as_deref(),
                interner,
            )
        });
        let mut graph = Self {
            nodes,
            sources,
            sinks,
            general,
            calls: vec![],
            file_positions,
            blocks,
            distances,
        };
        graph.calls = workers.map(transpose(calls), |_, lists: Vec<Vec<TaskCall>>| {
            let mut calls: FxHashMap<u32, Calls> = FxHashMap::default();
            for (general, node) in lists.into_iter().flatten() {
                let calls = calls.entry(general).or_default();
                calls.has_specializations |= node.is_specialized;
                if !graph.edges(node.node).is_empty() {
                    calls.nodes.push(node);
                }
            }
            for calls in calls.values_mut() {
                // Two functions can have the same node: one of them as a vertex is enough.
                calls
                    .nodes
                    .sort_unstable_by_key(|node| (node.call, node.node, !node.is_specialized));
                calls.nodes.dedup_by_key(|node| node.node);
            }
            calls
        });
        graph
    }

    pub fn node(&self, number: u32) -> Option<&'g DataFlowNode> {
        self.nodes[number as usize]
    }

    pub fn sink(&self, number: u32) -> Option<&'g DataFlowNode> {
        self.sinks.get(&number).copied()
    }

    pub fn general(&self, number: u32) -> u32 {
        self.general[number as usize]
    }

    /// Whether a path from this node can reach a sink. True for each node if the graph has all
    /// edges.
    pub fn reaches_sink(&self, number: u32) -> bool {
        self.distances
            .as_ref()
            .is_none_or(|distances| distances[self.general(number) as usize] != UNREACHED)
    }

    pub fn edges(&self, number: u32) -> &[Edge<'g>] {
        let block = &self.blocks[(number >> BLOCK_BITS) as usize];
        let index = (number & ((1 << BLOCK_BITS) - 1)) as usize;
        &block.edges[block.starts[index] as usize..block.starts[index + 1] as usize]
    }

    /// The call in whose context this node is.
    pub fn call(&self, id: &DataFlowNodeId) -> Call {
        let (_, (file, offset)) = id.unspecialize();
        Call(self.file_positions[&file], offset)
    }

    fn calls(&self, general: u32) -> Option<&Calls> {
        self.calls.get(calls_shard(general))?.get(&general)
    }

    /// Whether the program has a vertex for this node in the context of a call.
    pub fn has_specializations(&self, general: u32) -> bool {
        self.calls(general)
            .is_some_and(|calls| calls.has_specializations)
    }

    /// The vertices with edges of this node in the context of each call.
    pub fn specializations(&self, general: u32) -> impl Iterator<Item = u32> {
        self.calls(general)
            .into_iter()
            .flat_map(|calls| &calls.nodes)
            .filter(|node| node.is_specialized)
            .map(|node| node.node)
    }

    /// The node in the context of this call, if it has edges.
    pub fn in_call(&self, general: u32, call: Call, must_be_specialized: bool) -> Option<u32> {
        let nodes = &self.calls(general)?.nodes;
        let index = nodes.binary_search_by_key(&call, |node| node.call).ok()?;
        (nodes[index].is_specialized || !must_be_specialized).then_some(nodes[index].node)
    }

    pub fn all_edges(&self) -> impl Iterator<Item = &Edge<'g>> {
        self.blocks.iter().flat_map(|block| &block.edges)
    }

    /// The sink kinds that an edge of the program can add to a path.
    pub fn added_sinks(&self) -> impl Iterator<Item = &SinkType> {
        self.blocks.iter().flat_map(|block| &block.added_sinks)
    }

    pub fn all_sinks(&self) -> impl Iterator<Item = &'g DataFlowNode> {
        self.sinks.values().copied()
    }

    pub fn all_nodes(&self) -> &[Option<&'g DataFlowNode>] {
        &self.nodes
    }
}

/// The parts in about `count` runs with about the same number of nodes and edges.
fn split_parts<'a, 'g>(parts: &'a [&'g GraphPart], count: usize) -> Vec<&'a [&'g GraphPart]> {
    let size = |part: &GraphPart| part.nodes.len() + part.outer_ids.len() + part.edges.len();
    let limit = parts.iter().copied().map(size).sum::<usize>() / count + 1;
    let mut runs = vec![];
    let mut first = 0;
    let mut run_size = 0;
    for (index, part) in parts.iter().enumerate() {
        run_size += size(part);
        if run_size >= limit {
            runs.push(&parts[first..=index]);
            first = index + 1;
            run_size = 0;
        }
    }
    if first < parts.len() {
        runs.push(&parts[first..]);
    }
    runs
}

/// From a list for each task and shard to a list for each shard and task.
fn transpose<T>(lists: Vec<Vec<Vec<T>>>) -> Vec<Vec<Vec<T>>> {
    let mut result: Vec<Vec<Vec<T>>> = vec![];
    for (task, lists) in lists.into_iter().enumerate() {
        for (shard, list) in lists.into_iter().enumerate() {
            if task == 0 {
                result.push(vec![]);
            }
            result[shard].push(list);
        }
    }
    result
}

fn is_in_call(id: &DataFlowNodeId) -> bool {
    matches!(
        id,
        DataFlowNodeId::SpecializedCallTo(..)
            | DataFlowNodeId::SpecializedFunctionLikeArg(..)
            | DataFlowNodeId::SpecializedFunctionLikeOut(..)
            | DataFlowNodeId::SpecializedThisBeforeMethod(..)
            | DataFlowNodeId::SpecializedThisAfterMethod(..)
    )
}

/// The ids of a part, in the order of their numbers, each with its node. After an id in the
/// context of a call comes the id without the call.
fn for_each_id<'g>(
    part: &'g GraphPart,
    mut visit: impl FnMut(IdRef<'g>, Option<&'g DataFlowNode>),
) {
    let nodes = part.nodes.iter().map(|node| (&node.id, Some(node)));
    let outer = part.outer_ids.iter().map(|id| (id, None));
    for (id, node) in nodes.chain(outer) {
        visit(IdRef::Id(id), node);
        if is_in_call(id) {
            visit(IdRef::General(id), None);
        }
    }
}

fn files_of_calls(parts: &[&GraphPart]) -> FxHashSet<FilePath> {
    let mut files = FxHashSet::default();
    for part in parts {
        for_each_id(part, |id, _| {
            if let IdRef::General(id) = id {
                files.insert(id.unspecialize().1.0);
            }
        });
    }
    files
}

fn shard_of(hash: u64) -> usize {
    (hash >> 56) as usize % SHARDS
}

fn mentions<'g>(parts: &[&'g GraphPart]) -> Vec<Vec<Mention<'g>>> {
    let mut mentions: Vec<Vec<Mention>> = (0..SHARDS).map(|_| vec![]).collect();
    for part in parts {
        for_each_id(part, |id, node| {
            let hash = id.hash();
            mentions[shard_of(hash)].push(Mention {
                hash: (hash >> 24) as u32,
                id,
                node,
            });
        });
    }
    mentions
}

impl<'g> Shard<'g> {
    /// The lists have the order of the parts.
    fn new(lists: Vec<Vec<Mention<'g>>>) -> Self {
        let count: usize = lists.iter().map(Vec::len).sum();
        // Open addressing: the slots have the numbers.
        let mut slots = vec![NONE; (count * 3 / 2 + 1).next_power_of_two()];
        let mask = slots.len() - 1;
        let mut shard = Self {
            ids: Vec::with_capacity(count),
            nodes: Vec::with_capacity(count),
            sources: vec![],
            sinks: vec![],
            numbers: Vec::with_capacity(lists.len()),
        };
        for list in lists {
            let mut numbers = Vec::with_capacity(list.len());
            for mention in list {
                let mut slot = mention.hash as usize & mask;
                let number = loop {
                    let number = slots[slot];
                    if number == NONE {
                        let number = shard.ids.len() as u32;
                        slots[slot] = number;
                        shard.ids.push((mention.hash, mention.id));
                        shard.nodes.push(None);
                        break number;
                    }
                    let (hash, id) = shard.ids[number as usize];
                    if hash == mention.hash && id.is_same(mention.id) {
                        break number;
                    }
                    slot = (slot + 1) & mask;
                };
                if let Some(node) = mention.node {
                    shard.add_node(number, node);
                }
                numbers.push(number);
            }
            shard.numbers.push(numbers);
        }
        for nodes in [&mut shard.sources, &mut shard.sinks] {
            // Of the declarations of a node, the last one comes first, and stays.
            nodes.reverse();
            nodes.sort_by_key(|(number, _)| *number);
            nodes.dedup_by_key(|(number, _)| *number);
        }
        shard
    }

    /// A vertex goes before a sink. Of two vertices or two sinks, the last one counts.
    fn add_node(&mut self, number: u32, node: &'g DataFlowNode) {
        match node.kind {
            DataFlowNodeKind::Vertex { .. } => self.nodes[number as usize] = Some(node),
            DataFlowNodeKind::TaintSink { .. } | DataFlowNodeKind::VariableUseSink { .. } => {
                self.sinks.push((number, node));
                let known = &mut self.nodes[number as usize];
                if !known.is_some_and(|known| matches!(known.kind, DataFlowNodeKind::Vertex { .. }))
                {
                    *known = Some(node);
                }
            }
            _ => self.sources.push((number, node)),
        }
    }
}

/// The number of a general node, and the node in the context of a call.
type TaskCall = (u32, CallNode);

fn calls_shard(general: u32) -> usize {
    general as usize % 64
}

/// The nodes of a task that are in the context of a call, and its edges by block.
fn read_task<'g>(
    parts: &[&'g GraphPart],
    task: usize,
    shards: &[Shard],
    first_numbers: &[u32],
    general: &[AtomicU32],
    file_positions: &FxHashMap<FilePath, u32>,
) -> (Vec<Vec<TaskCall>>, Vec<Vec<RawEdge<'g>>>) {
    let mut positions = [0usize; SHARDS];
    let mut calls: Vec<Vec<TaskCall>> = (0..64).map(|_| vec![]).collect();
    let mut edges: Vec<Vec<RawEdge>> = (0..general.len().div_ceil(1 << BLOCK_BITS))
        .map(|_| vec![])
        .collect();
    let mut numbers = vec![];
    for part in parts {
        numbers.clear();
        // The same order as in `mentions`.
        for_each_id(part, |id, _| {
            let shard = shard_of(id.hash());
            let number = first_numbers[shard] + shards[shard].numbers[task][positions[shard]];
            positions[shard] += 1;
            match id {
                IdRef::Id(_) => numbers.push(number),
                IdRef::General(id) => {
                    let (_, (file_path, offset)) = id.unspecialize();
                    let index = numbers.len() - 1;
                    let is_specialized = part
                        .nodes
                        .get(index)
                        .is_some_and(DataFlowNode::is_specialized)
                        || part.also_specialized.contains(&(index as u32));
                    general[numbers[index] as usize].store(number, Ordering::Relaxed);
                    calls[calls_shard(number)].push((
                        number,
                        CallNode {
                            call: Call(file_positions[&file_path], offset),
                            node: numbers[index],
                            is_specialized,
                        },
                    ));
                }
            }
        });
        for edge in &part.edges {
            let from = numbers[edge.from as usize];
            edges[(from >> BLOCK_BITS) as usize].push(RawEdge {
                from,
                to: numbers[edge.to as usize],
                path: &edge.path,
            });
        }
    }
    (calls, edges)
}

/// For each general node, a number of steps that a path from it needs at least to reach a sink, or
/// `UNREACHED` if no path does.
///
/// Each step of the forward search takes one edge that is not an aggregate. Before it, the search can
/// go from a node to the same node in the context of a call, or back, but these have one general
/// node. So a path of the search with n steps gives a walk with n edges between general nodes here,
/// whatever its fields, sanitizers and calls, and no walk to a sink is shorter than the number that
/// this breadth-first search gives. The path can need more steps than that, never fewer.
fn distances_to_sinks(
    edges: &[Vec<Vec<RawEdge>>],
    general: &[u32],
    sinks: impl Iterator<Item = u32>,
    workers: &Workers,
) -> Vec<u8> {
    let count = general.len();
    let lists: Vec<&[RawEdge]> = edges.iter().flatten().map(Vec::as_slice).collect();
    let edge_count: usize = lists.iter().map(|list| list.len()).sum();
    assert!(
        edge_count < NONE as usize,
        "too many edges in the data-flow graph"
    );
    // No path takes an aggregate edge.
    let taken = |list: &'_ [RawEdge]| {
        let mut taken = vec![];
        for edge in list {
            if edge.path.kind != PathKind::Aggregate {
                taken.push((general[edge.from as usize], general[edge.to as usize]));
            }
        }
        taken
    };

    // The edges in reverse. First the end of the list of each node, then each edge goes to the
    // last free position of its list. Then each end is the start.
    let starts: Vec<AtomicU32> = (0..=count).map(|_| AtomicU32::new(0)).collect();
    workers.map(lists.clone(), |_, list| {
        for (_, to) in taken(list) {
            starts[to as usize].fetch_add(1, Ordering::Relaxed);
        }
    });
    let mut total = 0;
    for start in &starts {
        total += start.load(Ordering::Relaxed);
        start.store(total, Ordering::Relaxed);
    }
    let origins: Vec<AtomicU32> = (0..total).map(|_| AtomicU32::new(0)).collect();
    workers.map(lists, |_, list| {
        for (from, to) in taken(list) {
            let position = starts[to as usize].fetch_sub(1, Ordering::Relaxed) - 1;
            origins[position as usize].store(from, Ordering::Relaxed);
        }
    });

    let distances: Vec<AtomicU8> = (0..count).map(|_| AtomicU8::new(UNREACHED)).collect();
    // The nodes of one round have one distance, so it does not matter which worker is the first.
    let is_new = |node: &u32, distance: u8| {
        let known = &distances[*node as usize];
        known.load(Ordering::Relaxed) == UNREACHED
            && known.swap(distance, Ordering::Relaxed) == UNREACHED
    };
    let sinks = sinks.map(|sink| general[sink as usize]);
    let mut frontier: Vec<u32> = sinks.filter(|node| is_new(node, 0)).collect();
    let mut distance = 0;
    while !frontier.is_empty() {
        // A larger distance counts as 254. The search has at most 255 steps, so at most 254 are
        // left after a step, and no state is left out because of this.
        distance = (distance + 1).min(UNREACHED - 1);
        let next = workers.map(frontier.chunks(4096).collect(), |_, nodes: &[u32]| {
            let mut next = vec![];
            for node in nodes {
                let start = starts[*node as usize].load(Ordering::Relaxed) as usize;
                let end = starts[*node as usize + 1].load(Ordering::Relaxed) as usize;
                let origins = origins[start..end].iter();
                next.extend(
                    origins
                        .map(|from| from.load(Ordering::Relaxed))
                        .filter(|node| is_new(node, distance)),
                );
            }
            next
        });
        frontier = next.into_iter().flatten().collect();
    }
    distances.into_iter().map(AtomicU8::into_inner).collect()
}

impl<'g> Block<'g> {
    fn new(
        block: usize,
        lists: Vec<Vec<RawEdge<'g>>>,
        nodes: &[Option<&DataFlowNode>],
        sinks: &FxHashMap<u32, &DataFlowNode>,
        general: &[u32],
        distances: Option<&[u8]>,
        interner: &Interner,
    ) -> Self {
        let first = block << BLOCK_BITS;
        let size = (general.len() - first).min(1 << BLOCK_BITS);
        // To a sink, no path takes an aggregate edge. A query reports at each node that has an
        // edge, also one that no path takes.
        let distance_of = |edge: &RawEdge| {
            distances.map_or(0, |distances| distances[general[edge.to as usize] as usize])
        };
        let is_kept = |edge: &&RawEdge| {
            distances.is_none()
                || (distance_of(edge) != UNREACHED && edge.path.kind != PathKind::Aggregate)
        };
        let kept = || lists.iter().flatten().filter(is_kept);
        // First count the edges of each node, then put each one at the next free position of its
        // node.
        let mut starts = vec![0u32; size + 1];
        for edge in kept() {
            starts[edge.from as usize - first + 1] += 1;
        }
        for index in 0..size {
            starts[index + 1] += starts[index];
        }
        let mut next = starts.clone();
        let mut sorted: Vec<Option<&RawEdge>> = vec![None; starts[size] as usize];
        for edge in kept() {
            let position = &mut next[edge.from as usize - first];
            sorted[*position as usize] = Some(edge);
            *position += 1;
        }

        let mut edges: Vec<Edge> = Vec::with_capacity(sorted.len());
        let mut first_edges = Vec::with_capacity(size + 1);
        let mut added_sinks = FxHashSet::default();
        for path in lists.iter().flatten().map(|edge| edge.path) {
            added_sinks.extend(path.added_taints.iter().cloned());
            for (_, to) in &path.source_transforms {
                added_sinks.extend(get_sinks_for_sources(to));
            }
        }
        let mut by_target: FxHashMap<u32, Vec<&'g DataFlowPath>> = FxHashMap::default();
        for index in 0..size {
            let node_edges = &sorted[starts[index] as usize..starts[index + 1] as usize];
            first_edges.push(edges.len() as u32);
            by_target.clear();
            let start = edges.len();
            for edge in node_edges.iter().flatten() {
                // Two functions can have the same edge.
                let is_known = if node_edges.len() <= 16 {
                    edges[start..]
                        .iter()
                        .any(|known| known.to == edge.to && known.path == edge.path)
                } else {
                    let paths = by_target.entry(edge.to).or_default();
                    let is_known = paths.contains(&edge.path);
                    if !is_known {
                        paths.push(edge.path);
                    }
                    is_known
                };
                if !is_known {
                    let has_node = nodes[edge.to as usize].is_some();
                    let is_to_sink = sinks.contains_key(&edge.to);
                    edges.push(Edge::new(edge, has_node, is_to_sink, distance_of(edge)));
                }
            }
            sort_edges(&mut edges[start..], nodes, interner);
        }
        first_edges.push(edges.len() as u32);
        Self {
            starts: first_edges,
            edges,
            added_sinks,
        }
    }
}

/// The edges of one node, by the ids of their ends and then by their paths.
fn sort_edges(edges: &mut [Edge], nodes: &[Option<&DataFlowNode>], interner: &Interner) {
    if edges.len() > 1 {
        let mut sorted = edges.to_vec();
        sorted.sort_by_cached_key(|edge| {
            // An edge without a node stops the search, wherever it is.
            let to = nodes[edge.to as usize].map(|node| id_key(&node.id, interner));
            (to, path_key(edge.path, interner))
        });
        edges.copy_from_slice(&sorted);
    }
}

impl<'g> Edge<'g> {
    fn new(edge: &RawEdge<'g>, has_node: bool, is_to_sink: bool, distance: u8) -> Self {
        let path = edge.path;
        Self {
            path,
            to: edge.to,
            step: if has_node {
                step(&path.kind)
            } else {
                Step::NoNode
            },
            is_in_state: is_in_state(&path.kind),
            is_to_sink,
            distance,
            changes_taints: !(path.added_taints.is_empty()
                && path.removed_taints.is_empty()
                && path.source_transforms.is_empty()),
        }
    }
}

fn step(kind: &PathKind) -> Step {
    match kind {
        PathKind::UnknownArrayFetch(_) | PathKind::ArrayFetch(..) => Step::ArrayFetch,
        PathKind::PropertyFetch(..) | PathKind::UnknownPropertyFetch => Step::PropertyFetch,
        PathKind::RemoveDictKey(_) => Step::RemoveDictKey,
        PathKind::ScalarTypeGuard => Step::ScalarTypeGuard,
        PathKind::RefineSymbol(_) => Step::RefineSymbol,
        PathKind::MethodReturn(_) => Step::MethodReturn,
        PathKind::ResourceContent => Step::ResourceContent,
        PathKind::ReadResource => Step::ReadResource,
        PathKind::StringTransform => Step::StringTransform,
        PathKind::StringComposition | PathKind::UriSuffix(_) => Step::Composition,
        PathKind::Serialize => Step::Serialize,
        PathKind::Encode(_) => Step::Encode,
        PathKind::Default
        | PathKind::UnknownArrayAssignment(_)
        | PathKind::ArrayAssignment(..)
        | PathKind::PropertyAssignment(..)
        | PathKind::UnknownPropertyAssignment
        | PathKind::Superglobal(_)
        | PathKind::AcceptHtmlSafeJson => Step::Plain,
        PathKind::Aggregate => Step::Aggregate,
    }
}

/// The rules for the next step of a path do not look at steps of these kinds.
pub(super) fn is_passive(kind: &PathKind) -> bool {
    matches!(
        kind,
        PathKind::Default
            | PathKind::MethodReturn(_)
            | PathKind::StringTransform
            | PathKind::StringComposition
            | PathKind::UriSuffix(_)
            | PathKind::AcceptHtmlSafeJson
    )
}

/// Whether a step of this kind is part of the state of a path. Two paths that differ only in
/// other steps have the same later steps, apart from what the state has on its own (the state of
/// a JavaScript value and the method receivers). A removed key counts as a `Default` step.
pub(super) fn is_in_state(kind: &PathKind) -> bool {
    !is_passive(kind) && !matches!(kind, PathKind::RemoveDictKey(_))
}

/// The files of the nodes.
pub(super) fn files(graph: &SearchGraph, workers: &Workers) -> FxHashSet<FilePath> {
    let sets = workers.map(
        graph.all_nodes().chunks(1 << 16).collect(),
        |_, nodes: &[Option<&DataFlowNode>]| {
            let mut files = FxHashSet::default();
            let mut last = None;
            for pos in nodes.iter().flatten().filter_map(|node| node.get_pos()) {
                if last != Some(pos.file_path) {
                    files.insert(pos.file_path);
                    last = Some(pos.file_path);
                }
            }
            files
        },
    );
    // A vertex can have the id of a source and another position.
    let sources = graph.sources.iter();
    let sources = sources.filter_map(|(_, source)| Some(source.get_pos()?.file_path));
    sets.into_iter().flatten().chain(sources).collect()
}
