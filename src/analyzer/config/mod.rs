use std::{
    error::Error,
    hash::{Hash, Hasher},
    path::Path,
    sync::Arc,
};

use hakana_code_info::{
    data_flow::{
        graph::{GraphKind, WholeProgramKind},
        tainted_node::TaintedNode,
    },
    issue::{Issue, IssueKind},
    taint::{SinkType, SourceType},
};
use hakana_str::{Interner, StrId};
use rustc_hash::{FxHashMap, FxHashSet, FxHasher};

use crate::custom_hook::CustomHook;

pub mod json_config;

#[derive(Debug)]
pub struct Config {
    pub migration_symbols: FxHashMap<String, String>,
    pub in_migration: bool,
    pub in_codegen: bool,
    pub find_unused_expressions: bool,
    pub find_unused_definitions: bool,
    pub allowed_issues: Option<FxHashSet<IssueKind>>,
    pub issues_to_fix: FxHashSet<IssueKind>,
    /// Optional rollout allowlist: fully qualified function/method + "::$parameter".
    pub parameter_fix_allowlist: Option<FxHashSet<String>>,
    pub graph_kind: GraphKind,
    pub ignore_files: Vec<String>,
    pub test_files: Vec<glob::Pattern>,
    pub ignore_issue_patterns: FxHashMap<IssueKind, Vec<glob::Pattern>>,
    pub ignore_all_issues_in_patterns: Vec<glob::Pattern>,
    pub banned_builtin_functions: FxHashMap<StrId, StrId>,
    pub security_config: SecurityConfig,
    pub root_dir: String,
    pub hooks: Vec<Arc<dyn CustomHook>>,
    pub ignore_mixed_issues: bool,
    pub add_fixmes: bool,
    pub remove_fixmes: bool,
    pub add_date_comments: bool,
    pub all_custom_issues: FxHashSet<String>,
    pub ast_diff: bool,
    pub max_changes_allowed: usize,
    pub collect_goto_definition_locations: bool,
    pub analyze_cyclomatic_complexity: bool,
    pub cyclomatic_complexity_threshold: u32,
    pub cyclomatic_complexity_file_patterns: Vec<glob::Pattern>,
    pub strict_falsable_types: bool,
    pub plugin_config: FxHashMap<String, serde_json::Value>,
    /// Hash of the raw config file this was loaded from (0 if none) — see `cache_fingerprint`
    pub config_file_hash: u64,
}

#[derive(Clone, Debug)]
pub struct SecurityConfig {
    pub ignore_test_files: bool,
    ignore_patterns: Vec<glob::Pattern>,
    ignore_sink_files: FxHashMap<String, Vec<glob::Pattern>>,
    pub max_depth: u8,
}

impl Default for SecurityConfig {
    fn default() -> Self {
        Self::new()
    }
}

impl SecurityConfig {
    /// The "SourceType -> SinkType" pairs of `ignore_sink_files`, with their file patterns.
    pub fn ignore_sink_files(&self) -> &FxHashMap<String, Vec<glob::Pattern>> {
        &self.ignore_sink_files
    }

    pub fn new() -> Self {
        Self {
            ignore_test_files: false,
            ignore_patterns: Vec::new(),
            ignore_sink_files: FxHashMap::default(),
            max_depth: 40,
        }
    }
}

impl Config {
    pub fn new(root_dir: String, all_custom_issues: FxHashSet<String>) -> Self {
        Self {
            root_dir,
            find_unused_expressions: false,
            find_unused_definitions: false,
            ignore_mixed_issues: false,
            allowed_issues: None,
            migration_symbols: FxHashMap::default(),
            graph_kind: GraphKind::FunctionBody,
            ignore_files: Vec::new(),
            test_files: Vec::new(),
            ignore_issue_patterns: FxHashMap::default(),
            ignore_all_issues_in_patterns: vec![],
            security_config: SecurityConfig::new(),
            issues_to_fix: FxHashSet::default(),
            parameter_fix_allowlist: None,
            hooks: vec![],
            add_fixmes: false,
            remove_fixmes: false,
            all_custom_issues,
            ast_diff: false,
            in_migration: false,
            in_codegen: false,
            add_date_comments: true,
            banned_builtin_functions: FxHashMap::default(),
            max_changes_allowed: 5000,
            collect_goto_definition_locations: false,
            analyze_cyclomatic_complexity: false,
            cyclomatic_complexity_threshold: 0,
            cyclomatic_complexity_file_patterns: Vec::new(),
            strict_falsable_types: false,
            plugin_config: FxHashMap::default(),
            config_file_hash: 0,
        }
    }

    /// A fingerprint of every setting that changes what a run scans or reports. It forms
    /// part of the on-disk cache key, so results cached under one configuration are never
    /// reused under another (e.g. after editing hakana.json or toggling `--find-unused-expressions`).
    pub fn cache_fingerprint(&self) -> u64 {
        fn hash_sorted(mut strings: Vec<String>, hasher: &mut FxHasher) {
            strings.sort();
            strings.hash(hasher);
        }

        let mut hasher = FxHasher::default();

        self.config_file_hash.hash(&mut hasher);
        self.find_unused_expressions.hash(&mut hasher);
        self.find_unused_definitions.hash(&mut hasher);
        self.ignore_mixed_issues.hash(&mut hasher);
        self.add_fixmes.hash(&mut hasher);
        self.remove_fixmes.hash(&mut hasher);
        if let Some(parameters) = &self.parameter_fix_allowlist {
            hash_sorted(parameters.iter().cloned().collect(), &mut hasher);
        }
        self.in_migration.hash(&mut hasher);
        self.in_codegen.hash(&mut hasher);
        self.collect_goto_definition_locations.hash(&mut hasher);
        self.analyze_cyclomatic_complexity.hash(&mut hasher);
        self.cyclomatic_complexity_threshold.hash(&mut hasher);

        match &self.graph_kind {
            GraphKind::FunctionBody => 0u8,
            GraphKind::WholeProgram(WholeProgramKind::Taint) => 1u8,
            GraphKind::WholeProgram(WholeProgramKind::Query) => 2u8,
        }
        .hash(&mut hasher);

        self.allowed_issues.is_some().hash(&mut hasher);
        hash_sorted(
            self.allowed_issues
                .iter()
                .flatten()
                .map(|issue| issue.to_string())
                .collect(),
            &mut hasher,
        );
        hash_sorted(
            self.issues_to_fix
                .iter()
                .map(|issue| issue.to_string())
                .collect(),
            &mut hasher,
        );
        hash_sorted(
            self.migration_symbols
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect(),
            &mut hasher,
        );
        hash_sorted(
            self.cyclomatic_complexity_file_patterns
                .iter()
                .map(|pattern| pattern.as_str().to_string())
                .collect(),
            &mut hasher,
        );

        hasher.finish()
    }

    /// Get the root path of the project being analyzed.
    pub fn root_path(&self) -> &Path {
        Path::new(&self.root_dir)
    }

    pub fn update_from_file(
        &mut self,
        cwd: &String,
        config_path: &Path,
        interner: &mut Interner,
    ) -> Result<(), Box<dyn Error>> {
        let json_config = json_config::read_from_file(config_path)?;

        // any change to the file must invalidate cached analysis results
        let mut hasher = FxHasher::default();
        std::fs::read(config_path)?.hash(&mut hasher);
        self.config_file_hash = hasher.finish();

        self.ignore_files = json_config
            .ignore_files
            .into_iter()
            .map(|v| format!("{}/{}", cwd, v))
            .collect();

        self.test_files = json_config
            .test_files
            .into_iter()
            .map(|v| glob::Pattern::new(&format!("{}/{}", cwd, v)).unwrap())
            .collect();

        self.ignore_issue_patterns = json_config
            .ignore_issue_files
            .iter()
            .filter(|(k, _)| *k != "*")
            .map(|(k, v)| {
                Ok((
                    IssueKind::from_str_custom(k.as_str(), &self.all_custom_issues)?,
                    v.iter()
                        .map(|v| glob::Pattern::new(&format!("{}/{}", cwd, v)).unwrap())
                        .collect(),
                ))
            })
            .collect::<Result<FxHashMap<_, _>, String>>()?;

        if let Some(v) = json_config.ignore_issue_files.get("*") {
            self.ignore_all_issues_in_patterns = v
                .iter()
                .map(|v| glob::Pattern::new(&format!("{}/{}", cwd, v)).unwrap())
                .collect();
        }

        self.allowed_issues = if json_config.allowed_issues.is_empty() {
            None
        } else {
            Some(
                json_config
                    .allowed_issues
                    .into_iter()
                    .map(|s| IssueKind::from_str_custom(s.as_str(), &self.all_custom_issues))
                    .collect::<Result<FxHashSet<_>, String>>()?,
            )
        };

        self.banned_builtin_functions = json_config
            .banned_builtin_functions
            .into_iter()
            .map(|(k, v)| (interner.intern(k), interner.intern(v)))
            .collect();

        self.security_config.ignore_test_files = json_config.security_analysis.ignore_test_files;
        self.security_config.ignore_patterns = json_config
            .security_analysis
            .ignore_files
            .into_iter()
            .map(|v| glob::Pattern::new(&format!("{}/{}", cwd, v)).unwrap())
            .collect();
        for pair in json_config.security_analysis.ignore_sink_files.keys() {
            let valid = pair.split_once(" -> ").is_some_and(|(source, sink)| {
                hakana_code_info::taint::string_to_source_types(source.to_string()).is_some()
                    && sink != "*"
                    && !hakana_code_info::taint::string_to_sink_types(sink.to_string()).is_empty()
            });
            if !valid {
                return Err(format!("Invalid security_analysis.ignore_sink_files key {pair:?}: expected an exact \"SourceType -> SinkType\" pair").into());
            }
        }
        self.security_config.ignore_sink_files = json_config
            .security_analysis
            .ignore_sink_files
            .into_iter()
            .map(|(k, v)| {
                (
                    k,
                    v.into_iter()
                        .map(|v| glob::Pattern::new(&format!("{}/{}", cwd, v)).unwrap())
                        .collect(),
                )
            })
            .collect();
        self.security_config.max_depth = json_config
            .security_analysis
            .max_depth
            .unwrap_or(SecurityConfig::default().max_depth);
        if self.security_config.max_depth == 0 {
            return Err("security_analysis.max_depth must be greater than zero".into());
        }

        self.strict_falsable_types = json_config.strict_falsable_types;

        self.plugin_config = json_config.plugins;

        Ok(())
    }

    pub fn can_add_issue(&self, issue: &Issue) -> bool {
        if let Some(issue_filter) = &self.allowed_issues
            && !issue_filter.contains(&issue.kind)
        {
            return false;
        }

        true
    }

    pub fn allow_issues_in_file(&self, file: &str) -> bool {
        for ignore_pattern in &self.ignore_all_issues_in_patterns {
            if ignore_pattern.matches(file) {
                return false;
            }
        }

        true
    }

    pub fn allow_issue_kind_in_file(&self, issue_kind: &IssueKind, file: &str) -> bool {
        // The config key "TaintedData" applies to all sink kinds. strum parses
        // the enum's payload as its default (HtmlTag), not as a wildcard.
        let config_kind = match issue_kind {
            IssueKind::TaintedData(_) => &IssueKind::TaintedData(Box::default()),
            kind => kind,
        };
        if let Some(issue_entries) = self.ignore_issue_patterns.get(config_kind) {
            for ignore_file_pattern in issue_entries {
                if ignore_file_pattern.matches(file) {
                    return false;
                }
            }
        }

        true
    }

    pub fn allow_taints_in_file(&self, file: &str) -> bool {
        if self.security_config.ignore_test_files && self.test_files.iter().any(|p| p.matches(file))
        {
            return false;
        }
        for ignore_file_pattern in &self.security_config.ignore_patterns {
            if ignore_file_pattern.matches(file) {
                return false;
            }
        }

        true
    }

    pub fn allow_data_from_source_in_file(
        &self,
        source_type: &SourceType,
        sink_type: &SinkType,
        node: &TaintedNode,
        interner: &Interner,
    ) -> bool {
        let str_type = source_type.to_string() + " -> " + &sink_type.to_string();

        if let Some(ignore_patterns) = self.security_config.ignore_sink_files.get(&str_type) {
            let mut previous = node;

            loop {
                if let Some(pos) = &previous.pos {
                    for ignore_pattern in ignore_patterns {
                        if ignore_pattern.matches(interner.lookup(&pos.file_path.0)) {
                            return false;
                        }
                    }
                }

                if let Some(more_previous) = &previous.previous {
                    previous = more_previous;
                } else {
                    return true;
                }
            }
        }

        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load(json: &str) -> Result<Config, Box<dyn Error>> {
        let path = std::env::temp_dir().join(format!(
            "hakana-security-config-{}-{}.json",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
        ));
        std::fs::write(&path, json)?;
        let mut config = Config::new("project".into(), FxHashSet::default());
        let result = config.update_from_file(&"project".into(), &path, &mut Interner::default());
        std::fs::remove_file(path)?;
        result?;
        Ok(config)
    }

    #[test]
    fn test_file_exclusion_requires_explicit_security_opt_in() {
        let default =
            load(r#"{"test_files":["src/**/testing/**"],"security_analysis":{}}"#).unwrap();
        assert!(default.allow_taints_in_file("project/src/api/testing/Fake.hack"));
        let opted_in = load(r#"{"test_files":["src/**/testing/**"],"security_analysis":{"ignore_test_files":true}}"#).unwrap();
        assert!(!opted_in.allow_taints_in_file("project/src/api/testing/Fake.hack"));
        assert!(opted_in.allow_taints_in_file("project/src/api/Handler.hack"));
    }

    #[test]
    fn tainted_data_config_filter_covers_all_sink_kinds_only_in_matching_files() {
        let config = load(r#"{"ignore_issue_files":{"TaintedData":["reviewed.hack"]}}"#).unwrap();
        for sink in [SinkType::HtmlTag, SinkType::Sql, SinkType::CurlUri] {
            assert!(!config.allow_issue_kind_in_file(
                &IssueKind::TaintedData(Box::new(sink.clone())),
                "project/reviewed.hack"
            ));
            assert!(config.allow_issue_kind_in_file(
                &IssueKind::TaintedData(Box::new(sink)),
                "project/other.hack"
            ));
        }
        assert!(config.allow_issue_kind_in_file(
            &IssueKind::InvalidSecurityAnnotation,
            "project/reviewed.hack"
        ));
    }

    #[test]
    fn misspelled_security_pairs_fail_configuration_loading() {
        assert!(load(r#"{"security_analysis":{"ignore_sink_files":{"UriRequestHeader -> CurlURL":["reviewed.hack"]}}}"#).is_err());
        assert!(load(r#"{"security_analysis":{"ignore_sink_files":{"UriRequestHeader->CurlUri":["reviewed.hack"]}}}"#).is_err());
        assert!(load(r#"{"security_analysis":{"ignore_sink_files":{"UriRequestHeader -> CurlUri":["reviewed.hack"]}}}"#).is_ok());
    }
}
