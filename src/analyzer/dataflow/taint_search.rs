//! The forward search over the graph of a whole program: from each source, along the paths that
//! the rules allow, to the sinks.

use super::search_graph::{Call, Edge, NONE, SearchGraph, Step, UNREACHED};
use super::workers::Workers;
use crate::config::Config;
use hakana_code_info::code_location::FilePath;
use hakana_code_info::data_flow::node::{DataFlowNode, DataFlowNodeId, DataFlowNodeKind};
use hakana_code_info::data_flow::path::{
    ArrayDataKind, DataFlowPath, MethodReceiver, PathKind, ReceiverBindings, ValueEncoding,
    bind_method_receiver,
};
use hakana_code_info::functionlike_identifier::FunctionLikeIdentifier;
use hakana_code_info::issue::{Issue, IssueKind};
use hakana_code_info::taint::{SinkType, SourceType, get_sinks_for_sources, is_request_server_key};
use hakana_str::{Interner, StrId};
use log::{Level, info, log_enabled};
use rustc_hash::{FxHashMap, FxHashSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::Arc;
use std::time::Instant;

/// A set of sink kinds.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
struct SinkSet {
    /// One bit for each kind that is built in.
    built_in: u32,
    /// The numbers of the kinds that the program names itself (`Custom`), in order. A kind is here
    /// once for each time that an edge added it: a query reports its target as many times. `None`
    /// if there are none.
    custom: Option<Arc<Vec<u32>>>,
}

/// The bit of the name "Custom" in `SinkSet::names`.
const CUSTOM: u32 = 1 << 19;

impl SinkSet {
    /// The names of the kinds, one bit each. All `Custom` kinds have one name.
    fn names(&self) -> u32 {
        self.built_in | if self.custom.is_some() { CUSTOM } else { 0 }
    }

    fn custom(&self) -> &[u32] {
        self.custom.as_ref().map_or(&[], |kinds| kinds.as_slice())
    }

    fn set_custom(&mut self, kinds: Vec<u32>) {
        self.custom = (!kinds.is_empty()).then(|| Arc::new(kinds));
    }

    fn add(&mut self, other: &Self) {
        self.built_in |= other.built_in;
        if other.custom.is_some() {
            let mut kinds = [self.custom(), other.custom()].concat();
            kinds.sort_unstable();
            self.set_custom(kinds);
        }
    }

    fn remove(&mut self, other: &Self) {
        self.built_in &= !other.built_in;
        if self.custom.is_some() && other.custom.is_some() {
            let kinds = self.custom().iter().copied();
            let kinds = kinds.filter(|kind| other.custom().binary_search(kind).is_err());
            self.set_custom(kinds.collect());
        }
    }

    fn has_one_of(&self, other: &Self) -> bool {
        self.built_in & other.built_in != 0
            || (other.custom().iter()).any(|kind| self.custom().binary_search(kind).is_ok())
    }
}

/// The source kinds of a path in their order, each as its position in `SOURCE_TYPES`. A kind can be
/// here more than one time: a source can declare it so, and two kinds of one source can become one.
/// The search reports a finding for each of them.
#[derive(Clone, PartialEq, Eq, Debug)]
enum SourceList {
    /// At most eight kinds, four bits each. Almost each source has one kind.
    Few(u32),
    Many(Arc<[u8]>),
}

const SOURCE_TYPES: [SourceType; 8] = [
    SourceType::UriRequestHeader,
    SourceType::NonUriRequestHeader,
    SourceType::RawUserData,
    SourceType::UserData,
    SourceType::UserEmail,
    SourceType::UserPII,
    SourceType::UserPassword,
    SourceType::SystemSecret,
];

fn source_index(source: &SourceType) -> u8 {
    match source {
        SourceType::UriRequestHeader => 0,
        SourceType::NonUriRequestHeader => 1,
        SourceType::RawUserData => 2,
        SourceType::UserData => 3,
        SourceType::UserEmail => 4,
        SourceType::UserPII => 5,
        SourceType::UserPassword => 6,
        SourceType::SystemSecret => 7,
    }
}

impl SourceList {
    fn new<'a>(types: impl Iterator<Item = &'a SourceType>) -> Self {
        let kinds: Vec<u8> = types.map(source_index).collect();
        if kinds.len() > 8 {
            return Self::Many(kinds.into());
        }
        let places = kinds.iter().enumerate();
        Self::Few(places.fold(0, |list, (place, kind)| {
            list | (u32::from(*kind) + 1) << (4 * place)
        }))
    }

    fn iter(&self) -> impl Iterator<Item = usize> {
        let (few, many) = match self {
            Self::Few(list) => (*list, &[][..]),
            Self::Many(kinds) => (0, &kinds[..]),
        };
        (0..8)
            .map(move |place| (few >> (4 * place)) & 15)
            .take_while(|index| *index != 0)
            .map(|index| index as usize - 1)
            .chain(many.iter().map(|kind| usize::from(*kind)))
    }

    /// The kinds without their order and number, one bit each.
    fn set(&self) -> u8 {
        self.iter().fold(0, |set, index| set | 1 << index)
    }
}

/// The sink kinds of a program.
struct Sinks {
    /// The names of the `Custom` kinds, in order. The number of a kind is its position.
    custom: Vec<String>,
    /// For each source kind, the sinks that it must not reach.
    of_sources: [SinkSet; SOURCE_TYPES.len()],
}

/// The bit of the name of a sink kind, as in `SinkSet::names`.
fn name_bit(sink: &SinkType) -> u32 {
    1 << match sink {
        SinkType::HtmlTag => 0,
        SinkType::Sql => 1,
        SinkType::Shell => 2,
        SinkType::FileSystem => 3,
        SinkType::RedirectUri => 4,
        SinkType::Unserialize => 5,
        SinkType::Cookie => 6,
        SinkType::CurlHeader => 7,
        SinkType::CurlUri => 8,
        SinkType::HtmlAttribute => 9,
        SinkType::HtmlAttributeUri => 10,
        SinkType::JavaScript => 11,
        SinkType::Css => 12,
        SinkType::ResponseHeader => 13,
        SinkType::Logging => 14,
        SinkType::Output => 15,
        SinkType::UnauthorizedDataFetchKey => 16,
        SinkType::HtmlActiveResourceUri => 17,
        SinkType::HtmlMediaUri => 18,
        SinkType::Custom(_) => CUSTOM.trailing_zeros(),
    }
}

/// The bit of this name, or 0 if no sink kind has it.
fn named(name: &str) -> u32 {
    let sink = name.parse::<SinkType>().ok();
    sink.filter(|sink| sink.to_string() == name)
        .map_or(0, |sink| name_bit(&sink))
}

impl Sinks {
    fn new(custom: FxHashSet<String>) -> Self {
        let mut custom: Vec<_> = custom.into_iter().collect();
        custom.sort();
        let mut sinks = Self {
            custom,
            of_sources: Default::default(),
        };
        sinks.of_sources = SOURCE_TYPES.map(|source| sinks.set(&get_sinks_for_sources(&source)));
        sinks
    }

    fn set(&self, sinks: &[SinkType]) -> SinkSet {
        let mut set = SinkSet::default();
        for sink in sinks {
            set.add(&self.one(sink));
        }
        set
    }

    fn one(&self, sink: &SinkType) -> SinkSet {
        let mut set = SinkSet::default();
        if let SinkType::Custom(name) = sink {
            let number = self.custom.partition_point(|known| known < name);
            set.set_custom(vec![number as u32]);
        } else {
            set.built_in = name_bit(sink);
        }
        set
    }
}

/// The state of a value for a JavaScript sink. Encoding belongs to a particular route through
/// the graph: an encoded alternative cannot sanitize an unencoded alternative at the same node.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum JavaScriptValue {
    Unknown,
    JsonExpression,
    ComposedJson,
}

impl JavaScriptValue {
    fn after(self, step: Step) -> Self {
        use JavaScriptValue::*;
        match step {
            Step::Encode => JsonExpression,
            Step::Composition if self != Unknown => ComposedJson,
            Step::StringTransform | Step::Serialize | Step::ArrayFetch | Step::PropertyFetch => {
                Unknown
            }
            _ => self,
        }
    }
}

/// The calls that a path is in: for each one, the nodes at which it went in.
#[derive(PartialEq, Eq, Debug)]
struct OpenCalls {
    entries: Vec<(Call, u32)>,
    key: Key,
}

impl OpenCalls {
    fn new(entries: Vec<(Call, u32)>) -> Option<Arc<Self>> {
        // Two paths in the same calls are in one state, wherever they went in.
        let key = Key::of(|hasher| {
            let mut last = None;
            for (Call(file, offset), _) in &entries {
                if last != Some((file, offset)) {
                    (file, offset).hash(hasher);
                    last = Some((file, offset));
                }
            }
        });
        (!entries.is_empty()).then(|| Arc::new(Self { entries, key }))
    }

    fn with(calls: Option<&Arc<Self>>, entry: (Call, u32)) -> Option<Arc<Self>> {
        let mut entries = calls.map_or_else(Vec::new, |calls| calls.entries.clone());
        if let Err(position) = entries.binary_search(&entry) {
            entries.insert(position, entry);
        }
        Self::new(entries)
    }

    fn without(&self, call: Call) -> Option<Arc<Self>> {
        Self::new(
            self.entries
                .iter()
                .filter(|(open, _)| *open != call)
                .copied()
                .collect(),
        )
    }
}

/// The classes that a method's receiver can have on a path, by method.
#[derive(PartialEq, Eq, Debug)]
struct Receivers {
    bindings: ReceiverBindings,
    key: Key,
}

impl Receivers {
    /// The receivers after one more return, or `None` if no object can take the path.
    fn after(known: Option<&Arc<Self>>, receiver: &MethodReceiver) -> Option<Option<Arc<Self>>> {
        let bindings = known
            .map(|known| known.bindings.clone())
            .unwrap_or_default();
        let bindings = bind_method_receiver(bindings, receiver)?;
        if bindings.is_empty() {
            return Some(None);
        }
        let key = Key::of(|hasher| bindings.hash(hasher));
        Some(Some(Arc::new(Self { bindings, key })))
    }
}

/// A state whose next steps are not taken yet.
#[derive(Clone)]
struct Live {
    /// The number of the state.
    state: u32,
    node: u32,
    /// The last state on the path (this one included) whose step is in the state (`Edge::is_in_state`).
    last_step: u32,
    sources: SourceList,
    sinks: SinkSet,
    /// A hash of the steps so far that are in the state.
    path_key: Key,
    java_script: JavaScriptValue,
    /// The path has only its source.
    is_source: bool,
    /// The path has the contents of a resource that nothing has read yet.
    has_unread_resource: bool,
    calls: Option<Arc<OpenCalls>>,
    receivers: Option<Arc<Receivers>>,
    /// The pairs of `ignore_sink_files` whose files the path has passed.
    ignored: Option<Arc<Vec<u64>>>,
}

/// What stays of each state until the search ends, for the traces and the rules that look back.
#[derive(Clone, Copy)]
struct Record<'g> {
    /// The state before, or `NONE` for a source.
    parent: u32,
    node: u32,
    /// The last state before this one whose step is in the state (`Edge::is_in_state`).
    last_step: u32,
    /// The step from the state before.
    step: Option<&'g PathKind>,
}

/// 128 bits of hash that stand for a value. Two values with one key would count as one, and a
/// finding could be lost, so the halves are two SipHash values, each with its own first byte:
/// the bits of the two are independent, and no input is special.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
struct Key(u64, u64);

impl Key {
    fn of(write: impl Fn(&mut DefaultHasher)) -> Self {
        let half = |half: u8| {
            let mut hasher = DefaultHasher::new();
            hasher.write_u8(half);
            write(&mut hasher);
            hasher.finish()
        };
        Self(half(0), half(1))
    }
}

/// Adds what the state of a path keeps of a step (`PathKind::to_unique_string`) to a key.
fn hash_step(kind: &PathKind, hasher: &mut DefaultHasher) {
    std::mem::discriminant(kind).hash(hasher);
    match kind {
        PathKind::ArrayFetch(data, key) | PathKind::ArrayAssignment(data, key) => {
            hasher.write_u8(u8::from(*data == ArrayDataKind::ArrayKey));
            key.hash(hasher);
        }
        PathKind::UnknownArrayFetch(data) | PathKind::UnknownArrayAssignment(data) => {
            hasher.write_u8(u8::from(*data == ArrayDataKind::ArrayKey));
        }
        PathKind::PropertyFetch(class, property)
        | PathKind::PropertyAssignment(class, property) => (class, property).hash(hasher),
        PathKind::Superglobal(name) => name.hash(hasher),
        // A state does not tell apart the symbols of two of these steps.
        PathKind::RefineSymbol(_)
        // One encoding, and the kinds without data.
        | PathKind::Encode(ValueEncoding::HtmlSafeJson)
        | PathKind::UnknownPropertyFetch
        | PathKind::UnknownPropertyAssignment
        | PathKind::ScalarTypeGuard
        | PathKind::Serialize
        | PathKind::Aggregate
        | PathKind::ResourceContent
        | PathKind::ReadResource => {}
        PathKind::Default
        | PathKind::MethodReturn(_)
        | PathKind::StringTransform
        | PathKind::StringComposition
        | PathKind::UriSuffix(_)
        | PathKind::AcceptHtmlSafeJson
        | PathKind::RemoveDictKey(_) => unreachable!("{kind} is not in the state of a path"),
    }
}

impl Live {
    /// The key of the state in the visited set: a hash of all that decides the later steps of a
    /// path. Debug builds and tests also describe each state in words, and stop if two different
    /// states have one key, or if one state has two keys.
    fn key(&self, with_ignored: bool) -> Key {
        let ignored = self.ignored.as_ref().filter(|_| with_ignored);
        Key::of(|hasher| {
            hasher.write_u64(
                u64::from(self.node) << 32
                    | u64::from(self.sources.set()) << 8
                    | self.java_script as u64,
            );
            // As the names of the kinds: two paths with other `Custom` kinds are one state, and so
            // are two paths that got a kind another number of times. The first one counts.
            hasher.write_u32(self.sinks.names());
            self.path_key.hash(hasher);
            self.calls.as_ref().map(|calls| calls.key).hash(hasher);
            self.receivers.as_ref().map(|known| known.key).hash(hasher);
            ignored.hash(hasher);
        })
    }
}

/// The states that the search has seen, by their keys, split by bits of the key so that the
/// keys of many states can go in on several threads.
struct Visited {
    shards: Vec<FxHashSet<Key>>,
    /// For each key, a hash of the description of its state, and the other way round. (The
    /// descriptions themselves can be too large to keep.)
    #[cfg(any(test, debug_assertions))]
    descriptions: FxHashMap<Key, Key>,
    #[cfg(any(test, debug_assertions))]
    keys: FxHashMap<Key, Key>,
}

impl Visited {
    const SHARDS: usize = 64;

    fn new() -> Self {
        Self {
            shards: vec![FxHashSet::default(); Self::SHARDS],
            #[cfg(any(test, debug_assertions))]
            descriptions: FxHashMap::default(),
            #[cfg(any(test, debug_assertions))]
            keys: FxHashMap::default(),
        }
    }

    fn shard(key: Key) -> usize {
        key.0 as usize % Self::SHARDS
    }

    fn contains(&self, key: Key) -> bool {
        self.shards[Self::shard(key)].contains(&key)
    }

    #[cfg(any(test, debug_assertions))]
    fn check(&mut self, key: Key, description: &str) {
        let hash = Key::of(|hasher| description.hash(hasher));
        let known = *self.descriptions.entry(key).or_insert(hash);
        assert_eq!(known, hash, "another state has the key of {description}");
        let known = *self.keys.entry(hash).or_insert(key);
        assert_eq!(known, key, "a state has two keys: {description}");
    }
}

/// The new states and the findings of a run of states next to each other in the frontier.
#[derive(Default)]
struct Expansion<'g> {
    /// The new states in order. Their numbers are not set yet.
    states: Vec<(Live, &'g Edge<'g>)>,
    /// By shard of the visited set: the key and the position in `states`.
    keys: Vec<Vec<(Key, u32)>>,
    issues: Vec<Issue>,
    /// For each issue, the state that reports it, without its ignored pairs.
    reports: Vec<(Key, Key, usize, u32)>,
    source_count: usize,
}

pub(super) struct Search<'g> {
    graph: &'g SearchGraph<'g>,
    config: &'g Config,
    interner: &'g Interner,
    workers: &'g Workers,
    /// Report each source that reaches a sink of its kinds. Otherwise report each data source
    /// that reaches its target.
    match_sinks: bool,
    /// Do not follow a state that needs more steps to a sink than the search has left. Always,
    /// except in the check of debug builds and tests that this loses no finding.
    pub leave_out_far_states: bool,
    sinks: Sinks,
    ignored_pairs: Option<IgnoredPairs>,
    uri_prefix_functions: FxHashSet<FunctionLikeIdentifier>,
    /// Queries only: the nodes that have the name of a custom sink kind, with its number. A data
    /// source looks for the node with the name of its target, and an edge can add or remove such a
    /// kind.
    targets: FxHashMap<u32, (u32, String)>,
    /// The nodes of the first states. A vertex can have the id of a source and another position.
    sources: Vec<&'g DataFlowNode>,
    records: Vec<Record<'g>>,
}

/// Nodes of the frontier in one task of a worker. A few nodes take hundreds of times longer than
/// the others, so the tasks are small.
const TASK_NODES: usize = 256;
/// The tasks of one batch, for each worker. New nodes wait in memory until the tasks of a batch
/// are done, so this bounds their number.
const BATCH_TASKS_PER_WORKER: usize = 4;

impl<'g> Search<'g> {
    pub fn new(
        graph: &'g SearchGraph<'g>,
        uri_prefix_functions: FxHashSet<FunctionLikeIdentifier>,
        config: &'g Config,
        interner: &'g Interner,
        workers: &'g Workers,
        match_sinks: bool,
    ) -> Self {
        let sinks = Sinks::new(custom_sinks(graph));
        let targets = if match_sinks {
            FxHashMap::default()
        } else {
            named_nodes(graph, &sinks, interner)
        };
        let ignored_pairs = match_sinks
            .then(|| IgnoredPairs::new(config, graph, interner, workers))
            .flatten();
        Self {
            graph,
            config,
            interner,
            workers,
            match_sinks,
            leave_out_far_states: true,
            sinks,
            ignored_pairs,
            uri_prefix_functions,
            targets,
            sources: vec![],
            records: vec![],
        }
    }

    /// The findings of the paths from these sources, in the order of the search.
    pub fn run(mut self, sources: &[(u32, &'g DataFlowNode)]) -> Vec<Issue> {
        let max_depth = self.config.security_config.max_depth;
        let mut visited = Visited::new();
        let mut frontier = vec![vec![]];
        for (number, source) in sources {
            let live = self.source_state(*number, source);
            if !self.graph.reaches_sink(*number) {
                continue;
            }
            let key = live.key(true);
            visited.shards[Visited::shard(key)].insert(key);
            self.sources.push(source);
            self.records.push(Record {
                parent: NONE,
                node: live.node,
                last_step: NONE,
                step: None,
            });
            #[cfg(any(test, debug_assertions))]
            visited.check(key, &self.describe(&live, None));
            frontier[0].push(live);
        }
        info!(
            " - backward reachability retained {} of {} sources",
            frontier[0].len(),
            sources.len()
        );
        info!(" - forward traversal workers: {}", self.workers.count());

        let mut issues = vec![];
        let mut reports = vec![];
        for depth in 0..max_depth {
            // The steps that the search takes after this one.
            let steps_left = if self.leave_out_far_states {
                max_depth - 1 - depth
            } else {
                UNREACHED
            };
            if frontier.iter().all(Vec::is_empty) {
                break;
            }
            // WebAssembly has no clock.
            let start = log_enabled!(Level::Debug).then(Instant::now);
            let mut source_count = 0;
            let mut next = vec![];
            let tasks: Vec<&[Live]> = frontier.iter().flat_map(|f| f.chunks(TASK_NODES)).collect();
            for batch in tasks.chunks(BATCH_TASKS_PER_WORKER * self.workers.count()) {
                let mut expansions = self.workers.map(batch.to_vec(), |_, nodes| {
                    let mut expansion = Expansion::default();
                    for live in nodes {
                        self.expand(live, steps_left, &visited, &mut expansion);
                    }
                    expansion
                });
                for expansion in &mut expansions {
                    source_count += expansion.source_count;
                    issues.append(&mut expansion.issues);
                    reports.append(&mut expansion.reports);
                }
                self.add_new_states(expansions, &mut visited, &mut next);
            }
            info!(
                " - generated {} new destinations from {} sources in {:.2?}",
                next.iter().map(Vec::len).sum::<usize>(),
                source_count,
                start.map(|start| start.elapsed()).unwrap_or_default()
            );
            if log_enabled!(Level::Info) {
                self.log_top_lines(&next);
            }
            frontier = next;
        }

        if self.ignored_pairs.is_some() {
            // States that differ only in their ignored pairs report a finding once.
            let mut seen = FxHashSet::default();
            let mut reports = reports.into_iter();
            issues.retain(|_| reports.next().is_none_or(|report| seen.insert(report)));
        }
        #[cfg(any(test, debug_assertions))]
        info!(
            " - state keys: {} states, each with one key of its own",
            visited.descriptions.len()
        );
        // Freeing millions of keys takes long: do it on another thread, so that the caller can
        // report the issues meanwhile. If no thread can start, they are freed here.
        #[cfg(not(target_arch = "wasm32"))]
        {
            let _ = std::thread::Builder::new().spawn(move || drop(visited));
        }
        issues
    }

    fn source_state(&mut self, number: u32, source: &'g DataFlowNode) -> Live {
        let mut live = Live {
            state: self.records.len() as u32,
            node: number,
            last_step: NONE,
            sources: SourceList::Few(0),
            sinks: SinkSet::default(),
            path_key: Key::default(),
            java_script: JavaScriptValue::Unknown,
            is_source: true,
            has_unread_resource: false,
            calls: None,
            receivers: None,
            ignored: None,
        };
        match &source.kind {
            DataFlowNodeKind::TaintSource { types, .. } => {
                live.sources = SourceList::new(types.iter());
                live.sinks = self.sinks_of(&live.sources);
            }
            DataFlowNodeKind::DataSource { target_id, .. } => {
                live.sinks = self.sinks.one(&SinkType::Custom(target_id.clone()));
            }
            kind => panic!("Unrecognised node kind {kind:#?}"),
        }
        if let Some(pairs) = &self.ignored_pairs
            && let Some(pos) = source.get_pos()
            && let Some(bits) = pairs.file_bits.get(&pos.file_path)
        {
            live.ignored = pairs
                .relevant(live.sinks.names(), bits.clone())
                .map(Arc::new);
        }
        live
    }

    /// The node of a state: `number` is its number in the graph.
    fn node_of(&self, state: u32, number: u32) -> Option<&'g DataFlowNode> {
        let source = self.sources.get(state as usize).copied();
        source.or_else(|| self.graph.node(number))
    }

    fn sinks_of(&self, sources: &SourceList) -> SinkSet {
        let mut set = SinkSet::default();
        for source in sources.iter() {
            set.add(&self.sinks.of_sources[source]);
        }
        set
    }

    /// Takes the next steps of a state.
    fn expand(
        &self,
        live: &Live,
        steps_left: u8,
        visited: &Visited,
        expansion: &mut Expansion<'g>,
    ) {
        let graph = self.graph;
        self.expand_at(
            live.node,
            live,
            live.calls.as_ref(),
            steps_left,
            visited,
            expansion,
        );

        // The same node in the context of a call, or without it.
        let general = graph.general(live.node);
        if !live.is_source && self.is_specialized(live.node) {
            let calls = OpenCalls::with(live.calls.as_ref(), (self.call(live.node), general));
            self.expand_at(
                general,
                live,
                calls.as_ref(),
                steps_left,
                visited,
                expansion,
            );
        } else if graph.has_specializations(live.node) {
            match &live.calls {
                None => {
                    for node in graph.specializations(live.node) {
                        self.expand_at(node, live, None, steps_left, visited, expansion);
                    }
                }
                Some(open) => {
                    let mut last = None;
                    for (call, _) in &open.entries {
                        if last == Some(*call) {
                            continue;
                        }
                        last = Some(*call);
                        if let Some(node) = graph.in_call(live.node, *call, true) {
                            let calls = open.without(*call);
                            self.expand_at(
                                node,
                                live,
                                calls.as_ref(),
                                steps_left,
                                visited,
                                expansion,
                            );
                        }
                    }
                }
            }
        } else if let Some(open) = &live.calls {
            for (call, entry) in &open.entries {
                if *entry == live.node
                    && let Some(node) = graph.in_call(live.node, *call, false)
                {
                    self.expand_at(node, live, Some(open), steps_left, visited, expansion);
                }
            }
        }
    }

    /// Whether the state of a path at this node is in the context of a call.
    fn is_specialized(&self, number: u32) -> bool {
        self.graph.general(number) != number
            && self
                .graph
                .node(number)
                .is_some_and(|node| match &node.kind {
                    DataFlowNodeKind::Vertex { is_specialized, .. } => *is_specialized,
                    // A parameter can be both a sink and an input to its function body. Preserve
                    // the call context when following that input.
                    DataFlowNodeKind::TaintSink { .. } => {
                        matches!(node.id, DataFlowNodeId::SpecializedFunctionLikeArg(..))
                    }
                    _ => false,
                })
    }

    fn call(&self, number: u32) -> Call {
        self.graph.call(&self.graph.node(number).unwrap().id)
    }

    fn expand_at(
        &self,
        number: u32,
        live: &Live,
        calls: Option<&Arc<OpenCalls>>,
        steps_left: u8,
        visited: &Visited,
        expansion: &mut Expansion<'g>,
    ) {
        let edges = self.graph.edges(number);
        if edges.is_empty() {
            return;
        }
        expansion.source_count += 1;
        if !self.match_sinks {
            self.report_target(number, live, expansion);
        }
        for edge in edges {
            // Such a state reports nothing in the steps that are left. A later path to the same
            // state has fewer steps left, so it is left out too, and each state that is not left
            // out still has the same first path to it.
            if edge.distance > steps_left {
                continue;
            }
            let Some(receivers) = self.allows(edge, live) else {
                continue;
            };
            if !self.match_sinks {
                self.report_target(edge.to, live, expansion);
            }
            let mut next = Live {
                // The state before, until the state has a number.
                state: live.state,
                node: edge.to,
                last_step: live.last_step,
                sources: live.sources.clone(),
                sinks: live.sinks.clone(),
                path_key: live.path_key,
                java_script: live.java_script.after(edge.step),
                is_source: false,
                has_unread_resource: match edge.step {
                    Step::ResourceContent => true,
                    Step::ReadResource => false,
                    _ => live.has_unread_resource,
                },
                calls: calls.cloned(),
                receivers: receivers.unwrap_or_else(|| live.receivers.clone()),
                ignored: None,
            };
            if edge.is_in_state {
                next.path_key = Key::of(|hasher| {
                    live.path_key.hash(hasher);
                    hash_step(&edge.path.kind, hasher);
                });
            }
            if edge.changes_taints {
                self.change_taints(edge.path, &mut next);
            }
            if let PathKind::UriSuffix(prefix) = &edge.path.kind
                && prefix.is_proven(&self.uri_prefix_functions)
            {
                next.sinks.remove(&self.sinks.set(&[
                    SinkType::CurlUri,
                    SinkType::RedirectUri,
                    SinkType::HtmlAttributeUri,
                ]));
            }
            if let Some(pairs) = &self.ignored_pairs {
                next.ignored = self.passed_files(pairs, live, edge.to);
            }

            // Report before the visited check, also for a state that another path has reached.
            if self.match_sinks
                && edge.is_to_sink
                && !next.has_unread_resource
                && let Some(sink) = self.graph.sink(edge.to)
            {
                self.report_sinks(number, live, calls, edge, sink, &mut next, expansion);
            }
            if steps_left == 0 {
                // Nothing reads the states after the last step.
                continue;
            }
            if let (Some(pairs), Some(bits)) = (&self.ignored_pairs, &next.ignored) {
                let kept = pairs.relevant(next.sinks.names(), bits.to_vec());
                if kept.as_deref() != Some(bits.as_slice()) {
                    next.ignored = kept.map(Arc::new);
                }
            }
            let key = next.key(true);
            // Debug builds and tests check the key of each state, also of a known one.
            if cfg!(any(test, debug_assertions)) || !visited.contains(key) {
                if expansion.keys.is_empty() {
                    expansion.keys.resize_with(Visited::SHARDS, Vec::new);
                }
                expansion.keys[Visited::shard(key)].push((key, expansion.states.len() as u32));
                expansion.states.push((next, edge));
            }
        }
    }

    /// Whether a path in this state can take the edge. For a method return, also the receivers
    /// after it.
    #[allow(clippy::option_option)]
    fn allows(&self, edge: &Edge<'g>, live: &Live) -> Option<Option<Option<Arc<Receivers>>>> {
        let kind = &edge.path.kind;
        let steps = || self.steps_before(live.last_step);
        let is_allowed = match edge.step {
            Step::ReadResource => live.has_unread_resource,
            // Transforming a handle's representation does not read its contents. Identity,
            // collection, and property edges still carry the handle.
            Step::StringTransform | Step::Composition | Step::Serialize | Step::Encode => {
                !live.has_unread_resource
            }
            Step::MethodReturn => {
                let PathKind::MethodReturn(receiver) = kind else {
                    unreachable!()
                };
                return Receivers::after(live.receivers.as_ref(), receiver).map(Some);
            }
            // If the last step that is not passive was an array or property assignment, skip.
            Step::ScalarTypeGuard => !has_recent_assignment(steps()),
            Step::RefineSymbol => {
                let PathKind::RefineSymbol(symbol) = kind else {
                    unreachable!()
                };
                !has_unmatched_property_assignment(symbol, steps())
            }
            Step::ArrayFetch => {
                !should_ignore_superglobal_fetch(kind, steps())
                    && !should_ignore_array_fetch(kind, &ArrayDataKind::ArrayKey, steps())
                    && !should_ignore_array_fetch(kind, &ArrayDataKind::ArrayValue, steps())
            }
            Step::RemoveDictKey => {
                !should_ignore_array_fetch(kind, &ArrayDataKind::ArrayValue, steps())
            }
            Step::PropertyFetch => !should_ignore_property_fetch(kind, steps()),
            Step::ResourceContent | Step::Plain => true,
            Step::Aggregate => false,
            Step::NoNode => panic!("nothing found for the end of an edge: {:?}", edge.path),
        };
        is_allowed.then_some(None)
    }

    /// The steps of a path that are in its state, from the last one to the first one.
    fn steps_before(&self, last_step: u32) -> impl Iterator<Item = &'g PathKind> {
        let mut state = last_step;
        std::iter::from_fn(move || {
            let record = self.records.get(state as usize)?;
            state = record.last_step;
            record.step
        })
    }

    fn change_taints(&self, path: &DataFlowPath, next: &mut Live) {
        if !path.source_transforms.is_empty() {
            let transformed = SourceList::new(next.sources.iter().map(|source| {
                let source = &SOURCE_TYPES[source];
                path.source_transforms
                    .iter()
                    .find(|(from, _)| from == source)
                    .map_or(source, |(_, to)| to)
            }));
            let mut lost = self.sinks_of(&next.sources);
            let mut gained = self.sinks_of(&transformed);
            // Keep prior sanitization for sinks shared by the old and new source kinds,
            // and keep obligations belonging to source kinds that were not transformed.
            let old_possible = lost.clone();
            lost.remove(&gained);
            gained.remove(&old_possible);
            next.sinks.remove(&lost);
            next.sinks.add(&gained);
            next.sources = transformed;
        }
        next.sinks.add(&self.sinks.set(&path.added_taints));
        next.sinks.remove(&self.sinks.set(&path.removed_taints));
    }

    /// The ignored pairs of a path after a step: those so far, and those of the file of the
    /// step. A step in the file of the step before adds nothing.
    fn passed_files(&self, pairs: &IgnoredPairs, live: &Live, to: u32) -> Option<Arc<Vec<u64>>> {
        let file = |node: Option<&DataFlowNode>| Some(node?.get_pos()?.file_path);
        if !pairs.has_file_bits(to) {
            return live.ignored.clone();
        }
        let from_file = file(self.node_of(live.state, live.node));
        let Some(file_bits) = file(self.graph.node(to))
            .filter(|to_file| from_file != Some(*to_file))
            .and_then(|to_file| pairs.file_bits.get(&to_file))
        else {
            return live.ignored.clone();
        };
        let mut bits = live
            .ignored
            .as_ref()
            .map_or_else(Vec::new, |bits| bits.to_vec());
        bits.resize(bits.len().max(file_bits.len()), 0);
        for (word, file_word) in bits.iter_mut().zip(file_bits) {
            *word |= file_word;
        }
        trimmed(bits).map(Arc::new)
    }

    #[allow(clippy::too_many_arguments)]
    fn report_sinks(
        &self,
        number: u32,
        live: &Live,
        calls: Option<&Arc<OpenCalls>>,
        edge: &Edge<'g>,
        sink: &DataFlowNode,
        next: &mut Live,
        expansion: &mut Expansion<'g>,
    ) {
        let DataFlowNodeKind::TaintSink { types, pos } = &sink.kind else {
            return;
        };
        let is_safe_java_script = match next.java_script {
            JavaScriptValue::JsonExpression => true,
            JavaScriptValue::ComposedJson => matches!(edge.path.kind, PathKind::AcceptHtmlSafeJson),
            JavaScriptValue::Unknown => false,
        };
        let reached: Vec<&SinkType> = types
            .iter()
            .filter(|sink| next.sinks.has_one_of(&self.sinks.one(sink)))
            .filter(|sink| !(is_safe_java_script && **sink == SinkType::JavaScript))
            .collect();
        if reached.is_empty() {
            return;
        }
        let states = self.ignored_pairs.as_ref().map(|_| {
            let mut before = live.clone();
            before.node = number;
            before.calls = calls.cloned();
            (before.key(false), next.key(false))
        });
        for source in next.sources.iter() {
            for sink in &reached {
                let name = name_bit(sink);
                if self
                    .ignored_pairs
                    .as_ref()
                    .is_some_and(|pairs| pairs.ignores(source, name, next.ignored.as_deref()))
                    || !self.config.allow_issue_kind_in_file(
                        &IssueKind::TaintedData(Box::new((*sink).clone())),
                        self.interner.lookup(&pos.file_path.0),
                    )
                {
                    continue;
                }
                next.sinks.remove(&self.sinks.one(sink));
                expansion.issues.push(Issue::new(
                    IssueKind::TaintedData(Box::new((*sink).clone())),
                    format!(
                        "Data from {} found its way to {} using path {}",
                        SOURCE_TYPES[source].get_error_message(),
                        sink.get_error_message(),
                        self.trace(live.state, Some((&edge.path.kind, edge.to)))
                    ),
                    *pos,
                    &None,
                ));
                if let Some((before, after)) = states {
                    expansion.reports.push((before, after, source, name));
                }
            }
        }
    }

    /// Queries only: reports the path of the state if it looks for this node.
    fn report_target(&self, number: u32, live: &Live, expansion: &mut Expansion<'g>) {
        let Some((kind, target)) = self.targets.get(&number) else {
            return;
        };
        let count = live.sinks.custom().iter().filter(|known| *known == kind);
        let count = count.count();
        if count == 0 {
            return;
        }
        let issue = Issue::new(
            IssueKind::TaintedData(Box::new(SinkType::Custom(target.clone()))),
            format!(
                "Data found its way to {} using path {}",
                target,
                self.trace(live.state, None)
            ),
            self.node_of(live.state, live.node)
                .unwrap()
                .get_pos()
                .unwrap(),
            &None,
        );
        expansion.issues.extend(std::iter::repeat_n(issue, count));
    }

    /// The path from its source to a state, and then one more step if there is one.
    fn trace(&self, state: u32, last: Option<(&PathKind, u32)>) -> String {
        let root_dir = &self.config.root_dir;
        let mut steps = vec![];
        let mut state = state;
        while let Some(record) = self.records.get(state as usize) {
            steps.push((record.step, self.node_of(state, record.node)));
            state = record.parent;
        }
        let mut trace = String::new();
        let last = last.map(|(step, number)| (Some(step), self.graph.node(number)));
        for (step, node) in steps.into_iter().rev().chain(last) {
            let node = node.unwrap();
            match step {
                None => {}
                Some(PathKind::RemoveDictKey(_)) => trace += " ----> ",
                Some(step) => trace += &format!(" --{step}--> "),
            }
            trace += &node.id.to_trace_label(self.interner, root_dir);
            if let Some(pos) = node.get_pos() {
                trace += &format!(
                    " ({}:{}:{})",
                    pos.file_path.get_relative_path(self.interner, root_dir),
                    pos.start_line,
                    pos.start_column
                );
            }
        }
        trace
    }

    /// Adds the states of the expansions that are new, in their order: of two states with one
    /// key, the first one stays.
    fn add_new_states(
        &mut self,
        mut expansions: Vec<Expansion<'g>>,
        visited: &mut Visited,
        next: &mut Vec<Vec<Live>>,
    ) {
        #[cfg(any(test, debug_assertions))]
        for expansion in &expansions {
            for (key, position) in expansion.keys.iter().flatten() {
                let (live, edge) = &expansion.states[*position as usize];
                visited.check(*key, &self.describe(live, Some(edge)));
            }
        }

        // Each shard of the visited set takes its own keys, on one thread, in order.
        let keys: Vec<Vec<Vec<(Key, u32)>>> = expansions
            .iter_mut()
            .map(|e| std::mem::take(&mut e.keys))
            .collect();
        let shards = visited.shards.iter_mut().enumerate().collect();
        let keys = &keys;
        let accepted: Vec<Vec<Vec<u32>>> = self.workers.map(shards, |_, (index, shard)| {
            keys.iter()
                .map(|keys| {
                    let keys = keys.get(index).map_or(&[][..], Vec::as_slice);
                    keys.iter()
                        .filter(|(key, _)| shard.insert(*key))
                        .map(|(_, position)| *position)
                        .collect()
                })
                .collect()
        });

        // Then each expansion keeps its new states, and gives them the next numbers.
        let first = self.records.len();
        let mut total = first;
        let mut tasks = vec![];
        for (index, expansion) in expansions.into_iter().enumerate() {
            let count: usize = accepted.iter().map(|shard| shard[index].len()).sum();
            tasks.push((expansion.states, total));
            total += count;
        }
        assert!(total < NONE as usize, "too many states");
        let accepted = &accepted;
        let new = self.workers.map(tasks, |index, (states, first)| {
            let mut is_new = vec![false; states.len()];
            for shard in accepted {
                for position in &shard[index] {
                    is_new[*position as usize] = true;
                }
            }
            let mut lives = vec![];
            let mut records = vec![];
            for ((mut live, edge), is_new) in states.into_iter().zip(is_new) {
                if !is_new {
                    continue;
                }
                let state = (first + lives.len()) as u32;
                records.push(Record {
                    parent: live.state,
                    node: live.node,
                    last_step: live.last_step,
                    step: Some(&edge.path.kind),
                });
                live.state = state;
                if edge.is_in_state {
                    live.last_step = state;
                }
                lives.push(live);
            }
            (lives, records)
        });
        for (lives, records) in new {
            self.records.extend(records);
            if !lives.is_empty() {
                next.push(lives);
            }
        }
    }

    /// The lines with the most new states.
    fn log_top_lines(&self, frontier: &[Vec<Live>]) {
        let mut lines: FxHashMap<(FilePath, u32), usize> = FxHashMap::default();
        for live in frontier.iter().flatten() {
            if let Some(pos) = self.graph.node(live.node).and_then(DataFlowNode::get_pos) {
                *lines.entry((pos.file_path, pos.start_line)).or_default() += 1;
            }
        }
        let mut lines: Vec<_> = lines.into_iter().filter(|line| line.1 > 10_000).collect();
        lines.sort_by_key(|line| std::cmp::Reverse(line.1));
        for ((file, line), count) in lines.into_iter().take(5) {
            info!(
                "   - {count} in {}:{line}",
                file.get_relative_path(self.interner, &self.config.root_dir),
            );
        }
    }

    /// Debug builds and tests only: all that the key of a state must tell apart. `last` is a step
    /// that the records do not have yet.
    #[cfg(any(test, debug_assertions))]
    fn describe(&self, live: &Live, last: Option<&Edge>) -> String {
        let steps: Vec<_> = last
            .into_iter()
            .filter(|edge| edge.is_in_state)
            .map(|edge| &edge.path.kind)
            .chain(self.steps_before(live.last_step))
            .map(PathKind::to_unique_string)
            .collect();
        format!(
            "{} {steps:?} {:x} {:x} {:?} {:?} {:?} {:?}",
            live.node,
            live.sinks.names(),
            live.sources.set(),
            live.calls.as_ref().map(|calls| {
                let mut calls: Vec<_> = calls.entries.iter().map(|(call, _)| *call).collect();
                calls.dedup();
                calls
            }),
            live.java_script,
            live.receivers.as_ref().map(|receivers| &receivers.bindings),
            live.ignored,
        )
    }
}

fn custom_sinks(graph: &SearchGraph) -> FxHashSet<String> {
    let mut names = FxHashSet::default();
    let mut add = |sinks: &[SinkType]| {
        for sink in sinks {
            if let SinkType::Custom(name) = sink {
                names.insert(name.clone());
            }
        }
    };
    for edge in graph.all_edges().filter(|edge| edge.changes_taints) {
        add(&edge.path.added_taints);
        add(&edge.path.removed_taints);
    }
    for sink in graph.all_sinks() {
        if let DataFlowNodeKind::TaintSink { types, .. } = &sink.kind {
            add(types);
        }
    }
    for (_, source) in &graph.sources {
        if let DataFlowNodeKind::DataSource { target_id, .. } = &source.kind {
            names.insert(target_id.clone());
        }
    }
    names
}

/// The nodes whose id is the name of a custom sink kind, with the number of the kind.
fn named_nodes(
    graph: &SearchGraph,
    sinks: &Sinks,
    interner: &Interner,
) -> FxHashMap<u32, (u32, String)> {
    let mut nodes = FxHashMap::default();
    let mut add = |number: u32, id: &DataFlowNodeId| {
        let id = id.to_string(interner);
        if let Ok(kind) = sinks.custom.binary_search(&id) {
            nodes.insert(number, (kind as u32, id));
        }
    };
    for (number, node) in graph.all_nodes().iter().enumerate() {
        let Some(node) = node else { continue };
        let number = number as u32;
        add(number, &node.id);
        // The node without the call has a number also if the program has no vertex for it.
        if graph.general(number) != number {
            add(graph.general(number), &node.id.unspecialize().0);
        }
    }
    for (number, source) in &graph.sources {
        add(*number, &source.id);
    }
    nodes
}

/// The pairs of `security_analysis.ignore_sink_files`, one bit each. A finding is reported if at
/// least one path, under the rules of the search, from a source of that kind to that sink
/// passes no file of the pair. The search keeps the first path that reaches a state, so the
/// pairs whose files a path has passed are part of its state: otherwise a path through such a
/// file that arrives first would hide the finding of a path that does not pass one.
struct IgnoredPairs {
    /// The source kind and the name of the sink kind of each pair, one bit for each.
    pairs: Vec<(u8, u32)>,
    /// The bits of the pairs whose sink kind an edge can add to a path again.
    addable: Vec<u64>,
    /// The bits of the pairs that name a file, for each file that has some.
    file_bits: FxHashMap<FilePath, Vec<u64>>,
    /// The nodes in those files, one bit for each node.
    nodes: Vec<u64>,
}

impl IgnoredPairs {
    fn new(
        config: &Config,
        graph: &SearchGraph,
        interner: &Interner,
        workers: &Workers,
    ) -> Option<Self> {
        let mut pairs: Vec<_> = config
            .security_config
            .ignore_sink_files()
            .iter()
            .filter_map(|(pair, patterns)| {
                let (source, sink) = pair.split_once(" -> ")?;
                Some((source, sink, patterns))
            })
            .collect();
        if pairs.is_empty() {
            return None;
        }
        pairs.sort_by_key(|(source, sink, _)| (*source, *sink));

        let words = pairs.len().div_ceil(64);
        let mut file_bits: FxHashMap<FilePath, Vec<u64>> = FxHashMap::default();
        for file in super::search_graph::files(graph, workers) {
            let path = interner.lookup(&file.0);
            for (bit, (_, _, patterns)) in pairs.iter().enumerate() {
                if patterns.iter().any(|pattern| pattern.matches(path)) {
                    file_bits.entry(file).or_insert_with(|| vec![0; words])[bit / 64] |=
                        1 << (bit % 64);
                }
            }
        }

        let pairs: Vec<(u8, u32)> = pairs
            .into_iter()
            .map(|(source, sink, _)| {
                let source = SOURCE_TYPES
                    .iter()
                    .position(|known| known.to_string() == source)
                    .map_or(0, |index| 1 << index);
                (source, named(sink))
            })
            .collect();
        let added = graph
            .added_sinks()
            .fold(0, |names, sink| names | name_bit(sink));
        let mut addable = vec![0; words];
        for (bit, (_, sink)) in pairs.iter().enumerate() {
            if sink & added != 0 {
                addable[bit / 64] |= 1 << (bit % 64);
            }
        }
        let nodes = workers.map(
            graph.all_nodes().chunks(64 * 1024).collect(),
            |_, nodes: &[Option<&DataFlowNode>]| {
                let mut words = vec![0u64; nodes.len().div_ceil(64)];
                for (index, node) in nodes.iter().enumerate() {
                    if let Some(pos) = node.and_then(DataFlowNode::get_pos)
                        && file_bits.contains_key(&pos.file_path)
                    {
                        words[index / 64] |= 1 << (index % 64);
                    }
                }
                words
            },
        );
        Some(Self {
            pairs,
            addable,
            file_bits,
            nodes: nodes.into_iter().flatten().collect(),
        })
    }

    fn has_file_bits(&self, node: u32) -> bool {
        self.nodes[node as usize / 64] & 1 << (node % 64) != 0
    }

    /// Whether the path passed a file of the pair `source -> sink`.
    fn ignores(&self, source: usize, sink: u32, bits: Option<&Vec<u64>>) -> bool {
        let Some(bits) = bits else {
            return false;
        };
        self.pairs.iter().enumerate().any(|(bit, pair)| {
            pair.0 & 1 << source != 0
                && pair.1 & sink != 0
                && bits
                    .get(bit / 64)
                    .is_some_and(|word| word & (1 << (bit % 64)) != 0)
        })
    }

    /// Drops the bits that can no longer change a finding: those of a pair whose sink kind the
    /// path does not carry and that no edge can add again. States that differ only there merge.
    fn relevant(&self, sinks: u32, mut bits: Vec<u64>) -> Option<Vec<u64>> {
        for (bit, (_, sink)) in self.pairs.iter().enumerate() {
            let (word, mask) = (bit / 64, 1u64 << (bit % 64));
            if word < bits.len() && self.addable[word] & mask == 0 && sinks & sink == 0 {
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

// The rules for the next step of a path. Each one gets the steps so far that are not passive,
// the last one first.

fn should_ignore_superglobal_fetch<'a>(
    path: &PathKind,
    previous: impl Iterator<Item = &'a PathKind>,
) -> bool {
    let PathKind::ArrayFetch(ArrayDataKind::ArrayValue, key) = path else {
        return false;
    };
    let mut depth = 0i32;
    for step in previous {
        match step {
            PathKind::ArrayFetch(ArrayDataKind::ArrayValue, _)
            | PathKind::UnknownArrayFetch(ArrayDataKind::ArrayValue) => depth += 1,
            PathKind::ArrayAssignment(ArrayDataKind::ArrayValue, _)
            | PathKind::UnknownArrayAssignment(ArrayDataKind::ArrayValue) => depth -= 1,
            PathKind::Serialize | PathKind::Encode(ValueEncoding::HtmlSafeJson) => {
                return false;
            }
            PathKind::Superglobal(name) => {
                return match name.as_str() {
                    "_SERVER" if depth == 0 => !is_request_server_key(key),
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

fn has_recent_assignment<'a>(previous: impl Iterator<Item = &'a PathKind>) -> bool {
    let mut nesting = 0;

    for filtered_path in previous {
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
            PathKind::Serialize | PathKind::Encode(ValueEncoding::HtmlSafeJson) => {
                return false;
            }
            _ => (),
        }
    }

    false
}

fn has_unmatched_property_assignment<'a>(
    symbol: &StrId,
    previous: impl Iterator<Item = &'a PathKind>,
) -> bool {
    let mut nesting = 0;

    for filtered_path in previous {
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
            PathKind::Serialize | PathKind::Encode(ValueEncoding::HtmlSafeJson) => {
                return false;
            }
            _ => (),
        }
    }

    true
}

pub(super) fn should_ignore_array_fetch<'a>(
    path_type: &PathKind,
    match_type: &ArrayDataKind,
    mut previous: impl Iterator<Item = &'a PathKind>,
) -> bool {
    if matches!(
        path_type,
        PathKind::ArrayFetch(inner, _) | PathKind::UnknownArrayFetch(inner)
            if inner == match_type
    ) {
        let mut fetch_nesting = 0;

        for previous_path_type in previous.by_ref() {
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
                PathKind::Serialize | PathKind::Encode(ValueEncoding::HtmlSafeJson) => {
                    return false;
                }
                _ => {}
            }
        }
    }

    if let PathKind::RemoveDictKey(key_name) = path_type
        && match_type == &ArrayDataKind::ArrayValue
        && let Some(PathKind::ArrayAssignment(ArrayDataKind::ArrayValue, assigned_name)) =
            previous.next()
        && assigned_name == key_name
    {
        return true;
    }

    false
}

pub(super) fn should_ignore_property_fetch<'a>(
    path_type: &PathKind,
    previous: impl Iterator<Item = &'a PathKind>,
) -> bool {
    // arraykey-fetch requires a matching arraykey-assignment at the same level
    // otherwise the tainting is not valid
    if let PathKind::PropertyFetch(_, _) = path_type {
        let mut fetch_nesting = 0;

        for previous_path_type in previous {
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
mod tests {
    use super::*;
    use crate::dataflow::program_analyzer::{find_connections, find_tainted_data};
    use crate::dataflow::reference_search;
    use hakana_code_info::code_location::HPos;
    use hakana_code_info::data_flow::graph::{DataFlowGraph, GraphKind, WholeProgramKind};
    use hakana_code_info::data_flow::path::method_receiver_bindings;
    use hakana_code_info::data_flow::program_graph::ProgramGraph;
    use hakana_code_info::data_flow::stable_order::id_key;
    use hakana_code_info::data_flow::uri_prefix;
    use hakana_code_info::method_identifier::MethodIdentifier;

    /// The findings of a search from these sources, in this order, over the graph of one
    /// function. The reference search must have the same ones.
    fn search(
        sources: &[DataFlowNode],
        graph: &DataFlowGraph,
        config: &Config,
        interner: &Interner,
        match_sinks: bool,
        prune: bool,
        threads: u8,
    ) -> Vec<Issue> {
        let program = ProgramGraph::from(graph.clone());
        let workers = Workers::new(threads);
        let numbered = SearchGraph::new(&program, prune, interner, &workers);
        let order: Vec<_> = sources
            .iter()
            .map(|source| {
                let same = |known: &&(u32, &DataFlowNode)| known.1.id == source.id;
                *numbered.sources.iter().find(same).unwrap()
            })
            .collect();
        let functions = uri_prefix::resolve(&program.uri_prefix_returns);
        let search = |leave_out_far_states: bool| {
            let functions = functions.clone();
            let mut search = Search::new(
                &numbered,
                functions,
                config,
                interner,
                &workers,
                match_sinks,
            );
            search.leave_out_far_states = leave_out_far_states;
            search.run(&order)
        };
        let issues = search(true);
        assert_eq!(issues, search(false), "a state was left out too early");
        let expected = reference_search::run(sources, graph, config, interner, match_sinks, prune);
        assert_eq!(issues, expected, "not the findings of the reference search");
        issues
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
    fn one_state_with_two_keys_stops_a_debug_build() {
        let mut visited = Visited::new();
        visited.check(Key(1, 1), "a");
        let stopped = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            visited.check(Key(1, 2), "a");
        }));
        assert!(stopped.is_err());
    }

    #[test]
    fn two_states_with_one_key_stop_a_debug_build() {
        let mut visited = Visited::new();
        visited.check(Key(1, 1), "a");
        visited.check(Key(1, 1), "a");
        visited.check(Key(1, 2), "b");
        let stopped = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            visited.check(Key(1, 1), "b");
        }));
        assert!(stopped.is_err());
    }

    #[test]
    fn array_fetches_distinguish_keys_values_and_nested_collections() {
        let key_fetch = PathKind::UnknownArrayFetch(ArrayDataKind::ArrayKey);
        let value_fetch = PathKind::UnknownArrayFetch(ArrayDataKind::ArrayValue);
        let key_assignment = PathKind::UnknownArrayAssignment(ArrayDataKind::ArrayKey);
        let value_assignment = PathKind::UnknownArrayAssignment(ArrayDataKind::ArrayValue);
        let ignored = |fetch: &PathKind, previous: &[PathKind]| {
            let previous = || previous.iter().rev();
            should_ignore_array_fetch(fetch, &ArrayDataKind::ArrayKey, previous())
                || should_ignore_array_fetch(fetch, &ArrayDataKind::ArrayValue, previous())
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
        let compatible =
            |path: &[&PathKind]| method_receiver_bindings(path.iter().copied()).is_some();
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
        assert!(!compatible(&[
            &item_to_wrapped,
            &wrapped_to_visit,
            &shape_return
        ]));
        assert!(compatible(&[
            &item_to_wrapped,
            &wrapped_to_visit,
            &text_return
        ]));
        assert!(compatible(&[
            &item_to_wrapped,
            &wrapped_to_visit,
            &text_return,
            &shape_return
        ]));
        // The receivers are part of the state of a path only when they constrain it.
        let after = |path: &[&PathKind]| {
            path.iter()
                .fold(None, |known: Option<Arc<Receivers>>, step| {
                    let PathKind::MethodReturn(receiver) = step else {
                        unreachable!()
                    };
                    Receivers::after(known.as_ref(), receiver).unwrap()
                })
        };
        assert!(after(&[&item_to_wrapped]).is_some());
        assert!(after(&[&text_return, &shape_return]).is_none());
        let any = method_return(visit, Some(wrapped), vec![base, text, shape]);
        assert!(after(&[&any]).is_none());
    }

    fn findings(graph: &DataFlowGraph, interner: &Interner, prune: bool) -> Vec<String> {
        let config = Config::new("project".into(), FxHashSet::default());
        let sources: Vec<_> = graph.sources.values().cloned().collect();
        let issues = search(&sources, graph, &config, interner, true, prune, 1);
        for threads in [2, 4] {
            let parallel = search(&sources, graph, &config, interner, true, prune, threads);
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
        let program = ProgramGraph::from(graph.clone());
        let numbered = SearchGraph::new(&program, true, &interner, &Workers::new(1));
        let reaches_sink = |id: &DataFlowNodeId| {
            let source = numbered.sources.iter().find(|(_, node)| node.id == *id);
            let is_it = |node: &Option<&DataFlowNode>| node.is_some_and(|node| node.id == *id);
            let position = || numbered.all_nodes().iter().position(is_it).unwrap();
            let number = source.map_or_else(position, |(number, _)| *number as usize);
            numbered.reaches_sink(number as u32)
        };
        let distance = |id: &DataFlowNodeId| {
            let is_it = |edge: &&Edge| numbered.node(edge.to).unwrap().id == *id;
            numbered.all_edges().find(is_it).map(|edge| edge.distance)
        };
        assert_eq!(distance(&data), Some(1));
        assert_eq!(distance(&sink), Some(0));
        assert!(reaches_sink(&source));
        assert!(reaches_sink(&sink));
        assert!(!reaches_sink(&dead));
        let pruned = findings(&graph, &interner, true);
        assert_eq!(pruned.len(), 1);
        assert_eq!(pruned, findings(&graph, &interner, false));
    }

    #[test]
    fn source_transforms_preserve_other_sources_and_prior_sanitization() {
        let live = with_state(|search, mut live| {
            live.sources =
                SourceList::new([SourceType::UriRequestHeader, SourceType::SystemSecret].iter());
            live.sinks = search
                .sinks
                .set(&[SinkType::Sql, SinkType::Logging, SinkType::Output]);
            let path = DataFlowPath {
                kind: PathKind::Default,
                added_taints: vec![],
                removed_taints: vec![],
                source_transforms: vec![(
                    SourceType::UriRequestHeader,
                    SourceType::NonUriRequestHeader,
                )],
            };
            search.change_taints(&path, &mut live);
            assert_eq!(
                live.sinks,
                search
                    .sinks
                    .set(&[SinkType::Sql, SinkType::Logging, SinkType::Output])
            );
            live
        });
        assert_eq!(
            live.sources,
            SourceList::new([SourceType::NonUriRequestHeader, SourceType::SystemSecret].iter())
        );
    }

    /// Calls `test` with a search over a graph with one source, and with the state of the source.
    fn with_state<T>(test: impl FnOnce(&Search, Live) -> T) -> T {
        let mut interner = Interner::default();
        let pos = position(&mut interner);
        let mut graph = DataFlowGraph::new(GraphKind::WholeProgram(WholeProgramKind::Taint));
        add_source(&mut graph, "source", vec![SourceType::UserData], pos);
        let program = ProgramGraph::from(graph);
        let workers = Workers::new(1);
        let graph = SearchGraph::new(&program, false, &interner, &workers);
        let config = Config::new("project".into(), FxHashSet::default());
        let functions = FxHashSet::default();
        let mut search = Search::new(&graph, functions, &config, &interner, &workers, true);
        let (number, source) = graph.sources[0];
        let live = search.source_state(number, source);
        test(&search, live)
    }

    #[test]
    fn source_kinds_with_the_same_sink_policy_have_distinct_visit_keys() {
        with_state(|_, live| {
            let of = |source: SourceType| Live {
                sources: SourceList::new([source].iter()),
                ..live.clone()
            };
            let (email, pii) = (of(SourceType::UserEmail), of(SourceType::UserPII));
            assert_eq!(email.sinks, pii.sinks);
            assert_ne!(email.key(true), pii.key(true));
        });
    }

    fn check_worker_equivalence(
        sources: Vec<DataFlowNode>,
        graph: &DataFlowGraph,
        config: &Config,
        interner: &Interner,
        match_sinks: bool,
    ) -> Vec<Issue> {
        let run = |threads| {
            search(
                &sources,
                graph,
                config,
                interner,
                match_sinks,
                match_sinks,
                threads,
            )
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
        // Cross several parallel tasks: equivalent origins must merge globally, but every direct
        // source-to-sink witness must still report.
        let count = 16 * TASK_NODES + 2;
        for i in 0..count {
            let node = DataFlowNode {
                id: DataFlowNodeId::String(format!("request-{i}")),
                kind: DataFlowNodeKind::TaintSource {
                    pos: Some(pos),
                    types: vec![SourceType::UriRequestHeader],
                },
            };
            sources.push(node.clone());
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
            sources.push(node.clone());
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
    ) -> DataFlowNode {
        let node = DataFlowNode {
            id: DataFlowNodeId::String(name.into()),
            kind: DataFlowNodeKind::TaintSource {
                pos: Some(pos),
                types: kinds,
            },
        };
        graph.add_node(node.clone());
        node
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
    ) -> (DataFlowGraph, Vec<DataFlowNode>) {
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
        sources: &[DataFlowNode],
        graph: &DataFlowGraph,
        config: &Config,
        interner: &Interner,
    ) -> Vec<Vec<Issue>> {
        let mut all = vec![];
        for order in orders(sources) {
            for threads in [1, 4] {
                let issues = search(&order, graph, config, interner, true, true, threads);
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
        sources: &[DataFlowNode],
        graph: &DataFlowGraph,
        config: &Config,
        interner: &Interner,
    ) -> std::collections::BTreeSet<String> {
        struct Path {
            node: DataFlowNode,
            sources: Vec<SourceType>,
            sinks: Vec<SinkType>,
            files: Vec<FilePath>,
        }
        let mut findings = std::collections::BTreeSet::new();
        let mut paths: Vec<_> = sources
            .iter()
            .map(|node| {
                let DataFlowNodeKind::TaintSource { types, .. } = &node.kind else {
                    unreachable!()
                };
                Path {
                    node: node.clone(),
                    sources: types.clone(),
                    sinks: types.iter().flat_map(get_sinks_for_sources).collect(),
                    files: vec![node.get_pos().unwrap().file_path],
                }
            })
            .collect();
        while let Some(path) = paths.pop() {
            let Some(edges) = graph.forward_edges.get(&path.node.id) else {
                continue;
            };
            for (to, edge_paths) in edges {
                for edge in edge_paths {
                    let mut sinks = path.sinks.clone();
                    let mut sources = path.sources.clone();
                    if let [(from, to)] = &edge.source_transforms[..] {
                        assert_eq!(sources, std::slice::from_ref(from));
                        sources = vec![to.clone()];
                        // The two kinds of these tests have the same sinks.
                        assert_eq!(get_sinks_for_sources(from), get_sinks_for_sources(to));
                    }
                    sinks.extend(edge.added_taints.clone());
                    sinks.retain(|sink| !edge.removed_taints.contains(sink));
                    let node = graph.get_node(to).unwrap().clone();
                    let mut files = path.files.clone();
                    files.push(node.get_pos().unwrap().file_path);
                    if let DataFlowNodeKind::TaintSink { types, pos } = &node.kind {
                        for sink in types {
                            let is_ignored = |source: &SourceType| {
                                config
                                    .security_config
                                    .ignore_sink_files()
                                    .get(&format!("{source} -> {sink}"))
                                    .is_some_and(|patterns| {
                                        files.iter().any(|file| {
                                            let file = interner.lookup(&file.0);
                                            patterns.iter().any(|pattern| pattern.matches(file))
                                        })
                                    })
                            };
                            if !sinks.contains(sink) {
                                continue;
                            }
                            for source in sources.iter().filter(|source| !is_ignored(source)) {
                                findings.insert(format!(
                                    "{}:{} Data from {} found its way to {}",
                                    pos.start_offset,
                                    pos.file_path.0.0,
                                    source.get_error_message(),
                                    sink.get_error_message()
                                ));
                                sinks.retain(|carried| carried != sink);
                            }
                        }
                    }
                    paths.push(Path {
                        node,
                        sources,
                        sinks,
                        files,
                    });
                }
            }
        }
        findings
    }

    /// The findings of each order equal those of every path, each reported once.
    fn assert_union_of_all_paths(
        sources: &[DataFlowNode],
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
            let program = ProgramGraph::from(graph);
            let workers = Workers::new(1);
            let graph = SearchGraph::new(&program, false, &interner, &workers);
            let pairs = IgnoredPairs::new(&config, &graph, &interner, &workers).unwrap();
            let carried = name_bit(&SinkType::Sql) | name_bit(&SinkType::HtmlTag);
            assert_eq!(pairs.relevant(carried, vec![1]), Some(vec![1]));
            let lost = name_bit(&SinkType::HtmlTag);
            assert_eq!(pairs.relevant(lost, vec![1]).is_none(), !addable);
        }
    }

    #[test]
    fn a_program_can_name_any_number_of_custom_sinks() {
        let mut interner = Interner::default();
        let pos = position(&mut interner);
        let mut graph = DataFlowGraph::new(GraphKind::WholeProgram(WholeProgramKind::Taint));
        let header = vec![SourceType::UriRequestHeader];
        let source = add_source(&mut graph, "source", header, pos);
        for index in 0..200 {
            let kind = || SinkType::Custom(format!("Kind{index}"));
            let middle = DataFlowNodeId::String(format!("middle {index}"));
            let middle = vertex(&mut graph, middle, pos);
            graph.add_path(&source.id, &middle, PathKind::Default, vec![kind()], vec![]);
            let sink = add_sink(&mut graph, &format!("sink {index}"), kind(), pos);
            graph.add_path(&middle, &sink, PathKind::Default, vec![], vec![]);
            let cleaned = add_sink(&mut graph, &format!("cleaned {index}"), kind(), pos);
            graph.add_path(&middle, &cleaned, PathKind::Default, vec![], vec![kind()]);
        }
        let issues = findings(&graph, &interner, true);
        assert_eq!(issues.len(), 200);
        assert!(!issues.iter().any(|issue| issue.contains("cleaned")));
    }

    #[test]
    fn states_that_differ_only_in_their_custom_kinds_are_one_state() {
        let mut interner = Interner::default();
        let pos = position(&mut interner);
        let mut graph = DataFlowGraph::new(GraphKind::WholeProgram(WholeProgramKind::Taint));
        let header = vec![SourceType::UriRequestHeader];
        let source = add_source(&mut graph, "source", header, pos);
        let middle = vertex(&mut graph, DataFlowNodeId::String("middle".into()), pos);
        let kind = |name: &str| SinkType::Custom(name.to_string());
        for name in ["A", "B"] {
            graph.add_path(
                &source.id,
                &middle,
                PathKind::Default,
                vec![kind(name)],
                vec![],
            );
            let sink = add_sink(&mut graph, name, kind(name), pos);
            graph.add_path(&middle, &sink, PathKind::Default, vec![], vec![]);
        }
        // The first path to `middle` wins, so the search finds only one of the two.
        assert_eq!(findings(&graph, &interner, true).len(), 1);
    }

    #[test]
    fn two_kinds_of_a_source_that_become_one_report_two_times() {
        let mut interner = Interner::default();
        let pos = position(&mut interner);
        let mut graph = DataFlowGraph::new(GraphKind::WholeProgram(WholeProgramKind::Taint));
        let kinds = vec![
            SourceType::UriRequestHeader,
            SourceType::NonUriRequestHeader,
        ];
        let source = add_source(&mut graph, "source", kinds, pos);
        let sink = add_sink(&mut graph, "sink", SinkType::Sql, pos);
        graph.add_path_with_source_transforms(
            &source.id,
            &sink,
            PathKind::Default,
            vec![],
            vec![],
            vec![(
                SourceType::UriRequestHeader,
                SourceType::NonUriRequestHeader,
            )],
        );
        let issues = findings(&graph, &interner, true);
        assert_eq!(issues.len(), 2);
        assert_eq!(issues[0], issues[1]);
    }

    #[test]
    #[should_panic(expected = "nothing found for the end of an edge")]
    fn an_edge_to_a_node_that_no_function_has_stops_the_search() {
        let mut interner = Interner::default();
        let pos = position(&mut interner);
        let mut graph = DataFlowGraph::new(GraphKind::WholeProgram(WholeProgramKind::Taint));
        let header = vec![SourceType::UriRequestHeader];
        let source = add_source(&mut graph, "source", header, pos);
        let nowhere = DataFlowNodeId::String("nowhere".into());
        let sink = add_sink(&mut graph, "sink", SinkType::Sql, pos);
        graph.add_path(&source.id, &nowhere, PathKind::Default, vec![], vec![]);
        graph.add_path(&nowhere, &sink, PathKind::Default, vec![], vec![]);
        findings(&graph, &interner, true);
    }

    #[test]
    fn no_set_of_ignored_pairs_has_the_key_of_no_pairs() {
        with_state(|_, live| {
            let with = |bits: Option<Vec<u64>>| {
                Live {
                    ignored: bits.map(Arc::new),
                    ..live.clone()
                }
                .key(true)
            };
            // The last one gives a product of zero in a hash that multiplies its words.
            for bits in [vec![0], vec![1], vec![0, 1], vec![0xe703_7ed1_a0b4_28db]] {
                assert_ne!(with(None), with(Some(bits)));
            }
        });
    }

    #[test]
    fn equal_sets_of_ignored_pairs_have_equal_bits() {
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
            sources.push(node.clone());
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
        let issues = find_tainted_data(&ProgramGraph::from(graph), &config, &interner, 1);
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].pos, pos);
        assert_eq!(
            issues[0].kind,
            IssueKind::TaintedData(Box::new(SinkType::Sql))
        );
    }

    /// Sources in a fixed order, with nodes that meet at the same key on both sides of the
    /// borders of three tasks. With `swap`, each pair arrives in the other order.
    fn order_test_graph(swap: bool) -> (Interner, DataFlowGraph, Vec<DataFlowNode>) {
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
        let pinned_border = TASK_NODES;
        let border_4 = 4 * TASK_NODES;
        let border_16 = 16 * TASK_NODES;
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
            sources.push(node.clone());
            graph.add_node(node);
        }
        (interner, graph, sources)
    }

    #[test]
    fn the_first_path_to_a_state_wins_whatever_the_number_of_workers() {
        for swap in [false, true] {
            let (interner, graph, sources) = order_test_graph(swap);
            for max_depth in [30, 31] {
                let mut config = Config::new("project".into(), FxHashSet::default());
                config.security_config.max_depth = max_depth;
                let issues = search(&sources, &graph, &config, &interner, true, true, 1);
                for threads in [4, 16] {
                    let parallel =
                        search(&sources, &graph, &config, &interner, true, true, threads);
                    assert_eq!(issues, parallel, "swap {swap}, {threads} workers");
                }
                let is_found = |label: &str| {
                    let text = format!(" using path {label} (");
                    issues
                        .iter()
                        .filter(|issue| issue.description.contains(&text))
                        .count()
                };
                let (first, second) = if swap { ("b", "a") } else { ("a", "b") };
                for pair in ["plain", "field", "call"] {
                    assert_eq!(is_found(&format!("{pair}-{first}")), 1, "{pair}");
                    assert_eq!(is_found(&format!("{pair}-{second}")), 0, "{pair}");
                }
                // Other states at the same node: another call, another source kind.
                assert_eq!(is_found("call-other"), 1);
                assert_eq!(is_found("kind-header"), 1);
                // Another field, and an encoded value: no finding.
                assert_eq!(is_found("field-other"), 0);
                assert_eq!(is_found("json-encoded"), 0);
                assert_eq!(is_found("json-plain"), 1);
                // A chain of as many edges as the depth is found, a longer one is not.
                assert_eq!(is_found("chain30"), 1);
                assert_eq!(is_found("chain31"), usize::from(max_depth >= 31));
            }
        }
    }

    #[test]
    fn a_trace_has_each_step_with_its_label_kind_and_position() {
        let mut interner = Interner::default();
        let mut graph = DataFlowGraph::new(GraphKind::WholeProgram(WholeProgramKind::Taint));
        let pos = in_file(&mut interner, "a.hack");
        let source = add_source(
            &mut graph,
            "source",
            vec![SourceType::UriRequestHeader],
            pos,
        );
        let steps = [
            (
                "b",
                "assigned",
                PathKind::UnknownArrayAssignment(ArrayDataKind::ArrayValue),
            ),
            ("c", "removed", PathKind::RemoveDictKey("key".into())),
            (
                "d",
                "fetched",
                PathKind::UnknownArrayFetch(ArrayDataKind::ArrayValue),
            ),
        ];
        let mut previous = source.id.clone();
        for (file, name, kind) in steps {
            let pos = in_file(&mut interner, &format!("{file}.hack"));
            let next = vertex(&mut graph, DataFlowNodeId::String(name.into()), pos);
            graph.add_path(&previous, &next, kind, vec![], vec![]);
            previous = next;
        }
        let sink = add_sink(&mut graph, "sink", SinkType::Sql, pos);
        graph.add_path(&previous, &sink, PathKind::Serialize, vec![], vec![]);
        let issues = findings(&graph, &interner, true);
        assert_eq!(
            issues,
            [
                "Data from a URL query string found its way to a SQL query using path \
                source (a.hack:1:1) --array-assignment--> assigned (b.hack:1:1) \
                ----> removed (c.hack:1:1) --array-fetch--> fetched (d.hack:1:1) \
                --serialize--> sink (a.hack:1:1)"
            ]
        );
    }

    #[test]
    fn a_query_does_not_follow_an_edge_that_removes_its_target() {
        let mut interner = Interner::default();
        let pos = position(&mut interner);
        let mut graph = DataFlowGraph::new(GraphKind::WholeProgram(WholeProgramKind::Query));
        let target = vertex(&mut graph, DataFlowNodeId::String("target".into()), pos);
        vertex(&mut graph, DataFlowNodeId::String("other".into()), pos);
        let removed = |name: &str| vec![SinkType::Custom(name.to_string())];
        for (name, removed) in [
            ("open", vec![]),
            ("removes-target", removed("target")),
            ("removes-other", removed("other")),
        ] {
            let source = DataFlowNode {
                id: DataFlowNodeId::String(name.into()),
                kind: DataFlowNodeKind::DataSource {
                    pos,
                    target_id: "target".to_string(),
                },
            };
            graph.add_node(source.clone());
            let middle = DataFlowNodeId::String(format!("{name}-middle"));
            let middle = vertex(&mut graph, middle, pos);
            graph.add_path(&source.id, &middle, PathKind::Default, vec![], removed);
            graph.add_path(&middle, &target, PathKind::Default, vec![], vec![]);
        }
        let config = Config::new("project".into(), FxHashSet::default());
        let issues = find_connections(&ProgramGraph::from(graph), &config, &interner, 1);
        let mut paths: Vec<_> = issues
            .iter()
            .map(|issue| issue.description.split(" using path ").nth(1).unwrap())
            .map(|path| path.split(' ').next().unwrap())
            .collect();
        paths.sort_unstable();
        assert_eq!(paths, ["open", "removes-other"]);
    }

    #[test]
    fn a_query_reports_once_for_each_time_that_its_path_got_the_target() {
        let mut interner = Interner::default();
        let pos = position(&mut interner);
        let mut graph = DataFlowGraph::new(GraphKind::WholeProgram(WholeProgramKind::Query));
        let source = DataFlowNode {
            id: DataFlowNodeId::String("source".into()),
            kind: DataFlowNodeKind::DataSource {
                pos,
                target_id: "target".to_string(),
            },
        };
        graph.add_node(source.clone());
        let middle = vertex(&mut graph, DataFlowNodeId::String("middle".into()), pos);
        let target = vertex(&mut graph, DataFlowNodeId::String("target".into()), pos);
        let again = vec![SinkType::Custom("target".to_string())];
        graph.add_path(&source.id, &middle, PathKind::Default, again, vec![]);
        graph.add_path(&middle, &target, PathKind::Default, vec![], vec![]);
        let config = Config::new("project".into(), FxHashSet::default());
        let issues = find_connections(&ProgramGraph::from(graph), &config, &interner, 1);
        assert_eq!(issues.len(), 2);
        assert_eq!(issues[0], issues[1]);
    }

    #[test]
    fn a_source_keeps_its_position_when_a_vertex_has_its_id() {
        let mut interner = Interner::default();
        let mut graph = DataFlowGraph::new(GraphKind::WholeProgram(WholeProgramKind::Taint));
        let source_pos = in_file(&mut interner, "ignored.hack");
        let other_pos = in_file(&mut interner, "other.hack");
        let source = add_source(
            &mut graph,
            "source",
            vec![SourceType::UriRequestHeader],
            source_pos,
        );
        vertex(&mut graph, source.id.clone(), other_pos);
        let sink = add_sink(&mut graph, "sink", SinkType::Sql, other_pos);
        graph.add_path(&source.id, &sink, PathKind::Default, vec![], vec![]);
        let issues = findings(&graph, &interner, true);
        assert_eq!(issues.len(), 1);
        assert!(issues[0].contains("using path source (ignored.hack:1:1)"));
    }

    #[test]
    fn the_files_have_that_of_a_source_when_no_other_node_is_in_it() {
        let mut interner = Interner::default();
        let mut graph = DataFlowGraph::new(GraphKind::WholeProgram(WholeProgramKind::Taint));
        let source_pos = in_file(&mut interner, "reviewed.hack");
        let other_pos = in_file(&mut interner, "other.hack");
        let source = add_source(
            &mut graph,
            "source",
            vec![SourceType::UriRequestHeader],
            source_pos,
        );
        vertex(&mut graph, source.id.clone(), other_pos);
        let sink = add_sink(&mut graph, "sink", SinkType::Sql, other_pos);
        graph.add_path(&source.id, &sink, PathKind::Default, vec![], vec![]);
        let program = ProgramGraph::from(graph);
        let graph = SearchGraph::new(&program, true, &interner, &Workers::new(1));
        let files = super::super::search_graph::files(&graph, &Workers::new(1));
        assert!(files.contains(&source_pos.file_path));
        assert!(files.contains(&other_pos.file_path));
    }

    /// The shortest way to the sink goes into a function at a call, and out of it at the same
    /// call. Each of these two changes of the node is free, so the search needs as many steps as
    /// there are edges.
    #[test]
    fn a_state_is_left_out_only_if_it_is_too_far_from_each_sink() {
        let mut interner = Interner::default();
        let pos = position(&mut interner);
        let call = HPos {
            start_offset: 7,
            ..pos
        };
        let function = FunctionLikeIdentifier::Function(interner.intern("f".into()));
        let mut graph = DataFlowGraph::new(GraphKind::WholeProgram(WholeProgramKind::Taint));
        let header = vec![SourceType::UriRequestHeader];
        let source = add_source(&mut graph, "source", header, pos).id;
        let mut add = |node: DataFlowNode| {
            graph.add_node(node.clone());
            node.id
        };
        let argument_at_call = add(DataFlowNode::get_for_method_argument(
            &function,
            0,
            Some(pos),
            Some(call),
        ));
        let argument = add(DataFlowNode::get_for_method_argument(
            &function,
            0,
            Some(pos),
            None,
        ));
        let result_at_call = add(DataFlowNode::get_for_method_return(
            &function,
            Some(pos),
            Some(call),
        ));
        let result = add(DataFlowNode::get_for_method_return(
            &function,
            Some(pos),
            None,
        ));
        let sink = add_sink(&mut graph, "sink", SinkType::Sql, pos);
        for (from, to) in [
            (&source, &argument_at_call),
            (&argument, &result),
            (&result_at_call, &sink),
        ] {
            graph.add_path(from, to, PathKind::Default, vec![], vec![]);
        }
        let mut config = Config::new("project".into(), FxHashSet::default());
        let program = ProgramGraph::from(graph);
        for (max_depth, count) in [(2, 0), (3, 1), (4, 1), (255, 1)] {
            config.security_config.max_depth = max_depth;
            let issues = find_tainted_data(&program, &config, &interner, 1);
            assert_eq!(issues.len(), count, "{max_depth} steps");
        }
    }

    /// The distances have 8 bits, and a search has at most 255 steps. A chain of 255 edges needs all
    /// of them, and each one of its steps. One more edge is too many, and nothing may wrap there.
    #[test]
    fn a_chain_is_found_up_to_the_largest_number_of_steps() {
        for edges in [254, 255, 256] {
            let mut interner = Interner::default();
            let pos = position(&mut interner);
            let mut graph = taint_graph();
            let header = vec![SourceType::UriRequestHeader];
            let source = add_source(&mut graph, "source", header, pos);
            let mut last = source.id.clone();
            for step in 1..edges {
                let next = vertex(&mut graph, DataFlowNodeId::String(format!("v{step}")), pos);
                edge(&mut graph, &last, &next);
                last = next;
            }
            let sink = add_sink(&mut graph, "sink", SinkType::Sql, pos);
            edge(&mut graph, &last, &sink);
            let mut config = Config::new("project".into(), FxHashSet::default());
            for max_depth in [253, 254, 255] {
                config.security_config.max_depth = max_depth;
                // These compare with the reference search.
                for (prune, threads) in [(true, 1), (true, 3), (false, 1)] {
                    let sources = [source.clone()];
                    let issues = search(&sources, &graph, &config, &interner, true, prune, threads);
                    let count = usize::from(edges <= u32::from(max_depth));
                    assert_eq!(issues.len(), count, "{edges} edges, {max_depth} steps");
                    let steps = issues
                        .iter()
                        .map(|issue| issue.description.matches("-->").count());
                    assert!(steps.into_iter().all(|steps| steps == edges as usize));
                }
                let issues =
                    find_tainted_data(&ProgramGraph::from(graph.clone()), &config, &interner, 3);
                assert_eq!(issues, expected_findings(&graph, &config, &interner));
            }
        }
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
        let issues = find_connections(&ProgramGraph::from(graph), &config, &interner, 1);
        assert_eq!(issues.len(), 41);
        assert!(issues.is_sorted_by_key(|issue| (issue.pos, issue.description.clone())));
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
                    let issues = find_tainted_data(&program, &config, &interner, threads);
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

    /// One sink that 9,001 nodes reach: more than two tasks of the backward search. Each of them
    /// has a source, and one more source has no way to a sink.
    #[test]
    fn a_backward_search_of_many_tasks_keeps_each_node_that_reaches_a_sink() {
        let mut interner = Interner::default();
        let pos = position(&mut interner);
        let mut graph = taint_graph();
        let sink = sink_of(&mut graph, "sink", vec![SinkType::Sql], pos);
        for index in 0..9001 {
            let source = DataFlowNodeId::String(format!("source {index}"));
            let source = header_source(&mut graph, source, pos);
            let middle = DataFlowNodeId::String(format!("middle {index}"));
            let middle = vertex(&mut graph, middle, pos);
            edge(&mut graph, &source, &middle);
            edge(&mut graph, &middle, &sink);
        }
        let lost = header_source(&mut graph, DataFlowNodeId::String("lost".into()), pos);
        let end = vertex(&mut graph, DataFlowNodeId::String("end".into()), pos);
        edge(&mut graph, &lost, &end);
        let program = ProgramGraph::from(graph);
        let numbered = SearchGraph::new(&program, true, &interner, &Workers::new(4));
        let numbers = 0..numbered.all_nodes().len() as u32;
        let reaching = numbers.filter(|number| numbered.reaches_sink(*number));
        assert_eq!(reaching.count(), 2 * 9001 + 1);
        let config = Config::new("project".into(), FxHashSet::default());
        for threads in [1, 3] {
            let issues = find_tainted_data(&program, &config, &interner, threads);
            assert_eq!(issues.len(), 9001);
        }
    }

    /// The finding of each source kind of a source, also of a kind that is there again.
    #[test]
    fn a_source_reports_each_of_its_kinds_whatever_their_number() {
        for count in [1, 8, 9, 40] {
            let mut interner = Interner::default();
            let pos = position(&mut interner);
            let mut graph = taint_graph();
            let kinds = vec![SourceType::UriRequestHeader; count];
            let source = add_source(&mut graph, "source", kinds, pos);
            let middle = vertex(&mut graph, DataFlowNodeId::String("middle".into()), pos);
            let sink = sink_of(&mut graph, "sink", vec![SinkType::Sql], pos);
            edge(&mut graph, &source.id, &middle);
            edge(&mut graph, &middle, &sink);
            assert_eq!(findings(&graph, &interner, true).len(), count);
        }
    }

    /// A query can have a source as its target, and a source with the id of a node at a call.
    #[test]
    fn a_query_finds_a_target_that_is_a_source() {
        let mut interner = Interner::default();
        let pos = position(&mut interner);
        let mut graph = DataFlowGraph::new(GraphKind::WholeProgram(WholeProgramKind::Query));
        let source = DataFlowNode {
            id: DataFlowNodeId::String("target".into()),
            kind: DataFlowNodeKind::DataSource {
                pos,
                target_id: "target".to_string(),
            },
        };
        graph.add_node(source.clone());
        let end = vertex(&mut graph, DataFlowNodeId::String("end".into()), pos);
        edge(&mut graph, &source.id, &end);
        let config = Config::new("project".into(), FxHashSet::default());
        let issues = search(&[source], &graph, &config, &interner, false, false, 1);
        assert_eq!(issues.len(), 1);
    }

    /// Two paths to `middle` get the target another number of times. They are one state, so the
    /// first path counts: a query reports one time for each time that it got the target.
    #[test]
    fn a_query_reports_as_often_as_the_first_path_to_a_state_got_the_target() {
        for (first, second) in [(1, 3), (3, 1)] {
            let mut interner = Interner::default();
            let pos = position(&mut interner);
            let mut graph = DataFlowGraph::new(GraphKind::WholeProgram(WholeProgramKind::Query));
            let source = DataFlowNode {
                id: DataFlowNodeId::String("source".into()),
                kind: DataFlowNodeKind::DataSource {
                    pos,
                    target_id: "target".to_string(),
                },
            };
            graph.add_node(source.clone());
            let middle = vertex(&mut graph, DataFlowNodeId::String("middle".into()), pos);
            let end = vertex(&mut graph, DataFlowNodeId::String("target".into()), pos);
            for (name, count) in [("a", first), ("b", second)] {
                let way = vertex(&mut graph, DataFlowNodeId::String(name.into()), pos);
                let again = vec![SinkType::Custom("target".into()); count - 1];
                graph.add_path(&source.id, &way, PathKind::Default, again, vec![]);
                edge(&mut graph, &way, &middle);
            }
            edge(&mut graph, &middle, &end);
            let config = Config::new("project".into(), FxHashSet::default());
            let issues = search(&[source], &graph, &config, &interner, false, false, 1);
            assert_eq!(issues.len(), first);
        }
    }

    /// The findings of the reference search on the graph of a whole program, in the order of an
    /// output.
    fn expected_findings(
        graph: &DataFlowGraph,
        config: &Config,
        interner: &Interner,
    ) -> Vec<Issue> {
        let mut sources: Vec<_> = graph.sources.values().collect();
        sources.sort_by_cached_key(|source| id_key(&source.id, interner));
        let sources: Vec<_> = sources.into_iter().cloned().collect();
        let mut issues = reference_search::run(&sources, graph, config, interner, true, true);
        issues.sort_by_key(|issue| {
            let file = interner.lookup(&issue.pos.file_path.0);
            (file, issue.pos, issue.description.clone())
        });
        issues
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
            let expected = expected_findings(&merged, &config, &interner);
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
                    let issues = find_tainted_data(&program, &config, &interner, threads);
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
