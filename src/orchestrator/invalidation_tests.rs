use super::*;
use std::path::PathBuf;

struct Project(PathBuf);

impl Project {
    fn new() -> Self {
        let path =
            std::env::temp_dir().join(format!("hakana-invalidation-{}", rand::random::<u64>()));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn analyze(
        &self,
        source: &str,
        previous: Option<(AnalysisResult, SuccessfulScanData)>,
    ) -> (AnalysisResult, SuccessfulScanData) {
        self.analyze_edits(&[("input.hack", source)], previous)
    }

    fn analyze_edits(
        &self,
        edits: &[(&str, &str)],
        previous: Option<(AnalysisResult, SuccessfulScanData)>,
    ) -> (AnalysisResult, SuccessfulScanData) {
        self.analyze_edits_with_unused(edits, previous, false)
    }

    fn analyze_edits_with_unused(
        &self,
        edits: &[(&str, &str)],
        previous: Option<(AnalysisResult, SuccessfulScanData)>,
        check_call_usage: bool,
    ) -> (AnalysisResult, SuccessfulScanData) {
        self.analyze_edits_with_config(edits, previous, |config| {
            if check_call_usage {
                config.find_unused_definitions = true;
                config.allowed_issues = Some(FxHashSet::from_iter([
                    IssueKind::UnusedReturnValue,
                    IssueKind::UnusedOptionalParameter,
                ]));
            }
        })
    }

    /// The analysis with every issue kind and the unused-definition checks, and its
    /// issues as `hakana analyze` prints them.
    fn analyze_all_issues(
        &self,
        edits: &[(&str, &str)],
        previous: Option<(AnalysisResult, SuccessfulScanData)>,
    ) -> ((AnalysisResult, SuccessfulScanData), Vec<String>) {
        let run = self.analyze_edits_with_config(edits, previous, |config| {
            config.find_unused_definitions = true;
            config.find_unused_expressions = true;
        });
        let root = self.0.to_string_lossy().into_owned();
        let issues: Vec<String> = run
            .0
            .get_all_issues(&run.1.interner, &root, true)
            .into_iter()
            .flat_map(|(path, issues)| {
                issues
                    .into_iter()
                    .map(|issue| issue.format(&path))
                    .collect::<Vec<_>>()
            })
            .collect();
        (run, issues)
    }

    fn analyze_edits_with_config(
        &self,
        edits: &[(&str, &str)],
        previous: Option<(AnalysisResult, SuccessfulScanData)>,
        configure: impl FnOnce(&mut Config),
    ) -> (AnalysisResult, SuccessfulScanData) {
        let changes = edits
            .iter()
            .map(|(name, source)| {
                let path = self.0.join(name).to_string_lossy().into_owned();
                fs::write(&path, source).unwrap();
                (path, FileStatus::Modified(0, 0))
            })
            .collect();
        let mut config = Config::new(self.0.to_string_lossy().into_owned(), FxHashSet::default());
        config.ast_diff = true;
        config.collect_goto_definition_locations = true;
        configure(&mut config);
        let (previous_result, previous_scan) = match previous {
            Some((result, scan)) => (Some(result), scan),
            None => (None, SuccessfulScanData::default()),
        };
        scan_and_analyze(
            vec![],
            None,
            None,
            Arc::new(config),
            None,
            1,
            false,
            "",
            Arc::new(Interner::default()),
            Some(previous_scan),
            previous_result,
            Some(changes),
            || {},
        )
        .unwrap()
    }
}

#[test]
fn production_call_usage_is_replaced_when_callers_change() {
    for (declaration, call) in [
        ("function value(int $x = 1): int { return $x; }", "value"),
        (
            "final class Values {
                public static function value(int $x = 1): int { return $x; }
                public function __toString(): string { return ''; }
            }",
            "Values::value",
        ),
    ] {
        let project = Project::new();
        let consumed = format!("function caller(): void {{ echo {call}(1); }}");
        let discarded = format!("function caller(): void {{ {call}(); }}");
        let before = project.analyze_edits_with_unused(
            &[("value.hack", declaration), ("caller.hack", &consumed)],
            None,
            true,
        );
        assert!(
            before
                .0
                .emitted_definition_issues
                .values()
                .all(Vec::is_empty)
        );
        let after =
            project.analyze_edits_with_unused(&[("caller.hack", &discarded)], Some(before), true);
        let kinds = after
            .0
            .emitted_definition_issues
            .values()
            .flatten()
            .map(|issue| issue.kind.clone())
            .collect::<FxHashSet<_>>();
        assert_eq!(
            kinds,
            FxHashSet::from_iter([
                IssueKind::UnusedReturnValue,
                IssueKind::UnusedOptionalParameter,
            ])
        );
        let restored =
            project.analyze_edits_with_unused(&[("caller.hack", &consumed)], Some(after), true);
        assert!(
            restored
                .0
                .emitted_definition_issues
                .values()
                .all(Vec::is_empty)
        );
        let removed = project.analyze_edits_with_unused(
            &[("caller.hack", "function caller(): void {}")],
            Some(restored),
            true,
        );
        assert!(
            removed
                .0
                .emitted_definition_issues
                .values()
                .all(Vec::is_empty)
        );
    }
}

#[test]
fn scanned_parse_errors_suspend_unused_definition_checks_until_fixed() {
    let project = Project::new();
    let before = project.analyze_edits_with_unused(
        &[
            ("value.hack", "function value(): int { return 1; }"),
            ("caller.hack", "function caller(): void { value(); }"),
        ],
        None,
        true,
    );
    let unused_return_count = |result: &AnalysisResult| {
        result
            .emitted_definition_issues
            .values()
            .flatten()
            .filter(|issue| issue.kind == IssueKind::UnusedReturnValue)
            .count()
    };
    assert_eq!(unused_return_count(&before.0), 1);

    let broken = project.analyze_edits_with_unused(
        &[("broken.hack", "function broken( {")],
        Some(before),
        true,
    );
    assert!(
        broken.0.has_invalid_hack_files,
        "Scanner errors must mark the analysis as incomplete"
    );
    assert!(
        broken
            .0
            .emitted_issues
            .values()
            .flatten()
            .any(|issue| issue.kind == IssueKind::InvalidHackFile)
    );
    assert!(
        broken
            .0
            .emitted_definition_issues
            .values()
            .all(Vec::is_empty)
    );

    // An unrelated edit must not lose the error or resume global diagnostics
    // while the invalid file remains unchanged.
    let still_broken = project.analyze_edits_with_unused(
        &[(
            "caller.hack",
            "function caller(): void { value(); value(); }",
        )],
        Some(broken),
        true,
    );
    assert!(still_broken.0.has_invalid_hack_files);
    assert!(
        still_broken
            .0
            .emitted_definition_issues
            .values()
            .all(Vec::is_empty)
    );

    let fixed = project.analyze_edits_with_unused(
        &[("broken.hack", "function fixed(): void {}")],
        Some(still_broken),
        true,
    );
    assert!(!fixed.0.has_invalid_hack_files);
    assert_eq!(unused_return_count(&fixed.0), 1);
}

#[test]
fn top_level_dependency_is_reanalyzed() {
    let project = Project::new();
    let caller = "function takes_int(int $x): void {}\ntakes_int(foo());\n";
    let before = project.analyze_edits(
        &[
            ("input.hack", caller),
            ("foo.hack", "function foo(): int { return 1; }"),
        ],
        None,
    );
    assert!(before.0.emitted_issues.values().all(Vec::is_empty));
    let after = project.analyze_edits(
        &[("foo.hack", "function foo(): string { return 'bad'; }")],
        Some(before),
    );
    assert!(
        after
            .0
            .emitted_issues
            .values()
            .flatten()
            .any(|issue| issue.kind == IssueKind::InvalidArgument),
        "issues: {:?}; references: {:?}",
        after.0.emitted_issues,
        after.0.symbol_references
    );
}

#[test]
fn deleted_dependency_clears_cached_definition_locations() {
    for caller in ["foo();\n", "function caller(): void { foo(); }\n"] {
        let project = Project::new();
        let source =
            format!("function stable(): void {{ bar(); }}\nfunction bar(): void {{}}\n{caller}");
        let before = project.analyze_edits(
            &[
                ("input.hack", &source),
                ("foo.hack", "function foo(): void {}"),
            ],
            None,
        );
        let after = project.analyze_edits(&[("foo.hack", "\n")], Some(before));
        assert!(
            after
                .0
                .emitted_issues
                .values()
                .flatten()
                .any(|issue| issue.kind == IssueKind::NonExistentFunction)
        );
        let locations = after
            .0
            .definition_locations
            .values()
            .flat_map(|locations| locations.values())
            .map(|symbol| after.1.interner.lookup(&symbol.0))
            .collect::<Vec<_>>();
        assert_eq!(
            locations,
            vec!["bar"],
            "the deleted target must be removed and the safe function's location preserved"
        );
    }
}

#[test]
fn deleted_class_is_removed_from_populated_return_types() {
    let project = Project::new();
    let before = project.analyze_edits(
        &[
            ("input.hack", "function foo(): A { return new A(); }"),
            ("a.hack", "final class A {}"),
        ],
        None,
    );
    let after = project.analyze_edits(&[("a.hack", "\n")], Some(before));
    let foo = after.1.interner.get("foo").unwrap();
    let return_type = after.1.codebase.functionlike_infos[&(foo, StrId::EMPTY)]
        .return_type
        .as_ref()
        .unwrap();
    assert!(matches!(
        &return_type.types[0],
        hakana_code_info::t_atomic::TAtomic::TReference { .. }
    ));
    assert!(
        after
            .0
            .definition_locations
            .values()
            .all(FxHashMap::is_empty)
    );
}

#[test]
fn watcher_event_without_previous_scan_falls_back_to_discovery() {
    let project = Project::new();
    fs::write(project.0.join("input.hack"), "function foo(): void {}").unwrap();
    let config = Arc::new(Config::new(
        project.0.to_string_lossy().into_owned(),
        FxHashSet::default(),
    ));
    let result = scanner::scan_files(
        &vec![config.root_dir.clone()],
        None,
        &config,
        1,
        false,
        "",
        &Arc::new(Interner::default()),
        None,
        Some(FxHashMap::default()),
        None,
        None,
    )
    .unwrap();
    assert!(
        result
            .interner
            .get(project.0.join("input.hack").to_str().unwrap())
            .is_some()
    );
}

impl Drop for Project {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn top_level_edit_matches_fresh_analysis() {
    let project = Project::new();
    let before = project.analyze("function foo(int $x): void {}\nfoo(1);\n", None);
    let source = "function foo(int $x): void {}\nfoo('bad');\n";
    let incremental = project.analyze(source, Some(before));
    let fresh = project.analyze(source, None);
    let kinds = |result: &AnalysisResult| {
        result
            .emitted_issues
            .values()
            .flatten()
            .map(|issue| issue.kind.to_string())
            .collect::<Vec<_>>()
    };
    assert!(!kinds(&fresh.0).is_empty());
    assert_eq!(kinds(&incremental.0), kinds(&fresh.0));
}

#[test]
fn fixing_parse_error_to_empty_file_clears_diagnostics() {
    let project = Project::new();
    let before = project.analyze("function broken( {", None);
    assert!(
        before
            .0
            .emitted_issues
            .values()
            .any(|issues| !issues.is_empty())
    );
    let after = project.analyze("\n", Some(before));
    assert!(after.0.emitted_issues.values().all(Vec::is_empty));
}

#[test]
fn removing_top_level_call_clears_definition_locations_and_references() {
    let project = Project::new();
    let before = project.analyze("function foo(): void {}\nfoo();\n", None);
    assert!(
        before
            .0
            .definition_locations
            .values()
            .any(|locations| !locations.is_empty())
    );
    let after = project.analyze("function foo(): void {}\n", Some(before));
    assert!(
        after
            .0
            .definition_locations
            .values()
            .all(FxHashMap::is_empty)
    );
    let file = after
        .1
        .interner
        .get(project.0.join("input.hack").to_str().unwrap())
        .unwrap();
    assert!(
        !after
            .0
            .symbol_references
            .symbol_references_to_symbols
            .contains_key(&(file, hakana_str::StrId::EMPTY))
    );
}

#[test]
fn deleted_file_removes_previous_resolved_names() {
    let project = Project::new();
    let before = project.analyze("function foo(): void {}\nfoo();", None);
    let path = project.0.join("input.hack").to_string_lossy().into_owned();
    let file = FilePath(before.1.interner.get(&path).unwrap());
    assert!(before.1.resolved_names.contains_key(&file));
    fs::remove_file(&path).unwrap();
    let config = Arc::new(Config::new(
        project.0.to_string_lossy().into_owned(),
        FxHashSet::default(),
    ));
    let after = scanner::scan_files(
        &vec![config.root_dir.clone()],
        None,
        &config,
        1,
        false,
        "",
        &Arc::new(Interner::default()),
        Some(before.1),
        Some(FxHashMap::from_iter([(path, FileStatus::Deleted)])),
        None,
        None,
    )
    .unwrap();
    assert!(!after.resolved_names.contains_key(&file));
}

#[test]
fn unchanged_test_only_method_keeps_its_class_references() {
    // `C::t` is the only caller of `callee` and `K::make`, and its signature is the only
    // reference to `S`. A change to `changed` analyzes `C` and `C::prod` again, but not
    // `C::t`. Then `C::t` stops calling `callee` and `K::make`.
    let functions = |signature: &str| {
        format!(
            "function changed({signature}): int {{ return 2; }}
            function callee(): int {{ return 1; }}
            final class K {{
                public static function make(): int {{ return 3; }}
            }}
            final class S {{}}"
        )
    };
    let class = |body: &str| {
        format!(
            r"final class C {{
                public static function prod(): int {{ return changed(); }}
                <<Hakana\TestOnly>>
                public static function t(?S $s = null): int {{ return {body}; }}
            }}

            <<__EntryPoint>>
            function main(): void {{ echo C::prod(); }}"
        )
    };
    let fresh = |functions: &str, class: &str| {
        Project::new()
            .analyze_all_issues(&[("functions.hack", functions), ("c.hack", class)], None)
            .1
    };
    let (before, after) = (functions(""), functions("?int $p = null"));
    let (calls, no_calls) = (class("callee() + K::make()"), class("0"));

    let project = Project::new();
    let (first, _) =
        project.analyze_all_issues(&[("functions.hack", &before), ("c.hack", &calls)], None);
    let (second, incremental) =
        project.analyze_all_issues(&[("functions.hack", &after)], Some(first));
    let expected = fresh(&after, &calls);
    let has = |text: &str| expected.iter().any(|issue| issue.contains(text));
    assert!(has("method K::make is only used in tests"), "{expected:?}");
    assert!(
        !has("function callee") && !has("class K ") && !has("class S "),
        "{expected:?}"
    );
    assert_eq!(incremental, expected);

    // The references that were added back go away with the calls.
    let (_, incremental) = project.analyze_all_issues(&[("c.hack", &no_calls)], Some(second));
    let expected = fresh(&after, &no_calls);
    assert!(
        expected
            .iter()
            .any(|issue| issue.contains("Unused function callee")),
        "{expected:?}"
    );
    assert_eq!(incremental, expected);
}

#[test]
fn kept_undefined_function_issue_suspends_unused_definition_checks() {
    let files = [
        (
            "used.hack",
            "<<__EntryPoint>>\nfunction main(): void { echo used(); }\nfunction used(): int { return 1; }",
        ),
        ("unused.hack", "function unused_fn(): int { return 2; }"),
        ("caller.hack", "function caller(): void { missing_fn(); }"),
        ("other.hack", "function other(): int { return 3; }"),
    ];
    let edit = [("other.hack", "function other(): int { return 4; }")];

    let project = Project::new();
    let (first, _) = project.analyze_all_issues(&files, None);
    // Only `other.hack` is analyzed again; the NonExistentFunction issue is kept.
    let (_, incremental) = project.analyze_all_issues(&edit, Some(first));

    let mut edited = files;
    edited[3] = edit[0];
    let (_, fresh) = Project::new().analyze_all_issues(&edited, None);
    assert!(
        fresh.len() == 1 && fresh[0].contains("NonExistentFunction"),
        "{fresh:?}"
    );
    assert_eq!(incremental, fresh);
}
