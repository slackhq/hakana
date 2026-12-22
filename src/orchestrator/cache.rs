use hakana_code_info::code_location::FilePath;
use hakana_code_info::codebase_info::CodebaseInfo;
use hakana_code_info::issue::Issue;
use hakana_code_info::symbol_references::SymbolReferences;
use hakana_str::Interner;
use hakana_str::StrId;
use log::info;
use rustc_hash::FxHashMap;
use std::fs;
use std::path::Path;

use crate::file::VirtualFileSystem;

pub(crate) fn load_cached_codebase(
    codebase_path: &String,
    use_codebase_cache: bool,
) -> Option<CodebaseInfo> {
    if Path::new(codebase_path).exists() && use_codebase_cache {
        info!("Deserializing stored codebase cache");
        let serialized = fs::read(codebase_path)
            .unwrap_or_else(|_| panic!("Could not read file {}", &codebase_path));
        if let Ok(d) = bincode::deserialize::<CodebaseInfo>(&serialized) {
            return Some(d);
        }
    }

    None
}

pub(crate) fn load_cached_interner(
    symbols_path: &String,
    use_codebase_cache: bool,
) -> Option<Interner> {
    if Path::new(symbols_path).exists() && use_codebase_cache {
        info!("Deserializing stored symbol cache");
        let serialized = fs::read(symbols_path)
            .unwrap_or_else(|_| panic!("Could not read file {}", &symbols_path));
        if let Ok(d) = bincode::deserialize::<Interner>(&serialized) {
            return Some(d);
        }
    }

    None
}

pub(crate) fn load_cached_aast_names(
    aast_names_path: &String,
    use_codebase_cache: bool,
) -> Option<FxHashMap<FilePath, FxHashMap<u32, StrId>>> {
    if Path::new(aast_names_path).exists() && use_codebase_cache {
        info!("Deserializing aast names cache");
        let serialized = fs::read(aast_names_path)
            .unwrap_or_else(|_| panic!("Could not read file {}", &aast_names_path));
        if let Ok(d) =
            bincode::deserialize::<FxHashMap<FilePath, FxHashMap<u32, StrId>>>(&serialized)
        {
            return Some(d);
        }
    }

    None
}

pub(crate) fn load_cached_existing_references(
    existing_references_path: &String,
    use_codebase_cache: bool,
) -> Option<SymbolReferences> {
    if Path::new(existing_references_path).exists() && use_codebase_cache {
        info!("Deserializing existing references cache");
        let serialized = fs::read(existing_references_path)
            .unwrap_or_else(|_| panic!("Could not read file {}", &existing_references_path));
        if let Ok(d) = bincode::deserialize::<SymbolReferences>(&serialized) {
            return Some(d);
        }
    }

    None
}

pub(crate) fn load_cached_existing_issues(
    existing_issues_path: &String,
    use_codebase_cache: bool,
) -> Option<FxHashMap<FilePath, Vec<Issue>>> {
    if Path::new(existing_issues_path).exists() && use_codebase_cache {
        info!("Deserializing existing issues cache");
        let serialized = fs::read(existing_issues_path)
            .unwrap_or_else(|_| panic!("Could not read file {}", &existing_issues_path));
        if let Ok(d) = bincode::deserialize::<FxHashMap<FilePath, Vec<Issue>>>(&serialized) {
            return Some(d);
        }
    }

    None
}

pub(crate) fn get_file_manifest(cache_dir: &String) -> Option<VirtualFileSystem> {
    let aast_manifest_path = format!("{}/manifest", cache_dir);

    if Path::new(&aast_manifest_path).exists() {
        let serialized = fs::read(&aast_manifest_path)
            .unwrap_or_else(|_| panic!("Could not read file {}", &aast_manifest_path));
        if let Ok(d) = bincode::deserialize::<VirtualFileSystem>(&serialized) {
            return Some(d);
        }
    }

    None
}

/// The cached files belong together only while this file exists. A run removes it before
/// it changes any cached file, and creates it again after it has written the last one.
const COMPLETE_MARKER: &str = "complete";

/// Takes the lock of the cache directory, waiting for another process that holds it.
/// Returns `None` (the run must then not use the cache) if the lock cannot be taken.
pub(crate) fn lock(cache_dir: &str) -> Option<fs::File> {
    let path = format!("{}/lock", cache_dir);
    let file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&path);
    let locked = file.and_then(|file| match file.try_lock() {
        Ok(()) => Ok(file),
        Err(fs::TryLockError::WouldBlock) => {
            eprintln!("Waiting for another Hakana process that uses the cache in {cache_dir}");
            file.lock().map(|()| file)
        }
        Err(fs::TryLockError::Error(error)) => Err(error),
    });
    match locked {
        Ok(file) => Some(file),
        Err(error) => {
            eprintln!("Cannot lock {path} ({error}), so this run does not use the cache");
            None
        }
    }
}

/// Call before the first write to the cache. If the last run did not complete its
/// writes, the cached files can be from different runs: removing the build checksum
/// makes this run treat all of them as absent. Returns false (the run must then not use
/// the cache) if it cannot remove the marker or that checksum.
pub(crate) fn start_update(cache_dir: &str) -> bool {
    // Ok(true): removed, Ok(false): it was not there.
    let remove = |path: String| match fs::remove_file(&path) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            eprintln!("Cannot remove {path} ({error}), so this run does not use the cache");
            Err(())
        }
        result => Ok(result.is_ok()),
    };
    match remove(format!("{}/{}", cache_dir, COMPLETE_MARKER)) {
        Ok(true) => true,
        Ok(false) => remove(format!("{}/buildinfo", cache_dir)).is_ok(),
        Err(()) => false,
    }
}

/// Call after the last write to the cache.
pub(crate) fn finish_update(cache_dir: &str) -> std::io::Result<()> {
    fs::File::create(format!("{}/{}", cache_dir, COMPLETE_MARKER)).map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;
    use hakana_code_info::{
        VarId,
        classlike_info::ClassLikeInfo,
        code_location::HPos,
        codebase_info::FxIndexMap,
        functionlike_info::{FunctionLikeInfo, MetaStart},
        functionlike_parameter::{DefaultType, FunctionLikeParameter},
        t_atomic::TAtomic,
        t_union::TUnion,
        type_resolution::TypeResolutionContext,
    };
    use std::sync::Arc;

    fn metadata() -> CodebaseInfo {
        let pos = HPos {
            file_path: FilePath(StrId(100)),
            start_offset: 0,
            end_offset: 1,
            start_line: 1,
            end_line: 1,
            start_column: 1,
            end_column: 2,
        };
        let meta = MetaStart {
            start_offset: 0,
            start_line: 1,
            start_column: 1,
        };
        let mut codebase = CodebaseInfo::new();
        let mut class = ClassLikeInfo::new(StrId(101), pos, meta, pos);
        class.enum_underlying_type = Some(Box::new(TAtomic::TInt));
        class.enum_as_type = Some(Box::new(TAtomic::TArraykey { from_any: false }));
        codebase.classlike_infos.insert(class.name, class);
        let mut function = FunctionLikeInfo::new(pos, meta);
        function.type_resolution_context = Some(TypeResolutionContext::new().into_shared());
        let mut param = FunctionLikeParameter::new(VarId(StrId(102)), pos, pos);
        param.default_type = Some(Box::new(DefaultType::NormalData(TAtomic::TLiteralInt {
            value: 42,
        })));
        function.params.push(param);
        codebase
            .functionlike_infos
            .insert((StrId(103), StrId::EMPTY), function.clone());
        codebase
            .functionlike_infos
            .insert((StrId(104), StrId::EMPTY), function);
        codebase
    }

    #[test]
    fn dense_metadata_maps_read_hashmap_cache_encoding() {
        let codebase = metadata();
        let old_classes: FxHashMap<_, _> = codebase.classlike_infos.into_iter().collect();
        let old_functions: FxHashMap<_, _> = codebase.functionlike_infos.into_iter().collect();
        let bytes = bincode::serialize(&(old_classes, old_functions)).unwrap();
        let (classes, functions): (
            FxIndexMap<StrId, ClassLikeInfo>,
            FxIndexMap<(StrId, StrId), FunctionLikeInfo>,
        ) = bincode::deserialize(&bytes).unwrap();
        assert_eq!(
            classes[&StrId(101)].enum_underlying_type.as_deref(),
            Some(&TAtomic::TInt)
        );
        assert_eq!(
            classes[&StrId(101)].enum_as_type.as_deref(),
            Some(&TAtomic::TArraykey { from_any: false })
        );
        assert_eq!(functions.len(), 2);
        assert_eq!(
            functions[&(StrId(103), StrId::EMPTY)].params[0]
                .default_type
                .as_deref(),
            Some(&DefaultType::NormalData(TAtomic::TLiteralInt { value: 42 })),
        );
    }

    #[test]
    fn cached_empty_contexts_share_storage_and_clone_mutations_are_isolated() {
        let bytes = bincode::serialize(&metadata()).unwrap();
        let restored: CodebaseInfo = bincode::deserialize(&bytes).unwrap();
        let first = restored.functionlike_infos[&(StrId(103), StrId::EMPTY)]
            .type_resolution_context
            .as_ref()
            .unwrap();
        let second = restored.functionlike_infos[&(StrId(104), StrId::EMPTY)]
            .type_resolution_context
            .as_ref()
            .unwrap();
        assert!(Arc::ptr_eq(first, second));
        assert!(Arc::ptr_eq(
            first,
            &TypeResolutionContext::new().into_shared()
        ));

        let mut cloned = restored.clone();
        let context = cloned
            .functionlike_infos
            .get_mut(&(StrId(103), StrId::EMPTY))
            .unwrap()
            .type_resolution_context
            .as_mut()
            .unwrap();
        Arc::make_mut(context)
            .template_supers
            .push((StrId(105), TUnion::new(vec![TAtomic::TInt])));
        assert!(first.template_supers.is_empty());
        assert!(second.template_supers.is_empty());
        assert_eq!(context.template_supers.len(), 1);
    }

    /// A project on disk, analyzed as `hakana analyze --diff` does.
    struct DiskProject(std::path::PathBuf);

    impl DiskProject {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!("hakana-cache-{}", rand::random::<u64>()));
            fs::create_dir_all(path.join("src")).unwrap();
            Self(path)
        }

        fn root(&self) -> String {
            self.0.join("src").to_string_lossy().into_owned()
        }

        fn write(&self, name: &str, contents: &str) {
            fs::write(self.0.join("src").join(name), contents).unwrap();
        }

        /// A new cache directory, outside the analyzed files.
        fn cache_dir(&self, name: &str) -> String {
            let path = self.0.join(name);
            fs::create_dir_all(&path).unwrap();
            path.to_string_lossy().into_owned()
        }

        /// The issues as `hakana analyze` prints them.
        fn analyze(&self, cache_dir: Option<&String>, chaos_monkey: impl FnOnce()) -> Vec<String> {
            let mut config =
                hakana_analyzer::config::Config::new(self.root(), rustc_hash::FxHashSet::default());
            config.ast_diff = true;
            config.find_unused_definitions = true;
            config.find_unused_expressions = true;
            let (result, scan_data) = crate::scan_and_analyze(
                vec![],
                None,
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
                chaos_monkey,
            )
            .unwrap();
            result
                .get_all_issues(&scan_data.interner, &self.root(), true)
                .into_iter()
                .flat_map(|(path, issues)| {
                    issues
                        .into_iter()
                        .map(|issue| issue.format(&path))
                        .collect::<Vec<_>>()
                })
                .collect()
        }
    }

    impl Drop for DiskProject {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    // Each version has an issue that the other does not have, so that a run that reports
    // nothing does not give the result of either.
    const INVALID: &str = "function a(): int { return 'bad'; }\n";
    const VALID: &str = "function a(): int { return 1; }\nfunction unused(): void {}\n";
    const MAIN: &str = "<<__EntryPoint>>\nfunction main(): void { echo a(); }\n";

    #[test]
    fn interrupted_cache_update_is_not_trusted() {
        let project = DiskProject::new();
        project.write("main.hack", MAIN);
        project.write("a.hack", INVALID);
        let old_cache = project.cache_dir("old");
        let old_issues = project.analyze(Some(&old_cache), || {});
        project.write("a.hack", VALID);
        let new_cache = project.cache_dir("new");
        let fresh = project.analyze(Some(&new_cache), || {});
        assert!(
            old_issues
                .iter()
                .any(|issue| issue.contains("InvalidReturnStatement"))
        );
        assert!(fresh.iter().any(|issue| issue.contains("UnusedFunction")));
        assert!(
            !fresh
                .iter()
                .any(|issue| issue.contains("InvalidReturnStatement"))
        );

        // The cached files in the order in which a run writes them. A run that stops after
        // some of them leaves its new files beside the files of the run before.
        let files = [
            "codebase",
            "interned_names",
            "aast_strids",
            "buildinfo",
            "manifest",
            "references",
            "issues",
        ];
        for written in 0..=files.len() {
            let cache = project.cache_dir(&format!("stopped-after-{written}"));
            for entry in fs::read_dir(&old_cache).unwrap() {
                let entry = entry.unwrap();
                fs::copy(entry.path(), Path::new(&cache).join(entry.file_name())).unwrap();
            }
            // The run had started to change the cache.
            let _ = fs::remove_file(format!("{cache}/complete"));
            for file in &files[..written] {
                fs::copy(format!("{new_cache}/{file}"), format!("{cache}/{file}")).unwrap();
            }
            assert_eq!(
                project.analyze(Some(&cache), || {}),
                fresh,
                "stopped after writing {written} files"
            );
        }
    }

    #[test]
    fn a_second_run_waits_until_the_first_has_written_the_cache() {
        let project = DiskProject::new();
        project.write("main.hack", MAIN);
        project.write("a.hack", INVALID);
        let cache = project.cache_dir("shared");
        project.analyze(Some(&cache), || {});
        project.write("a.hack", VALID);
        let fresh = project.analyze(None, || {});
        assert!(fresh.iter().any(|issue| issue.contains("UnusedFunction")));

        let (project, cache) = (&project, &cache);
        let (paused, wait_for_pause) = std::sync::mpsc::channel();
        let (resume, wait_for_resume) = std::sync::mpsc::channel::<()>();
        std::thread::scope(|scope| {
            // The first run stops after its scan has written to the cache, before its
            // analysis.
            let first = scope.spawn(move || {
                project.analyze(Some(cache), move || {
                    paused.send(()).unwrap();
                    wait_for_resume.recv().unwrap();
                })
            });
            wait_for_pause.recv().unwrap();
            let second = scope.spawn(move || project.analyze(Some(cache), || {}));
            // Without the lock, the second run ends while the first one is stopped.
            let start = std::time::Instant::now();
            while !second.is_finished() && start.elapsed() < std::time::Duration::from_secs(10) {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            let waited = !second.is_finished();
            resume.send(()).unwrap();
            assert_eq!(first.join().unwrap(), fresh);
            assert_eq!(second.join().unwrap(), fresh);
            assert!(waited, "the second run did not wait for the first");
        });
    }

    #[test]
    fn file_changed_during_analysis_is_not_trusted_later() {
        let project = DiskProject::new();
        project.write("main.hack", MAIN);
        project.write("a.hack", VALID);
        let fresh = project.analyze(None, || {});
        project.write("a.hack", INVALID);
        let cache = project.cache_dir("cache");
        project.analyze(Some(&cache), || {});

        // The run scans the new version of the file, which then changes before the
        // analysis, so the analysis skips it. When the next run starts, the file is again
        // what this run scanned, so that run sees no change to it.
        project.write("a.hack", VALID);
        let changed = project.analyze(Some(&cache), || {
            std::thread::sleep(std::time::Duration::from_millis(10));
            project.write("a.hack", INVALID);
        });
        assert!(
            changed
                .iter()
                .any(|issue| issue.contains("File changed during analysis")),
            "{changed:?}"
        );
        project.write("a.hack", VALID);
        assert_eq!(project.analyze(Some(&cache), || {}), fresh);
    }

    #[test]
    fn failed_cache_write_keeps_the_result() {
        let project = DiskProject::new();
        project.write("main.hack", MAIN);
        project.write("a.hack", VALID);
        let cache = project.cache_dir("cache");
        let fresh = project.analyze(None, || {});

        // A directory where the run creates the file that marks the cache complete.
        let result = project.analyze(Some(&cache), || {
            fs::create_dir_all(format!("{cache}/complete")).unwrap();
        });
        assert_eq!(result, fresh);
    }

    #[test]
    fn cache_that_cannot_be_invalidated_is_not_used() {
        let project = DiskProject::new();
        project.write("main.hack", MAIN);
        project.write("a.hack", VALID);
        let cache = project.cache_dir("cache");
        // The run cannot remove this, so it must not change the cache.
        fs::create_dir_all(format!("{cache}/complete")).unwrap();

        assert_eq!(
            project.analyze(Some(&cache), || {}),
            project.analyze(None, || {})
        );
        assert!(!Path::new(&format!("{cache}/references")).exists());
    }
}
