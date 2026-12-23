//! The data-flow graph of a whole program, as the graphs of its functions one after the other.
//!
//! While a function is analyzed, its graph is a [`DataFlowGraph`]: hash maps by node id. It also
//! gets the graphs of the closures in it. The analysis does not read it again when the function is
//! done, so it is then kept as two flat lists ([`GraphPart`]). These are never merged: a search
//! over the whole program gives each node a number when it starts, on all its workers.

use super::{
    graph::{DataFlowGraph, GraphKind},
    node::{DataFlowNode, DataFlowNodeId},
    path::DataFlowPath,
    uri_prefix::UriPrefix,
};
use crate::{code_location::FilePath, functionlike_identifier::FunctionLikeIdentifier};
use hakana_str::StrId;
use rustc_hash::{FxHashMap, FxHashSet};
use std::collections::hash_map::Entry;

/// The graph of one function whose analysis is done.
#[derive(Debug, Clone)]
pub struct GraphPart {
    /// The file of the function.
    pub file_path: FilePath,
    /// Vertices, sources and sinks. An id can be here more than one time: as a vertex and as a
    /// sink, say.
    pub nodes: Vec<DataFlowNode>,
    /// The positions of vertices in the context of a call that do not say so: the function added
    /// the vertex again without its `is_specialized`. A path can still go to it from the node
    /// without the call.
    pub also_specialized: Vec<u32>,
    /// The ends of edges that are not in `nodes`: another function has the node.
    pub outer_ids: Vec<DataFlowNodeId>,
    pub edges: Vec<PartEdge>,
}

/// An edge between two nodes of a part. The numbers are positions in `nodes`, and then in
/// `outer_ids`.
#[derive(Debug, Clone)]
pub struct PartEdge {
    pub from: u32,
    pub to: u32,
    pub path: DataFlowPath,
}

impl GraphPart {
    fn new(file_path: FilePath, graph: DataFlowGraph) -> Self {
        let mut numbers =
            FxHashMap::with_capacity_and_hasher(graph.vertices.len(), Default::default());
        let mut nodes =
            Vec::with_capacity(graph.vertices.len() + graph.sources.len() + graph.sinks.len());
        let mut specialized_count = 0;
        for (id, node) in graph
            .vertices
            .into_iter()
            .chain(graph.sources)
            .chain(graph.sinks)
        {
            specialized_count += usize::from(node.is_specialized());
            numbers.entry(id).or_insert(nodes.len() as u32);
            nodes.push(node);
        }

        // Each vertex with `is_specialized` is in `specializations`. So if the two have one size,
        // they are equal.
        let calls = graph.specializations.values();
        let calls_count: usize = calls.map(FxHashSet::len).sum();
        let mut also_specialized = vec![];
        if calls_count != specialized_count {
            for (id, calls) in &graph.specializations {
                for (file_path, offset) in calls {
                    let number = numbers[&id.specialize(*file_path, *offset)];
                    if !nodes[number as usize].is_specialized() {
                        also_specialized.push(number);
                    }
                }
            }
        }

        let mut outer_ids = vec![];
        let mut edges = Vec::with_capacity(graph.forward_edges.len());
        let mut number_of = |id: DataFlowNodeId| match numbers.entry(id) {
            Entry::Occupied(entry) => *entry.get(),
            Entry::Vacant(entry) => {
                let number = (nodes.len() + outer_ids.len()) as u32;
                outer_ids.push(entry.key().clone());
                *entry.insert(number)
            }
        };
        for (from, targets) in graph.forward_edges {
            let from = number_of(from);
            for (to, paths) in targets {
                let to = number_of(to);
                edges.extend(paths.into_iter().map(|path| PartEdge { from, to, path }));
            }
        }
        edges.shrink_to_fit();
        outer_ids.shrink_to_fit();
        Self {
            file_path,
            nodes,
            also_specialized,
            outer_ids,
            edges,
        }
    }

    /// The id of the node with this number.
    pub fn id(&self, number: u32) -> &DataFlowNodeId {
        let number = number as usize;
        match self.nodes.get(number) {
            Some(node) => &node.id,
            None => &self.outer_ids[number - self.nodes.len()],
        }
    }
}

/// The graphs of all functions of a program.
///
/// Two functions can declare one node in different ways. Then the last vertex, the last source and
/// the last sink with its id count, in the order of the file names, and of the functions in a file.
/// `parts` has the functions of a file in their order, but the files in the order in which the
/// workers were done: a search sorts them.
#[derive(Debug, Clone)]
pub struct ProgramGraph {
    pub kind: GraphKind,
    pub parts: Vec<GraphPart>,
    pub uri_prefix_returns: FxHashMap<FunctionLikeIdentifier, Option<UriPrefix>>,
}

impl ProgramGraph {
    pub fn new(kind: GraphKind) -> Self {
        Self {
            kind,
            parts: vec![],
            uri_prefix_returns: FxHashMap::default(),
        }
    }

    /// Adds the graph of a function whose analysis is done.
    pub fn add_function_graph(&mut self, file_path: FilePath, mut graph: DataFlowGraph) {
        assert_eq!(self.kind, graph.kind, "Graph kinds are different");
        self.add_uri_prefixes(std::mem::take(&mut graph.uri_prefix_returns));
        let part = GraphPart::new(file_path, graph);
        if !(part.nodes.is_empty() && part.edges.is_empty()) {
            self.parts.push(part);
        }
    }

    pub fn extend(&mut self, other: Self) {
        assert_eq!(self.kind, other.kind, "Graph kinds are different");
        self.add_uri_prefixes(other.uri_prefix_returns);
        self.parts.extend(other.parts);
    }

    fn add_uri_prefixes(&mut self, prefixes: FxHashMap<FunctionLikeIdentifier, Option<UriPrefix>>) {
        for (id, prefix) in prefixes {
            super::uri_prefix::add_return(&mut self.uri_prefix_returns, id, prefix);
        }
    }
}

impl From<DataFlowGraph> for ProgramGraph {
    fn from(graph: DataFlowGraph) -> Self {
        let mut program = Self::new(graph.kind);
        program.add_function_graph(FilePath(StrId::EMPTY), graph);
        program
    }
}
