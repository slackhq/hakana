use hakana_code_info::data_flow::node::DataFlowNodeId;
use hakana_code_info::data_flow::node::DataFlowNodeKind;
use hakana_str::Interner;
use hakana_str::StrId;
use itertools::Itertools;
use log::{Level, info, log_enabled};
#[cfg(not(target_arch = "wasm32"))]
use rayon::prelude::*;
use rustc_hash::FxHashMap;
use rustc_hash::FxHashSet;
use std::hash::{Hash, Hasher};
use std::sync::Arc;
use std::time::Instant;

use super::search_graph::SearchGraph;
use super::workers::Workers;
use crate::config::Config;
use hakana_code_info::code_location::FilePath;
use hakana_code_info::data_flow::path::ArrayDataKind;
use hakana_code_info::data_flow::path::PathKind;
use hakana_code_info::data_flow::program_graph::ProgramGraph;
use hakana_code_info::data_flow::stable_order::call_key;
use hakana_code_info::data_flow::tainted_node::TaintedNode;
use hakana_code_info::issue::Issue;
use hakana_code_info::issue::IssueKind;
use hakana_code_info::taint::{SinkType, SourceType, get_sinks_for_sources};

pub fn find_tainted_data(
    program: &ProgramGraph,
    config: &Config,
    interner: &Interner,
    threads: u8,
) -> Vec<Issue> {
    let mut new_issues = vec![];
    let executor = FrontierExecutor::new(threads);
    let graph = SearchGraph::new(program, interner, &Workers::new(threads));

    let sources = graph
        .sources
        .iter()
        .map(|(_, v)| Arc::new(TaintedNode::from(v)))
        .collect::<Vec<_>>();

    info!("Security analysis: detecting paths");
    info!(" - initial sources count: {}", sources.len());
    info!(" - initial sinks count:   {}", graph.sinks.len());

    find_paths_to_sinks(
        sources,
        &graph,
        config,
        &mut new_issues,
        true,
        interner,
        true,
        &executor,
    );

    sort_issues(&mut new_issues, interner);
    new_issues
}

/// Graph/interner insertion order can vary between scans. Keep independent
/// source findings at the same sink stable in reports and snapshots.
fn sort_issues(issues: &mut [Issue], interner: &Interner) {
    issues.sort_by(|a, b| {
        let file = |issue: &Issue| interner.lookup(&issue.pos.file_path.0);
        file(a)
            .cmp(file(b))
            .then_with(|| a.pos.cmp(&b.pos))
            .then_with(|| a.description.cmp(&b.description))
    });
}

pub fn find_connections(
    program: &ProgramGraph,
    config: &Config,
    interner: &Interner,
    threads: u8,
) -> Vec<Issue> {
    let mut new_issues = vec![];
    let executor = FrontierExecutor::new(threads);
    let graph = SearchGraph::new(program, interner, &Workers::new(threads));

    let sources = graph
        .sources
        .iter()
        .filter(|(_, v)| matches!(v.kind, DataFlowNodeKind::DataSource { .. }))
        .map(|(_, v)| Arc::new(TaintedNode::from(v)))
        .collect::<Vec<_>>();

    info!(" - initial sources count: {}", sources.len());

    find_paths_to_sinks(
        sources,
        &graph,
        config,
        &mut new_issues,
        false,
        interner,
        false,
        &executor,
    );

    sort_issues(&mut new_issues, interner);
    new_issues
}

fn find_paths_to_sinks(
    mut sources: Vec<Arc<TaintedNode>>,
    graph: &SearchGraph,
    config: &Config,
    new_issues: &mut Vec<Issue>,
    match_sinks: bool,
    interner: &Interner,
    prune_unreachable: bool,
    executor: &FrontierExecutor,
) {
    let ignored_pairs = match_sinks
        .then(|| IgnoredSinkPairs::new(config, graph))
        .flatten();
    if let Some(ignored_pairs) = &ignored_pairs {
        sources = sources
            .into_iter()
            .map(|source| ignored_pairs.with_source_file(source, interner))
            .collect();
    }
    let first_issue = new_issues.len();
    let mut report_states = vec![];

    // Backward BFS is deliberately context-insensitive: it over-approximates
    // reachability. The forward BFS still validates every field, sanitizer and
    // call-context transition, so pruning cannot create an invalid witness.
    let sink_reachable = (match_sinks && prune_unreachable).then(|| nodes_reaching_sinks(graph));
    if let Some(reachable) = &sink_reachable {
        let before = sources.len();
        sources.retain(|source| reachable.contains(&reachability_id(&source.id)));
        info!(
            " - backward reachability retained {} of {} sources",
            sources.len(),
            before
        );
    }
    let mut seen_sources = VisitedSet::new();
    let uri_prefix_functions =
        hakana_code_info::data_flow::uri_prefix::resolve(graph.uri_prefix_returns);

    for source in &sources {
        seen_sources.insert(StateKey::new(source.get_unique_source_id(interner)));
    }

    info!(" - forward traversal workers: {}", executor.workers());

    if !match_sinks || !graph.sinks.is_empty() {
        for _ in 0..config.security_config.max_depth {
            if !sources.is_empty() {
                let now = if log_enabled!(Level::Debug) {
                    Some(Instant::now())
                } else {
                    None
                };
                let mut actual_source_count = 0;
                let mut new_sources = Vec::new();

                let mut file_nodes = FxHashMap::default();

                if executor.workers() == 1 {
                    // Merge immediately and release each old frontier reference
                    // as we go. The synchronous path needs no candidate buffers.
                    for source in sources {
                        actual_source_count += expand_source(
                            source,
                            graph,
                            config,
                            &uri_prefix_functions,
                            sink_reachable.as_ref(),
                            ignored_pairs.as_ref(),
                            match_sinks,
                            interner,
                            new_issues,
                            &mut report_states,
                            &mut |id, destination| {
                                if seen_sources.insert(StateKey::new(id)) {
                                    if let Some(pos) = &destination.pos {
                                        *file_nodes
                                            .entry((pos.file_path, pos.start_line))
                                            .or_insert(0) += 1;
                                    }
                                    new_sources.push(Arc::new(destination));
                                }
                            },
                        );
                    }
                } else {
                    // Bound speculative expansion to a batch rather than buffering
                    // the entire next frontier. The visited set is read-only while
                    // workers run, then updated in original source/edge order.
                    let batch_size = FRONTIER_BATCH_PER_WORKER * executor.workers();
                    let mut rest = sources.into_iter();
                    loop {
                        let batch: Vec<Arc<TaintedNode>> = rest.by_ref().take(batch_size).collect();
                        if batch.is_empty() {
                            break;
                        }
                        let expansions = executor.expand(&batch, |source| {
                            let mut expansion = Expansion::default();
                            expansion.source_count = expand_source(
                                source.clone(),
                                graph,
                                config,
                                &uri_prefix_functions,
                                sink_reachable.as_ref(),
                                ignored_pairs.as_ref(),
                                match_sinks,
                                interner,
                                &mut expansion.issues,
                                &mut expansion.report_states,
                                &mut |id, destination| {
                                    let key = StateKey::new(id);
                                    if !seen_sources.contains(&key) {
                                        expansion.destinations.push((key, Arc::new(destination)));
                                    }
                                },
                            );
                            expansion
                        });
                        let mut keys = Vec::new();
                        let mut destinations = Vec::new();
                        for expansion in expansions {
                            actual_source_count += expansion.source_count;
                            new_issues.extend(expansion.issues);
                            report_states.extend(expansion.report_states);
                            for (key, destination) in expansion.destinations {
                                keys.push(key);
                                destinations.push(destination);
                            }
                        }
                        let is_new = executor.insert_visited(&mut seen_sources, keys);
                        for (destination, is_new) in destinations.into_iter().zip(is_new) {
                            if is_new {
                                if let Some(pos) = &destination.pos {
                                    *file_nodes
                                        .entry((pos.file_path, pos.start_line))
                                        .or_insert(0) += 1;
                                }
                                new_sources.push(destination);
                            }
                        }
                        // The nodes of this batch are done, and the new nodes keep short
                        // copies of them. Free them now, on the workers: a frontier can
                        // have millions of nodes, and the next one grows meanwhile.
                        executor.free(batch);
                        #[cfg(test)]
                        BATCH_FREED.with(|hook| {
                            if let Some(hook) = hook.borrow_mut().as_mut() {
                                hook();
                            }
                        });
                    }
                }

                info!(
                    " - generated {} new destinations from {} sources{}",
                    new_sources.len(),
                    actual_source_count,
                    if let Some(now) = now {
                        let elapsed = now.elapsed();
                        format!(" in {:.2?}", elapsed)
                    } else {
                        "".to_string()
                    }
                );

                let top_files = file_nodes.iter().sorted_by(|a, b| b.1.cmp(a.1)).take(5);

                for top_file in top_files {
                    if *top_file.1 > 10000 {
                        info!(
                            "   - {} in {}:{}",
                            top_file.1,
                            top_file.0.0.get_relative_path(interner, &config.root_dir),
                            top_file.0.1,
                        );
                    }
                }

                #[cfg(test)]
                FRONTIER_LOG.with(|log| {
                    if let Some(log) = log.borrow_mut().as_mut() {
                        log.push(new_sources.clone());
                    }
                });

                sources = new_sources;
            } else {
                break;
            }
        }
    }

    if ignored_pairs.is_some() {
        dedupe_reports(new_issues, first_issue, report_states);
    }

    // Freeing the visited set and the last frontier (and through it each node
    // on a path to it) takes seconds on one core for a large program. Free them
    // on another thread, so that the caller can report the issues meanwhile.
    #[cfg(any(test, debug_assertions))]
    info!(
        " - state ids: {} states, no two different ids with the same key",
        seen_sources.checked_ids()
    );

    #[cfg(not(target_arch = "wasm32"))]
    {
        let visited = (sources, seen_sources, sink_reachable);
        // If no thread can start, the closure is dropped here, and the data with it.
        let _ = std::thread::Builder::new().spawn(move || drop(visited));
    }
}

#[cfg(test)]
thread_local! {
    /// Tests only: when set, the new frontier of each traversal step, in order.
    static FRONTIER_LOG: std::cell::RefCell<Option<Vec<Vec<Arc<TaintedNode>>>>> =
        std::cell::RefCell::new(None);
    /// Tests only: when set, called each time the nodes of a parallel batch are freed.
    static BATCH_FREED: std::cell::RefCell<Option<Box<dyn FnMut()>>> =
        std::cell::RefCell::new(None);
}

/// Frontier nodes in each parallel batch, for each worker. A batch ends when its
/// slowest node is expanded, and a few nodes take hundreds of times longer than
/// the others: with too few nodes for each worker, the other workers wait for
/// them. The result does not depend on the batch size.
const FRONTIER_BATCH_PER_WORKER: usize = 1024;

/// A private pool respects --threads without changing Rayon's process-wide pool.
/// WebAssembly and --threads 1 merge destinations synchronously as they expand.
struct FrontierExecutor {
    #[cfg(not(target_arch = "wasm32"))]
    pool: Option<rayon::ThreadPool>,
}

impl FrontierExecutor {
    fn new(threads: u8) -> Self {
        #[cfg(not(target_arch = "wasm32"))]
        {
            let pool = if threads > 1 {
                match rayon::ThreadPoolBuilder::new()
                    .num_threads(usize::from(threads))
                    .thread_name(|i| format!("hakana-dataflow-{i}"))
                    .build()
                {
                    Ok(pool) => Some(pool),
                    Err(error) => {
                        log::warn!("Cannot start dataflow workers; using one thread: {error}");
                        None
                    }
                }
            } else {
                None
            };
            Self { pool }
        }
        #[cfg(target_arch = "wasm32")]
        {
            let _ = threads;
            Self {}
        }
    }

    fn workers(&self) -> usize {
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(pool) = &self.pool {
            return pool.current_num_threads();
        }
        1
    }

    fn expand(
        &self,
        sources: &[Arc<TaintedNode>],
        expand: impl Fn(&Arc<TaintedNode>) -> Expansion + Sync + Send,
    ) -> Vec<Expansion> {
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(pool) = &self.pool {
            // Indexed collection preserves frontier order independently of
            // scheduling. Racing to insert visited states would change witnesses.
            return pool.install(|| sources.par_iter().map(expand).collect());
        }
        sources.iter().map(expand).collect()
    }

    /// Frees the nodes of a batch that is done, on the workers.
    fn free(&self, batch: Vec<Arc<TaintedNode>>) {
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(pool) = &self.pool {
            pool.install(|| batch.into_par_iter().for_each(drop));
            return;
        }
        drop(batch);
    }

    /// Adds the keys to the visited set in their order, and says for each one whether it
    /// was new. Each shard takes its own keys on a thread, in their order.
    fn insert_visited(&self, visited: &mut VisitedSet, keys: Vec<StateKey>) -> Vec<bool> {
        let mut is_new = vec![false; keys.len()];
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(pool) = &self.pool {
            let mut by_shard = (0..VisitedSet::SHARDS)
                .map(|_| Vec::new())
                .collect::<Vec<_>>();
            for (index, key) in keys.into_iter().enumerate() {
                by_shard[key.shard()].push((index, key));
            }
            let accepted: Vec<Vec<usize>> = pool.install(|| {
                visited
                    .shards
                    .par_iter_mut()
                    .zip(by_shard)
                    .map(|(shard, keys)| {
                        keys.into_iter()
                            .filter_map(|(index, key)| shard.insert(key).then_some(index))
                            .collect::<Vec<_>>()
                    })
                    .collect()
            });
            for index in accepted.into_iter().flatten() {
                is_new[index] = true;
            }
            return is_new;
        }
        for (index, key) in keys.into_iter().enumerate() {
            is_new[index] = visited.insert(key);
        }
        is_new
    }
}

/// The key of a state in the visited set: a 128-bit hash of its id (`get_unique_source_id`).
/// A large program has millions of states, and their ids are hundreds of bytes each, so the
/// set keeps the hashes and not the ids.
///
/// The hash is two SipHash values of the id, each with its own prefix byte. The search
/// assumes that the two values are independent, so that two different ids get the same key
/// with a probability of about 2^-128. If two ids did share a key, the search would take the
/// second state for one that it has seen, and would not follow it. The keys do not depend on
/// the run, so such a pair would be the same on each run. Debug builds and tests keep the
/// ids too, and stop if two different ids share a key.
struct StateKey {
    hash: u128,
    #[cfg(any(test, debug_assertions))]
    id: String,
}

impl StateKey {
    fn new(id: String) -> Self {
        let half = |prefix: u8| {
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            prefix.hash(&mut hasher);
            id.hash(&mut hasher);
            hasher.finish()
        };
        let hash = (u128::from(half(0)) << 64) | u128::from(half(1));
        Self {
            hash,
            #[cfg(any(test, debug_assertions))]
            id,
        }
    }

    /// The shard of the key: bits of its high half. The sets hash the whole key again for
    /// their buckets.
    fn shard(&self) -> usize {
        ((self.hash >> 64) as usize) % VisitedSet::SHARDS
    }
}

#[derive(Default)]
struct VisitedShard {
    keys: FxHashSet<u128>,
    /// Debug builds and tests only: the id of each key.
    #[cfg(any(test, debug_assertions))]
    ids: FxHashMap<u128, String>,
}

impl VisitedShard {
    fn contains(&self, key: &StateKey) -> bool {
        let seen = self.keys.contains(&key.hash);
        #[cfg(any(test, debug_assertions))]
        if seen {
            self.check(key);
        }
        seen
    }

    fn insert(&mut self, key: StateKey) -> bool {
        let is_new = self.keys.insert(key.hash);
        #[cfg(any(test, debug_assertions))]
        if is_new {
            self.ids.insert(key.hash, key.id);
        } else {
            self.check(&key);
        }
        is_new
    }

    /// Stops if the key is in the set for a different id.
    #[cfg(any(test, debug_assertions))]
    fn check(&self, key: &StateKey) {
        let seen = self.ids.get(&key.hash);
        assert!(
            seen == Some(&key.id),
            "two state ids have the same key {:032x}: {seen:?} and {:?}",
            key.hash,
            key.id
        );
    }
}

/// The states that the forward traversal has seen, by their keys. The set is split by bits
/// of the key, so that the keys of a batch can go in on several threads. Whether a key is
/// new depends only on the earlier keys of its own shard, so the result is the same as with
/// one set, when each shard takes its keys in frontier order.
struct VisitedSet {
    shards: Vec<VisitedShard>,
}

impl VisitedSet {
    const SHARDS: usize = 64;

    fn new() -> Self {
        Self {
            shards: (0..Self::SHARDS).map(|_| VisitedShard::default()).collect(),
        }
    }

    fn contains(&self, key: &StateKey) -> bool {
        self.shards[key.shard()].contains(key)
    }

    fn insert(&mut self, key: StateKey) -> bool {
        self.shards[key.shard()].insert(key)
    }

    /// Debug builds and tests only: the number of states whose ids the set has checked.
    #[cfg(any(test, debug_assertions))]
    fn checked_ids(&self) -> usize {
        self.shards.iter().map(|shard| shard.ids.len()).sum()
    }
}

#[derive(Default)]
struct Expansion {
    destinations: Vec<(StateKey, Arc<TaintedNode>)>,
    issues: Vec<Issue>,
    report_states: Vec<String>,
    source_count: usize,
}

fn expand_source(
    source: Arc<TaintedNode>,
    graph: &SearchGraph,
    config: &Config,
    uri_prefix_functions: &FxHashSet<
        hakana_code_info::functionlike_identifier::FunctionLikeIdentifier,
    >,
    sink_reachable: Option<&FxHashSet<DataFlowNodeId>>,
    ignored_pairs: Option<&IgnoredSinkPairs>,
    match_sinks: bool,
    interner: &Interner,
    new_issues: &mut Vec<Issue>,
    report_states: &mut Vec<String>,
    visit: &mut impl FnMut(String, TaintedNode),
) -> usize {
    let now = log_enabled!(Level::Debug).then(Instant::now);
    let generated_sources = get_specialized_sources(graph, source.clone(), interner);
    let source_count = generated_sources.len();
    for generated_source in generated_sources {
        get_child_nodes(
            graph,
            config,
            uri_prefix_functions,
            &generated_source,
            &source.taint_sinks,
            new_issues,
            report_states,
            sink_reachable,
            ignored_pairs,
            match_sinks,
            interner,
            visit,
        );
    }
    if let Some(now) = now {
        let elapsed = now.elapsed();
        if elapsed.as_millis() > 100 {
            info!(
                "    - took {:.2?} to generate from {}",
                elapsed,
                source.id.to_string(interner)
            );
        }
    }
    source_count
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

fn nodes_reaching_sinks(graph: &SearchGraph) -> FxHashSet<DataFlowNodeId> {
    let mut predecessors: FxHashMap<DataFlowNodeId, Vec<DataFlowNodeId>> = FxHashMap::default();
    for (from, edges) in graph.all_edges() {
        for edge in edges {
            if edge.path.kind != PathKind::Aggregate {
                predecessors
                    .entry(reachability_id(&graph.id(edge.to)))
                    .or_default()
                    .push(reachability_id(&graph.id(from)));
            }
        }
    }
    let sinks = graph.sinks.keys();
    let mut reachable: FxHashSet<_> = sinks
        .map(|sink| reachability_id(&graph.id(*sink)))
        .collect();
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
    graph: &SearchGraph,
    source: Arc<TaintedNode>,
    interner: &Interner,
) -> Vec<Arc<TaintedNode>> {
    let mut generated_sources = vec![];

    if graph.has_edges(&source.id) {
        generated_sources.push(source.clone());
    }

    if source.is_specialized {
        let (unspecialized_id, specialization_key) = source.id.unspecialize();
        if graph.has_edges(&unspecialized_id) {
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
    } else if let Some(specializations) = graph.specializations(&source.id) {
        for specialization in specializations {
            if source.specialized_calls.is_empty()
                || source.specialized_calls.contains_key(&specialization)
            {
                let new_id = source.id.specialize(specialization.0, specialization.1);

                if graph.has_edges(&new_id) {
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

                if graph.has_edges(&new_forward_edge_id) {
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
    graph: &SearchGraph,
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
    let forward_edges = graph.edges(&generated_source.id);
    if !forward_edges.is_empty() {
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

        // The step before each new node in its trace, made when the first new node needs it.
        let mut trace_parent: Option<Arc<TaintedNode>> = None;

        for edge in forward_edges {
            let path = edge.path;
            let to_id = &*graph.id(edge.to);
            if sink_reachable.is_some_and(|reachable| !reachable.contains(&reachability_id(to_id)))
            {
                continue;
            }
            let destination_node = graph.node(edge.to).unwrap_or_else(|| {
                panic!("nothing found for {}", to_id.to_string(interner));
            });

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

            new_destination.previous = Some(
                trace_parent
                    .get_or_insert_with(|| Arc::new(trace_step(generated_source)))
                    .clone(),
            );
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
                && let Some(sink) = graph.sink(edge.to)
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

/// `node` as a step in the trace of the nodes after it. The nodes after a node read only
/// these parts of it: its label, its position and its last path kind (`get_trace`), its
/// source kinds (`get_taint_sources`), and its position (`allow_data_from_source_in_file`).
/// The other search state of a node (all its path kinds, its sink kinds, its specialized
/// calls, its ignored pairs) is read only while the node itself is expanded. So the nodes
/// after it keep this copy, and the node is freed with its frontier: otherwise each state
/// would stay in memory, with a list of path kinds as long as its path, until the search ends.
fn trace_step(node: &TaintedNode) -> TaintedNode {
    TaintedNode {
        id: node.id.clone(),
        pos: node.pos.clone(),
        is_specialized: node.is_specialized,
        taint_sources: node.taint_sources.clone(),
        taint_sinks: vec![],
        previous: node.previous.clone(),
        path_types: node.path_types.last().cloned().into_iter().collect(),
        specialized_calls: FxHashMap::default(),
        ignored_sink_pairs: None,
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
    fn new(config: &'a Config, graph: &SearchGraph) -> Option<Self> {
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
        for (_, edges) in graph.all_edges() {
            for path in edges.iter().map(|edge| edge.path) {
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

pub(crate) fn should_ignore_array_fetch(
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

pub(crate) fn should_ignore_property_fetch(
    path_type: &PathKind,
    previous_path_types: &[PathKind],
) -> bool {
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

#[cfg(test)]
mod security_search_tests {
    use super::*;
    use hakana_code_info::code_location::{FilePath, HPos};
    use hakana_code_info::data_flow::graph::{DataFlowGraph, GraphKind, WholeProgramKind};
    use hakana_code_info::data_flow::node::DataFlowNode;
    use hakana_code_info::function_context::FunctionLikeIdentifier;
    use hakana_code_info::taint::SourceType;

    // These have the names of what they test, and take the graph of one function.

    fn find_tainted_data(
        graph: &DataFlowGraph,
        config: &Config,
        interner: &Interner,
        threads: u8,
    ) -> Vec<Issue> {
        super::find_tainted_data(&graph.clone().into(), config, interner, threads)
    }

    fn find_connections(
        graph: &DataFlowGraph,
        config: &Config,
        interner: &Interner,
        threads: u8,
    ) -> Vec<Issue> {
        super::find_connections(&graph.clone().into(), config, interner, threads)
    }

    fn nodes_reaching_sinks(
        graph: &DataFlowGraph,
        interner: &Interner,
    ) -> FxHashSet<DataFlowNodeId> {
        let program = graph.clone().into();
        super::nodes_reaching_sinks(&SearchGraph::new(&program, interner, &Workers::new(1)))
    }

    /// The search from these sources in this order.
    fn find_paths_to_sinks(
        sources: Vec<Arc<TaintedNode>>,
        graph: &DataFlowGraph,
        config: &Config,
        new_issues: &mut Vec<Issue>,
        match_sinks: bool,
        interner: &Interner,
        prune_unreachable: bool,
        threads: u8,
    ) {
        let program = graph.clone().into();
        super::find_paths_to_sinks(
            sources,
            &SearchGraph::new(&program, interner, &Workers::new(threads)),
            config,
            new_issues,
            match_sinks,
            interner,
            prune_unreachable,
            &FrontierExecutor::new(threads),
        );
    }

    fn position(interner: &mut Interner) -> HPos {
        HPos {
            file_path: FilePath(interner.intern("test.hack".into())),
            start_offset: 0,
            end_offset: 1,
            start_line: 1,
            end_line: 1,
            start_column: 1,
            end_column: 2,
        }
    }

    fn vertex(graph: &mut DataFlowGraph, id: DataFlowNodeId, pos: HPos) -> DataFlowNodeId {
        graph.add_node(DataFlowNode {
            id: id.clone(),
            kind: DataFlowNodeKind::Vertex {
                pos: Some(pos),
                is_specialized: false,
            },
        });
        id
    }

    #[test]
    fn the_findings_of_a_query_do_not_have_the_order_of_a_hash_map() {
        let mut interner = Interner::default();
        let pos = position(&mut interner);
        let mut graph = DataFlowGraph::new(GraphKind::WholeProgram(WholeProgramKind::Query));
        let target = vertex(&mut graph, DataFlowNodeId::String("target".into()), pos);
        let end = vertex(&mut graph, DataFlowNodeId::String("end".into()), pos);
        graph.add_path(&target, &end, PathKind::Default, vec![], vec![]);
        for index in 0..40 {
            let source = DataFlowNode {
                id: DataFlowNodeId::String(format!("source {index:02}")),
                kind: DataFlowNodeKind::DataSource {
                    pos,
                    target_id: "target".to_string(),
                },
            };
            graph.add_node(source.clone());
            graph.add_path(&source.id, &target, PathKind::Default, vec![], vec![]);
        }
        let config = Config::new("project".into(), FxHashSet::default());
        let issues = find_connections(&graph, &config, &interner, 1);
        assert_eq!(issues.len(), 41);
        assert!(issues.is_sorted_by_key(|issue| (issue.pos, issue.description.clone())));
    }

    #[test]
    fn the_visited_set_takes_each_id_once_and_stops_at_two_ids_with_one_key() {
        let mut visited = VisitedSet::new();
        let ids: Vec<String> = (0..10_000)
            .map(|i| format!("node-{i}|path|-Sql|"))
            .collect();
        for id in &ids {
            assert!(!visited.contains(&StateKey::new(id.clone())));
            assert!(visited.insert(StateKey::new(id.clone())));
        }
        for id in &ids {
            assert!(visited.contains(&StateKey::new(id.clone())));
            assert!(!visited.insert(StateKey::new(id.clone())));
        }
        assert_eq!(visited.checked_ids(), ids.len());
        // The ids go to more than one shard, and a key does not depend on the run.
        let used = visited
            .shards
            .iter()
            .filter(|shard| !shard.keys.is_empty())
            .count();
        assert!(used > VisitedSet::SHARDS / 2, "{used} shards");
        assert_eq!(
            StateKey::new("a".into()).hash,
            StateKey::new("a".into()).hash
        );
        assert_ne!(
            StateKey::new("a".into()).hash,
            StateKey::new("b".into()).hash
        );

        // A second id with the key of the first one: the check stops the search.
        let forged = StateKey {
            hash: StateKey::new(ids[0].clone()).hash,
            id: "another id".into(),
        };
        let stopped =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| visited.contains(&forged)));
        assert!(stopped.is_err());
    }

    #[test]
    fn array_fetches_distinguish_keys_values_and_nested_collections() {
        let key_fetch = PathKind::UnknownArrayFetch(ArrayDataKind::ArrayKey);
        let value_fetch = PathKind::UnknownArrayFetch(ArrayDataKind::ArrayValue);
        let key_assignment = PathKind::UnknownArrayAssignment(ArrayDataKind::ArrayKey);
        let value_assignment = PathKind::UnknownArrayAssignment(ArrayDataKind::ArrayValue);
        let ignored = |fetch: &PathKind, previous: &[PathKind]| {
            should_ignore_array_fetch(fetch, &ArrayDataKind::ArrayKey, previous)
                || should_ignore_array_fetch(fetch, &ArrayDataKind::ArrayValue, previous)
        };
        assert!(ignored(&key_fetch, std::slice::from_ref(&value_assignment)));
        assert!(ignored(&value_fetch, std::slice::from_ref(&key_assignment)));
        assert!(!ignored(&key_fetch, std::slice::from_ref(&key_assignment)));
        assert!(!ignored(
            &value_fetch,
            std::slice::from_ref(&value_assignment)
        ));
        assert!(!ignored(&key_fetch, &[]));
        assert!(!ignored(&value_fetch, &[]));
        assert!(ignored(
            &key_fetch,
            &[
                key_assignment.clone(),
                key_fetch.clone(),
                value_assignment.clone()
            ],
        ));
        assert!(!ignored(
            &key_fetch,
            &[
                key_assignment.clone(),
                value_assignment.clone(),
                value_fetch.clone()
            ],
        ));
        assert!(!ignored(
            &value_fetch,
            &[value_assignment, PathKind::Serialize],
        ));
        assert!(!ignored(
            &key_fetch,
            &[PathKind::ArrayAssignment(
                ArrayDataKind::ArrayKey,
                "private".into()
            )],
        ));
        assert!(ignored(
            &PathKind::ArrayFetch(ArrayDataKind::ArrayValue, "public".into()),
            &[PathKind::ArrayAssignment(
                ArrayDataKind::ArrayValue,
                "private".into()
            )],
        ));
    }

    #[test]
    fn method_receiver_constraints_follow_this_but_not_unrelated_objects() {
        use hakana_code_info::data_flow::path::MethodReceiver;
        use hakana_code_info::method_identifier::MethodIdentifier;

        let mut interner = Interner::default();
        let base = interner.intern("Visitor".into());
        let text = interner.intern("TextVisitor".into());
        let shape = interner.intern("ShapeVisitor".into());
        let item = interner.intern("item".into());
        let wrapped = MethodIdentifier(base, interner.intern("wrapped".into()));
        let visit = MethodIdentifier(base, interner.intern("visit".into()));
        let method_return = |callee, caller: Option<MethodIdentifier>, classes| {
            PathKind::MethodReturn(Arc::new(MethodReceiver {
                callee,
                caller: caller.map(|caller| (caller, Arc::new(vec![base, text, shape]))),
                classes,
            }))
        };
        let item_to_wrapped =
            method_return(MethodIdentifier(text, item), Some(wrapped), vec![text]);
        let wrapped_to_visit = method_return(wrapped, Some(visit), vec![text, shape]);
        let shape_return = method_return(visit, None, vec![shape]);
        let text_return = method_return(visit, None, vec![text]);
        assert!(!method_receivers_compatible(
            [
                item_to_wrapped.clone(),
                wrapped_to_visit.clone(),
                shape_return.clone()
            ]
            .iter(),
        ));
        assert!(method_receivers_compatible(
            [
                item_to_wrapped.clone(),
                wrapped_to_visit.clone(),
                text_return.clone()
            ]
            .iter(),
        ));
        assert!(method_receivers_compatible(
            [
                item_to_wrapped.clone(),
                wrapped_to_visit,
                text_return.clone(),
                shape_return.clone()
            ]
            .iter(),
        ));
        let pos = position(&mut interner);
        let mut source = TaintedNode::from(&DataFlowNode {
            id: DataFlowNodeId::String("shared".into()),
            kind: DataFlowNodeKind::TaintSource {
                pos: Some(pos),
                types: vec![SourceType::UserData],
            },
        });
        let unconstrained = source.get_unique_source_id(&interner);
        source.path_types = vec![item_to_wrapped];
        assert_ne!(source.get_unique_source_id(&interner), unconstrained);
        source.path_types = vec![text_return, shape_return];
        assert_eq!(source.get_unique_source_id(&interner), unconstrained);
        source.path_types = vec![method_return(visit, Some(wrapped), vec![base, text, shape])];
        assert_eq!(source.get_unique_source_id(&interner), unconstrained);
    }

    fn findings(graph: &DataFlowGraph, interner: &Interner, prune: bool) -> Vec<String> {
        let config = Config::new("project".into(), FxHashSet::default());
        let sources = graph
            .sources
            .values()
            .map(|node| Arc::new(TaintedNode::from(node)))
            .collect();
        let mut issues = vec![];
        find_paths_to_sinks(
            sources,
            graph,
            &config,
            &mut issues,
            true,
            interner,
            prune,
            1,
        );
        for threads in [2, 4] {
            let mut parallel = vec![];
            find_paths_to_sinks(
                graph
                    .sources
                    .values()
                    .map(|node| Arc::new(TaintedNode::from(node)))
                    .collect(),
                graph,
                &config,
                &mut parallel,
                true,
                interner,
                prune,
                threads,
            );
            assert_eq!(issues, parallel);
        }
        let mut messages: Vec<_> = issues.into_iter().map(|issue| issue.description).collect();
        messages.sort();
        messages
    }

    #[test]
    fn resource_contents_require_a_read_and_preserve_field_selection() {
        let mut interner = Interner::default();
        let pos = position(&mut interner);
        let mut graph = DataFlowGraph::new(GraphKind::WholeProgram(WholeProgramKind::Taint));
        let source = DataFlowNodeId::String("request-body".into());
        graph.add_node(DataFlowNode {
            id: source.clone(),
            kind: DataFlowNodeKind::TaintSource {
                pos: Some(pos),
                types: vec![SourceType::NonUriRequestHeader],
            },
        });
        let handle = vertex(&mut graph, DataFlowNodeId::String("handle".into()), pos);
        let collection = vertex(&mut graph, DataFlowNodeId::String("collection".into()), pos);
        let selected = vertex(&mut graph, DataFlowNodeId::String("selected".into()), pos);
        let other = vertex(&mut graph, DataFlowNodeId::String("other".into()), pos);
        let sink = DataFlowNodeId::String("html".into());
        graph.add_node(DataFlowNode {
            id: sink.clone(),
            kind: DataFlowNodeKind::TaintSink {
                pos,
                types: vec![SinkType::HtmlTag],
            },
        });
        graph.add_path(&source, &handle, PathKind::ResourceContent, vec![], vec![]);
        graph.add_path(&handle, &sink, PathKind::Default, vec![], vec![]);
        // A read edge alone cannot turn an ordinary value into resource contents.
        graph.add_path(&source, &sink, PathKind::ReadResource, vec![], vec![]);
        for transform in [
            PathKind::Serialize,
            PathKind::StringComposition,
            PathKind::StringTransform,
        ] {
            let transformed = vertex(
                &mut graph,
                DataFlowNodeId::String(format!("transformed-{transform}")),
                pos,
            );
            graph.add_path(&handle, &transformed, transform, vec![], vec![]);
            graph.add_path(&transformed, &sink, PathKind::ReadResource, vec![], vec![]);
        }
        graph.add_path(
            &handle,
            &collection,
            PathKind::ArrayAssignment(ArrayDataKind::ArrayValue, "input".into()),
            vec![],
            vec![],
        );
        graph.add_path(
            &collection,
            &other,
            PathKind::ArrayFetch(ArrayDataKind::ArrayValue, "memory".into()),
            vec![],
            vec![],
        );
        graph.add_path(&other, &sink, PathKind::ReadResource, vec![], vec![]);
        assert!(findings(&graph, &interner, true).is_empty());
        graph.add_path(
            &collection,
            &selected,
            PathKind::ArrayFetch(ArrayDataKind::ArrayValue, "input".into()),
            vec![],
            vec![],
        );
        graph.add_path(&selected, &sink, PathKind::ReadResource, vec![], vec![]);
        let pruned = findings(&graph, &interner, true);
        assert_eq!(pruned.len(), 1);
        assert!(pruned[0].contains("--read-resource-->"));
        assert_eq!(pruned, findings(&graph, &interner, false));
    }

    #[test]
    fn reverse_pruning_preserves_specialized_field_paths_and_parallel_edges() {
        let mut interner = Interner::default();
        let pos = position(&mut interner);
        let mut graph = DataFlowGraph::new(GraphKind::WholeProgram(WholeProgramKind::Taint));
        let source = DataFlowNodeId::String("request".into());
        graph.add_node(DataFlowNode {
            id: source.clone(),
            kind: DataFlowNodeKind::TaintSource {
                pos: Some(pos),
                types: vec![SourceType::UriRequestHeader],
            },
        });
        let sink = DataFlowNodeId::String("html".into());
        graph.add_node(DataFlowNode {
            id: sink.clone(),
            kind: DataFlowNodeKind::TaintSink {
                pos,
                types: vec![SinkType::HtmlTag],
            },
        });
        let method = FunctionLikeIdentifier::Function(interner.intern("identity".into()));
        let arg = DataFlowNode::get_for_method_argument(&method, 0, Some(pos), Some(pos));
        graph.add_node(arg.clone());
        let base = vertex(&mut graph, arg.id.unspecialize().0, pos);
        let data = vertex(&mut graph, DataFlowNodeId::String("fields".into()), pos);
        graph.add_path(&source, &arg.id, PathKind::Default, vec![], vec![]);
        graph.add_path(
            &base,
            &data,
            PathKind::ArrayAssignment(ArrayDataKind::ArrayValue, "unsafe".into()),
            vec![],
            vec![],
        );
        // Same endpoints from another file/summary must not overwrite "unsafe".
        let mut extra = DataFlowGraph::new(graph.kind);
        extra.add_path(
            &base,
            &data,
            PathKind::ArrayAssignment(ArrayDataKind::ArrayValue, "safe".into()),
            vec![],
            vec![SinkType::HtmlTag],
        );
        graph.add_graph(extra);
        graph.add_path(
            &data,
            &sink,
            PathKind::ArrayFetch(ArrayDataKind::ArrayValue, "unsafe".into()),
            vec![],
            vec![],
        );
        // A node-only meeting at this field would incorrectly create a second issue.
        graph.add_path(
            &data,
            &sink,
            PathKind::ArrayFetch(ArrayDataKind::ArrayValue, "other".into()),
            vec![],
            vec![],
        );
        let dead = vertex(&mut graph, DataFlowNodeId::String("dead".into()), pos);
        graph.add_path(&source, &dead, PathKind::Default, vec![], vec![]);
        graph.add_path(&dead, &sink, PathKind::Aggregate, vec![], vec![]);
        let reachable = nodes_reaching_sinks(&graph, &interner);
        assert!(reachable.contains(&source));
        assert!(!reachable.contains(&dead));
        let pruned = findings(&graph, &interner, true);
        assert_eq!(pruned.len(), 1);
        assert_eq!(pruned, findings(&graph, &interner, false));
    }

    #[test]
    fn source_transforms_preserve_other_sources_and_prior_sanitization() {
        let (sources, sinks) = transform_sources(
            &[SourceType::UriRequestHeader, SourceType::SystemSecret],
            &[SinkType::Sql, SinkType::Logging, SinkType::Output],
            &[(
                SourceType::UriRequestHeader,
                SourceType::NonUriRequestHeader,
            )],
        );
        assert_eq!(
            sources,
            vec![SourceType::NonUriRequestHeader, SourceType::SystemSecret]
        );
        assert!(sinks.contains(&SinkType::Logging));
        assert!(sinks.contains(&SinkType::Output));
        assert!(sinks.contains(&SinkType::Sql));
        assert!(!sinks.contains(&SinkType::HtmlTag));
    }

    #[test]
    fn source_kinds_with_the_same_sink_policy_have_distinct_visit_keys() {
        let mut interner = Interner::default();
        let pos = position(&mut interner);
        let node = |source| {
            TaintedNode::from(&DataFlowNode {
                id: DataFlowNodeId::String("shared".into()),
                kind: DataFlowNodeKind::TaintSource {
                    pos: Some(pos),
                    types: vec![source],
                },
            })
        };
        assert_ne!(
            node(SourceType::UserEmail).get_unique_source_id(&interner),
            node(SourceType::UserPII).get_unique_source_id(&interner),
        );
    }

    fn check_worker_equivalence(
        sources: Vec<Arc<TaintedNode>>,
        graph: &DataFlowGraph,
        config: &Config,
        interner: &Interner,
        match_sinks: bool,
    ) -> Vec<Issue> {
        let run = |threads| {
            let mut issues = vec![];
            find_paths_to_sinks(
                sources.clone(),
                graph,
                config,
                &mut issues,
                match_sinks,
                interner,
                match_sinks,
                threads,
            );
            issues
        };
        let serial = run(1);
        // Compare complete ordered witnesses, not just counts.
        for threads in [2, 4, 4] {
            assert_eq!(serial, run(threads));
        }
        serial
    }

    #[test]
    fn parallel_batches_preserve_global_deduplication_and_report_before_dedup() {
        let mut interner = Interner::default();
        let pos = position(&mut interner);
        let mut graph = DataFlowGraph::new(GraphKind::WholeProgram(WholeProgramKind::Taint));
        let join = vertex(&mut graph, DataFlowNodeId::String("join".into()), pos);
        let tail = vertex(&mut graph, DataFlowNodeId::String("tail".into()), pos);
        let sink = DataFlowNodeId::String("html".into());
        graph.add_node(DataFlowNode {
            id: sink.clone(),
            kind: DataFlowNodeKind::TaintSink {
                pos,
                types: vec![SinkType::HtmlTag],
            },
        });
        let mut sources = vec![];
        // Cross several bounded parallel batches with each worker count of
        // `check_worker_equivalence`; equivalent origins must merge globally, but
        // every direct source-to-sink witness must still report.
        let count = 2 * 4 * FRONTIER_BATCH_PER_WORKER + 2;
        for i in 0..count {
            let node = DataFlowNode {
                id: DataFlowNodeId::String(format!("request-{i}")),
                kind: DataFlowNodeKind::TaintSource {
                    pos: Some(pos),
                    types: vec![SourceType::UriRequestHeader],
                },
            };
            sources.push(Arc::new(TaintedNode::from(&node)));
            graph.add_path(&node.id, &join, PathKind::Default, vec![], vec![]);
            graph.add_path(&node.id, &sink, PathKind::Default, vec![], vec![]);
            graph.add_node(node);
        }
        graph.add_path(&join, &tail, PathKind::Default, vec![], vec![]);
        graph.add_path(&tail, &join, PathKind::Default, vec![], vec![]);
        graph.add_path(&tail, &sink, PathKind::Default, vec![], vec![]);
        let mut config = Config::new("project".into(), FxHashSet::default());
        config.security_config.max_depth = 2;
        let issues = check_worker_equivalence(sources.clone(), &graph, &config, &interner, true);
        assert_eq!(issues.len(), count);
        assert!(
            issues
                .iter()
                .all(|issue| matches!(issue.kind, IssueKind::TaintedData(_)))
        );

        config.security_config.max_depth = 10;
        let issues = check_worker_equivalence(sources, &graph, &config, &interner, true);
        assert_eq!(issues.len(), count + 1);
        assert!(issues.last().unwrap().description.contains("request-0"));
    }

    #[test]
    fn parallel_queries_preserve_target_reports_and_cycles() {
        let mut interner = Interner::default();
        let pos = position(&mut interner);
        let mut graph = DataFlowGraph::new(GraphKind::WholeProgram(WholeProgramKind::Query));
        let join = vertex(&mut graph, DataFlowNodeId::String("join".into()), pos);
        let target = vertex(&mut graph, DataFlowNodeId::String("target".into()), pos);
        let mut sources = vec![];
        for i in 0..1050 {
            let node = DataFlowNode {
                id: DataFlowNodeId::String(format!("origin-{i}")),
                kind: DataFlowNodeKind::DataSource {
                    pos,
                    target_id: target.to_string(&interner),
                },
            };
            sources.push(Arc::new(TaintedNode::from(&node)));
            graph.add_path(&node.id, &join, PathKind::Default, vec![], vec![]);
            graph.add_path(&node.id, &target, PathKind::Default, vec![], vec![]);
            graph.add_node(node);
        }
        graph.add_path(&join, &target, PathKind::Default, vec![], vec![]);
        graph.add_path(&target, &join, PathKind::Default, vec![], vec![]);
        let config = Config::new("project".into(), FxHashSet::default());
        let issues = check_worker_equivalence(sources, &graph, &config, &interner, false);
        assert_eq!(issues.len(), 1052);
    }

    /// A config with `security_analysis.ignore_sink_files` set to `pairs`, a JSON object.
    fn config_ignoring_sink_files(pairs: &str, interner: &mut Interner) -> Config {
        static COUNT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let mut config = Config::new("project".into(), FxHashSet::default());
        let path = std::env::temp_dir().join(format!(
            "hakana-ignore-sink-files-{}-{}.json",
            std::process::id(),
            COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        ));
        std::fs::write(
            &path,
            format!(r#"{{"security_analysis":{{"ignore_files":[],"ignore_sink_files":{pairs}}}}}"#),
        )
        .unwrap();
        let loaded = config.update_from_file(&"project".into(), &path, interner);
        std::fs::remove_file(path).unwrap();
        loaded.unwrap();
        config
    }

    fn in_file(interner: &mut Interner, file: &str) -> HPos {
        HPos {
            file_path: FilePath(interner.intern(format!("project/{file}"))),
            ..position(interner)
        }
    }

    fn add_source(
        graph: &mut DataFlowGraph,
        name: &str,
        kinds: Vec<SourceType>,
        pos: HPos,
    ) -> Arc<TaintedNode> {
        let node = DataFlowNode {
            id: DataFlowNodeId::String(name.into()),
            kind: DataFlowNodeKind::TaintSource {
                pos: Some(pos),
                types: kinds,
            },
        };
        let source = Arc::new(TaintedNode::from(&node));
        graph.add_node(node);
        source
    }

    fn add_sink(
        graph: &mut DataFlowGraph,
        name: &str,
        kind: SinkType,
        pos: HPos,
    ) -> DataFlowNodeId {
        let id = DataFlowNodeId::String(name.into());
        graph.add_node(DataFlowNode {
            id: id.clone(),
            kind: DataFlowNodeKind::TaintSink {
                pos,
                types: vec![kind],
            },
        });
        id
    }

    /// Each source reaches `join` in `depth` edges, over vertices in its own file; `join`
    /// reaches each sink. Sources are in test.hack.
    fn ignore_test_graph(
        interner: &mut Interner,
        sources: &[(&str, SourceType, &str)],
        depth: usize,
        sinks: &[(&str, SinkType)],
    ) -> (DataFlowGraph, Vec<Arc<TaintedNode>>) {
        let pos = position(interner);
        let mut graph = DataFlowGraph::new(GraphKind::WholeProgram(WholeProgramKind::Taint));
        let join = vertex(&mut graph, DataFlowNodeId::String("join".into()), pos);
        for (name, kind) in sinks {
            let sink = add_sink(&mut graph, name, kind.clone(), pos);
            graph.add_path(&join, &sink, PathKind::Default, vec![], vec![]);
        }
        let mut tainted = vec![];
        for (name, kind, file) in sources {
            let file_pos = in_file(interner, file);
            let source = add_source(&mut graph, name, vec![kind.clone()], pos);
            let mut previous = source.id.clone();
            for step in 1..depth {
                let next = vertex(
                    &mut graph,
                    DataFlowNodeId::String(format!("{name}-{step}")),
                    file_pos,
                );
                graph.add_path(&previous, &next, PathKind::Default, vec![], vec![]);
                previous = next;
            }
            graph.add_path(&previous, &join, PathKind::Default, vec![], vec![]);
            tainted.push(source);
        }
        (graph, tainted)
    }

    /// Each order of `items`.
    fn orders<T: Clone>(items: &[T]) -> Vec<Vec<T>> {
        if items.len() <= 1 {
            return vec![items.to_vec()];
        }
        let mut all = vec![];
        for (index, item) in items.iter().enumerate() {
            let mut rest = items.to_vec();
            rest.remove(index);
            for mut order in orders(&rest) {
                order.insert(0, item.clone());
                all.push(order);
            }
        }
        all
    }

    /// The issues of each source order, with 1 and 4 workers.
    fn issues_in_each_order(
        sources: &[Arc<TaintedNode>],
        graph: &DataFlowGraph,
        config: &Config,
        interner: &Interner,
    ) -> Vec<Vec<Issue>> {
        let mut all = vec![];
        for order in orders(sources) {
            for threads in [1, 4] {
                let mut issues = vec![];
                find_paths_to_sinks(
                    order.clone(),
                    graph,
                    config,
                    &mut issues,
                    true,
                    interner,
                    true,
                    threads,
                );
                all.push(issues);
            }
        }
        all
    }

    /// The findings without their paths: "Data from ... found its way to ...", by sink.
    fn without_paths(issues: &[Issue]) -> std::collections::BTreeSet<String> {
        issues
            .iter()
            .map(|issue| {
                format!(
                    "{}:{} {}",
                    issue.pos.start_offset,
                    issue.pos.file_path.0.0,
                    issue.description.split(" using path ").next().unwrap()
                )
            })
            .collect()
    }

    /// Every path from each source to each sink, without merging states: a finding for each
    /// source kind and sink kind that the path carries at the sink, unless the path passed a
    /// file of that pair. Graphs without cycles only.
    fn findings_on_every_path(
        sources: &[Arc<TaintedNode>],
        graph: &DataFlowGraph,
        config: &Config,
        interner: &Interner,
    ) -> std::collections::BTreeSet<String> {
        let mut findings = std::collections::BTreeSet::new();
        let mut paths: Vec<Arc<TaintedNode>> = sources.to_vec();
        while let Some(node) = paths.pop() {
            let Some(edges) = graph.forward_edges.get(&node.id) else {
                continue;
            };
            for (to, edge_paths) in edges {
                for edge in edge_paths {
                    let (transformed, mut taints) = transform_sources(
                        node.get_taint_sources(),
                        &node.taint_sinks,
                        &edge.source_transforms,
                    );
                    taints.extend(edge.added_taints.clone());
                    taints.retain(|taint| !edge.removed_taints.contains(taint));
                    let destination = graph
                        .vertices
                        .get(to)
                        .or_else(|| graph.sinks.get(to))
                        .unwrap();
                    let mut next = TaintedNode::from(destination);
                    next.previous = Some(node.clone());
                    if !transformed.is_empty() {
                        next.taint_sources = transformed;
                    }
                    let mut carried = taints.clone();
                    if let DataFlowNodeKind::TaintSink { types, pos } = &destination.kind {
                        for sink in types.iter().filter(|sink| taints.contains(*sink)) {
                            for source in next.get_taint_sources() {
                                if config
                                    .allow_data_from_source_in_file(source, sink, &next, interner)
                                {
                                    findings.insert(format!(
                                        "{}:{} Data from {} found its way to {}",
                                        pos.start_offset,
                                        pos.file_path.0.0,
                                        source.get_error_message(),
                                        sink.get_error_message()
                                    ));
                                    carried.retain(|taint| taint != sink);
                                }
                            }
                        }
                    }
                    next.taint_sinks = carried;
                    paths.push(Arc::new(next));
                }
            }
        }
        findings
    }

    /// The findings of each order equal those of every path, each reported once.
    fn assert_union_of_all_paths(
        sources: &[Arc<TaintedNode>],
        graph: &DataFlowGraph,
        config: &Config,
        interner: &Interner,
        expected: usize,
    ) -> Vec<Vec<Issue>> {
        let every_path = findings_on_every_path(sources, graph, config, interner);
        assert_eq!(every_path.len(), expected, "{every_path:?}");
        let all = issues_in_each_order(sources, graph, config, interner);
        for issues in &all {
            assert_eq!(without_paths(issues), every_path, "{issues:?}");
            assert_eq!(
                issues.len(),
                every_path.len(),
                "reported more than once: {issues:?}"
            );
        }
        all
    }

    #[test]
    fn ignored_sink_file_on_one_path_does_not_hide_another_path() {
        let mut interner = Interner::default();
        let config = config_ignoring_sink_files(
            r#"{"UriRequestHeader -> HtmlTag":["ignored.hack"]}"#,
            &mut interner,
        );
        let (graph, sources) = ignore_test_graph(
            &mut interner,
            &[
                (
                    "through-ignored",
                    SourceType::UriRequestHeader,
                    "ignored.hack",
                ),
                ("reported", SourceType::UriRequestHeader, "clean.hack"),
            ],
            2,
            &[("html", SinkType::HtmlTag)],
        );
        for issues in assert_union_of_all_paths(&sources, &graph, &config, &interner, 1) {
            assert!(issues[0].description.contains(" using path reported ("));
        }
    }

    #[test]
    fn ignored_sink_files_of_two_pairs_on_three_paths_meeting_deeper() {
        let mut interner = Interner::default();
        let config = config_ignoring_sink_files(
            r#"{"UriRequestHeader -> HtmlTag":["html-reviewed.hack"],
                "UriRequestHeader -> Sql":["sql-reviewed.hack"]}"#,
            &mut interner,
        );
        let (graph, sources) = ignore_test_graph(
            &mut interner,
            &[
                (
                    "html-reviewed",
                    SourceType::UriRequestHeader,
                    "html-reviewed.hack",
                ),
                (
                    "sql-reviewed",
                    SourceType::UriRequestHeader,
                    "sql-reviewed.hack",
                ),
                ("clean", SourceType::UriRequestHeader, "clean.hack"),
            ],
            3,
            &[("html", SinkType::HtmlTag), ("sql", SinkType::Sql)],
        );
        // Three states at `join`, but each finding once.
        for issues in assert_union_of_all_paths(&sources, &graph, &config, &interner, 2) {
            let html = SinkType::HtmlTag.get_error_message();
            for issue in &issues {
                let to_html = issue
                    .description
                    .contains(&format!("found its way to {html} "));
                let source = if to_html {
                    "html-reviewed ("
                } else {
                    "sql-reviewed ("
                };
                assert!(
                    !issue.description.contains(&format!(" using path {source}")),
                    "{issue:?}"
                );
            }
        }
    }

    #[test]
    fn join_of_two_ignored_paths_reports_nothing() {
        let mut interner = Interner::default();
        let config = config_ignoring_sink_files(
            r#"{"UriRequestHeader -> HtmlTag":["reviewed.hack"]}"#,
            &mut interner,
        );
        let (graph, sources) = ignore_test_graph(
            &mut interner,
            &[
                ("first", SourceType::UriRequestHeader, "reviewed.hack"),
                ("second", SourceType::UriRequestHeader, "reviewed.hack"),
            ],
            2,
            &[("html", SinkType::HtmlTag)],
        );
        assert_union_of_all_paths(&sources, &graph, &config, &interner, 0);
    }

    #[test]
    fn ignored_sink_file_before_a_taint_that_an_edge_removes_and_adds_again() {
        // source -> step (file) -> removes Sql -> join -> adds Sql -> again -> sql
        for (file, expected) in [("reviewed.hack", 0), ("clean.hack", 1)] {
            let mut interner = Interner::default();
            let config = config_ignoring_sink_files(
                r#"{"UriRequestHeader -> Sql":["reviewed.hack"]}"#,
                &mut interner,
            );
            let pos = position(&mut interner);
            let step_pos = in_file(&mut interner, file);
            let mut graph = DataFlowGraph::new(GraphKind::WholeProgram(WholeProgramKind::Taint));
            let source = add_source(
                &mut graph,
                "source",
                vec![SourceType::UriRequestHeader],
                pos,
            );
            let step = vertex(&mut graph, DataFlowNodeId::String("step".into()), step_pos);
            let join = vertex(&mut graph, DataFlowNodeId::String("join".into()), pos);
            let again = vertex(&mut graph, DataFlowNodeId::String("again".into()), pos);
            let sql = add_sink(&mut graph, "sql", SinkType::Sql, pos);
            graph.add_path(&source.id, &step, PathKind::Default, vec![], vec![]);
            graph.add_path(&step, &join, PathKind::Default, vec![], vec![SinkType::Sql]);
            graph.add_path(
                &join,
                &again,
                PathKind::Default,
                vec![SinkType::Sql],
                vec![],
            );
            graph.add_path(&again, &sql, PathKind::Default, vec![], vec![]);
            assert_union_of_all_paths(&[source], &graph, &config, &interner, expected);
        }
    }

    #[test]
    fn ignored_sink_file_before_a_source_transform() {
        // A path through the file is ignored for the kind that the source becomes.
        let mut interner = Interner::default();
        let config = config_ignoring_sink_files(
            r#"{"NonUriRequestHeader -> HtmlTag":["reviewed.hack"]}"#,
            &mut interner,
        );
        let pos = position(&mut interner);
        let mut graph = DataFlowGraph::new(GraphKind::WholeProgram(WholeProgramKind::Taint));
        let join = vertex(&mut graph, DataFlowNodeId::String("join".into()), pos);
        let html = add_sink(&mut graph, "html", SinkType::HtmlTag, pos);
        graph.add_path(&join, &html, PathKind::Default, vec![], vec![]);
        let mut sources = vec![];
        for (name, file) in [
            ("through-reviewed", "reviewed.hack"),
            ("clean", "clean.hack"),
        ] {
            let step_pos = in_file(&mut interner, file);
            let source = add_source(&mut graph, name, vec![SourceType::UriRequestHeader], pos);
            let step = vertex(
                &mut graph,
                DataFlowNodeId::String(format!("{name}-1")),
                step_pos,
            );
            graph.add_path(&source.id, &step, PathKind::Default, vec![], vec![]);
            graph.add_path_with_source_transforms(
                &step,
                &join,
                PathKind::Default,
                vec![],
                vec![],
                vec![(
                    SourceType::UriRequestHeader,
                    SourceType::NonUriRequestHeader,
                )],
            );
            sources.push(source);
        }
        for issues in assert_union_of_all_paths(&sources, &graph, &config, &interner, 1) {
            assert!(
                issues[0].description.contains(" using path clean ("),
                "{issues:?}"
            );
        }
    }

    #[test]
    fn ignored_sink_file_of_the_sink_itself() {
        let mut interner = Interner::default();
        let config = config_ignoring_sink_files(
            r#"{"UriRequestHeader -> HtmlTag":["reviewed.hack"]}"#,
            &mut interner,
        );
        let pos = position(&mut interner);
        let reviewed = in_file(&mut interner, "reviewed.hack");
        let mut graph = DataFlowGraph::new(GraphKind::WholeProgram(WholeProgramKind::Taint));
        let source = add_source(
            &mut graph,
            "source",
            vec![SourceType::UriRequestHeader],
            pos,
        );
        let in_reviewed = add_sink(&mut graph, "in-reviewed", SinkType::HtmlTag, reviewed);
        let elsewhere = add_sink(&mut graph, "elsewhere", SinkType::HtmlTag, pos);
        graph.add_path(&source.id, &in_reviewed, PathKind::Default, vec![], vec![]);
        graph.add_path(&source.id, &elsewhere, PathKind::Default, vec![], vec![]);
        for issues in assert_union_of_all_paths(&[source], &graph, &config, &interner, 1) {
            assert!(
                issues[0].description.ends_with("elsewhere (test.hack:1:1)"),
                "{issues:?}"
            );
        }
    }

    #[test]
    fn ignored_sink_file_of_the_source_itself() {
        let mut interner = Interner::default();
        let config = config_ignoring_sink_files(
            r#"{"UriRequestHeader -> HtmlTag":["reviewed.hack"]}"#,
            &mut interner,
        );
        let pos = position(&mut interner);
        let reviewed = in_file(&mut interner, "reviewed.hack");
        let mut graph = DataFlowGraph::new(GraphKind::WholeProgram(WholeProgramKind::Taint));
        let join = vertex(&mut graph, DataFlowNodeId::String("join".into()), pos);
        let html = add_sink(&mut graph, "html", SinkType::HtmlTag, pos);
        graph.add_path(&join, &html, PathKind::Default, vec![], vec![]);
        let mut sources = vec![];
        for (name, source_pos) in [("in-reviewed", reviewed), ("clean", pos)] {
            let source = add_source(
                &mut graph,
                name,
                vec![SourceType::UriRequestHeader],
                source_pos,
            );
            graph.add_path(&source.id, &join, PathKind::Default, vec![], vec![]);
            sources.push(source);
        }
        for issues in assert_union_of_all_paths(&sources, &graph, &config, &interner, 1) {
            assert!(
                issues[0].description.contains(" using path clean ("),
                "{issues:?}"
            );
        }
    }

    #[test]
    fn ignored_sink_file_for_one_of_two_source_kinds() {
        let mut interner = Interner::default();
        let config = config_ignoring_sink_files(
            r#"{"UriRequestHeader -> HtmlTag":["reviewed.hack"]}"#,
            &mut interner,
        );
        let pos = position(&mut interner);
        let reviewed = in_file(&mut interner, "reviewed.hack");
        let mut graph = DataFlowGraph::new(GraphKind::WholeProgram(WholeProgramKind::Taint));
        let join = vertex(&mut graph, DataFlowNodeId::String("join".into()), pos);
        let html = add_sink(&mut graph, "html", SinkType::HtmlTag, pos);
        graph.add_path(&join, &html, PathKind::Default, vec![], vec![]);
        let both = add_source(
            &mut graph,
            "both-kinds",
            vec![
                SourceType::UriRequestHeader,
                SourceType::NonUriRequestHeader,
            ],
            pos,
        );
        let step = vertex(&mut graph, DataFlowNodeId::String("step".into()), reviewed);
        graph.add_path(&both.id, &step, PathKind::Default, vec![], vec![]);
        graph.add_path(&step, &join, PathKind::Default, vec![], vec![]);
        let clean = add_source(&mut graph, "clean", vec![SourceType::UriRequestHeader], pos);
        graph.add_path(&clean.id, &join, PathKind::Default, vec![], vec![]);
        // a URL query string from "clean", a server request from "both-kinds"
        assert_union_of_all_paths(&[both, clean], &graph, &config, &interner, 2);
    }

    #[test]
    fn ignored_sink_files_with_64_65_and_130_pairs() {
        let sources = [
            "NonUriRequestHeader",
            "RawUserData",
            "SystemSecret",
            "UriRequestHeader",
            "UserData",
            "UserEmail",
            "UserPII",
            "UserPassword",
        ];
        let sinks = [
            "Cookie",
            "Css",
            "CurlHeader",
            "CurlUri",
            "FileSystem",
            "HtmlActiveResourceUri",
            "HtmlAttribute",
            "HtmlAttributeUri",
            "HtmlMediaUri",
            "HtmlTag",
            "JavaScript",
            "Logging",
            "Output",
            "RedirectUri",
            "ResponseHeader",
            "Shell",
            "Sql",
            "UnauthorizedDataFetchKey",
            "Unserialize",
        ];
        let target = "UserPassword -> Logging";
        for count in [64, 65, 130] {
            // The pairs before `target` in sort order, then `target`: its bit is the last.
            let mut pairs: Vec<String> = sources
                .iter()
                .flat_map(|source| sinks.iter().map(move |sink| format!("{source} -> {sink}")))
                .filter(|pair| pair != target)
                .take(count - 1)
                .map(|pair| format!(r#""{pair}":["other.hack"]"#))
                .collect();
            pairs.push(format!(r#""{target}":["reviewed.hack"]"#));
            let mut interner = Interner::default();
            let config =
                config_ignoring_sink_files(&format!("{{{}}}", pairs.join(",")), &mut interner);
            let pos = position(&mut interner);
            let mut graph = DataFlowGraph::new(GraphKind::WholeProgram(WholeProgramKind::Taint));
            let join = vertex(&mut graph, DataFlowNodeId::String("join".into()), pos);
            let log = add_sink(&mut graph, "log", SinkType::Logging, pos);
            graph.add_path(&join, &log, PathKind::Default, vec![], vec![]);
            let mut tainted = vec![];
            for (name, file) in [
                ("through-reviewed", "reviewed.hack"),
                ("clean", "clean.hack"),
            ] {
                let step_pos = in_file(&mut interner, file);
                let source = add_source(&mut graph, name, vec![SourceType::UserPassword], pos);
                let step = vertex(
                    &mut graph,
                    DataFlowNodeId::String(format!("{name}-1")),
                    step_pos,
                );
                graph.add_path(&source.id, &step, PathKind::Default, vec![], vec![]);
                graph.add_path(&step, &join, PathKind::Default, vec![], vec![]);
                tainted.push(source);
            }
            for issues in assert_union_of_all_paths(&tainted, &graph, &config, &interner, 1) {
                assert!(
                    issues[0].description.contains(" using path clean ("),
                    "{count}: {issues:?}"
                );
            }
            let through_reviewed = &tainted[..1];
            assert_union_of_all_paths(through_reviewed, &graph, &config, &interner, 0);
        }
    }

    #[test]
    fn ignored_pair_bits_of_a_lost_sink_kind_are_dropped_unless_an_edge_can_add_it() {
        for addable in [false, true] {
            let mut interner = Interner::default();
            let config = config_ignoring_sink_files(
                r#"{"UriRequestHeader -> Sql":["reviewed.hack"]}"#,
                &mut interner,
            );
            let pos = position(&mut interner);
            let mut graph = DataFlowGraph::new(GraphKind::WholeProgram(WholeProgramKind::Taint));
            let a = vertex(&mut graph, DataFlowNodeId::String("a".into()), pos);
            let b = vertex(&mut graph, DataFlowNodeId::String("b".into()), pos);
            let added = if addable { vec![SinkType::Sql] } else { vec![] };
            graph.add_path(&a, &b, PathKind::Default, added, vec![]);
            let program = graph.clone().into();
            let search_graph = SearchGraph::new(&program, &interner, &Workers::new(1));
            let pairs = IgnoredSinkPairs::new(&config, &search_graph).unwrap();
            let state = |bits: Option<Vec<u64>>, sinks: Vec<SinkType>| {
                let mut node = TaintedNode::from(graph.vertices.get(&a).unwrap());
                node.taint_sinks = sinks;
                node.taint_sources = vec![SourceType::UriRequestHeader];
                node.ignored_sink_pairs = bits.map(Arc::new);
                pairs.keep_relevant(&mut node);
                node.get_unique_source_id(&interner)
            };
            let carried = vec![SinkType::Sql, SinkType::HtmlTag];
            assert_ne!(state(Some(vec![1]), carried.clone()), state(None, carried));
            let lost = vec![SinkType::HtmlTag];
            assert_eq!(
                state(Some(vec![1]), lost.clone()) == state(None, lost),
                !addable,
                "addable: {addable}"
            );
        }
    }

    #[test]
    fn visit_keys_of_ignored_pairs_are_unchanged_without_bits_and_ignore_zero_words() {
        let mut interner = Interner::default();
        let pos = position(&mut interner);
        let mut graph = DataFlowGraph::new(GraphKind::WholeProgram(WholeProgramKind::Taint));
        let a = vertex(&mut graph, DataFlowNodeId::String("a".into()), pos);
        let node = TaintedNode::from(graph.vertices.get(&a).unwrap());
        assert!(!node.get_unique_source_id(&interner).contains("|ignored:"));
        assert_eq!(trimmed(vec![1, 0, 0]), Some(vec![1]));
        assert_eq!(trimmed(vec![0, 0]), None);
        assert_eq!(trimmed(vec![0, 2]), Some(vec![0, 2]));
    }

    #[test]
    fn parallel_reporting_preserves_path_specific_ignores() {
        let mut interner = Interner::default();
        let pos = position(&mut interner);
        let ignored_pos = HPos {
            file_path: FilePath(interner.intern("project/ignored.hack".into())),
            ..pos
        };
        let mut config = Config::new("project".into(), FxHashSet::default());
        let config_path = std::env::temp_dir().join(format!(
            "hakana-parallel-ignore-{}-{}.json",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
        ));
        std::fs::write(
            &config_path,
            r#"{"security_analysis":{"ignore_files":[],"ignore_sink_files":{
                "UriRequestHeader -> HtmlTag":["ignored.hack"]
            }}}"#,
        )
        .unwrap();
        let loaded = config.update_from_file(&"project".into(), &config_path, &mut interner);
        std::fs::remove_file(config_path).unwrap();
        loaded.unwrap();

        let mut graph = DataFlowGraph::new(GraphKind::WholeProgram(WholeProgramKind::Taint));
        let mut sources = vec![];
        for (id, source_pos) in [("ignored", ignored_pos), ("reported", pos)] {
            let node = DataFlowNode {
                id: DataFlowNodeId::String(id.into()),
                kind: DataFlowNodeKind::TaintSource {
                    pos: Some(source_pos),
                    types: vec![SourceType::UriRequestHeader],
                },
            };
            sources.push(Arc::new(TaintedNode::from(&node)));
            graph.add_node(node);
        }
        let sink = DataFlowNodeId::String("sink".into());
        graph.add_node(DataFlowNode {
            id: sink.clone(),
            kind: DataFlowNodeKind::TaintSink {
                pos,
                types: vec![SinkType::HtmlTag],
            },
        });
        for source in &sources {
            graph.add_path(&source.id, &sink, PathKind::Default, vec![], vec![]);
        }
        let issues = check_worker_equivalence(sources, &graph, &config, &interner, true);
        assert_eq!(issues.len(), 1);
        assert!(issues[0].description.contains("reported"));
    }

    #[test]
    fn issue_file_filter_does_not_clear_taint_before_a_later_sink() {
        let mut interner = Interner::default();
        let pos = position(&mut interner);
        let ignored_pos = HPos {
            file_path: FilePath(interner.intern("project/ignored.hack".into())),
            ..pos
        };
        let mut config = Config::new("project".into(), FxHashSet::default());
        config.ignore_issue_patterns.insert(
            IssueKind::TaintedData(Box::default()),
            vec![glob::Pattern::new("project/ignored.hack").unwrap()],
        );
        let mut graph = DataFlowGraph::new(GraphKind::WholeProgram(WholeProgramKind::Taint));
        let source = DataFlowNodeId::String("request".into());
        let ignored = DataFlowNodeId::String("ignored-sql".into());
        let reported = DataFlowNodeId::String("reported-sql".into());
        graph.add_node(DataFlowNode {
            id: source.clone(),
            kind: DataFlowNodeKind::TaintSource {
                pos: Some(pos),
                types: vec![SourceType::UriRequestHeader],
            },
        });
        for (id, pos) in [(ignored.clone(), ignored_pos), (reported.clone(), pos)] {
            graph.add_node(DataFlowNode {
                id,
                kind: DataFlowNodeKind::TaintSink {
                    pos,
                    types: vec![SinkType::Sql],
                },
            });
        }
        graph.add_path(&source, &ignored, PathKind::Default, vec![], vec![]);
        graph.add_path(&ignored, &reported, PathKind::Default, vec![], vec![]);
        let issues = find_tainted_data(&graph, &config, &interner, 1);
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].pos, pos);
        assert_eq!(
            issues[0].kind,
            IssueKind::TaintedData(Box::new(SinkType::Sql))
        );
    }

    // The traversal before parallel batches, kept as a reference for the test below: one
    // visited set, filled one node at a time in frontier order. Returns the issues and the
    // new frontier of each step.
    fn reference_traversal(
        mut sources: Vec<Arc<TaintedNode>>,
        graph: &DataFlowGraph,
        config: &Config,
        interner: &Interner,
    ) -> (Vec<Issue>, Vec<Vec<Arc<TaintedNode>>>) {
        let program = graph.clone().into();
        let graph = &SearchGraph::new(&program, interner, &Workers::new(1));
        let ignored_pairs = IgnoredSinkPairs::new(config, graph);
        if let Some(ignored_pairs) = &ignored_pairs {
            sources = sources
                .into_iter()
                .map(|source| ignored_pairs.with_source_file(source, interner))
                .collect();
        }
        let reachable = super::nodes_reaching_sinks(graph);
        sources.retain(|source| reachable.contains(&reachability_id(&source.id)));
        let uri_prefix_functions =
            hakana_code_info::data_flow::uri_prefix::resolve(graph.uri_prefix_returns);
        let mut visited = FxHashSet::default();
        for source in &sources {
            visited.insert(source.get_unique_source_id(interner));
        }
        let mut issues = vec![];
        let mut report_states = vec![];
        let mut frontiers = vec![];
        for _ in 0..config.security_config.max_depth {
            if sources.is_empty() {
                break;
            }
            let mut next = vec![];
            for source in sources {
                expand_source(
                    source,
                    graph,
                    config,
                    &uri_prefix_functions,
                    Some(&reachable),
                    ignored_pairs.as_ref(),
                    true,
                    interner,
                    &mut issues,
                    &mut report_states,
                    &mut |id, destination| {
                        if visited.insert(id) {
                            next.push(Arc::new(destination));
                        }
                    },
                );
            }
            frontiers.push(next.clone());
            sources = next;
        }
        if ignored_pairs.is_some() {
            dedupe_reports(&mut issues, 0, report_states);
        }
        (issues, frontiers)
    }

    fn logged_traversal(
        sources: Vec<Arc<TaintedNode>>,
        graph: &DataFlowGraph,
        config: &Config,
        interner: &Interner,
        threads: u8,
    ) -> (Vec<Issue>, Vec<Vec<Arc<TaintedNode>>>) {
        FRONTIER_LOG.with(|log| *log.borrow_mut() = Some(vec![]));
        let mut issues = vec![];
        find_paths_to_sinks(
            sources,
            graph,
            config,
            &mut issues,
            true,
            interner,
            true,
            threads,
        );
        let frontiers = FRONTIER_LOG.with(|log| log.borrow_mut().take()).unwrap();
        (issues, frontiers)
    }

    /// The visit key and the trace of each node of each step.
    fn keys_and_traces(
        frontiers: &[Vec<Arc<TaintedNode>>],
        interner: &Interner,
    ) -> Vec<Vec<(String, String)>> {
        frontiers
            .iter()
            .map(|frontier| {
                frontier
                    .iter()
                    .map(|node| {
                        (
                            node.get_unique_source_id(interner),
                            node.get_trace(interner, "project"),
                        )
                    })
                    .collect()
            })
            .collect()
    }

    fn first_difference<T: PartialEq + std::fmt::Debug>(
        expected: &[T],
        actual: &[T],
    ) -> Option<String> {
        if let Some(index) = expected
            .iter()
            .zip(actual)
            .position(|(expected, actual)| expected != actual)
        {
            return Some(format!(
                "entry {index}:\nexpected {:?}\nfound    {:?}",
                expected[index], actual[index]
            ));
        }
        (expected.len() != actual.len()).then(|| {
            format!(
                "{} entries expected, {} found",
                expected.len(),
                actual.len()
            )
        })
    }

    /// Sources in a fixed order, with nodes that meet at the same key on both sides of the
    /// batch borders: 1023/1024 (the pinned batch), 4095/4096 (4 workers) and 16383/16384
    /// (16 workers). With `swap`, each pair arrives in the other order.
    fn order_test_graph(swap: bool) -> (Interner, DataFlowGraph, Vec<Arc<TaintedNode>>) {
        let mut interner = Interner::default();
        let pos = position(&mut interner);
        let mut graph = DataFlowGraph::new(GraphKind::WholeProgram(WholeProgramKind::Taint));
        let sink = |graph: &mut DataFlowGraph, name: &str, types: Vec<SinkType>| {
            let id = DataFlowNodeId::String(name.into());
            graph.add_node(DataFlowNode {
                id: id.clone(),
                kind: DataFlowNodeKind::TaintSink { pos, types },
            });
            id
        };
        let html = sink(&mut graph, "html", vec![SinkType::HtmlTag]);
        let sql = sink(&mut graph, "sql", vec![SinkType::Sql]);
        let script = sink(&mut graph, "script", vec![SinkType::JavaScript]);
        let filler_sink = sink(&mut graph, "filler-sink", vec![SinkType::HtmlTag]);
        let chain_sink = sink(&mut graph, "chain-sink", vec![SinkType::HtmlTag]);

        // A join of plain values, a join of one array field (and another field), a join at
        // one call site (and another call site), and two encodings of one value.
        let join = vertex(&mut graph, DataFlowNodeId::String("join".into()), pos);
        graph.add_path(&join, &html, PathKind::Default, vec![], vec![]);
        let fields = vertex(&mut graph, DataFlowNodeId::String("fields".into()), pos);
        graph.add_path(
            &fields,
            &html,
            PathKind::ArrayFetch(ArrayDataKind::ArrayValue, "f".into()),
            vec![],
            vec![],
        );
        let callee = FunctionLikeIdentifier::Function(interner.intern("callee".into()));
        let call = |offset: u32| HPos {
            start_offset: offset,
            end_offset: offset + 1,
            ..pos
        };
        let first_call =
            DataFlowNode::get_for_method_argument(&callee, 0, Some(pos), Some(call(10)));
        let second_call =
            DataFlowNode::get_for_method_argument(&callee, 0, Some(pos), Some(call(20)));
        let param = vertex(&mut graph, first_call.id.unspecialize().0, pos);
        let body = vertex(&mut graph, DataFlowNodeId::String("body".into()), pos);
        graph.add_path(&param, &body, PathKind::Default, vec![], vec![]);
        graph.add_path(&body, &sql, PathKind::Default, vec![], vec![]);
        let first_call_id = first_call.id.clone();
        let second_call_id = second_call.id.clone();
        graph.add_node(first_call);
        graph.add_node(second_call);
        let json = vertex(&mut graph, DataFlowNodeId::String("json".into()), pos);
        graph.add_path(&json, &script, PathKind::Default, vec![], vec![]);

        let field = |name: &str| PathKind::ArrayAssignment(ArrayDataKind::ArrayValue, name.into());
        let html_safe_json =
            PathKind::Encode(hakana_code_info::data_flow::path::ValueEncoding::HtmlSafeJson);
        let header = SourceType::UriRequestHeader;
        let pinned_border = 1024;
        let border_4 = 4 * FRONTIER_BATCH_PER_WORKER;
        let border_16 = 16 * FRONTIER_BATCH_PER_WORKER;
        let count = border_16 + 64;
        let mut slots: Vec<Option<(&str, SourceType, Option<(DataFlowNodeId, PathKind)>)>> =
            vec![None; count];
        let specials = [
            (
                pinned_border - 1,
                "plain-a",
                header.clone(),
                Some((join.clone(), PathKind::Default)),
            ),
            (
                pinned_border,
                "plain-b",
                header.clone(),
                Some((join.clone(), PathKind::Default)),
            ),
            (
                border_4 - 1,
                "field-a",
                header.clone(),
                Some((fields.clone(), field("f"))),
            ),
            (
                border_4,
                "field-b",
                header.clone(),
                Some((fields.clone(), field("f"))),
            ),
            (
                border_4 + 1,
                "field-other",
                header.clone(),
                Some((fields.clone(), field("g"))),
            ),
            (
                border_16 - 1,
                "call-a",
                header.clone(),
                Some((first_call_id.clone(), PathKind::Default)),
            ),
            (
                border_16,
                "call-b",
                header.clone(),
                Some((first_call_id.clone(), PathKind::Default)),
            ),
            (
                border_16 + 1,
                "call-other",
                header.clone(),
                Some((second_call_id, PathKind::Default)),
            ),
            (
                border_16 + 2,
                "kind-pii",
                SourceType::UserPII,
                Some((join.clone(), PathKind::Default)),
            ),
            (
                border_16 + 3,
                "kind-header",
                SourceType::NonUriRequestHeader,
                Some((join.clone(), PathKind::Default)),
            ),
            (
                border_16 + 4,
                "json-encoded",
                header.clone(),
                Some((json.clone(), html_safe_json)),
            ),
            (
                border_16 + 5,
                "json-plain",
                header.clone(),
                Some((json.clone(), PathKind::Default)),
            ),
            (border_16 + 6, "chain30", header.clone(), None),
            (border_16 + 7, "chain31", header.clone(), None),
        ];
        for (index, name, kind, edge) in specials {
            slots[index] = Some((name, kind, edge));
        }
        if swap {
            for border in [pinned_border, border_4, border_16] {
                slots.swap(border - 1, border);
            }
        }

        let mut sources = vec![];
        for (index, slot) in slots.into_iter().enumerate() {
            let (name, kind, edge) = match slot {
                Some((name, kind, edge)) => (name.to_string(), kind, edge),
                None => (
                    format!("filler-{index}"),
                    SourceType::UriRequestHeader,
                    Some((filler_sink.clone(), PathKind::Default)),
                ),
            };
            let node = DataFlowNode {
                id: DataFlowNodeId::String(name.clone()),
                kind: DataFlowNodeKind::TaintSource {
                    pos: Some(pos),
                    types: vec![kind],
                },
            };
            match edge {
                Some((to, path)) => graph.add_path(&node.id, &to, path, vec![], vec![]),
                None => {
                    // A chain of `length` edges to a sink: found only at max depth >= length.
                    let length: usize = name["chain".len()..].parse().unwrap();
                    let mut previous = node.id.clone();
                    for step in 1..length {
                        let next = vertex(
                            &mut graph,
                            DataFlowNodeId::String(format!("c{length}-{step}")),
                            pos,
                        );
                        graph.add_path(&previous, &next, PathKind::Default, vec![], vec![]);
                        previous = next;
                    }
                    graph.add_path(&previous, &chain_sink, PathKind::Default, vec![], vec![]);
                }
            }
            sources.push(Arc::new(TaintedNode::from(&node)));
            graph.add_node(node);
        }
        (interner, graph, sources)
    }

    /// The test graph does what it is for: the first arrival wins each equal-key join,
    /// other keys stay apart, and the long chain is found only at the larger depth.
    fn check_reference(
        frontiers: &[Vec<Arc<TaintedNode>>],
        issues: &[Issue],
        interner: &Interner,
        swap: bool,
        max_depth: u8,
    ) {
        let first_step: Vec<String> = frontiers[0]
            .iter()
            .map(|node| node.get_trace(interner, "project"))
            .collect();
        let count = |label: &str| {
            let prefix = format!("{label} (");
            first_step
                .iter()
                .filter(|trace| trace.starts_with(&prefix))
                .count()
        };
        let (first, second) = if swap { ("b", "a") } else { ("a", "b") };
        for pair in ["plain", "field", "call"] {
            assert_eq!(
                (
                    count(&format!("{pair}-{first}")),
                    count(&format!("{pair}-{second}"))
                ),
                (1, 0),
                "{pair}: the first arrival must win: {first_step:?}"
            );
        }
        for label in [
            "field-other",
            "call-other",
            "kind-pii",
            "kind-header",
            "json-encoded",
            "json-plain",
        ] {
            assert_eq!(count(label), 1, "{label}: {first_step:?}");
        }
        assert_eq!(frontiers.len(), usize::from(max_depth));
        let found = |label: &str| {
            let text = format!("{label} (");
            issues.iter().any(|issue| issue.description.contains(&text))
        };
        assert!(found("chain30"));
        assert_eq!(found("chain31"), max_depth >= 31);
        assert!(found("call-other"));
    }

    #[test]
    fn differential_parallel_traversal_matches_the_serial_reference() {
        for swap in [false, true] {
            let (interner, graph, sources) = order_test_graph(swap);
            for max_depth in [30, 31] {
                let mut config = Config::new("project".into(), FxHashSet::default());
                config.security_config.max_depth = max_depth;
                let (expected_issues, expected_frontiers) =
                    reference_traversal(sources.clone(), &graph, &config, &interner);
                check_reference(
                    &expected_frontiers,
                    &expected_issues,
                    &interner,
                    swap,
                    max_depth,
                );
                let expected = keys_and_traces(&expected_frontiers, &interner);
                for threads in [1, 4, 16] {
                    let context = format!("swap {swap}, max depth {max_depth}, {threads} workers");
                    let (issues, frontiers) =
                        logged_traversal(sources.clone(), &graph, &config, &interner, threads);
                    let actual = keys_and_traces(&frontiers, &interner);
                    assert_eq!(actual.len(), expected.len(), "{context}: steps");
                    for (step, (expected, actual)) in expected.iter().zip(&actual).enumerate() {
                        if let Some(difference) = first_difference(expected, actual) {
                            panic!("{context}, step {}: {difference}", step + 1);
                        }
                    }
                    if let Some(difference) = first_difference(&expected_issues, &issues) {
                        panic!("{context}, issues: {difference}");
                    }
                }
            }
        }
    }

    #[test]
    fn short_copies_give_the_same_traces_and_source_kinds_as_full_nodes() {
        let mut interner = Interner::default();
        let config = config_ignoring_sink_files(
            r#"{"NonUriRequestHeader -> HtmlTag":["reviewed.hack"]}"#,
            &mut interner,
        );
        let pos = position(&mut interner);
        let assignment = PathKind::ArrayAssignment(ArrayDataKind::ArrayValue, "f".into());
        let fetch = PathKind::ArrayFetch(ArrayDataKind::ArrayValue, "f".into());
        // A chain of five steps: label, file, the path kind of the edge to it, and its own
        // source kinds. The source kind of the third step is a transformed one.
        let steps = [
            ("source", "a.hack", None, vec![SourceType::UriRequestHeader]),
            ("assigned", "b.hack", Some(assignment), vec![]),
            (
                "fetched",
                "reviewed.hack",
                Some(fetch),
                vec![SourceType::NonUriRequestHeader],
            ),
            ("returned", "c.hack", Some(PathKind::Default), vec![]),
            ("sink", "d.hack", Some(PathKind::Serialize), vec![]),
        ];
        let pairs = [
            (SourceType::NonUriRequestHeader, SinkType::HtmlTag),
            (SourceType::UriRequestHeader, SinkType::Sql),
        ];
        let mut full: Option<Arc<TaintedNode>> = None;
        let mut short: Option<Arc<TaintedNode>> = None;
        let mut path_types = vec![];
        for (name, file, kind, sources) in steps {
            path_types.extend(kind);
            let node = TaintedNode {
                id: DataFlowNodeId::String(name.into()),
                pos: Some(Arc::new(in_file(&mut interner, file))),
                is_specialized: false,
                taint_sources: sources,
                taint_sinks: vec![SinkType::HtmlTag, SinkType::Sql],
                previous: None,
                path_types: path_types.clone(),
                specialized_calls: FxHashMap::from_iter([(
                    (pos.file_path, 10),
                    FxHashSet::from_iter([DataFlowNodeId::String(name.into())]),
                )]),
                ignored_sink_pairs: None,
            };
            // The reference: each node points at the full node before it.
            let full_node = Arc::new(TaintedNode {
                previous: full.clone(),
                ..node.clone()
            });
            // As the search does it: each node points at the short copy of the node before it.
            let short_node = Arc::new(TaintedNode {
                previous: short
                    .as_ref()
                    .map(|previous| Arc::new(trace_step(previous))),
                ..node
            });
            assert_eq!(
                short_node.get_trace(&interner, "project"),
                full_node.get_trace(&interner, "project")
            );
            assert_eq!(
                short_node.get_taint_sources(),
                full_node.get_taint_sources()
            );
            assert_eq!(
                short_node.get_unique_source_id(&interner),
                full_node.get_unique_source_id(&interner)
            );
            for (source, sink) in &pairs {
                assert_eq!(
                    config.allow_data_from_source_in_file(source, sink, &short_node, &interner),
                    config.allow_data_from_source_in_file(source, sink, &full_node, &interner),
                    "{name}: {source} -> {sink}"
                );
            }
            full = Some(full_node);
            short = Some(short_node);
        }

        let last = short.unwrap();
        // The trace has the five steps, and the last source kinds are the transformed ones.
        assert_eq!(
            last.get_trace(&interner, "project").matches("-->").count(),
            4
        );
        assert_eq!(
            last.get_taint_sources(),
            &vec![SourceType::NonUriRequestHeader]
        );
        // The path passed reviewed.hack, and the check of the files finds it in a short copy.
        assert!(!config.allow_data_from_source_in_file(&pairs[0].0, &pairs[0].1, &last, &interner));
        // The step before the last node has its last path kind only, and no other search state.
        let before = last.previous.as_ref().unwrap();
        assert_eq!(before.path_types, [PathKind::Default]);
        assert!(before.taint_sinks.is_empty());
        assert!(before.specialized_calls.is_empty());
    }

    #[test]
    fn the_nodes_of_a_batch_are_freed_when_the_batch_is_done() {
        let mut interner = Interner::default();
        let pos = position(&mut interner);
        let mut graph = DataFlowGraph::new(GraphKind::WholeProgram(WholeProgramKind::Taint));
        let join = vertex(&mut graph, DataFlowNodeId::String("join".into()), pos);
        let sink = add_sink(&mut graph, "html", SinkType::HtmlTag, pos);
        graph.add_path(&join, &sink, PathKind::Default, vec![], vec![]);
        // Three batches of two workers. Each source has its own vertex before `join`, so that
        // the first step makes a new node for each source.
        let threads = 2;
        let count = 3 * usize::from(threads) * FRONTIER_BATCH_PER_WORKER;
        let mut sources = vec![];
        for i in 0..count {
            let source = add_source(
                &mut graph,
                &format!("request-{i}"),
                vec![SourceType::UriRequestHeader],
                pos,
            );
            let own = vertex(&mut graph, DataFlowNodeId::String(format!("own-{i}")), pos);
            graph.add_path(&source.id, &own, PathKind::Default, vec![], vec![]);
            graph.add_path(&own, &join, PathKind::Default, vec![], vec![]);
            sources.push(source);
        }
        let first = Arc::downgrade(&sources[0]);
        let last = Arc::downgrade(&sources[count - 1]);
        assert!(first.upgrade().is_some() && last.upgrade().is_some());

        // No frontier log: it would keep the nodes. At each batch: is the first node of the
        // first batch freed, and is the last node of the last batch still there?
        let seen = std::rc::Rc::new(std::cell::RefCell::new(vec![]));
        let record = seen.clone();
        BATCH_FREED.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || {
                record
                    .borrow_mut()
                    .push((first.upgrade().is_none(), last.upgrade().is_some()));
            }));
        });
        let config = Config::new("project".into(), FxHashSet::default());
        let mut issues = vec![];
        find_paths_to_sinks(
            sources,
            &graph,
            &config,
            &mut issues,
            true,
            &interner,
            true,
            threads,
        );
        BATCH_FREED.with(|hook| *hook.borrow_mut() = None);

        let seen = seen.borrow();
        // After the first batch of the first step, its nodes are freed, and the last batch
        // still waits. After the third batch, each source is freed.
        assert_eq!(seen[..3], [(true, true), (true, true), (true, false)]);
        // The search went on after the sources, and found the path of the first source.
        assert!(seen.len() > 3);
        assert_eq!(issues.len(), 1);
        assert!(issues[0].description.contains("request-0 ("));
    }

    /// The graph of a program with these functions, each with its file.
    fn program_of(functions: Vec<(FilePath, DataFlowGraph)>) -> ProgramGraph {
        let mut program = ProgramGraph::new(GraphKind::WholeProgram(WholeProgramKind::Taint));
        for (file_path, function) in functions {
            program.add_function_graph(file_path, function);
        }
        program
    }

    /// The findings of a program, as text, with each function in a file of its own: `part0`,
    /// `part1`. Each program is built with two orders of its names in the interner, its functions
    /// are done in many orders, and the search has one and three workers: the findings, their
    /// traces and their order must be the same in all of them.
    fn stable_findings(
        names: &[&str],
        build: impl Fn(&mut Interner) -> Vec<DataFlowGraph>,
    ) -> Vec<String> {
        stable_findings_ignoring("{}", names, build)
    }

    /// The same, with these pairs of `ignore_sink_files`.
    fn stable_findings_ignoring(
        ignored_pairs: &str,
        names: &[&str],
        build: impl Fn(&mut Interner) -> Vec<DataFlowGraph>,
    ) -> Vec<String> {
        let mut outputs = vec![];
        for reverse_names in [false, true] {
            for order in 0.. {
                let mut interner = Interner::default();
                let mut names = names.to_vec();
                names.extend(["part0", "part1", "part2"]);
                if reverse_names {
                    names.reverse();
                }
                for name in names {
                    interner.intern(name.to_string());
                }
                let mut functions: Vec<_> = build(&mut interner)
                    .into_iter()
                    .enumerate()
                    .map(|(index, graph)| {
                        let file = FilePath(interner.intern(format!("part{index}")));
                        (file, graph)
                    })
                    .collect();
                // Each function is the first one two times: in the order of the list, and
                // in the other direction.
                if order == 2 * functions.len() {
                    break;
                }
                if order % 2 == 1 {
                    functions.reverse();
                }
                functions.rotate_left(order / 2);
                let config = config_ignoring_sink_files(ignored_pairs, &mut interner);
                for threads in [1, 3] {
                    let program = program_of(functions.clone());
                    let issues = super::find_tainted_data(&program, &config, &interner, threads);
                    let text: Vec<_> = issues
                        .iter()
                        .map(|issue| {
                            let file = interner.lookup(&issue.pos.file_path.0);
                            format!("{file}:{} {}", issue.pos.start_offset, issue.description)
                        })
                        .collect();
                    let context =
                        format!("names reversed {reverse_names}, order {order}, {threads}");
                    outputs.push((context, text));
                }
            }
        }
        let (_, expected) = outputs[0].clone();
        for (context, output) in outputs {
            assert_eq!(output, expected, "{context} workers");
        }
        expected
    }

    fn taint_graph() -> DataFlowGraph {
        DataFlowGraph::new(GraphKind::WholeProgram(WholeProgramKind::Taint))
    }

    fn header_source(graph: &mut DataFlowGraph, id: DataFlowNodeId, pos: HPos) -> DataFlowNodeId {
        graph.add_node(DataFlowNode {
            id: id.clone(),
            kind: DataFlowNodeKind::TaintSource {
                pos: Some(pos),
                types: vec![SourceType::UriRequestHeader],
            },
        });
        id
    }

    fn sink_of(
        graph: &mut DataFlowGraph,
        name: &str,
        types: Vec<SinkType>,
        pos: HPos,
    ) -> DataFlowNodeId {
        let id = DataFlowNodeId::String(name.into());
        graph.add_node(DataFlowNode {
            id: id.clone(),
            kind: DataFlowNodeKind::TaintSink { pos, types },
        });
        id
    }

    fn edge(graph: &mut DataFlowGraph, from: &DataFlowNodeId, to: &DataFlowNodeId) {
        graph.add_path(from, to, PathKind::Default, vec![], vec![]);
    }

    /// One source goes through a variable in each of eight files to one sink: eight paths of one
    /// length, and the search reports the first one.
    #[test]
    fn the_first_of_two_equal_paths_does_not_depend_on_the_run() {
        let files = ["c", "a", "h", "e", "b", "g", "d", "f"];
        let findings = stable_findings(&files, |interner| {
            let start = in_file(interner, "start.hack");
            let source = DataFlowNodeId::String("source".into());
            let function = |interner: &mut Interner, file: &str| {
                let mut graph = taint_graph();
                let source = header_source(&mut graph, source.clone(), start);
                let pos = in_file(interner, file);
                let name = hakana_code_info::VarId(interner.intern("$x".into()));
                let through = DataFlowNodeId::Var(name, pos.file_path, 0, 1);
                let through = vertex(&mut graph, through, pos);
                let join = vertex(&mut graph, DataFlowNodeId::String("join".into()), start);
                let sink = sink_of(&mut graph, "sink", vec![SinkType::Sql], start);
                edge(&mut graph, &source, &through);
                edge(&mut graph, &through, &join);
                edge(&mut graph, &join, &sink);
                graph
            };
            files.map(|file| function(interner, file)).into()
        });
        assert_eq!(findings.len(), 1);
        assert!(findings[0].contains("$x (a:1:1)"), "{findings:?}");
    }

    /// Four sources reach one node, and the search follows the first one.
    #[test]
    fn the_first_of_two_sources_does_not_depend_on_the_run() {
        let functions = ["read_c", "read_a", "read_d", "read_b"];
        let findings = stable_findings(&functions, |interner| {
            let pos = in_file(interner, "start.hack");
            functions
                .map(|name| {
                    let mut graph = taint_graph();
                    let name = FunctionLikeIdentifier::Function(interner.intern(name.into()));
                    let source = header_source(&mut graph, DataFlowNodeId::CallTo(name), pos);
                    let join = vertex(&mut graph, DataFlowNodeId::String("join".into()), pos);
                    let sink = sink_of(&mut graph, "sink", vec![SinkType::Sql], pos);
                    edge(&mut graph, &source, &join);
                    edge(&mut graph, &join, &sink);
                    graph
                })
                .into()
        });
        assert_eq!(findings.len(), 1);
        assert!(findings[0].contains("call to read_a"), "{findings:?}");
    }

    /// The result of one function goes back to a call in each of four files, and from there to one
    /// node: the search follows the first call.
    #[test]
    fn the_first_of_two_calls_does_not_depend_on_the_run() {
        let files = ["c", "a", "d", "b"];
        let findings = stable_findings(&files, |interner| {
            let start = in_file(interner, "start.hack");
            let name = FunctionLikeIdentifier::Function(interner.intern("read".into()));
            let mut read = taint_graph();
            let source = DataFlowNodeId::String("source".into());
            let source = header_source(&mut read, source, start);
            let result = DataFlowNode::get_for_method_return(&name, Some(start), None);
            read.add_node(result.clone());
            edge(&mut read, &source, &result.id);
            let mut functions = vec![read];
            for file in files {
                let mut graph = taint_graph();
                let pos = in_file(interner, file);
                let result = DataFlowNode::get_for_method_return(&name, Some(start), Some(pos));
                graph.add_node(result.clone());
                let name = hakana_code_info::VarId(interner.intern("$x".into()));
                let through = DataFlowNodeId::Var(name, pos.file_path, 0, 1);
                let through = vertex(&mut graph, through, pos);
                let join = vertex(&mut graph, DataFlowNodeId::String("join".into()), start);
                let sink = sink_of(&mut graph, "sink", vec![SinkType::Sql], start);
                edge(&mut graph, &result.id, &through);
                edge(&mut graph, &through, &join);
                edge(&mut graph, &join, &sink);
                functions.push(graph);
            }
            functions
        });
        assert_eq!(findings.len(), 1);
        assert!(findings[0].contains("$x (a:1:1)"), "{findings:?}");
    }

    /// Three functions have an edge between the same nodes, and each adds another custom kind. The
    /// three states have one key, so the search finds the sink of the first edge only.
    #[test]
    fn the_first_of_two_edges_between_two_nodes_does_not_depend_on_the_run() {
        let findings = stable_findings(&[], |interner| {
            let pos = in_file(interner, "start.hack");
            ["B", "A", "C"]
                .map(|kind| {
                    let kind = SinkType::Custom(kind.into());
                    let mut graph = taint_graph();
                    let source = DataFlowNodeId::String("source".into());
                    let source = header_source(&mut graph, source, pos);
                    let middle = vertex(&mut graph, DataFlowNodeId::String("middle".into()), pos);
                    graph.add_path(
                        &source,
                        &middle,
                        PathKind::Default,
                        vec![kind.clone()],
                        vec![],
                    );
                    let name = format!("sink {kind:?}");
                    let sink = sink_of(&mut graph, &name, vec![kind], pos);
                    edge(&mut graph, &middle, &sink);
                    graph
                })
                .into()
        });
        assert_eq!(findings.len(), 1);
        assert!(findings[0].contains("sink Custom(\"A\")"), "{findings:?}");
    }

    /// Three functions declare one source, one vertex and one sink, each at another position, and
    /// the sink also with another kind.
    #[test]
    fn the_last_of_two_declarations_of_a_node_does_not_depend_on_the_run() {
        let files = ["b.hack", "a.hack", "c.hack"];
        let findings = stable_findings(&files, |interner| {
            let kinds = [SinkType::Sql, SinkType::Logging, SinkType::HtmlTag];
            files
                .iter()
                .zip(kinds)
                .map(|(file, kind)| {
                    let mut graph = taint_graph();
                    let pos = in_file(interner, file);
                    let source = DataFlowNodeId::String("source".into());
                    let source = header_source(&mut graph, source, pos);
                    let middle = vertex(&mut graph, DataFlowNodeId::String("middle".into()), pos);
                    let sink = sink_of(&mut graph, "sink", vec![kind], pos);
                    edge(&mut graph, &source, &middle);
                    edge(&mut graph, &middle, &sink);
                    graph
                })
                .collect()
        });
        assert_eq!(
            findings,
            [
                "project/c.hack:0 Data from a URL query string found its way to an HTML tag using path \
                source (c.hack:1:1) ----> middle (c.hack:1:1) ----> sink (c.hack:1:1)"
            ]
        );
    }

    /// The label of a closure has the path of its file.
    #[test]
    fn the_label_of_a_closure_does_not_depend_on_the_run() {
        let findings = stable_findings(&["b.hack", "a.hack"], |interner| {
            let pos = in_file(interner, "a.hack");
            let closure = FunctionLikeIdentifier::Closure(pos.file_path, 7);
            let mut graph = taint_graph();
            let source = header_source(&mut graph, DataFlowNodeId::CallTo(closure), pos);
            let sink = sink_of(&mut graph, "sink", vec![SinkType::Sql], pos);
            edge(&mut graph, &source, &sink);
            vec![graph]
        });
        assert!(findings[0].contains("call to a.hack:7 "), "{findings:?}");
    }

    #[test]
    fn two_functions_with_the_same_edge_give_one_finding() {
        let findings = stable_findings(&[], |interner| {
            let pos = position(interner);
            let source = DataFlowNodeId::String("source".into());
            let sink = DataFlowNodeId::String("sink".into());
            // The first function has the source, the second one the sink, and the two have the edge.
            let mut first = taint_graph();
            header_source(&mut first, source.clone(), pos);
            let mut second = taint_graph();
            sink_of(&mut second, "sink", vec![SinkType::Sql], pos);
            for graph in [&mut first, &mut second] {
                edge(graph, &source, &sink);
            }
            vec![first, second]
        });
        assert_eq!(findings.len(), 1);
    }

    /// Two functions declare the nodes of two routes to one sink, and each of them has another one
    /// of the two in the ignored file. Whichever function counts, one route does not pass that
    /// file. A mix of the two functions can have both nodes in it, and the finding is lost.
    #[test]
    fn the_nodes_of_one_declaration_stay_together() {
        let pairs = r#"{"UriRequestHeader -> Sql":["z.hack"]}"#;
        let findings = stable_findings_ignoring(pairs, &["z.hack", "a.hack"], |interner| {
            let start = in_file(interner, "start.hack");
            [("z.hack", "a.hack"), ("a.hack", "z.hack")]
                .map(|(first, second)| {
                    let mut graph = taint_graph();
                    let source = DataFlowNodeId::String("source".into());
                    let source = header_source(&mut graph, source, start);
                    let sink = sink_of(&mut graph, "sink", vec![SinkType::Sql], start);
                    for (name, file) in [("first", first), ("second", second)] {
                        let pos = in_file(interner, file);
                        let route = DataFlowNodeId::String(name.into());
                        let route = vertex(&mut graph, route, pos);
                        edge(&mut graph, &source, &route);
                        edge(&mut graph, &route, &sink);
                    }
                    graph
                })
                .into()
        });
        assert_eq!(findings.len(), 1);
    }

    /// The analyzer adds the result of a call as a vertex in the context of the call, and then
    /// again without `is_specialized`. A path from the function still goes to it.
    #[test]
    fn a_vertex_at_a_call_that_is_added_again_stays_in_the_context_of_the_call() {
        let findings = stable_findings(&[], |interner| {
            let pos = position(interner);
            let name = FunctionLikeIdentifier::Function(interner.intern("read".into()));
            let mut graph = taint_graph();
            let source = DataFlowNodeId::String("source".into());
            let source = header_source(&mut graph, source, pos);
            let result = DataFlowNode::get_for_method_return(&name, Some(pos), None);
            let at_call = DataFlowNode::get_for_method_return(&name, Some(pos), Some(pos));
            graph.add_node(result.clone());
            graph.add_node(at_call.clone());
            vertex(&mut graph, at_call.id.clone(), pos);
            let sink = sink_of(&mut graph, "sink", vec![SinkType::Sql], pos);
            edge(&mut graph, &source, &result.id);
            edge(&mut graph, &at_call.id, &sink);
            vec![graph]
        });
        assert_eq!(findings.len(), 1);
    }

    /// The same with two sinks: each function has one SQL sink and one HTML sink, the other way
    /// round. Whichever function counts, there is one finding of each kind.
    #[test]
    fn the_sinks_of_one_declaration_stay_together() {
        let findings = stable_findings(&["z.hack", "a.hack"], |interner| {
            let start = in_file(interner, "start.hack");
            let sql = (SinkType::Sql, in_file(interner, "a.hack"));
            let html = (SinkType::HtmlTag, in_file(interner, "z.hack"));
            [[sql.clone(), html.clone()], [html, sql]]
                .map(|sinks| {
                    let mut graph = taint_graph();
                    let source = DataFlowNodeId::String("source".into());
                    let source = header_source(&mut graph, source, start);
                    for (name, (kind, pos)) in ["first", "second"].into_iter().zip(sinks) {
                        let sink = sink_of(&mut graph, name, vec![kind], pos);
                        edge(&mut graph, &source, &sink);
                    }
                    graph
                })
                .into()
        });
        assert_eq!(findings.len(), 2);
        assert!(findings[0].contains("a SQL query"), "{findings:?}");
        assert!(findings[1].contains("an HTML tag"), "{findings:?}");
    }

    /// Some functions of a program, each with its file, in the order of the file names. The
    /// functions declare the same few nodes at different positions, and the sinks and the sources
    /// also with different kinds. Two functions can be in one file.
    fn random_files(seed: u64, interner: &mut Interner) -> Vec<(FilePath, DataFlowGraph)> {
        let mut state = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
        let mut below = |limit: u64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 20) % limit
        };
        let kinds = [
            SinkType::Sql,
            SinkType::HtmlTag,
            SinkType::Logging,
            SinkType::Custom("a".into()),
            SinkType::Custom("b".into()),
        ];
        let sources = [SourceType::UriRequestHeader, SourceType::RawUserData];
        let mut files = vec![];
        for index in 0..2 + below(5) {
            let mut graph = taint_graph();
            let mut pos = |below: &mut dyn FnMut(u64) -> u64| {
                let offset = below(4) as u32;
                HPos {
                    start_offset: offset,
                    start_line: offset + 1,
                    ..in_file(interner, ["a.hack", "m.hack", "z.hack"][below(3) as usize])
                }
            };
            for source in 0..2 {
                if below(3) > 0 {
                    graph.add_node(DataFlowNode {
                        id: DataFlowNodeId::String(format!("source {source}")),
                        kind: DataFlowNodeKind::TaintSource {
                            pos: Some(pos(&mut below)),
                            types: vec![sources[below(2) as usize].clone()],
                        },
                    });
                }
            }
            for name in ["v0", "v1", "v2", "v3"] {
                let pos = pos(&mut below);
                vertex(&mut graph, DataFlowNodeId::String(name.into()), pos);
            }
            for name in ["sink 0", "sink 1"] {
                let types = vec![kinds[below(5) as usize].clone()];
                let pos = pos(&mut below);
                sink_of(&mut graph, name, types, pos);
            }
            let from = ["source 0", "source 1", "v0", "v1", "v2", "v3"];
            let to = ["v0", "v1", "v2", "v3", "sink 0", "sink 1"];
            for _ in 0..3 + below(6) {
                let [from, to] =
                    [from, to].map(|names| DataFlowNodeId::String(names[below(6) as usize].into()));
                let added = match below(3) {
                    0 => vec![kinds[below(5) as usize].clone()],
                    _ => vec![],
                };
                graph.add_path(&from, &to, PathKind::Default, added, vec![]);
            }
            files.push((
                FilePath(interner.intern(format!("file{}", index / 2))),
                graph,
            ));
        }
        files
    }

    /// The order in which the workers are done does not matter: the output is that of a merge of
    /// the functions one after the other, in the order of their files.
    #[test]
    fn a_program_is_the_merge_of_its_files_in_the_order_of_their_names() {
        let pairs = r#"{"UriRequestHeader -> Sql":["z.hack"],"RawUserData -> HtmlTag":["a.hack"]}"#;
        let mut count = 0;
        for seed in 0..400 {
            let mut interner = Interner::default();
            if seed % 2 == 1 {
                // The names have other numbers than their order.
                for name in [
                    "file2",
                    "file1",
                    "file0",
                    "project/z.hack",
                    "project/a.hack",
                ] {
                    interner.intern(name.into());
                }
            }
            let functions = random_files(seed, &mut interner);
            let config = config_ignoring_sink_files(pairs, &mut interner);
            let mut merged = taint_graph();
            for (_, graph) in &functions {
                merged.add_graph(graph.clone());
            }
            let expected = find_tainted_data(&merged, &config, &interner, 1);
            count += expected.len();

            // The workers have the functions of a file in their order, and the files in any order.
            let mut files: Vec<Vec<(FilePath, DataFlowGraph)>> = vec![];
            for function in functions {
                match files.last_mut() {
                    Some(file) if file[0].0 == function.0 => file.push(function),
                    _ => files.push(vec![function]),
                }
            }
            for turn in 0..files.len() {
                files.rotate_left(1);
                if turn % 2 == 1 {
                    files.reverse();
                }
                for threads in [1, 3] {
                    let functions = files.iter().flatten().cloned().collect();
                    let program = program_of(functions);
                    let issues = super::find_tainted_data(&program, &config, &interner, threads);
                    assert_eq!(
                        issues, expected,
                        "seed {seed}, turn {turn}, {threads} workers"
                    );
                }
            }
        }
        assert!(count > 1000, "only {count} findings");
    }
}
