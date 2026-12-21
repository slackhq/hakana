use std::fs;
use std::io;
use std::io::Write;
use std::path::Path;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::RwLock;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::time::Instant;

use super::HhiAsset;
use super::HslAsset;
use super::update_progressbar;
use crate::SuccessfulScanData;
use crate::ast_differ;
use crate::cache::get_file_manifest;
use crate::cache::load_cached_aast_names;
use crate::cache::load_cached_codebase;
use crate::cache::load_cached_interner;
use crate::file::FileStatus;
use crate::file::VirtualFileSystem;
use crate::read_ahead::{self, ConsumerGuard, FileQueue, ReadFile};
use crate::{get_aast_for_path, get_aast_for_path_and_read_contents};
use ast_differ::get_diff;
use hakana_aast_helper::name_context::NameContext;
use hakana_analyzer::config::Config;
use hakana_code_info::FileSource;
use hakana_code_info::code_location::FilePath;
use hakana_code_info::codebase_info::CodebaseInfo;
use hakana_code_info::codebase_info::symbols::SymbolKind;
use hakana_code_info::diff::CodebaseDiff;
use hakana_code_info::file_info::FileInfo;
use hakana_code_info::file_info::ParserError;
use hakana_str::Interner;
use hakana_str::StrId;
use hakana_str::ThreadedInterner;
use indicatif::ProgressBar;
use indicatif::ProgressStyle;
use log::{debug, info};
use rustc_hash::FxHashMap;
use rustc_hash::FxHashSet;

/// Combines the binary's build header with a fingerprint of the pre-interned
/// string table and of the effective configuration. Cached analysis data stores
/// raw StrIds, so caches must be invalidated whenever the pre-interned list
/// changes — even if the binary's version header is unchanged (e.g. local builds
/// where only a dependency crate was modified). Cached issues and references are
/// likewise only valid for the configuration they were produced under.
pub fn get_combined_build_checksum(build_checksum: &str, config: &Config) -> String {
    format!(
        "{}\nInterner:  {:x}\nConfig:    {:x}",
        build_checksum,
        hakana_str::INTERNED_STRINGS_HASH,
        config.cache_fingerprint()
    )
}

#[derive(Debug)]
pub struct ScanFilesResult {
    pub codebase: CodebaseInfo,
    pub interner: Interner,
    pub file_system: VirtualFileSystem,
    pub resolved_names: FxHashMap<FilePath, FxHashMap<u32, StrId>>,
    pub codebase_diff: CodebaseDiff,
    pub files_to_analyze: Vec<String>,
    pub invalid_files: FxHashSet<FilePath>,
    pub changed_files: FxHashSet<FilePath>,
    pub force_full_analysis: bool,
    /// False when the on-disk cache was absent or produced by a different build or
    /// configuration — cached issues and references must then be ignored too.
    pub cache_is_valid: bool,
}

pub fn scan_files(
    scan_dirs: &Vec<String>,
    cache_dir: Option<&String>,
    config: &Arc<Config>,
    threads: u8,
    show_progress: bool,
    build_checksum: &str,
    starter_interner: &Arc<Interner>,
    starter_data: Option<SuccessfulScanData>,
    language_server_changes: Option<FxHashMap<String, FileStatus>>,
    files_scanned: Option<Arc<AtomicU32>>,
    total_files_to_scan: Option<Arc<AtomicU32>>,
) -> io::Result<ScanFilesResult> {
    debug!("{:#?}", scan_dirs);

    let mut files_to_scan = vec![];

    let mut files_to_analyze = vec![];

    let codebase_path = cache_dir.map(|cache_dir| format!("{}/codebase", cache_dir));

    let symbols_path = cache_dir.map(|cache_dir| format!("{}/interned_names", cache_dir));

    let aast_names_path = cache_dir.map(|cache_dir| format!("{}/aast_strids", cache_dir));

    let mut use_codebase_cache = true;

    if let (Some(cache_dir), Some(codebase_path_unwrapped)) = (cache_dir, codebase_path.clone()) {
        let build_checksum_path = format!("{}/buildinfo", cache_dir);
        let build_checksum_path = Path::new(&build_checksum_path);

        if build_checksum_path.exists() {
            if let Ok(contents) = fs::read_to_string(build_checksum_path) {
                if contents != get_combined_build_checksum(build_checksum, config) {
                    use_codebase_cache = false;
                }
            } else {
                use_codebase_cache = false;
            }
        } else {
            use_codebase_cache = false;
        }

        if !use_codebase_cache && Path::new(&codebase_path_unwrapped).exists() {
            fs::remove_file(&codebase_path_unwrapped).unwrap();
        }
    }

    let has_starter = starter_data.is_some();

    let mut existing_file_system = None;

    let mut interner;
    let mut codebase;
    let mut resolved_names;

    if let Some(starter_data) = starter_data {
        existing_file_system = Some(starter_data.file_system);
        interner = starter_data.interner;
        codebase = starter_data.codebase;
        resolved_names = starter_data.resolved_names;
    } else {
        interner = (**starter_interner).clone();
        codebase = CodebaseInfo::new();
        resolved_names = FxHashMap::default();
    }

    if existing_file_system.is_none()
        && use_codebase_cache
        && let Some(cache_dir) = cache_dir
    {
        existing_file_system = get_file_manifest(cache_dir);
    };

    let file_discovery_now = Instant::now();
    let load_from_cache_now = Instant::now();

    if let Some(symbols_path) = &symbols_path
        && let Some(cached_interner) = load_cached_interner(symbols_path, use_codebase_cache)
    {
        interner = cached_interner;
    }

    let file_system = if let Some(language_server_changes) = language_server_changes
        && let Some(mut file_system) = existing_file_system.clone()
    {
        file_system.apply_language_server_changes(
            language_server_changes,
            &mut files_to_scan,
            &mut interner,
            config,
            &mut files_to_analyze,
        );

        file_system
    } else {
        get_filesystem(
            &mut files_to_scan,
            &mut interner,
            scan_dirs,
            &existing_file_system,
            config,
            cache_dir,
            &mut files_to_analyze,
            None,
        )
    };

    let file_discovery_elapsed = file_discovery_now.elapsed();

    debug!("File discovery took {:.2?}", file_discovery_elapsed);

    let mut file_statuses =
        file_system.get_file_statuses(&files_to_scan, &interner, &existing_file_system);

    let mut changed_files = file_statuses
        .iter()
        .filter(|(_, v)| !matches!(v, FileStatus::Unchanged(..)))
        .map(|(k, _)| *k)
        .collect::<FxHashSet<_>>();

    // this needs to come after we've loaded interned strings
    if !has_starter
        && let Some(codebase_path) = &codebase_path
        && let Some(cache_codebase) = load_cached_codebase(codebase_path, use_codebase_cache)
    {
        codebase = cache_codebase;
    }

    if let Some(aast_names_path) = &aast_names_path
        && let Some(cached_resolved_names) =
            load_cached_aast_names(aast_names_path, use_codebase_cache)
    {
        resolved_names = cached_resolved_names
    };

    let had_duplicate_definitions = codebase.has_duplicates();
    add_duplicate_definition_files(&codebase, &mut changed_files);
    let force_full_analysis = had_duplicate_definitions && !changed_files.is_empty();

    for changed_file in &changed_files {
        let Some(status) = file_statuses.get_mut(changed_file) else {
            continue;
        };

        let unchanged_hash_and_time = match status {
            FileStatus::Unchanged(hash, modified_time) => Some((*hash, *modified_time)),
            _ => None,
        };

        if let Some((hash, modified_time)) = unchanged_hash_and_time {
            *status = FileStatus::Modified(hash, modified_time);
        }
    }

    let load_from_cache_elapsed = load_from_cache_now.elapsed();

    debug!(
        "Loading serialised codebase information from cache took {:.2?}",
        load_from_cache_elapsed
    );

    invalidate_changed_codebase_elements(&mut codebase, &changed_files);
    // Failed parses and deletions must not leave offset-to-name maps from an old AST.
    resolved_names.retain(|file, _| !changed_files.contains(file));

    let mut files_to_scan = vec![];

    for (target_file, status) in &file_statuses {
        if matches!(status, FileStatus::Added(..) | FileStatus::Modified(..)) {
            files_to_scan.push(target_file);
        }
    }

    let mut existing_changed_files = FxHashMap::default();

    let files = codebase.files;

    let mut existing_unchanged_files = FxHashMap::default();

    for (file_id, file_info) in files {
        if changed_files.contains(&file_id) {
            existing_changed_files.insert(file_id, file_info);
        } else {
            existing_unchanged_files.insert(file_id, file_info);
        }
    }

    codebase.files = existing_unchanged_files;

    // get the full list of unchanged symbols
    let mut codebase_diff = if config.ast_diff {
        let mut codebase_diff = get_diff(&codebase.files, &codebase.files);

        for (target_file, status) in &file_statuses {
            if let FileStatus::Deleted = status {
                add_deleted_file_to_diff(
                    &mut codebase_diff,
                    *target_file,
                    existing_changed_files.get(target_file),
                );
            }
        }

        codebase_diff
    } else {
        CodebaseDiff::default()
    };

    let interner = Arc::new(RwLock::new(interner));
    let resolved_names = Arc::new(Mutex::new(resolved_names));

    let has_new_files = !files_to_scan.is_empty() || !changed_files.is_empty();

    let invalid_files = Arc::new(Mutex::new(vec![]));

    if !files_to_scan.is_empty() {
        let file_scanning_now = Instant::now();

        // Set total files to scan if external counter provided
        if let Some(ref total_counter) = total_files_to_scan {
            total_counter.store(files_to_scan.len() as u32, Ordering::Relaxed);
        }

        let bar = if show_progress {
            let pb = ProgressBar::new(files_to_scan.len() as u64);
            let sty =
                ProgressStyle::with_template("{bar:40.green/yellow} {pos:>7}/{len:7}").unwrap();
            pb.set_style(sty);
            Some(Arc::new(pb))
        } else {
            None
        };

        // Use external counter if provided, otherwise create internal one for progress bar
        let internal_counter = Arc::new(AtomicU32::new(0));
        let files_scanned_counter = files_scanned
            .clone()
            .unwrap_or_else(|| internal_counter.clone());

        let mut group_size = threads as usize;

        if files_to_scan.len() < 4 * group_size {
            group_size = 1;
        }

        let paths = Arc::new(files_to_scan.into_iter().copied().collect::<Vec<_>>());

        let mut handles = vec![];

        // Files are read ahead by threads of their own (see `read_ahead`),
        // and each worker takes the next file read as it becomes free.
        let readers = read_ahead::READERS.min(paths.len());
        let queue = Arc::new(FileQueue::new(readers, group_size));
        let next_path = Arc::new(AtomicUsize::new(0));

        for _ in 0..readers {
            let paths = paths.clone();
            let next_path = next_path.clone();
            let queue = queue.clone();
            let interner = interner.clone();

            handles.push(std::thread::spawn(move || {
                loop {
                    let index = next_path.fetch_add(1, Ordering::Relaxed);
                    let Some(file_path) = paths.get(index) else {
                        break;
                    };
                    let str_path = interner.read().unwrap().lookup(&file_path.0).to_string();
                    if !queue.push(ReadFile {
                        index,
                        contents: read_ahead::read_file(&str_path),
                    }) {
                        break;
                    }
                }
                queue.close();
            }));
        }

        let thread_codebases = Arc::new(Mutex::new(vec![]));

        let analyze_map = Arc::new(files_to_analyze.iter().cloned().collect::<FxHashSet<_>>());

        for _ in 0..group_size {
            let paths = paths.clone();
            let queue = queue.clone();

            let codebases = thread_codebases.clone();

            let bar = bar.clone();
            let files_scanned_counter = files_scanned_counter.clone();

            let analyze_map = analyze_map.clone();

            let interner = interner.clone();

            let resolved_names = resolved_names.clone();

            let config = config.clone();
            let invalid_files = invalid_files.clone();

            let handle = std::thread::spawn(move || {
                let mut new_codebase = CodebaseInfo::new();
                let mut new_interner = ThreadedInterner::new(interner);
                let empty_name_context = NameContext::new(&mut new_interner);
                let mut local_resolved_names = FxHashMap::default();

                let _guard = ConsumerGuard(&queue);
                while let Some(read) = queue.pop() {
                    let file_path = &paths[read.index];
                    let str_path = new_interner
                        .parent
                        .read()
                        .unwrap()
                        .lookup(&file_path.0)
                        .to_string();

                    match scan_file(
                        &str_path,
                        *file_path,
                        read.contents.map(|(contents, _)| contents),
                        &config.all_custom_issues,
                        &mut new_codebase,
                        &mut new_interner,
                        empty_name_context.clone(),
                        analyze_map.contains(&str_path),
                        !config.test_files.iter().any(|p| p.matches(&str_path)),
                    ) {
                        Ok(scanner_result) => {
                            local_resolved_names.insert(*file_path, scanner_result);
                        }
                        Err(parser_error) => {
                            local_resolved_names.remove(file_path);
                            new_codebase.files.insert(
                                *file_path,
                                FileInfo {
                                    parser_errors: vec![parser_error],
                                    ..FileInfo::default()
                                },
                            );
                            invalid_files.lock().unwrap().push(*file_path);
                        }
                    };

                    let tally = files_scanned_counter.fetch_add(1, Ordering::Relaxed) + 1;

                    update_progressbar(tally as u64, bar.clone());
                }

                resolved_names.lock().unwrap().extend(local_resolved_names);

                let mut codebases = codebases.lock().unwrap();
                codebases.push(new_codebase);
            });

            handles.push(handle);
        }

        for handle in handles {
            handle.join().unwrap();
        }

        if let Ok(thread_codebases) = Arc::try_unwrap(thread_codebases) {
            for thread_codebase in thread_codebases.into_inner().unwrap().into_iter() {
                if config.ast_diff {
                    codebase_diff.extend(get_diff(&existing_changed_files, &thread_codebase.files));
                }

                codebase.extend(thread_codebase);
            }
        }

        if let Some(bar) = &bar {
            bar.finish_and_clear();
        }

        let file_scanning_elapsed = file_scanning_now.elapsed();

        debug!("Scanning files took {:.2?}", file_scanning_elapsed);
    }

    let interner = Arc::try_unwrap(interner).unwrap().into_inner().unwrap();
    let invalid_files = Arc::try_unwrap(invalid_files)
        .unwrap()
        .into_inner()
        .unwrap();

    let resolved_names = Arc::try_unwrap(resolved_names)
        .unwrap()
        .into_inner()
        .unwrap();

    if has_new_files {
        if let Some(codebase_path) = codebase_path {
            let mut codebase_file = fs::File::create(codebase_path).unwrap();
            let serialized_codebase = bincode::serialize(&codebase).unwrap();
            codebase_file.write_all(&serialized_codebase)?;
        }

        if let Some(symbols_path) = symbols_path {
            let mut symbols_file = fs::File::create(symbols_path).unwrap();
            let serialized_symbols = bincode::serialize(&interner).unwrap();
            symbols_file.write_all(&serialized_symbols)?;
        }

        if let Some(aast_names_path) = aast_names_path {
            let mut aast_names_file = fs::File::create(aast_names_path).unwrap();
            let serialized_aast_names = bincode::serialize(&resolved_names).unwrap();
            aast_names_file.write_all(&serialized_aast_names)?;
        }

        codebase.functionlike_infos.shrink_to_fit();
        codebase.classlike_infos.shrink_to_fit();
        codebase.type_definitions.shrink_to_fit();
        codebase.constant_infos.shrink_to_fit();
        codebase.files.shrink_to_fit();
        codebase.symbols.all.shrink_to_fit();
    }

    Ok(ScanFilesResult {
        codebase,
        interner,
        resolved_names,
        codebase_diff,
        files_to_analyze,
        file_system,
        invalid_files: invalid_files.into_iter().collect(),
        changed_files,
        force_full_analysis,
        cache_is_valid: use_codebase_cache,
    })
}

pub fn get_filesystem(
    files_to_scan: &mut Vec<String>,
    interner: &mut Interner,
    scan_dirs: &Vec<String>,
    existing_file_system: &Option<VirtualFileSystem>,
    config: &Arc<Config>,
    cache_dir: Option<&String>,
    files_to_analyze: &mut Vec<String>,
    include_builtins: Option<bool>,
) -> VirtualFileSystem {
    let mut file_system = VirtualFileSystem::default();

    if include_builtins.unwrap_or(true) {
        add_builtins_to_scan(files_to_scan, interner, &mut file_system);
    }

    info!("Looking for Hack files");

    for scan_dir in scan_dirs {
        debug!(" - in {}", scan_dir);

        files_to_scan.extend(file_system.find_files_in_dir(
            scan_dir,
            interner,
            existing_file_system,
            config,
            cache_dir.is_some() || config.ast_diff,
            files_to_analyze,
        ));
    }

    file_system
}

pub fn add_builtins_to_scan(
    files_to_scan: &mut Vec<String>,
    interner: &mut Interner,
    file_system: &mut VirtualFileSystem,
) {
    // add HHVM libs
    for file in HhiAsset::iter() {
        files_to_scan.push(file.to_string());
        let interned_file_path = FilePath(interner.intern(file.to_string()));
        file_system
            .file_hashes_and_times
            .insert(interned_file_path, (0, 0));
    }

    // add HSL
    for file in HslAsset::iter() {
        files_to_scan.push(file.to_string());
        let interned_file_path = FilePath(interner.intern(file.to_string()));
        file_system
            .file_hashes_and_times
            .insert(interned_file_path, (0, 0));
    }
}

pub(crate) fn scan_file(
    str_path: &str,
    file_path: FilePath,
    read_ahead: Option<String>,
    all_custom_issues: &FxHashSet<String>,
    codebase: &mut CodebaseInfo,
    interner: &mut ThreadedInterner,
    empty_name_context: NameContext<'_>,
    user_defined: bool,
    is_production_code: bool,
) -> Result<FxHashMap<u32, StrId>, ParserError> {
    debug!("scanning {}", str_path);

    let arena = hakana_aast_helper::FileArena::new();
    let parsed = match &read_ahead {
        Some(contents) => {
            get_aast_for_path_and_read_contents(&arena, file_path, str_path, contents)?
        }
        None => get_aast_for_path(&arena, file_path, str_path)?,
    };

    let (resolved_names, uses) =
        hakana_aast_helper::scope_names(&parsed.program, interner, empty_name_context);

    hakana_reflector::collect_info_for_aast(
        &parsed.program,
        &resolved_names,
        interner,
        codebase,
        all_custom_issues,
        FileSource {
            is_production_code,
            file_path_actual: str_path.to_string(),
            file_path,
            hh_fixmes: &parsed.comments.fixmes,
            comments: &parsed.comments.comments,
            file_contents: parsed.file_contents,
            line_index: &parsed.lines,
            arena: &arena,
        },
        user_defined,
        uses,
        parsed.parser_errors,
    );

    Ok(resolved_names)
}

fn add_duplicate_definition_files(
    codebase: &CodebaseInfo,
    changed_files: &mut FxHashSet<FilePath>,
) {
    loop {
        let mut duplicate_definition_files = Vec::new();

        for definitions in codebase
            .classlike_infos_defs
            .values()
            .chain(codebase.functionlike_infos_defs.values())
            .chain(codebase.type_definitions_defs.values())
            .chain(codebase.constant_infos_defs.values())
        {
            if definitions.len() > 1
                && definitions
                    .iter()
                    .any(|file_path| changed_files.contains(file_path))
            {
                duplicate_definition_files.extend(definitions.iter().copied());
            }
        }

        let previous_len = changed_files.len();
        changed_files.extend(duplicate_definition_files);
        if changed_files.len() == previous_len {
            break;
        }
    }
}

fn add_deleted_file_to_diff(
    codebase_diff: &mut CodebaseDiff,
    target_file: FilePath,
    deleted_file_info: Option<&FileInfo>,
) {
    if let Some(deleted_file_info) = deleted_file_info {
        for node in &deleted_file_info.ast_nodes {
            codebase_diff
                .add_or_delete
                .insert((node.name, StrId::EMPTY));
        }
    }

    codebase_diff
        .deletion_ranges_map
        .insert(target_file, vec![(0, u32::MAX)]);
}

fn invalidate_changed_codebase_elements(
    codebase: &mut CodebaseInfo,
    changed_files: &FxHashSet<FilePath>,
) {
    for (file_path, file_storage) in codebase
        .files
        .iter()
        .filter(|f| changed_files.contains(f.0))
    {
        for ast_node in &file_storage.ast_nodes {
            // Functions and constants live in their own namespaces and never appear in
            // `symbols.all`, so check them first: a function `Foo` must not remove an
            // unrelated class `Foo` defined elsewhere.
            if ast_node.is_function {
                codebase
                    .functionlike_infos
                    .swap_remove(&(ast_node.name, StrId::EMPTY));
                // Also remove from defs tracking
                codebase
                    .functionlike_infos_defs
                    .remove(&(ast_node.name, StrId::EMPTY));
            } else if ast_node.is_constant {
                codebase.constant_infos.remove(&ast_node.name);
                // Also remove from defs tracking
                codebase.constant_infos_defs.remove(&ast_node.name);
            } else if let Some(kind) = codebase.symbols.all.remove(&ast_node.name) {
                if let SymbolKind::TypeDefinition | SymbolKind::NewtypeDefinition = kind {
                    codebase.type_definitions.remove(&ast_node.name);
                    // Also remove from defs tracking
                    codebase.type_definitions_defs.remove(&ast_node.name);
                } else if let Some(classlike_info) =
                    codebase.classlike_infos.swap_remove(&ast_node.name)
                {
                    // Also remove from defs tracking
                    codebase.classlike_infos_defs.remove(&ast_node.name);
                    for method_name in classlike_info.methods {
                        codebase
                            .functionlike_infos
                            .swap_remove(&(ast_node.name, method_name));
                    }
                }
            }
        }

        // closures are keyed by (file, start offset) and tracked per file
        for closure_ref in &file_storage.closure_refs {
            codebase
                .functionlike_infos
                .swap_remove(&(file_path.0, StrId(*closure_ref)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changing_one_duplicate_definition_invalidates_every_defining_file() {
        let first_symbol = StrId(100);
        let second_symbol = StrId(104);
        let first_file = FilePath(StrId(101));
        let second_file = FilePath(StrId(102));
        let third_file = FilePath(StrId(103));
        let unrelated_file = FilePath(StrId(105));

        let mut codebase = CodebaseInfo::new();
        codebase
            .classlike_infos_defs
            .insert(first_symbol, vec![first_file, second_file]);
        codebase
            .classlike_infos_defs
            .insert(second_symbol, vec![second_file, third_file]);

        let mut changed_files = FxHashSet::from_iter([first_file, unrelated_file]);
        add_duplicate_definition_files(&codebase, &mut changed_files);

        assert_eq!(
            changed_files,
            FxHashSet::from_iter([first_file, second_file, third_file, unrelated_file])
        );
    }

    #[test]
    fn deleted_file_diff_invalidates_all_cached_ranges() {
        let target_file = FilePath(StrId(100));
        let mut codebase_diff = CodebaseDiff::default();

        add_deleted_file_to_diff(&mut codebase_diff, target_file, None);

        assert_eq!(
            codebase_diff.deletion_ranges_map.get(&target_file),
            Some(&vec![(0, u32::MAX)])
        );
    }

    #[test]
    fn build_checksum_changes_when_config_changes() {
        let mut config = Config::new("root".to_string(), FxHashSet::default());
        let original = get_combined_build_checksum("build", &config);

        config.find_unused_expressions = true;
        assert_ne!(original, get_combined_build_checksum("build", &config));

        config.find_unused_expressions = false;
        config.config_file_hash = 42;
        assert_ne!(original, get_combined_build_checksum("build", &config));

        config.config_file_hash = 0;
        assert_eq!(original, get_combined_build_checksum("build", &config));
    }

    #[test]
    fn filtered_run_does_not_change_the_cache_of_full_runs() {
        let root = std::env::temp_dir().join(format!("hakana-filtered-{}", rand::random::<u64>()));
        for dir in ["src", "tests", "cache"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        // (1) a production method that only a test in the filter uses, (2) one that a test
        // and production code use, (3) a banned call outside the filter, (4) an enum value
        // that two classes use for an exclusive constant
        fs::write(
            root.join("src/prod.hack"),
            "final class Prod {
                public static function only_test(): int { return 1; }
                public static function both(): int { return 2; }
            }

            <<Hakana\\BannedFunction('Do not call banned')>>
            function banned(): void {}",
        )
        .unwrap();
        fs::write(
            root.join("src/main.hack"),
            "<<__EntryPoint>>\nfunction main(): void { echo Prod::both(); banned(); }",
        )
        .unwrap();
        fs::write(
            root.join("src/tasks.hack"),
            "enum Priority: int { LOW = 1; MEDIUM = 2; }
            abstract class AbstractTask { abstract const Priority TASK_PRIORITY; }
            final class EmailTask extends AbstractTask {
                const Priority TASK_PRIORITY = Priority::MEDIUM;
            }
            final class BackupTask extends AbstractTask {
                const Priority TASK_PRIORITY = Priority::MEDIUM;
            }",
        )
        .unwrap();
        fs::write(
            root.join("tests/prod_test.hack"),
            "function test_prod(): int { echo Prod::only_test(); echo Prod::both(); return 'x'; }",
        )
        .unwrap();
        let root_dir = root.to_string_lossy().into_owned();
        let cache_dir = root.join("cache").to_string_lossy().into_owned();

        // The issues as `hakana analyze --diff` prints them, or with a filter as
        // `hakana analyze --filter <path>` (without --diff) prints them.
        let analyze = |filter: Option<&str>, cache_dir: Option<&String>, whole_program: bool| {
            let mut config = Config::new(root_dir.clone(), FxHashSet::default());
            config.ast_diff = filter.is_none();
            config.find_unused_definitions = whole_program;
            config.find_unused_expressions = true;
            config.test_files = vec![glob::Pattern::new(&format!("{root_dir}/tests/*")).unwrap()];
            let (result, scan_data) = crate::scan_and_analyze(
                vec![],
                filter.map(str::to_string),
                None,
                Arc::new(config),
                cache_dir,
                4,
                false,
                "",
                Arc::new(Interner::default()),
                None,
                None,
                None,
                || {},
            )
            .unwrap();
            result
                .get_all_issues(&scan_data.interner, &root_dir, true)
                .into_iter()
                .flat_map(|(path, issues)| {
                    issues
                        .into_iter()
                        .map(|issue| issue.format(&path))
                        .collect::<Vec<_>>()
                })
                .collect::<Vec<_>>()
        };

        let full = analyze(None, None, true);
        let has = |text: &str| full.iter().any(|issue| issue.contains(text));
        assert!(has("Prod::only_test is only used in tests"), "{full:?}");
        assert!(!has("both"), "{full:?}");
        assert!(has("BannedFunction - src/main.hack"), "{full:?}");
        assert!(has("ExclusiveEnumValueReused"), "{full:?}");
        assert!(
            has("InvalidReturnStatement - tests/prod_test.hack"),
            "{full:?}"
        );
        assert_eq!(analyze(None, Some(&cache_dir), true), full);

        // `hakana analyze --filter` makes no whole-program checks: it reports the issues of
        // the filtered files only.
        let filtered = analyze(Some("tests/"), None, false);
        assert!(
            filtered.len() == 1 && filtered[0].contains("InvalidReturnStatement - tests/"),
            "{filtered:?}"
        );

        // Whatever it checks, a filtered run does not change the cache.
        analyze(Some("tests/"), Some(&cache_dir), true);
        assert_eq!(analyze(None, Some(&cache_dir), true), full);

        let _ = fs::remove_dir_all(&root);
    }
}
