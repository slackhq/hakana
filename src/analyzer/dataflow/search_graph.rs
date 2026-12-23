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
use hakana_code_info::data_flow::uri_prefix::UriPrefix;
use hakana_code_info::functionlike_identifier::FunctionLikeIdentifier;
use hakana_code_info::taint::{SinkType, get_sinks_for_sources};
use hakana_str::Interner;
use rustc_hash::{FxHashMap, FxHashSet, FxHasher};
use std::borrow::Cow;
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

/// No node: an empty slot.
const NONE: u32 = u32::MAX;

/// The node numbers are given out in this many independent ranges.
const SHARDS: usize = 256;
/// The edges are kept in blocks, each with those of `1 << BLOCK_BITS` nodes.
const BLOCK_BITS: u32 = 16;

#[derive(Clone, Copy)]
pub(super) struct Edge<'g> {
    pub path: &'g DataFlowPath,
    pub to: u32,
}

pub(super) struct SearchGraph<'g> {
    /// For each number, the node: its vertex if it has one, or else its sink. `None` for a source,
    /// and for a number that only stands for its specialized nodes.
    nodes: Vec<Option<&'g DataFlowNode>>,
    /// By their ids.
    pub sources: Vec<(u32, &'g DataFlowNode)>,
    pub sinks: FxHashMap<u32, &'g DataFlowNode>,
    /// For a node in the context of one call (specialized), the number of the node without the
    /// call. For each other node, its own number.
    general: Vec<u32>,
    /// The nodes in the context of a call, by the number of the general node (`calls_shard`).
    calls: Vec<FxHashMap<u32, Calls>>,
    /// The files of the calls, by their names.
    call_files: Vec<FilePath>,
    blocks: Vec<Block<'g>>,
    /// For each general node, whether it reaches a sink. `None` if the graph has all edges.
    reaches_sink: Option<Vec<bool>>,
    /// The number of each id: the slot of an id is in the shard of its hash.
    ids: Vec<Ids<'g>>,
    pub uri_prefix_returns: &'g FxHashMap<FunctionLikeIdentifier, Option<UriPrefix>>,
}

struct Ids<'g> {
    /// The number of the first id of the shard.
    first: u32,
    ids: Vec<(u32, IdRef<'g>)>,
    /// Open addressing: the positions in `ids`, or `NONE`.
    slots: Vec<u32>,
}

impl Ids<'_> {
    /// The position of an id, or the empty slot where it belongs.
    fn find(&self, hash: u32, id: IdRef) -> Result<u32, usize> {
        let mask = self.slots.len() - 1;
        let mut slot = hash as usize & mask;
        loop {
            let position = self.slots[slot];
            if position == NONE {
                return Err(slot);
            }
            let (known_hash, known) = self.ids[position as usize];
            if known_hash == hash && known.is_same(id) {
                return Ok(position);
            }
            slot = (slot + 1) & mask;
        }
    }
}

/// A call: the position of its file in `call_files`, and its offset in the file. So the order of
/// two calls is the order of their files by name.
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
    ids: Ids<'g>,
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
        for shard in &mut shards {
            first_numbers.push(count as u32);
            shard.ids.first = count as u32;
            count += shard.ids.ids.len();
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
        let file_positions = positions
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
        let ids: Vec<Ids> = shards.into_iter().map(|shard| shard.ids).collect();
        let general: Vec<u32> = general.into_iter().map(AtomicU32::into_inner).collect();
        let (calls, edges): (Vec<_>, Vec<_>) = read.into_iter().unzip();

        let reaches_sink = to_sinks
            .then(|| nodes_reaching_sinks(&edges, &general, sinks.keys().copied(), workers));
        let blocks = workers.map(transpose(edges), |block, lists| {
            let id = |number: u32| id_of(number, &nodes, &ids);
            let reaches_sink = reaches_sink.as_deref();
            Block::new(block, lists, &general, reaches_sink, id, interner)
        });
        let mut graph = Self {
            nodes,
            sources,
            sinks,
            general,
            calls: vec![],
            call_files,
            blocks,
            reaches_sink,
            ids,
            uri_prefix_returns: &program.uri_prefix_returns,
        };
        graph.calls = workers.map(transpose(calls), |_, lists: Vec<Vec<TaskCall>>| {
            let mut calls: FxHashMap<u32, Calls> = FxHashMap::default();
            for (general, node) in lists.into_iter().flatten() {
                let calls = calls.entry(general).or_default();
                calls.has_specializations |= node.is_specialized;
                if !graph.edges_of(node.node).is_empty() {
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

    /// The number of a node, or `None` if the program does not name it.
    pub fn number(&self, id: &DataFlowNodeId) -> Option<u32> {
        let hash = IdRef::Id(id).hash();
        let ids = &self.ids[shard_of(hash)];
        let position = ids.find(slot_hash(hash), IdRef::Id(id)).ok()?;
        Some(ids.first + position)
    }

    pub fn id(&self, number: u32) -> Cow<'g, DataFlowNodeId> {
        id_of(number, &self.nodes, &self.ids)
    }

    fn edges_of(&self, number: u32) -> &[Edge<'g>] {
        let block = &self.blocks[(number >> BLOCK_BITS) as usize];
        let index = (number & ((1 << BLOCK_BITS) - 1)) as usize;
        &block.edges[block.starts[index] as usize..block.starts[index + 1] as usize]
    }

    /// The edges from a node.
    pub fn edges(&self, id: &DataFlowNodeId) -> &[Edge<'g>] {
        self.number(id).map_or(&[], |number| self.edges_of(number))
    }

    pub fn has_edges(&self, id: &DataFlowNodeId) -> bool {
        !self.edges(id).is_empty()
    }

    /// The sink kinds that an edge of the program can add to a path.
    pub fn added_sinks(&self) -> impl Iterator<Item = &SinkType> {
        self.blocks.iter().flat_map(|block| &block.added_sinks)
    }

    /// Whether a path from this node can reach a sink. True for each node if the graph has all
    /// edges.
    pub fn reaches_sink(&self, id: &DataFlowNodeId) -> bool {
        self.reaches_sink.as_ref().is_none_or(|reaches_sink| {
            self.number(id)
                .is_some_and(|number| reaches_sink[self.general(number) as usize])
        })
    }

    /// The calls in whose context the program has a vertex with edges for this node, or `None`
    /// if it has no vertex for the node in the context of a call.
    pub fn specializations(
        &self,
        id: &DataFlowNodeId,
    ) -> Option<impl Iterator<Item = (FilePath, u32)>> {
        let calls = self.calls(self.number(id)?)?;
        let nodes = calls.nodes.iter().filter(|node| node.is_specialized);
        calls
            .has_specializations
            .then(|| nodes.map(|node| (self.call_files[node.call.0 as usize], node.call.1)))
    }

    fn calls(&self, general: u32) -> Option<&Calls> {
        self.calls.get(calls_shard(general))?.get(&general)
    }
}

fn id_of<'g>(
    number: u32,
    nodes: &[Option<&'g DataFlowNode>],
    ids: &[Ids<'g>],
) -> Cow<'g, DataFlowNodeId> {
    if let Some(node) = nodes[number as usize] {
        return Cow::Borrowed(&node.id);
    }
    let shard = ids.partition_point(|ids| ids.first <= number) - 1;
    let ids = &ids[shard];
    match ids.ids[(number - ids.first) as usize].1 {
        IdRef::Id(id) => Cow::Borrowed(id),
        IdRef::General(id) => Cow::Owned(id.unspecialize().0),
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

fn slot_hash(hash: u64) -> u32 {
    (hash >> 24) as u32
}

fn mentions<'g>(parts: &[&'g GraphPart]) -> Vec<Vec<Mention<'g>>> {
    let mut mentions: Vec<Vec<Mention>> = (0..SHARDS).map(|_| vec![]).collect();
    for part in parts {
        for_each_id(part, |id, node| {
            let hash = id.hash();
            mentions[shard_of(hash)].push(Mention {
                hash: slot_hash(hash),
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
        let mut shard = Self {
            ids: Ids {
                first: 0,
                ids: Vec::with_capacity(count),
                slots: vec![NONE; (count * 3 / 2 + 1).next_power_of_two()],
            },
            nodes: Vec::with_capacity(count),
            sources: vec![],
            sinks: vec![],
            numbers: Vec::with_capacity(lists.len()),
        };
        for list in lists {
            let mut numbers = Vec::with_capacity(list.len());
            for mention in list {
                let number = match shard.ids.find(mention.hash, mention.id) {
                    Ok(number) => number,
                    Err(slot) => {
                        let number = shard.nodes.len() as u32;
                        shard.ids.slots[slot] = number;
                        shard.ids.ids.push((mention.hash, mention.id));
                        shard.nodes.push(None);
                        number
                    }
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

/// For each general node, whether it reaches a sink. This does not look at the calls, the fields or
/// the sanitizers of a path, so it is true for each node from which the forward search can reach a
/// sink: to leave out the others cannot lose a finding.
fn nodes_reaching_sinks(
    edges: &[Vec<Vec<RawEdge>>],
    general: &[u32],
    sinks: impl Iterator<Item = u32>,
    workers: &Workers,
) -> Vec<bool> {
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

    let reached: Vec<AtomicBool> = (0..count).map(|_| AtomicBool::new(false)).collect();
    let is_new = |node: &u32| !reached[*node as usize].swap(true, Ordering::Relaxed);
    let sinks = sinks.map(|sink| general[sink as usize]);
    let mut frontier: Vec<u32> = sinks.filter(is_new).collect();
    while !frontier.is_empty() {
        let next = workers.map(frontier.chunks(4096).collect(), |_, nodes: &[u32]| {
            let mut next = vec![];
            for node in nodes {
                let start = starts[*node as usize].load(Ordering::Relaxed) as usize;
                let end = starts[*node as usize + 1].load(Ordering::Relaxed) as usize;
                let origins = origins[start..end].iter();
                next.extend(
                    origins
                        .map(|from| from.load(Ordering::Relaxed))
                        .filter(is_new),
                );
            }
            next
        });
        frontier = next.into_iter().flatten().collect();
    }
    reached.into_iter().map(AtomicBool::into_inner).collect()
}

impl<'g> Block<'g> {
    fn new(
        block: usize,
        lists: Vec<Vec<RawEdge<'g>>>,
        general: &[u32],
        reaches_sink: Option<&[bool]>,
        id: impl Fn(u32) -> Cow<'g, DataFlowNodeId>,
        interner: &Interner,
    ) -> Self {
        let first = block << BLOCK_BITS;
        let size = (general.len() - first).min(1 << BLOCK_BITS);
        // To a sink, no path takes an aggregate edge. A query reports at each node that has an
        // edge, also one that no path takes.
        let is_kept = |edge: &&RawEdge| {
            reaches_sink.is_none_or(|reaches_sink| {
                reaches_sink[general[edge.to as usize] as usize]
                    && edge.path.kind != PathKind::Aggregate
            })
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
                    edges.push(Edge {
                        path: edge.path,
                        to: edge.to,
                    });
                }
            }
            sort_edges(&mut edges[start..], &id, interner);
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
fn sort_edges<'g>(
    edges: &mut [Edge<'g>],
    id: impl Fn(u32) -> Cow<'g, DataFlowNodeId>,
    interner: &Interner,
) {
    if edges.len() < 2 {
        return;
    }
    let ids: Vec<_> = edges.iter().map(|edge| id(edge.to)).collect();
    let mut order: Vec<_> = (0..edges.len()).collect();
    order.sort_by_cached_key(|index| {
        (
            id_key(&ids[*index], interner),
            path_key(edges[*index].path, interner),
        )
    });
    let sorted: Vec<_> = order.into_iter().map(|index| edges[index]).collect();
    edges.copy_from_slice(&sorted);
}
