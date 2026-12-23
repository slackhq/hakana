pub mod program_analyzer;
#[cfg(test)]
mod reference_search;
mod search_graph;
mod taint_search;
pub(crate) mod unused_variable_analyzer;
mod workers;
