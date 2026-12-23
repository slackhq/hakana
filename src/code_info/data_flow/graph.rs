use super::{
    node::{DataFlowNode, DataFlowNodeId, DataFlowNodeKind},
    path::{DataFlowPath, PathKind},
};
use crate::code_location::HPos;
use crate::{
    code_location::FilePath,
    data_flow::node::VariableSourceKind,
    function_context::FunctionLikeIdentifier,
    t_union::TUnion,
    taint::{SinkType, SourceType},
};
use hakana_str::StrId;
use rustc_hash::{FxHashMap, FxHashSet};
use std::collections::hash_map::Entry;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WholeProgramKind {
    Taint,
    Query,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GraphKind {
    FunctionBody,
    WholeProgram(WholeProgramKind),
}

#[derive(Debug, Clone)]
pub struct DataFlowGraph {
    pub kind: GraphKind,
    pub vertices: FxHashMap<DataFlowNodeId, DataFlowNode>,
    pub forward_edges: FxHashMap<DataFlowNodeId, FxHashMap<DataFlowNodeId, Vec<DataFlowPath>>>,
    pub backward_edges: FxHashMap<DataFlowNodeId, FxHashSet<DataFlowNodeId>>,
    pub sources: FxHashMap<DataFlowNodeId, DataFlowNode>,
    pub sinks: FxHashMap<DataFlowNodeId, DataFlowNode>,
    pub mixed_source_counts: FxHashMap<DataFlowNodeId, FxHashSet<String>>,
    pub specializations: FxHashMap<DataFlowNodeId, FxHashSet<(FilePath, u32)>>,
    pub uri_prefix_returns: FxHashMap<FunctionLikeIdentifier, Option<super::uri_prefix::UriPrefix>>,
    specialized_calls: FxHashMap<(FilePath, u32), FxHashSet<DataFlowNodeId>>,
}

impl DataFlowGraph {
    pub fn new(kind: GraphKind) -> Self {
        Self {
            kind,
            vertices: FxHashMap::default(),
            forward_edges: FxHashMap::default(),
            backward_edges: FxHashMap::default(),
            sources: FxHashMap::default(),
            sinks: FxHashMap::default(),
            mixed_source_counts: FxHashMap::default(),
            specializations: FxHashMap::default(),
            uri_prefix_returns: FxHashMap::default(),
            specialized_calls: FxHashMap::default(),
        }
    }

    pub fn add_node(&mut self, node: DataFlowNode) {
        match &node.kind {
            DataFlowNodeKind::Vertex { is_specialized, .. } => {
                if let GraphKind::WholeProgram(_) = &self.kind
                    && *is_specialized
                {
                    let (unspecialized_id, specialization_key) = node.id.unspecialize();
                    self.specializations
                        .entry(unspecialized_id.clone())
                        .or_default()
                        .insert(specialization_key);

                    self.specialized_calls
                        .entry(specialization_key)
                        .or_default()
                        .insert(unspecialized_id.clone());
                }

                self.vertices.insert(node.id.clone(), node);
            }
            DataFlowNodeKind::TaintSource { .. }
            | DataFlowNodeKind::VariableUseSource { .. }
            | DataFlowNodeKind::DataSource { .. }
            | DataFlowNodeKind::ForLoopInit { .. } => {
                self.sources.insert(node.id.clone(), node);
            }
            DataFlowNodeKind::TaintSink { .. } | DataFlowNodeKind::VariableUseSink { .. } => {
                self.sinks.insert(node.id.clone(), node);
            }
        };
    }

    pub fn add_path(
        &mut self,
        from_id: &DataFlowNodeId,
        to_id: &DataFlowNodeId,
        path_kind: PathKind,
        added_taints: Vec<SinkType>,
        removed_taints: Vec<SinkType>,
    ) {
        self.add_path_with_source_transforms(
            from_id,
            to_id,
            path_kind,
            added_taints,
            removed_taints,
            vec![],
        );
    }

    pub fn add_path_with_source_transforms(
        &mut self,
        from_id: &DataFlowNodeId,
        to_id: &DataFlowNodeId,
        path_kind: PathKind,
        added_taints: Vec<SinkType>,
        removed_taints: Vec<SinkType>,
        source_transforms: Vec<(SourceType, SourceType)>,
    ) {
        if from_id == to_id {
            return;
        }

        if let GraphKind::FunctionBody = self.kind {
            self.backward_edges
                .entry(to_id.clone())
                .or_default()
                .insert(from_id.clone());
        }

        let paths = self
            .forward_edges
            .entry(from_id.clone())
            .or_default()
            .entry(to_id.clone())
            // Almost each edge has one path. An empty `Vec` would make room for four.
            .or_insert_with(|| Vec::with_capacity(1));
        let path = DataFlowPath {
            kind: path_kind,
            added_taints,
            removed_taints,
            source_transforms,
        };
        if self.kind == GraphKind::FunctionBody {
            paths.clear();
        }
        if !paths.contains(&path) {
            paths.push(path);
        }
    }

    pub fn add_graph(&mut self, graph: DataFlowGraph) {
        if self.kind != graph.kind {
            panic!("Graph kinds are different");
        }

        for (id, prefix) in graph.uri_prefix_returns {
            self.uri_prefix_returns
                .entry(id)
                .and_modify(|existing| {
                    *existing = existing
                        .clone()
                        .zip(prefix.clone())
                        .map(|(left, right)| left.join(right));
                })
                .or_insert(prefix);
        }

        if self.kind == GraphKind::FunctionBody {
            // A function-body graph holds exactly one path per edge and no
            // self-edges (see `add_path_with_source_transforms`), and its
            // backward edges mirror its forward ones. So the edges can be
            // moved across rather than re-added one path at a time, with an
            // incoming edge replacing the one already here.
            for (from_id, edges) in graph.forward_edges {
                match self.forward_edges.entry(from_id) {
                    Entry::Vacant(entry) => {
                        entry.insert(edges);
                    }
                    Entry::Occupied(mut entry) => {
                        entry.get_mut().extend(edges);
                    }
                }
            }

            for (key, edges) in graph.backward_edges {
                self.backward_edges.entry(key).or_default().extend(edges);
            }
            for (key, count) in graph.mixed_source_counts {
                if let Some(existing_count) = self.mixed_source_counts.get_mut(&key) {
                    existing_count.extend(count);
                } else {
                    self.mixed_source_counts.insert(key, count);
                }
            }
        } else {
            for (key, edges) in graph.forward_edges {
                for (to_id, paths) in edges {
                    for path in paths {
                        self.add_path_with_source_transforms(
                            &key,
                            &to_id,
                            path.kind,
                            path.added_taints,
                            path.removed_taints,
                            path.source_transforms,
                        );
                    }
                }
            }

            for (key, specializations) in graph.specializations {
                self.specializations
                    .entry(key)
                    .or_default()
                    .extend(specializations);
            }
        }

        self.vertices.extend(graph.vertices);
        self.sources.extend(graph.sources);
        self.sinks.extend(graph.sinks);
    }

    /// Returns a set of nodes that are origin nodes for the given assignment
    pub fn get_origin_node_ids(
        &self,
        assignment_node_id: &DataFlowNodeId,
        ignore_paths: &[PathKind],
        var_ids_only: bool,
    ) -> Vec<DataFlowNodeId> {
        let mut visited_child_ids = FxHashSet::default();

        let mut origin_nodes = vec![];

        let mut child_node_ids = vec![];

        if self.vertices.contains_key(assignment_node_id)
            || self.sources.contains_key(assignment_node_id)
        {
            child_node_ids.push(assignment_node_id.clone());
        }

        for _ in 0..50 {
            let mut all_parent_nodes = vec![];

            for child_node_id in child_node_ids {
                if visited_child_ids.contains(&child_node_id) {
                    continue;
                }

                visited_child_ids.insert(child_node_id.clone());

                if var_ids_only
                    && let DataFlowNodeId::Var(..) | DataFlowNodeId::Param(..) = child_node_id
                {
                    origin_nodes.push(child_node_id);
                    continue;
                }

                let mut new_parent_nodes = FxHashSet::default();
                let mut has_visited_a_parent_already = false;

                if let Some(backward_edges) = self.backward_edges.get(&child_node_id) {
                    for from_id in backward_edges {
                        if let Some(forward_flows) = self.forward_edges.get(from_id)
                            && let Some(paths) = forward_flows.get(&child_node_id)
                            && paths.iter().all(|path| ignore_paths.contains(&path.kind))
                        {
                            break;
                        }

                        if self.vertices.contains_key(from_id) || self.sources.contains_key(from_id)
                        {
                            if !visited_child_ids.contains(from_id) {
                                new_parent_nodes.insert(from_id.clone());
                            } else {
                                has_visited_a_parent_already = true;
                            }
                        }
                    }
                }

                if new_parent_nodes.is_empty() {
                    if !has_visited_a_parent_already {
                        origin_nodes.push(child_node_id);
                    }
                } else {
                    new_parent_nodes.retain(|f| !visited_child_ids.contains(f));
                    all_parent_nodes.extend(new_parent_nodes);
                }
            }

            child_node_ids = all_parent_nodes;

            if child_node_ids.is_empty() {
                break;
            }
        }

        origin_nodes
    }

    #[inline]
    pub fn get_node(&self, id: &DataFlowNodeId) -> Option<&DataFlowNode> {
        if let Some(node) = self.vertices.get(id) {
            Some(node)
        } else if let Some(node) = self.sources.get(id) {
            Some(node)
        } else if let Some(node) = self.sinks.get(id) {
            Some(node)
        } else {
            None
        }
    }

    pub fn add_mixed_data(&mut self, assignment_node: &DataFlowNode, pos: HPos) {
        let pos_key = format!(
            "{}:{}:{}",
            pos.file_path.0.0, pos.start_offset, pos.end_offset
        );
        let origin_node_ids = self.get_origin_node_ids(&assignment_node.id, &[], false);

        for origin_node_id in origin_node_ids {
            if let DataFlowNodeId::CallTo(..) | DataFlowNodeId::SpecializedCallTo(..) =
                origin_node_id
            {
                if let Some(entry) = self.mixed_source_counts.get_mut(&origin_node_id) {
                    entry.insert(pos_key.clone());
                } else {
                    self.mixed_source_counts.insert(
                        origin_node_id.clone(),
                        FxHashSet::from_iter([pos_key.clone()]),
                    );
                }
            }
        }
    }

    pub fn get_source_functions(
        &self,
        expr_type: &TUnion,
        ignore_paths: &[PathKind],
    ) -> Vec<FunctionLikeIdentifier> {
        let mut origin_node_ids = vec![];

        for parent_node in &expr_type.parent_nodes {
            origin_node_ids.extend(self.get_origin_node_ids(&parent_node.id, ignore_paths, false));
        }

        let mut source_functions = vec![];

        for origin_node_id in origin_node_ids {
            match &origin_node_id {
                DataFlowNodeId::CallTo(functionlike_id)
                | DataFlowNodeId::SpecializedCallTo(functionlike_id, ..) => {
                    let origin_node = self.get_node(&origin_node_id).unwrap();

                    if let DataFlowNodeKind::Vertex { .. } = origin_node.kind {
                        source_functions.push(*functionlike_id);
                    }
                }
                _ => {}
            }
        }

        source_functions
    }

    pub fn get_source_properties(&self, expr_type: &TUnion) -> Vec<(StrId, StrId)> {
        let mut origin_node_ids = vec![];

        for parent_node in &expr_type.parent_nodes {
            origin_node_ids.extend(self.get_origin_node_ids(&parent_node.id, &[], false));
        }

        let mut source_properties = vec![];

        for origin_node_id in origin_node_ids {
            match &origin_node_id {
                DataFlowNodeId::Property(a, b) | DataFlowNodeId::SpecializedProperty(a, b, ..) => {
                    source_properties.push((*a, *b));
                }
                _ => {}
            }
        }

        source_properties
    }

    pub fn is_from_param(&self, stmt_var_type: &TUnion) -> bool {
        let mut origin_node_ids = vec![];
        for parent_node in &stmt_var_type.parent_nodes {
            origin_node_ids.extend(self.get_origin_node_ids(&parent_node.id, &[], false));
        }

        origin_node_ids.iter().any(|id| {
            let node = &self.get_node(id).unwrap();
            match &node.kind {
                DataFlowNodeKind::VariableUseSource { kind, .. } => {
                    matches!(
                        kind,
                        VariableSourceKind::PrivateParam | VariableSourceKind::NonPrivateParam
                    )
                }
                _ => false,
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(name: &str) -> DataFlowNodeId {
        DataFlowNodeId::String(name.into())
    }

    fn kinds(graph: &DataFlowGraph, from: &str, to: &str) -> Vec<PathKind> {
        graph.forward_edges[&id(from)][&id(to)]
            .iter()
            .map(|path| path.kind.clone())
            .collect()
    }

    #[test]
    fn an_edge_of_a_whole_program_graph_keeps_each_distinct_path() {
        let mut graph = DataFlowGraph::new(GraphKind::WholeProgram(WholeProgramKind::Taint));
        let (a, b) = (id("a"), id("b"));

        graph.add_path(&a, &b, PathKind::Default, vec![], vec![]);
        assert_eq!(kinds(&graph, "a", "b"), [PathKind::Default]);
        // One path does not get room for four.
        assert!(graph.forward_edges[&a][&b].capacity() < 4);

        // The same path again adds nothing. A second and a third path are kept, in order.
        graph.add_path(&a, &b, PathKind::Default, vec![], vec![]);
        graph.add_path(&a, &b, PathKind::Serialize, vec![], vec![]);
        graph.add_path(&a, &b, PathKind::ScalarTypeGuard, vec![], vec![]);
        graph.add_path(&a, &b, PathKind::Default, vec![SinkType::Sql], vec![]);
        assert_eq!(
            kinds(&graph, "a", "b"),
            [
                PathKind::Default,
                PathKind::Serialize,
                PathKind::ScalarTypeGuard,
                PathKind::Default
            ]
        );
        assert_eq!(graph.forward_edges[&a][&b][3].added_taints, [SinkType::Sql]);
    }

    #[test]
    fn whole_program_graphs_merge_the_paths_of_an_edge() {
        let kind = GraphKind::WholeProgram(WholeProgramKind::Taint);
        let (a, b) = (id("a"), id("b"));
        let mut graph = DataFlowGraph::new(kind);
        graph.add_path(&a, &b, PathKind::Default, vec![], vec![]);
        let mut other = DataFlowGraph::new(kind);
        other.add_path(&a, &b, PathKind::Default, vec![], vec![]);
        other.add_path(&a, &b, PathKind::Serialize, vec![], vec![]);
        other.add_path(&a, &id("c"), PathKind::ScalarTypeGuard, vec![], vec![]);

        graph.add_graph(other);
        assert_eq!(
            kinds(&graph, "a", "b"),
            [PathKind::Default, PathKind::Serialize]
        );
        assert_eq!(kinds(&graph, "a", "c"), [PathKind::ScalarTypeGuard]);
    }

    #[test]
    fn an_edge_of_a_function_body_graph_has_its_last_path_only() {
        let (a, b) = (id("a"), id("b"));
        let mut graph = DataFlowGraph::new(GraphKind::FunctionBody);
        graph.add_path(&a, &b, PathKind::Default, vec![], vec![]);
        graph.add_path(&a, &b, PathKind::Serialize, vec![], vec![]);
        assert_eq!(kinds(&graph, "a", "b"), [PathKind::Serialize]);
        assert!(graph.backward_edges[&b].contains(&a));

        // A graph that is added replaces the path of an edge that the two graphs have.
        let mut other = DataFlowGraph::new(GraphKind::FunctionBody);
        other.add_path(&a, &b, PathKind::ScalarTypeGuard, vec![], vec![]);
        other.add_path(&a, &id("c"), PathKind::Default, vec![], vec![]);
        graph.add_graph(other);
        assert_eq!(kinds(&graph, "a", "b"), [PathKind::ScalarTypeGuard]);
        assert_eq!(kinds(&graph, "a", "c"), [PathKind::Default]);
    }
}
