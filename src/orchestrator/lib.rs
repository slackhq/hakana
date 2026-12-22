pub(crate) mod populator;

use analyzer::analyze_files;
use diff::{CachedAnalysis, mark_safe_symbols_from_diff};

#[cfg(test)]
mod invalidation_tests;
use file::{FileStatus, VirtualFileSystem};
use hakana_aast_helper::{Bump, get_aast_for_path_and_contents};
use hakana_analyzer::config::Config;
use hakana_analyzer::dataflow::program_analyzer::{find_connections, find_tainted_data};
use hakana_code_info::analysis_result::AnalysisResult;
use hakana_code_info::code_location::{FilePath, HPos};
use hakana_code_info::codebase_info::CodebaseInfo;
use hakana_code_info::data_flow::graph::{GraphKind, WholeProgramKind};
use hakana_code_info::file_info::ParserError;
use hakana_code_info::issue::{Issue, IssueKind};
use hakana_code_info::symbol_references::SymbolReferences;
use hakana_parser::aast;
use hakana_parser::aast::ScouredComments;
use hakana_str::{Interner, StrId};
use indicatif::ProgressBar;
use log::{debug, info};
use populator::populate_codebase;
use rust_embed::RustEmbed;
use rustc_hash::{FxHashMap, FxHashSet};
use scanner::{ScanFilesResult, scan_files};

#[cfg(feature = "memory-profile")]
mod memory_profile;
use std::fs;
use std::io::{self, Write};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use unused_symbols::find_unused_definitions;

mod analyzer;
mod ast_differ;
mod cache;
mod cst_edits;
mod diff;
pub mod file;
mod optional_parameter_fixer;
mod promoted_property_fixer;
mod read_ahead;
pub mod scanner;
mod unused_call_results;
mod unused_symbols;
pub mod wasm;

#[derive(RustEmbed)]
#[folder = "$CARGO_MANIFEST_DIR/../../third-party/hhvm/hphp/hack/hhi"]
#[prefix = "hhi_embedded_"]
#[include = "*.hhi"]
#[include = "*.php"]
#[include = "*.hack"]
struct HhiAsset;

#[derive(RustEmbed)]
#[folder = "$CARGO_MANIFEST_DIR/../../third-party/hhvm/hphp/hsl/src"]
#[prefix = "hsl_embedded_"]
#[include = "*.hhi"]
#[include = "*.php"]
#[include = "*.hack"]
struct HslAsset;

#[derive(Clone, Debug)]
pub struct SuccessfulScanData {
    pub codebase: CodebaseInfo,
    pub interner: Interner,
    pub file_system: VirtualFileSystem,
    pub resolved_names: FxHashMap<FilePath, FxHashMap<u32, StrId>>,
}

impl Default for SuccessfulScanData {
    fn default() -> Self {
        SuccessfulScanData {
            codebase: CodebaseInfo::new(),
            interner: Interner::default(),
            file_system: VirtualFileSystem::default(),
            resolved_names: FxHashMap::default(),
        }
    }
}

pub struct AnalysisProgress {
    pub files_scanned: Arc<AtomicU32>,
    pub total_files_to_scan: Arc<AtomicU32>,
    pub files_analyzed: Arc<AtomicU32>,
    pub total_files_to_analyze: Arc<AtomicU32>,
}

pub fn scan_and_analyze<F: FnOnce()>(
    stubs_dirs: Vec<String>,
    filter: Option<String>,
    ignored_paths: Option<FxHashSet<String>>,
    config: Arc<Config>,
    cache_dir: Option<&String>,
    threads: u8,
    show_progress: bool,
    header: &str,
    interner: Arc<Interner>,
    previous_scan_data: Option<SuccessfulScanData>,
    previous_analysis_result: Option<AnalysisResult>,
    language_server_changes: Option<FxHashMap<String, FileStatus>>,
    chaos_monkey: F,
) -> io::Result<(AnalysisResult, SuccessfulScanData)> {
    scan_and_analyze_with_progress(
        stubs_dirs,
        filter,
        ignored_paths,
        config,
        cache_dir,
        threads,
        show_progress,
        header,
        interner,
        previous_scan_data,
        previous_analysis_result,
        language_server_changes,
        chaos_monkey,
        None,
    )
}

pub fn scan_and_analyze_with_progress<F: FnOnce()>(
    stubs_dirs: Vec<String>,
    filter: Option<String>,
    ignored_paths: Option<FxHashSet<String>>,
    config: Arc<Config>,
    cache_dir: Option<&String>,
    threads: u8,
    show_progress: bool,
    header: &str,
    interner: Arc<Interner>,
    previous_scan_data: Option<SuccessfulScanData>,
    previous_analysis_result: Option<AnalysisResult>,
    language_server_changes: Option<FxHashMap<String, FileStatus>>,
    chaos_monkey: F,
    analysis_progress: Option<AnalysisProgress>,
) -> io::Result<(AnalysisResult, SuccessfulScanData)> {
    #[cfg(feature = "memory-profile")]
    let memory_profile = memory_profile::MemoryProfile::from_env()?;

    // A run with a filter or ignored paths analyzes part of the codebase. Its references
    // and issues must not replace those of a full analysis in the cache, and its manifest
    // must not mark the files it did not analyze as up to date, so it uses no cache.
    let cache_dir = cache_dir.filter(|_| analyzes_all_files(&filter, &ignored_paths));

    let mut all_scanned_dirs = stubs_dirs.clone();
    all_scanned_dirs.push(config.root_dir.clone());

    let file_discovery_and_scanning_now = Instant::now();

    let files_scanned = analysis_progress.as_ref().map(|p| p.files_scanned.clone());
    let total_files_to_scan = analysis_progress
        .as_ref()
        .map(|p| p.total_files_to_scan.clone());
    let files_analyzed = analysis_progress.as_ref().map(|p| p.files_analyzed.clone());

    info!("Scanning files");

    // One run at a time reads and writes the cache. The lock is released when this
    // function returns.
    let cache_lock = cache_dir.and_then(|cache_dir| cache::lock(cache_dir));
    let cache_dir = cache_dir
        .filter(|_| cache_lock.is_some())
        .filter(|cache_dir| cache::start_update(cache_dir));

    let ScanFilesResult {
        mut codebase,
        mut interner,
        resolved_names,
        codebase_diff,
        file_system,
        mut files_to_analyze,
        invalid_files,
        changed_files,
        force_full_analysis,
        cache_is_valid,
    } = scan_files(
        &all_scanned_dirs,
        cache_dir,
        &config,
        threads,
        show_progress,
        header,
        &interner,
        previous_scan_data,
        language_server_changes,
        files_scanned,
        total_files_to_scan,
    )?;

    let file_discovery_and_scanning_elapsed = file_discovery_and_scanning_now.elapsed();

    debug!(
        "File discovery & scanning took {:.2?}",
        file_discovery_and_scanning_elapsed
    );

    if let Some(cache_dir) = cache_dir {
        let timestamp_path = format!("{}/buildinfo", cache_dir);
        let mut timestamp_file = fs::File::create(timestamp_path).unwrap();
        write!(
            timestamp_file,
            "{}",
            scanner::get_combined_build_checksum(header, &config)
        )
        .unwrap();

        let aast_manifest_path = format!("{}/manifest", cache_dir);
        fs::File::create(&aast_manifest_path)
            .unwrap()
            .write_all(&bincode::serialize(&file_system).unwrap())
            .unwrap_or_else(|_| panic!("Could not write aast manifest {}", &aast_manifest_path));
    }

    let mut cached_analysis = if config.ast_diff && !force_full_analysis {
        mark_safe_symbols_from_diff(
            codebase_diff,
            &codebase,
            &mut interner,
            invalid_files,
            changed_files,
            &mut files_to_analyze,
            &get_issues_path(cache_dir).filter(|_| cache_is_valid),
            &get_references_path(cache_dir).filter(|_| cache_is_valid),
            previous_analysis_result,
            config.max_changes_allowed,
        )
    } else {
        CachedAnalysis::default()
    };

    info!("Calculating symbol inheritance");

    #[cfg(feature = "memory-profile")]
    if let Some(profile) = &memory_profile {
        profile.write(
            "before-populate",
            memory_profile::Roots {
                codebase: &codebase,
                interner: &interner,
                resolved_names: &resolved_names,
                file_system: &file_system,
                symbol_references: &cached_analysis.symbol_references,
            },
        )?;
    }

    let populating_now = Instant::now();

    populate_codebase(
        &mut codebase,
        &interner,
        &mut cached_analysis.symbol_references,
        cached_analysis.safe_symbols,
        cached_analysis.safe_symbol_members,
        &config,
    );

    for hook in &config.hooks {
        hook.after_populate(&codebase, &interner, &config);
    }

    let populating_elapsed = populating_now.elapsed();

    debug!("Populating codebase took {:.2?}", populating_elapsed);

    #[cfg(feature = "memory-profile")]
    if let Some(profile) = &memory_profile {
        profile.write(
            "after-populate",
            memory_profile::Roots {
                codebase: &codebase,
                interner: &interner,
                resolved_names: &resolved_names,
                file_system: &file_system,
                symbol_references: &cached_analysis.symbol_references,
            },
        )?;
    }

    // Check for duplicate definitions and skip analysis if found
    if codebase.has_duplicates() {
        info!("ERROR: Duplicate definitions found in codebase. Skipping analysis.");

        let duplicate_issues = emit_duplicate_definition_issues(&codebase, &interner);

        let (analysis_result, arc_scan_data) = get_analysis_ready(
            &config,
            codebase,
            interner,
            file_system,
            resolved_names,
            cached_analysis.symbol_references,
            cached_analysis.existing_issues,
            cached_analysis.definition_locations,
        );

        // Add duplicate issues to the result
        {
            let mut result = analysis_result.lock().unwrap();
            for (file_path, issues) in duplicate_issues {
                result
                    .emitted_issues
                    .entry(file_path)
                    .or_default()
                    .extend(issues);
            }
            result.has_invalid_hack_files = true;
        }

        let scan_data = Arc::try_unwrap(arc_scan_data).unwrap();
        let analysis_result = Arc::try_unwrap(analysis_result)
            .unwrap()
            .into_inner()
            .unwrap();
        return Ok((analysis_result, scan_data));
    }

    let (analysis_result, arc_scan_data) = get_analysis_ready(
        &config,
        codebase,
        interner,
        file_system,
        resolved_names,
        cached_analysis.symbol_references,
        cached_analysis.existing_issues,
        cached_analysis.definition_locations,
    );

    info!("Analyzing {} files", files_to_analyze.len());
    if let Some(total_files_to_analyze) = analysis_progress
        .as_ref()
        .map(|p| p.total_files_to_analyze.clone())
    {
        total_files_to_analyze.store(files_to_analyze.len() as u32, Ordering::Relaxed);
    }

    let mut pure_file_analysis_time = Duration::default();

    chaos_monkey();

    let analysis_filter = filter.clone();
    analyze_files(
        files_to_analyze,
        arc_scan_data.clone(),
        config.clone(),
        &analysis_result,
        filter,
        &ignored_paths,
        threads,
        show_progress,
        &mut pure_file_analysis_time,
        files_analyzed,
    )?;

    debug!(
        "File analysis took {:.2?} (excluding re-parsing)",
        pure_file_analysis_time
    );

    // Take ownership instead of cloning — the merged AnalysisResult can be very
    // large, and a clone would keep two copies alive for the rest of this function.
    let mut analysis_result = Arc::try_unwrap(analysis_result)
        .unwrap()
        .into_inner()
        .unwrap();

    analysis_result.time_in_analysis = pure_file_analysis_time;

    // The cache is marked complete only after all of it is written. A file that changed
    // during the analysis was not analyzed, but the manifest has the hash that the scan
    // saw, so the cache stays incomplete for it too. A failed write only costs the next
    // run its cache: this run's result stands.
    if let Some(cache_dir) = cache_dir {
        let written = cache_analysis_data(Some(cache_dir), &analysis_result).and_then(|()| {
            if analysis_result.changed_during_analysis_files.is_empty() {
                cache::finish_update(cache_dir)
            } else {
                Ok(())
            }
        });
        if let Err(error) = written {
            eprintln!(
                "Cannot write the cache in {cache_dir} ({error}), so the next run does not use it"
            );
        }
    }

    let mut scan_data = Arc::try_unwrap(arc_scan_data).unwrap();

    // The alias expansions the analysis remembered have done their job. They
    // would only take up room in a process that keeps the codebase around.
    for type_definition in scan_data.codebase.type_definitions.values_mut() {
        type_definition.expansions = Default::default();
    }

    add_invalid_files(&scan_data, &mut analysis_result);

    if config.find_unused_definitions {
        find_unused_definitions(
            &mut analysis_result,
            &config,
            &mut scan_data.codebase,
            &scan_data.interner,
            &ignored_paths,
            analysis_filter.as_deref(),
            &mut scan_data.file_system,
        );
    }

    if let GraphKind::WholeProgram(whole_program_kind) = config.graph_kind {
        let issues = match whole_program_kind {
            WholeProgramKind::Taint => find_tainted_data(
                &analysis_result.program_dataflow_graph,
                &config,
                &scan_data.interner,
                threads,
            ),
            WholeProgramKind::Query => find_connections(
                &analysis_result.program_dataflow_graph,
                &config,
                &scan_data.interner,
                threads,
            ),
        };

        for issue in issues {
            analysis_result
                .emitted_issues
                .entry(issue.pos.file_path)
                .or_default()
                .push(issue);
        }
    }

    Ok((analysis_result, scan_data))
}

/// Checks the codebase for duplicate definitions and emits issues for them.
/// Returns a map of file paths to issues for each duplicate definition found.
fn emit_duplicate_definition_issues(
    codebase: &CodebaseInfo,
    interner: &Interner,
) -> FxHashMap<FilePath, Vec<Issue>> {
    let mut issues: FxHashMap<FilePath, Vec<Issue>> = FxHashMap::default();

    // Check for duplicate classlike definitions
    for (name, file_paths) in &codebase.classlike_infos_defs {
        if file_paths.len() > 1 {
            let name_str = interner.lookup(name);
            for file_path in file_paths {
                let other_files: Vec<&str> = file_paths
                    .iter()
                    .filter(|fp| *fp != file_path)
                    .map(|fp| interner.lookup(&fp.0))
                    .collect();
                let message = format!(
                    "Class/interface/trait/enum `{}` is also defined in: {}",
                    name_str,
                    other_files.join(", ")
                );
                issues.entry(*file_path).or_default().push(Issue::new(
                    IssueKind::DuplicateClassDefinition,
                    message,
                    HPos {
                        file_path: *file_path,
                        start_offset: 0,
                        end_offset: 0,
                        start_line: 1,
                        end_line: 1,
                        start_column: 1,
                        end_column: 1,
                    },
                    &None,
                ));
            }
        }
    }

    // Check for duplicate function definitions
    for (key, file_paths) in &codebase.functionlike_infos_defs {
        if file_paths.len() > 1 {
            let name_str = interner.lookup(&key.0);
            for file_path in file_paths {
                let other_files: Vec<&str> = file_paths
                    .iter()
                    .filter(|fp| *fp != file_path)
                    .map(|fp| interner.lookup(&fp.0))
                    .collect();
                let message = format!(
                    "Function `{}` is also defined in: {}",
                    name_str,
                    other_files.join(", ")
                );
                issues.entry(*file_path).or_default().push(Issue::new(
                    IssueKind::DuplicateFunctionDefinition,
                    message,
                    HPos {
                        file_path: *file_path,
                        start_offset: 0,
                        end_offset: 0,
                        start_line: 1,
                        end_line: 1,
                        start_column: 1,
                        end_column: 1,
                    },
                    &None,
                ));
            }
        }
    }

    // Check for duplicate type definitions
    for (name, file_paths) in &codebase.type_definitions_defs {
        if file_paths.len() > 1 {
            let name_str = interner.lookup(name);
            for file_path in file_paths {
                let other_files: Vec<&str> = file_paths
                    .iter()
                    .filter(|fp| *fp != file_path)
                    .map(|fp| interner.lookup(&fp.0))
                    .collect();
                let message = format!(
                    "Type definition `{}` is also defined in: {}",
                    name_str,
                    other_files.join(", ")
                );
                issues.entry(*file_path).or_default().push(Issue::new(
                    IssueKind::DuplicateTypeDefinition,
                    message,
                    HPos {
                        file_path: *file_path,
                        start_offset: 0,
                        end_offset: 0,
                        start_line: 1,
                        end_line: 1,
                        start_column: 1,
                        end_column: 1,
                    },
                    &None,
                ));
            }
        }
    }

    // Check for duplicate constant definitions
    for (name, file_paths) in &codebase.constant_infos_defs {
        if file_paths.len() > 1 {
            let name_str = interner.lookup(name);
            for file_path in file_paths {
                let other_files: Vec<&str> = file_paths
                    .iter()
                    .filter(|fp| *fp != file_path)
                    .map(|fp| interner.lookup(&fp.0))
                    .collect();
                let message = format!(
                    "Constant `{}` is also defined in: {}",
                    name_str,
                    other_files.join(", ")
                );
                issues.entry(*file_path).or_default().push(Issue::new(
                    IssueKind::DuplicateConstantDefinition,
                    message,
                    HPos {
                        file_path: *file_path,
                        start_offset: 0,
                        end_offset: 0,
                        start_line: 1,
                        end_line: 1,
                        start_column: 1,
                        end_column: 1,
                    },
                    &None,
                ));
            }
        }
    }

    issues
}

fn get_analysis_ready(
    config: &Arc<Config>,
    codebase: CodebaseInfo,
    interner: Interner,
    file_system: VirtualFileSystem,
    resolved_names: FxHashMap<FilePath, FxHashMap<u32, StrId>>,
    symbol_references: SymbolReferences,
    existing_issues: FxHashMap<FilePath, Vec<Issue>>,
    definition_locations: FxHashMap<FilePath, FxHashMap<(u32, u32), (StrId, StrId)>>,
) -> (Arc<Mutex<AnalysisResult>>, Arc<SuccessfulScanData>) {
    let mut analysis_result = AnalysisResult::new(config.graph_kind, symbol_references);

    // Kept issues count as if they were emitted again: `find_unused_definitions` skips
    // its checks when the counts have a NonExistentClass or NonExistentFunction issue.
    for issue in existing_issues.values().flatten() {
        *analysis_result
            .issue_counts
            .entry(issue.kind.clone())
            .or_insert(0) += 1;
    }
    analysis_result.emitted_issues = existing_issues;
    analysis_result.definition_locations = definition_locations;

    let analysis_result = Arc::new(Mutex::new(analysis_result));

    let scan_data = SuccessfulScanData {
        codebase,
        interner,
        file_system,
        resolved_names,
    };

    let arc_scan_data = Arc::new(scan_data);
    (analysis_result, arc_scan_data)
}

fn cache_analysis_data(
    cache_dir: Option<&String>,
    analysis_result: &AnalysisResult,
) -> Result<(), io::Error> {
    if let Some(references_path) = get_references_path(cache_dir) {
        let mut symbols_file = fs::File::create(references_path).unwrap();
        let serialized_symbol_references =
            bincode::serialize(&analysis_result.symbol_references).unwrap();
        symbols_file.write_all(&serialized_symbol_references)?;
    }
    if let Some(issues_path) = get_issues_path(cache_dir) {
        let mut issues_file = fs::File::create(issues_path).unwrap();
        let serialized_issues = bincode::serialize(&analysis_result.emitted_issues).unwrap();
        issues_file.write_all(&serialized_issues)?;
    };
    Ok(())
}

fn get_issues_path(cache_dir: Option<&String>) -> Option<String> {
    cache_dir.map(|cache_dir| format!("{}/issues", cache_dir))
}

fn get_references_path(cache_dir: Option<&String>) -> Option<String> {
    cache_dir.map(|cache_dir| format!("{}/references", cache_dir))
}

/// False for a run with a filter or ignored paths, which analyzes part of the codebase.
/// Such a run must not use the cache, and it cannot make the checks that need references
/// from every file (unused definitions, unused parameters and return values).
pub fn analyzes_all_files(
    filter: &Option<String>,
    ignored_paths: &Option<FxHashSet<String>>,
) -> bool {
    filter.is_none() && ignored_paths.as_ref().is_none_or(|paths| paths.is_empty())
}

/// Reads a file into `arena`: from disk, or from the HSL/HHI definitions built
/// into the binary.
pub fn get_file_contents<'a>(arena: &'a Bump, file_path_str: &str) -> Result<&'a str, ParserError> {
    if file_path_str.starts_with("hsl_embedded_") {
        let asset = HslAsset::get(file_path_str)
            .unwrap_or_else(|| panic!("Could not read HSL file {}", file_path_str));
        let contents = std::str::from_utf8(&asset.data)
            .unwrap_or_else(|_| panic!("Could not convert HSL file {}", file_path_str));
        return Ok(arena.alloc_str(contents));
    }

    if file_path_str.starts_with("hhi_embedded_") {
        let asset = HhiAsset::get(file_path_str)
            .unwrap_or_else(|| panic!("Could not read HHI file {}", file_path_str));
        let contents = std::str::from_utf8(&asset.data)
            .unwrap_or_else(|_| panic!("Could not convert HHI file {}", file_path_str));
        return Ok(arena.alloc_str(contents));
    }

    // Read straight into the arena rather than into a `String` that then has to
    // be kept alongside it.
    let mut file = fs::File::open(file_path_str).map_err(|_| ParserError::CannotReadFile)?;
    let len = file
        .metadata()
        .map_err(|_| ParserError::CannotReadFile)?
        .len() as usize;
    let buffer = arena.alloc_slice_fill_copy(len, 0u8);
    let mut filled = 0;
    while filled < len {
        match std::io::Read::read(&mut file, &mut buffer[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return Err(ParserError::CannotReadFile),
        }
    }
    std::str::from_utf8(&buffer[..filled]).map_err(|_| ParserError::CannotReadFile)
}

/// A file read and parsed by [`get_aast_for_path`]. Everything borrowed lives
/// in the arena passed to it.
pub struct ParsedFile<'a> {
    pub program: aast::Program<'a>,
    pub comments: ScouredComments,
    /// The file's line table: positions in the tree are byte ranges.
    pub lines: hakana_aast_helper::LineIndex,
    pub file_contents: &'a str,
    pub parser_errors: Vec<ParserError>,
    /// The file has a syntax error: `program` only declares what could be
    /// salvaged, without function bodies, so there is nothing to analyse.
    pub has_syntax_error: bool,
}

/// Reads and parses a file.
pub fn get_aast_for_path<'a>(
    arena: &'a Bump,
    file_path: FilePath,
    file_path_str: &str,
) -> Result<ParsedFile<'a>, ParserError> {
    let file_contents = get_file_contents(arena, file_path_str)?;
    get_aast_for_path_and_read_contents(arena, file_path, file_path_str, file_contents)
}

/// Parses a file already read.
pub(crate) fn get_aast_for_path_and_read_contents<'a>(
    arena: &'a Bump,
    file_path: FilePath,
    file_path_str: &str,
    file_contents: &'a str,
) -> Result<ParsedFile<'a>, ParserError> {
    let parsed = get_aast_for_path_and_contents(arena, file_path, file_path_str, file_contents)?;
    Ok(ParsedFile {
        program: parsed.program,
        comments: parsed.comments,
        lines: parsed.lines,
        file_contents,
        parser_errors: parsed.parser_errors,
        has_syntax_error: parsed.has_syntax_error,
    })
}

fn update_progressbar(percentage: u64, bar: Option<Arc<ProgressBar>>) {
    if let Some(bar) = bar {
        bar.set_position(percentage);
    }
}

fn add_invalid_files(scan_data: &SuccessfulScanData, analysis_result: &mut AnalysisResult) {
    for (file_path, file_info) in &scan_data.codebase.files {
        for parser_error in &file_info.parser_errors {
            // Files rejected by the scanner never reach analyze_file, which
            // normally sets this flag. Retained scan errors must also suspend
            // global unused-definition checks on subsequent incremental runs.
            analysis_result.has_invalid_hack_files = true;
            analysis_result.emitted_issues.insert(
                *file_path,
                vec![match parser_error {
                    ParserError::NotAHackFile => Issue::new(
                        IssueKind::InvalidHackFile,
                        "Invalid Hack file".to_string(),
                        HPos {
                            file_path: *file_path,
                            start_offset: 0,
                            end_offset: 0,
                            start_line: 0,
                            end_line: 0,
                            start_column: 0,
                            end_column: 0,
                        },
                        &None,
                    ),
                    ParserError::CannotReadFile => Issue::new(
                        IssueKind::InvalidHackFile,
                        "Cannot read file".to_string(),
                        HPos {
                            file_path: *file_path,
                            start_offset: 0,
                            end_offset: 0,
                            start_line: 0,
                            end_line: 0,
                            start_column: 0,
                            end_column: 0,
                        },
                        &None,
                    ),
                    ParserError::SyntaxError { message, pos } => {
                        Issue::new(IssueKind::InvalidHackFile, message.clone(), *pos, &None)
                    }
                }],
            );
        }
    }
}
