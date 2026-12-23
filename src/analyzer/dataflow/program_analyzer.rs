use super::search_graph::SearchGraph;
use super::taint_search::Search;
use super::workers::Workers;
use crate::config::Config;
use hakana_code_info::data_flow::node::DataFlowNodeKind;
use hakana_code_info::data_flow::program_graph::ProgramGraph;
use hakana_code_info::data_flow::uri_prefix;
use hakana_code_info::issue::Issue;
use hakana_str::Interner;
use log::{Level, debug, info, log_enabled};
use std::time::Instant;

pub fn find_tainted_data(
    program: &ProgramGraph,
    config: &Config,
    interner: &Interner,
    threads: u8,
) -> Vec<Issue> {
    info!("Security analysis: detecting paths");
    find_paths(program, config, interner, threads, true, true)
}

pub fn find_connections(
    program: &ProgramGraph,
    config: &Config,
    interner: &Interner,
    threads: u8,
) -> Vec<Issue> {
    find_paths(program, config, interner, threads, false, false)
}

/// `prune` leaves out the nodes that reach no sink. This is a backward search that does not look
/// at the context of a path: the forward search still checks every field, sanitizer and call
/// context, so pruning cannot create an invalid witness.
fn find_paths(
    program: &ProgramGraph,
    config: &Config,
    interner: &Interner,
    threads: u8,
    match_sinks: bool,
    prune: bool,
) -> Vec<Issue> {
    let workers = Workers::new(threads);
    // WebAssembly has no clock.
    let start = log_enabled!(Level::Debug).then(Instant::now);
    let graph = SearchGraph::new(program, prune, interner, &workers);
    let mut sources = graph.sources.clone();
    if !match_sinks {
        sources.retain(|(_, node)| matches!(node.kind, DataFlowNodeKind::DataSource { .. }));
    }
    if let Some(start) = start {
        debug!("The graph of the search took {:.2?}", start.elapsed());
    }
    info!(" - initial sources count: {}", sources.len());
    info!(" - initial sinks count:   {}", graph.all_sinks().count());

    let uri_prefix_functions = uri_prefix::resolve(&program.uri_prefix_returns);
    let search = || {
        let functions = uri_prefix_functions.clone();
        Search::new(&graph, functions, config, interner, &workers, match_sinks)
    };
    let mut issues = search().run(&sources);
    #[cfg(any(test, debug_assertions))]
    {
        let mut all_states = search();
        all_states.leave_out_far_states = false;
        let expected = all_states.run(&sources);
        assert_eq!(issues, expected, "the search left out a state that reports");
        info!(
            " - the search of all states has the same {} findings",
            expected.len()
        );
    }

    // Keep independent source findings at the same sink stable in reports and snapshots.
    issues.sort_by(|a, b| {
        let file = |issue: &Issue| interner.lookup(&issue.pos.file_path.0);
        file(a)
            .cmp(file(b))
            .then_with(|| a.pos.cmp(&b.pos))
            .then_with(|| a.description.cmp(&b.description))
    });
    issues
}
