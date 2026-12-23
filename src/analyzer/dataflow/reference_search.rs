//! Tests only: the search of `taint_search`, one state at a time and in the form of its rules. A state
//! has the id of its node and all steps of its path, and its key is a text. The tests compare the
//! findings of the two, with their traces, their repeats and their order.

use crate::config::Config;
use hakana_code_info::code_location::{FilePath, HPos};
use hakana_code_info::data_flow::graph::DataFlowGraph;
use hakana_code_info::data_flow::node::{DataFlowNode, DataFlowNodeId, DataFlowNodeKind};
use hakana_code_info::data_flow::path::{
    ArrayDataKind, DataFlowPath, PathKind, ValueEncoding, method_receiver_bindings,
};
use hakana_code_info::data_flow::stable_order::{call_key, id_key, path_key};
use hakana_code_info::data_flow::uri_prefix;
use hakana_code_info::issue::{Issue, IssueKind};
use hakana_code_info::taint::{SinkType, SourceType, get_sinks_for_sources};
use hakana_str::{Interner, StrId};
use rustc_hash::{FxHashMap, FxHashSet};
use std::collections::BTreeSet;
use std::sync::Arc;

/// The findings of a search from these sources, in this order. With `prune`, it leaves out the nodes
/// that reach no sink.
pub(super) fn run(
    sources: &[DataFlowNode],
    graph: &DataFlowGraph,
    config: &Config,
    interner: &Interner,
    match_sinks: bool,
    prune: bool,
) -> Vec<Issue> {
    let ignored_pairs = match_sinks
        .then(|| IgnoredSinkPairs::new(config, graph))
        .flatten();
    let reachable = prune.then(|| nodes_reaching_sinks(graph));
    let mut sources: Vec<_> = sources
        .iter()
        .map(|source| Arc::new(TaintedNode::from(source)))
        .filter(|source| {
            let id = reachability_id(&source.id);
            reachable.as_ref().is_none_or(|nodes| nodes.contains(&id))
        })
        .collect();
    if let Some(ignored_pairs) = &ignored_pairs {
        let with_file = |source| ignored_pairs.with_source_file(source, interner);
        sources = sources.into_iter().map(with_file).collect();
    }
    let uri_prefix_functions = uri_prefix::resolve(&graph.uri_prefix_returns);
    let mut visited: FxHashSet<_> = sources
        .iter()
        .map(|source| source.get_unique_source_id(interner))
        .collect();
    let mut issues = vec![];
    let mut report_states = vec![];
    for _ in 0..config.security_config.max_depth {
        let mut next = vec![];
        for source in sources {
            for generated in get_specialized_sources(graph, source.clone(), interner) {
                get_child_nodes(
                    graph,
                    config,
                    &uri_prefix_functions,
                    &generated,
                    &source.taint_sinks,
                    &mut issues,
                    &mut report_states,
                    reachable.as_ref(),
                    ignored_pairs.as_ref(),
                    match_sinks,
                    interner,
                    &mut |id, destination| {
                        if visited.insert(id) {
                            next.push(Arc::new(destination));
                        }
                    },
                );
            }
        }
        sources = next;
    }
    if ignored_pairs.is_some() {
        dedupe_reports(&mut issues, 0, report_states);
    }
    issues
}

/// The edges from a node, by the names of their ends.
fn edges<'g>(
    graph: &'g DataFlowGraph,
    from: &DataFlowNodeId,
    interner: &Interner,
) -> Vec<(&'g DataFlowNodeId, &'g DataFlowPath)> {
    let targets = graph.forward_edges.get(from).into_iter().flatten();
    let mut edges: Vec<_> = targets
        .flat_map(|(to, paths)| paths.iter().map(move |path| (to, path)))
        .collect();
    edges.sort_by_cached_key(|(to, path)| (id_key(to, interner), path_key(path, interner)));
    edges
}

fn reachability_id(id: &DataFlowNodeId) -> DataFlowNodeId {
    match id {
        DataFlowNodeId::SpecializedCallTo(..)
        | DataFlowNodeId::SpecializedFunctionLikeArg(..)
        | DataFlowNodeId::SpecializedFunctionLikeOut(..)
        | DataFlowNodeId::SpecializedThisBeforeMethod(..)
        | DataFlowNodeId::SpecializedThisAfterMethod(..) => id.unspecialize().0,
        _ => id.clone(),
    }
}

fn nodes_reaching_sinks(graph: &DataFlowGraph) -> FxHashSet<DataFlowNodeId> {
    let mut predecessors: FxHashMap<DataFlowNodeId, Vec<DataFlowNodeId>> = FxHashMap::default();
    for (from, edges) in &graph.forward_edges {
        for (to, paths) in edges {
            if paths.iter().any(|path| path.kind != PathKind::Aggregate) {
                predecessors
                    .entry(reachability_id(to))
                    .or_default()
                    .push(reachability_id(from));
            }
        }
    }
    let mut reachable: FxHashSet<_> = graph.sinks.keys().map(reachability_id).collect();
    let mut queue: std::collections::VecDeque<_> = reachable.iter().cloned().collect();
    while let Some(node) = queue.pop_front() {
        if let Some(parents) = predecessors.get(&node) {
            for parent in parents {
                if reachable.insert(parent.clone()) {
                    queue.push_back(parent.clone());
                }
            }
        }
    }
    reachable
}

fn get_specialized_sources(
    graph: &DataFlowGraph,
    source: Arc<TaintedNode>,
    interner: &Interner,
) -> Vec<Arc<TaintedNode>> {
    let mut generated_sources = vec![];

    if graph.forward_edges.contains_key(&source.id) {
        generated_sources.push(source.clone());
    }

    if source.is_specialized {
        let (unspecialized_id, specialization_key) = source.id.unspecialize();
        if graph.forward_edges.contains_key(&unspecialized_id) {
            let mut new_source = (*source).clone();

            new_source.id = unspecialized_id;
            new_source.is_specialized = false;

            new_source
                .specialized_calls
                .entry(specialization_key)
                .or_default()
                .insert(new_source.id.clone());

            generated_sources.push(Arc::new(new_source));
        }
    } else if let Some(specializations) = graph.specializations.get(&source.id) {
        let mut specializations: Vec<_> = specializations.iter().copied().collect();
        specializations.sort_by_key(|call| call_key(*call, interner));
        for specialization in specializations {
            if source.specialized_calls.is_empty()
                || source.specialized_calls.contains_key(&specialization)
            {
                let new_id = source.id.specialize(specialization.0, specialization.1);

                if graph.forward_edges.contains_key(&new_id) {
                    let mut new_source = (*source).clone();
                    new_source.id = new_id;

                    new_source.is_specialized = false;
                    new_source.specialized_calls.remove(&specialization);

                    generated_sources.push(Arc::new(new_source));
                }
            }
        }
    } else {
        let mut calls: Vec<_> = source.specialized_calls.iter().collect();
        calls.sort_by_key(|(call, _)| call_key(**call, interner));
        for (key, map) in calls {
            if map.contains(&source.id) {
                let new_forward_edge_id = source.id.specialize(key.0, key.1);

                if graph.forward_edges.contains_key(&new_forward_edge_id) {
                    let mut new_source = (*source).clone();
                    new_source.id = new_forward_edge_id;
                    new_source.is_specialized = false;
                    generated_sources.push(Arc::new(new_source));
                }
            }
        }
    }

    generated_sources
}

fn get_child_nodes(
    graph: &DataFlowGraph,
    config: &Config,
    uri_prefix_functions: &FxHashSet<
        hakana_code_info::functionlike_identifier::FunctionLikeIdentifier,
    >,
    generated_source: &Arc<TaintedNode>,
    source_taints: &Vec<SinkType>,
    new_issues: &mut Vec<Issue>,
    report_states: &mut Vec<String>,
    sink_reachable: Option<&FxHashSet<DataFlowNodeId>>,
    ignored_pairs: Option<&IgnoredSinkPairs>,
    match_sinks: bool,
    interner: &Interner,
    visit: &mut impl FnMut(String, TaintedNode),
) {
    if graph.forward_edges.contains_key(&generated_source.id) {
        if !match_sinks {
            for t in source_taints {
                if let SinkType::Custom(target_id) = t
                    && &generated_source.id.to_string(interner) == target_id
                {
                    let message = format!(
                        "Data found its way to {} using path {}",
                        target_id,
                        generated_source.get_trace(interner, &config.root_dir)
                    );
                    new_issues.push(Issue::new(
                        IssueKind::TaintedData(Box::new(t.clone())),
                        message,
                        **generated_source.pos.as_ref().unwrap(),
                        &None,
                    ));
                }
            }
        }

        for (to_id, path) in edges(graph, &generated_source.id, interner) {
            if sink_reachable.is_some_and(|reachable| !reachable.contains(&reachability_id(to_id)))
            {
                continue;
            }
            let destination_node = if let Some(n) = graph.vertices.get(to_id) {
                n
            } else if let Some(n) = graph.sinks.get(to_id) {
                n
            } else {
                println!("nothing found for {}", to_id.to_string(interner));
                panic!();
            };

            if let PathKind::Aggregate = &path.kind {
                continue;
            }

            let unread_resource = generated_source.has_unread_resource_content();
            if path.kind == PathKind::ReadResource && !unread_resource {
                continue;
            }
            // Transforming a handle's representation does not read its contents.
            // Identity, collection, and property edges still carry the handle.
            if unread_resource
                && matches!(
                    path.kind,
                    PathKind::StringTransform
                        | PathKind::StringComposition
                        | PathKind::UriSuffix(_)
                        | PathKind::Serialize
                        | PathKind::Encode(_)
                )
            {
                continue;
            }

            if should_ignore_superglobal_fetch(&path.kind, &generated_source.path_types) {
                continue;
            }

            if matches!(path.kind, PathKind::MethodReturn(_))
                && !method_receivers_compatible(
                    generated_source
                        .path_types
                        .iter()
                        .chain(std::iter::once(&path.kind)),
                )
            {
                continue;
            }

            // if we're going through a scalar type guard and the last non-default path was
            // an array or property assignment, skip
            if let PathKind::ScalarTypeGuard = &path.kind
                && has_recent_assignment(&generated_source.path_types)
            {
                continue;
            }

            if let PathKind::RefineSymbol(symbol_id) = &path.kind
                && has_unmatched_property_assignment(symbol_id, &generated_source.path_types)
            {
                continue;
            }

            if should_ignore_array_fetch(
                &path.kind,
                &ArrayDataKind::ArrayKey,
                &generated_source.path_types,
            ) {
                continue;
            }

            if should_ignore_array_fetch(
                &path.kind,
                &ArrayDataKind::ArrayValue,
                &generated_source.path_types,
            ) {
                continue;
            }

            if should_ignore_property_fetch(&path.kind, &generated_source.path_types) {
                continue;
            }

            if !match_sinks {
                for t in source_taints {
                    if let SinkType::Custom(target_id) = t
                        && &to_id.to_string(interner) == target_id
                    {
                        let message = format!(
                            "Data found its way to {} using path {}",
                            target_id,
                            generated_source.get_trace(interner, &config.root_dir)
                        );
                        new_issues.push(Issue::new(
                            IssueKind::TaintedData(Box::new(t.clone())),
                            message,
                            **generated_source.pos.as_ref().unwrap(),
                            &None,
                        ));
                    }
                }
            }

            let (transformed_sources, mut new_taints) = transform_sources(
                generated_source.get_taint_sources(),
                source_taints,
                &path.source_transforms,
            );
            new_taints.extend(path.added_taints.clone());
            new_taints.retain(|t| !path.removed_taints.contains(t));
            if let PathKind::UriSuffix(prefix) = &path.kind
                && prefix.is_proven(uri_prefix_functions)
            {
                new_taints.retain(|t| {
                    !matches!(
                        t,
                        SinkType::CurlUri | SinkType::RedirectUri | SinkType::HtmlAttributeUri
                    )
                });
            }

            let mut new_destination = TaintedNode::from(destination_node);

            new_destination.previous = Some(generated_source.clone());
            new_destination.taint_sinks.clone_from(&new_taints);
            if !transformed_sources.is_empty() {
                new_destination.taint_sources = transformed_sources;
            }
            new_destination
                .specialized_calls
                .clone_from(&generated_source.specialized_calls);

            // Room for the path kinds so far and the new one, not for two times as many.
            let mut new_path_types = Vec::with_capacity(generated_source.path_types.len() + 1);
            new_path_types.extend_from_slice(&generated_source.path_types);

            new_path_types.push(match &path.kind {
                PathKind::RemoveDictKey(_) => PathKind::Default,
                _ => path.kind.clone(),
            });

            new_destination.path_types = new_path_types;
            if let Some(ignored_pairs) = ignored_pairs {
                new_destination.ignored_sink_pairs =
                    ignored_pairs.after_step(generated_source, &new_destination, interner);
            }

            if match_sinks
                && !new_destination.has_unread_resource_content()
                && let Some(sink) = graph.sinks.get(to_id)
                && let DataFlowNodeKind::TaintSink {
                    types,
                    pos: sink_pos,
                    ..
                } = &sink.kind
            {
                let mut matching_sinks = types.clone();
                matching_sinks.retain(|t| new_taints.contains(t));
                if new_destination
                    .has_html_safe_javascript(matches!(path.kind, PathKind::AcceptHtmlSafeJson))
                {
                    matching_sinks.retain(|t| *t != SinkType::JavaScript);
                }

                if !matching_sinks.is_empty() {
                    // States that differ only in their ignored pairs report a finding once,
                    // as the one state that they were before (`dedupe_reports`).
                    let state = ignored_pairs.map(|_| {
                        unmasked_state(generated_source, interner)
                            + "|"
                            + &unmasked_state(&new_destination, interner)
                    });
                    let taint_sources = new_destination.get_taint_sources().to_vec();
                    for taint_source in &taint_sources {
                        for matching_sink in &matching_sinks {
                            if ignored_pairs.is_some_and(|pairs| {
                                pairs.ignores(taint_source, matching_sink, &new_destination)
                            }) || !config.allow_issue_kind_in_file(
                                &IssueKind::TaintedData(Box::new(matching_sink.clone())),
                                interner.lookup(&sink_pos.file_path.0),
                            ) {
                                continue;
                            }

                            new_destination.taint_sinks.retain(|s| s != matching_sink);

                            let message = format!(
                                "Data from {} found its way to {} using path {}",
                                taint_source.get_error_message(),
                                matching_sink.get_error_message(),
                                new_destination.get_trace(interner, &config.root_dir)
                            );
                            new_issues.push(Issue::new(
                                IssueKind::TaintedData(Box::new(matching_sink.clone())),
                                message,
                                *sink_pos,
                                &None,
                            ));
                            if let Some(state) = &state {
                                report_states
                                    .push(format!("{state}|{taint_source}|{matching_sink}"));
                            }
                        }
                    }
                }
            }

            if let Some(ignored_pairs) = ignored_pairs {
                ignored_pairs.keep_relevant(&mut new_destination);
            }
            let source_id = new_destination.get_unique_source_id(interner);

            // Reporting and clearing matched sinks must happen before either
            // visited check, including for paths merged in an earlier batch.
            visit(source_id, new_destination);
        }
    }
}

/// The pairs of `security_analysis.ignore_sink_files`, one bit each. A finding is reported if at
/// least one path, under the rules of the search, from a source of that kind to that sink
/// passes no file of the pair. The search keeps the first path that reaches a state, so the
/// pairs whose files a path has passed are part of its state
/// (`TaintedNode::ignored_sink_pairs`): otherwise a path through such a file that arrives first
/// would hide the finding of a path that does not pass one.
struct IgnoredSinkPairs<'a> {
    pairs: Vec<IgnoredSinkPair<'a>>,
    /// The bits of the pairs whose sink kind an edge can add to a path again.
    addable: Vec<u64>,
}

struct IgnoredSinkPair<'a> {
    source: &'a str,
    sink: &'a str,
    patterns: &'a [glob::Pattern],
}

impl<'a> IgnoredSinkPairs<'a> {
    fn new(config: &'a Config, graph: &DataFlowGraph) -> Option<Self> {
        let mut pairs: Vec<_> = config
            .security_config
            .ignore_sink_files()
            .iter()
            .filter_map(|(pair, patterns)| {
                let (source, sink) = pair.split_once(" -> ")?;
                Some(IgnoredSinkPair {
                    source,
                    sink,
                    patterns: patterns.as_slice(),
                })
            })
            .collect();
        if pairs.is_empty() {
            return None;
        }
        pairs.sort_by(|a, b| (a.source, a.sink).cmp(&(b.source, b.sink)));

        let mut addable_sinks = FxHashSet::default();
        for edges in graph.forward_edges.values() {
            for path in edges.values().flatten() {
                addable_sinks.extend(path.added_taints.iter().map(|sink| sink.to_string()));
                for (_, to) in &path.source_transforms {
                    addable_sinks.extend(
                        get_sinks_for_sources(to)
                            .into_iter()
                            .map(|sink| sink.to_string()),
                    );
                }
            }
        }
        let mut addable = vec![0; pairs.len().div_ceil(64)];
        for (bit, pair) in pairs.iter().enumerate() {
            if addable_sinks.contains(pair.sink) {
                addable[bit / 64] |= 1 << (bit % 64);
            }
        }
        Some(Self { pairs, addable })
    }

    /// The bits of the pairs whose files include `file`, or `None`.
    fn file_bits(&self, file: FilePath, interner: &Interner) -> Option<Vec<u64>> {
        let path = interner.lookup(&file.0);
        let mut bits: Option<Vec<u64>> = None;
        for (bit, pair) in self.pairs.iter().enumerate() {
            if pair.patterns.iter().any(|pattern| pattern.matches(path)) {
                bits.get_or_insert_with(|| vec![0; self.addable.len()])[bit / 64] |=
                    1 << (bit % 64);
            }
        }
        bits
    }

    fn with_source_file(&self, source: Arc<TaintedNode>, interner: &Interner) -> Arc<TaintedNode> {
        let file_bits = source
            .pos
            .as_ref()
            .and_then(|pos| self.file_bits(pos.file_path, interner));
        let Some(bits) = file_bits.and_then(|bits| self.relevant(&source.taint_sinks, bits)) else {
            return source;
        };
        let mut source = (*source).clone();
        source.ignored_sink_pairs = Some(Arc::new(bits));
        Arc::new(source)
    }

    /// The bits of a new step: those of the path so far and those of the step's file.
    /// A step in the file of the step before adds nothing.
    fn after_step(
        &self,
        previous: &TaintedNode,
        step: &TaintedNode,
        interner: &Interner,
    ) -> Option<Arc<Vec<u64>>> {
        let inherited = previous.ignored_sink_pairs.clone();
        let Some(pos) = &step.pos else {
            return inherited;
        };
        if previous.pos.as_ref().map(|previous| previous.file_path) == Some(pos.file_path) {
            return inherited;
        }
        let Some(file_bits) = self.file_bits(pos.file_path, interner) else {
            return inherited;
        };
        let mut bits = inherited.map_or_else(Vec::new, |bits| bits.to_vec());
        bits.resize(bits.len().max(file_bits.len()), 0);
        for (word, file_word) in bits.iter_mut().zip(&file_bits) {
            *word |= file_word;
        }
        trimmed(bits).map(Arc::new)
    }

    /// Whether the path to `node` passed a file of the pair `source -> sink`.
    fn ignores(&self, source: &SourceType, sink: &SinkType, node: &TaintedNode) -> bool {
        let Some(bits) = &node.ignored_sink_pairs else {
            return false;
        };
        let (source, sink) = (source.to_string(), sink.to_string());
        self.pairs.iter().enumerate().any(|(bit, pair)| {
            pair.source == source
                && pair.sink == sink
                && bits
                    .get(bit / 64)
                    .is_some_and(|word| word & (1 << (bit % 64)) != 0)
        })
    }

    /// Drops the bits that can no longer change a finding: those of a pair whose sink kind the
    /// path does not carry and that no edge can add again. States that differ only there merge.
    fn keep_relevant(&self, node: &mut TaintedNode) {
        let Some(bits) = &node.ignored_sink_pairs else {
            return;
        };
        let kept = self.relevant(&node.taint_sinks, bits.to_vec());
        if kept.as_deref() != Some(bits.as_slice()) {
            node.ignored_sink_pairs = kept.map(Arc::new);
        }
    }

    fn relevant(&self, sinks: &[SinkType], mut bits: Vec<u64>) -> Option<Vec<u64>> {
        let sinks: Vec<String> = sinks.iter().map(|sink| sink.to_string()).collect();
        for (bit, pair) in self.pairs.iter().enumerate() {
            let (word, mask) = (bit / 64, 1u64 << (bit % 64));
            if word >= bits.len() {
                break;
            }
            if bits[word] & mask != 0
                && self.addable[word] & mask == 0
                && !sinks.iter().any(|sink| sink == pair.sink)
            {
                bits[word] &= !mask;
            }
        }
        trimmed(bits)
    }
}

/// `bits` without its zero words at the end, or `None` when no bit is set, so that equal sets
/// of bits give equal visit keys.
fn trimmed(mut bits: Vec<u64>) -> Option<Vec<u64>> {
    while bits.last() == Some(&0) {
        bits.pop();
    }
    (!bits.is_empty()).then_some(bits)
}

/// The visit key of `node` without its ignored pairs.
fn unmasked_state(node: &TaintedNode, interner: &Interner) -> String {
    if node.ignored_sink_pairs.is_none() {
        return node.get_unique_source_id(interner);
    }
    let mut node = node.clone();
    node.ignored_sink_pairs = None;
    node.get_unique_source_id(interner)
}

/// Keeps, from `first`, the first issue of each of `report_states` (one for each issue), in
/// frontier order. States that differ only in their ignored pairs were one state before the
/// pairs were part of the state, and that state reported each finding once.
fn dedupe_reports(issues: &mut Vec<Issue>, first: usize, report_states: Vec<String>) {
    let mut seen = FxHashSet::default();
    let mut states = report_states.into_iter();
    let mut index = 0;
    issues.retain(|_| {
        let keep = index < first || states.next().is_none_or(|state| seen.insert(state));
        index += 1;
        keep
    });
}

fn transform_sources(
    sources: &[hakana_code_info::taint::SourceType],
    sinks: &[SinkType],
    transforms: &[(
        hakana_code_info::taint::SourceType,
        hakana_code_info::taint::SourceType,
    )],
) -> (Vec<hakana_code_info::taint::SourceType>, Vec<SinkType>) {
    if transforms.is_empty() {
        return (vec![], sinks.to_vec());
    }
    let transformed: Vec<_> = sources
        .iter()
        .map(|source| {
            transforms
                .iter()
                .find(|(from, _)| from == source)
                .map_or_else(|| source.clone(), |(_, to)| to.clone())
        })
        .collect();
    let old_possible: FxHashSet<_> = sources.iter().flat_map(get_sinks_for_sources).collect();
    let new_possible: FxHashSet<_> = transformed.iter().flat_map(get_sinks_for_sources).collect();
    // Keep prior sanitization for sinks shared by the old and new source kinds,
    // and keep obligations belonging to source kinds that were not transformed.
    let mut new_sinks: Vec<_> = sinks
        .iter()
        .filter(|sink| !old_possible.contains(*sink) || new_possible.contains(*sink))
        .cloned()
        .collect();
    new_sinks.extend(new_possible.difference(&old_possible).cloned());
    (transformed, new_sinks)
}

fn should_ignore_superglobal_fetch(path: &PathKind, previous: &[PathKind]) -> bool {
    let PathKind::ArrayFetch(ArrayDataKind::ArrayValue, key) = path else {
        return false;
    };
    let mut depth = 0i32;
    for step in previous.iter().rev() {
        match step {
            PathKind::ArrayFetch(ArrayDataKind::ArrayValue, _)
            | PathKind::UnknownArrayFetch(ArrayDataKind::ArrayValue) => depth += 1,
            PathKind::ArrayAssignment(ArrayDataKind::ArrayValue, _)
            | PathKind::UnknownArrayAssignment(ArrayDataKind::ArrayValue) => depth -= 1,
            PathKind::Serialize
            | PathKind::Encode(hakana_code_info::data_flow::path::ValueEncoding::HtmlSafeJson) => {
                return false;
            }
            PathKind::Superglobal(name) => {
                return match name.as_str() {
                    "_SERVER" if depth == 0 => !hakana_code_info::taint::is_request_server_key(key),
                    "_FILES" if depth == 1 => {
                        !matches!(key.as_str(), "name" | "type" | "full_path")
                    }
                    _ => false,
                };
            }
            _ => {}
        }
    }
    false
}

fn has_recent_assignment(generated_path_types: &[PathKind]) -> bool {
    let filtered_paths = generated_path_types
        .iter()
        .rev()
        .filter(|t| !matches!(t, PathKind::Default));

    let mut nesting = 0;

    for filtered_path in filtered_paths {
        match filtered_path {
            PathKind::ArrayAssignment(_, _)
            | PathKind::UnknownArrayAssignment(_)
            | PathKind::PropertyAssignment(_, _)
            | PathKind::UnknownPropertyAssignment => {
                if nesting == 0 {
                    return true;
                }

                nesting -= 1;
            }
            PathKind::ArrayFetch(_, _)
            | PathKind::UnknownArrayFetch(_)
            | PathKind::PropertyFetch(_, _)
            | PathKind::UnknownPropertyFetch => {
                nesting += 1;
            }
            PathKind::Serialize
            | PathKind::Encode(hakana_code_info::data_flow::path::ValueEncoding::HtmlSafeJson) => {
                return false;
            }
            _ => (),
        }
    }

    false
}

fn has_unmatched_property_assignment(symbol: &StrId, generated_path_types: &[PathKind]) -> bool {
    let filtered_paths = generated_path_types
        .iter()
        .rev()
        .filter(|t| !matches!(t, PathKind::Default));

    let mut nesting = 0;

    for filtered_path in filtered_paths {
        match filtered_path {
            PathKind::PropertyAssignment(assignment_symbol, _) => {
                if assignment_symbol == symbol {
                    if nesting == 0 {
                        return false;
                    }

                    nesting -= 1;
                }
            }
            PathKind::UnknownPropertyAssignment => {
                if nesting == 0 {
                    return false;
                }

                nesting -= 1;
            }
            PathKind::PropertyFetch(fetch_symbol, _) => {
                if fetch_symbol == symbol {
                    nesting += 1;
                }
            }
            PathKind::UnknownPropertyFetch => {
                nesting += 1;
            }
            PathKind::Serialize
            | PathKind::Encode(hakana_code_info::data_flow::path::ValueEncoding::HtmlSafeJson) => {
                return false;
            }
            _ => (),
        }
    }

    true
}

fn method_receivers_compatible<'a>(paths: impl Iterator<Item = &'a PathKind>) -> bool {
    hakana_code_info::data_flow::path::method_receiver_bindings(paths).is_some()
}

fn should_ignore_array_fetch(
    path_type: &PathKind,
    match_type: &ArrayDataKind,
    previous_path_types: &[PathKind],
) -> bool {
    if matches!(
        path_type,
        PathKind::ArrayFetch(inner, _) | PathKind::UnknownArrayFetch(inner)
            if inner == match_type
    ) {
        let mut fetch_nesting = 0;

        for previous_path_type in previous_path_types.iter().rev() {
            match &previous_path_type {
                PathKind::UnknownArrayAssignment(inner) | PathKind::ArrayAssignment(inner, _) => {
                    if fetch_nesting > 0 {
                        fetch_nesting -= 1;
                        continue;
                    }
                    if inner != match_type {
                        return true;
                    }
                    return matches!(
                        (path_type, previous_path_type),
                        (PathKind::ArrayFetch(_, fetched_key), PathKind::ArrayAssignment(_, assigned_key))
                            if fetched_key != assigned_key
                    );
                }
                PathKind::UnknownArrayFetch(_) | PathKind::ArrayFetch(_, _) => {
                    fetch_nesting += 1;
                }
                PathKind::Serialize
                | PathKind::Encode(
                    hakana_code_info::data_flow::path::ValueEncoding::HtmlSafeJson,
                ) => return false,
                _ => {}
            }
        }
    }

    if let PathKind::RemoveDictKey(key_name) = path_type
        && match_type == &ArrayDataKind::ArrayValue
        && let Some(PathKind::ArrayAssignment(ArrayDataKind::ArrayValue, assigned_name)) =
            previous_path_types.iter().rfind(|t| {
                !matches!(
                    t,
                    PathKind::Default
                        | PathKind::MethodReturn(_)
                        | PathKind::StringTransform
                        | PathKind::StringComposition
                        | PathKind::UriSuffix(_)
                        | PathKind::AcceptHtmlSafeJson
                )
            })
        && assigned_name == key_name
    {
        return true;
    }

    false
}

fn should_ignore_property_fetch(path_type: &PathKind, previous_path_types: &[PathKind]) -> bool {
    // arraykey-fetch requires a matching arraykey-assignment at the same level
    // otherwise the tainting is not valid
    if let PathKind::PropertyFetch(_, _) = path_type {
        let mut fetch_nesting = 0;

        for previous_path_type in previous_path_types.iter().rev() {
            match &previous_path_type {
                PathKind::UnknownPropertyAssignment => {
                    if fetch_nesting == 0 {
                        return false;
                    }

                    fetch_nesting -= 1;
                }
                PathKind::PropertyAssignment(_, previous_assignment_value) => {
                    if fetch_nesting > 0 {
                        fetch_nesting -= 1;
                        continue;
                    }

                    if let PathKind::PropertyFetch(_, fetch_value) = &path_type
                        && fetch_value == previous_assignment_value
                    {
                        return false;
                    }

                    return true;
                }
                PathKind::UnknownPropertyFetch | PathKind::PropertyFetch(_, _) => {
                    fetch_nesting += 1;
                }
                _ => {}
            }
        }
    }

    false
}

#[derive(Debug, Clone)]
struct TaintedNode {
    id: DataFlowNodeId,
    pos: Option<Arc<HPos>>,
    is_specialized: bool,
    taint_sources: Vec<SourceType>,
    taint_sinks: Vec<SinkType>,
    previous: Option<Arc<TaintedNode>>,
    path_types: Vec<PathKind>,
    specialized_calls: FxHashMap<(FilePath, u32), FxHashSet<DataFlowNodeId>>,
    /// The `security_analysis.ignore_sink_files` pairs whose files this path has passed, one
    /// bit each, as the security search sets them; `None` when there are none. Part of the
    /// visit key: a path that passed such a file and one that did not must not merge.
    ignored_sink_pairs: Option<Arc<Vec<u64>>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum JavaScriptValueState {
    Unknown,
    JsonExpression,
    ComposedJson,
}

impl TaintedNode {
    fn has_unread_resource_content(&self) -> bool {
        self.path_types
            .iter()
            .rev()
            .find_map(|path| match path {
                PathKind::ResourceContent => Some(true),
                PathKind::ReadResource => Some(false),
                _ => None,
            })
            .unwrap_or(false)
    }

    /// Encoding belongs to a particular route through the graph. An encoded
    /// alternative cannot sanitize an unencoded alternative at the same node.
    fn javascript_value_state(&self) -> JavaScriptValueState {
        use JavaScriptValueState::*;
        let mut state = Unknown;
        for step in &self.path_types {
            match step {
                PathKind::Encode(ValueEncoding::HtmlSafeJson) => state = JsonExpression,
                PathKind::StringComposition | PathKind::UriSuffix(_) => {
                    if state != Unknown {
                        state = ComposedJson;
                    }
                }
                PathKind::StringTransform
                | PathKind::Serialize
                | PathKind::ArrayFetch(..)
                | PathKind::UnknownArrayFetch(..)
                | PathKind::PropertyFetch(..)
                | PathKind::UnknownPropertyFetch => state = Unknown,
                _ => {}
            }
        }
        state
    }

    fn has_html_safe_javascript(&self, accepts_composed_json: bool) -> bool {
        match self.javascript_value_state() {
            JavaScriptValueState::JsonExpression => true,
            JavaScriptValueState::ComposedJson => accepts_composed_json,
            JavaScriptValueState::Unknown => false,
        }
    }

    fn get_trace(&self, interner: &Interner, root_dir: &str) -> String {
        let mut source_descriptor = format!(
            "{}{}",
            self.id.to_trace_label(interner, root_dir),
            if let Some(pos) = &self.pos {
                format!(
                    " ({}:{}:{})",
                    &pos.file_path.get_relative_path(interner, root_dir),
                    pos.start_line,
                    pos.start_column
                )
            } else {
                "".to_string()
            }
        );

        if let Some(previous_source) = &self.previous {
            let path = self.path_types.iter().last();
            source_descriptor = format!(
                "{} {} {}",
                previous_source.get_trace(interner, root_dir),
                if let Some(path) = path {
                    format!("--{}-->", path)
                } else {
                    "-->".to_string()
                },
                source_descriptor
            );
        }

        source_descriptor
    }

    fn get_taint_sources(&self) -> &Vec<SourceType> {
        if !self.taint_sources.is_empty() {
            return &self.taint_sources;
        }

        if let Some(previous_source) = &self.previous {
            return previous_source.get_taint_sources();
        }

        &self.taint_sources
    }

    fn from(node: &DataFlowNode) -> Self {
        match &node.kind {
            DataFlowNodeKind::Vertex {
                pos,
                is_specialized,
                ..
            } => TaintedNode {
                id: node.id.clone(),
                pos: pos.as_ref().map(|p| Arc::new(*p)),
                is_specialized: *is_specialized,
                taint_sinks: vec![],
                previous: None,
                path_types: Vec::new(),
                specialized_calls: FxHashMap::default(),
                ignored_sink_pairs: None,
                taint_sources: vec![],
            },
            DataFlowNodeKind::TaintSource { pos, types, .. } => {
                let mut sinks = vec![];

                for source_type in types {
                    sinks.extend(get_sinks_for_sources(source_type));
                }

                TaintedNode {
                    id: node.id.clone(),
                    pos: pos.as_ref().map(|p| Arc::new(*p)),
                    is_specialized: false,
                    taint_sinks: sinks,
                    previous: None,
                    path_types: Vec::new(),
                    specialized_calls: FxHashMap::default(),
                    ignored_sink_pairs: None,
                    taint_sources: types.clone(),
                }
            }
            DataFlowNodeKind::TaintSink { pos, types, .. } => TaintedNode {
                id: node.id.clone(),
                pos: Some(Arc::new(*pos)),
                // A parameter can be both a sink and an input to its function
                // body. Preserve the call context when following that input.
                is_specialized: matches!(node.id, DataFlowNodeId::SpecializedFunctionLikeArg(..)),
                taint_sinks: types.clone(),
                taint_sources: vec![],
                previous: None,
                path_types: Vec::new(),
                specialized_calls: FxHashMap::default(),
                ignored_sink_pairs: None,
            },
            DataFlowNodeKind::DataSource { pos, target_id, .. } => TaintedNode {
                id: node.id.clone(),
                pos: Some(Arc::new(*pos)),
                is_specialized: false,
                taint_sinks: vec![SinkType::Custom(target_id.clone())],
                previous: None,
                path_types: Vec::new(),
                specialized_calls: FxHashMap::default(),
                ignored_sink_pairs: None,
                taint_sources: vec![],
            },
            _ => {
                panic!("Unrecognised node kind {:#?}", node.kind);
            }
        }
    }

    fn get_unique_source_id(&self, interner: &Interner) -> String {
        let mut id = self.id.to_string(interner)
            + "|"
            + self
                .path_types
                .iter()
                .filter(|t| {
                    !matches!(
                        t,
                        PathKind::Default
                            | PathKind::MethodReturn(_)
                            | PathKind::StringTransform
                            | PathKind::StringComposition
                            | PathKind::UriSuffix(_)
                            | PathKind::AcceptHtmlSafeJson
                    )
                })
                .map(|k| k.to_unique_string())
                .collect::<Vec<_>>()
                .join("-")
                .as_str()
            + "|";

        for taint_type in self
            .taint_sinks
            .iter()
            .map(|t| t.to_string())
            .collect::<BTreeSet<_>>()
        {
            id += "-";
            id += taint_type.as_str();
        }

        id += "|";

        for source in self
            .get_taint_sources()
            .iter()
            .map(|s| s.to_string())
            .collect::<BTreeSet<_>>()
        {
            id += &source;
            id += ",";
        }
        id += "|";

        for specialization in self
            .specialized_calls
            .iter()
            .map(|t| format!("{}:{}", t.0.0.0.0, t.0.1))
            .collect::<BTreeSet<_>>()
        {
            id += "-";
            id += &specialization;
        }

        id.push_str(match self.javascript_value_state() {
            JavaScriptValueState::Unknown => "|js:unknown",
            JavaScriptValueState::JsonExpression => "|js:json",
            JavaScriptValueState::ComposedJson => "|js:composed-json",
        });
        if let Some(bindings) = method_receiver_bindings(self.path_types.iter())
            && !bindings.is_empty()
        {
            id.push_str(&format!("|receivers:{bindings:?}"));
        }
        if let Some(bits) = &self.ignored_sink_pairs {
            id.push_str("|ignored:");
            id.push_str(
                &bits
                    .iter()
                    .map(|word| format!("{word:x}"))
                    .collect::<Vec<_>>()
                    .join("."),
            );
        }
        id
    }
}
