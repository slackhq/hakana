use chrono::{Datelike, Utc};
use hakana_analyzer::config::Config;
use hakana_code_info::analysis_result::{AnalysisResult, Replacement};
use hakana_code_info::classlike_info::ClassLikeInfo;
use hakana_code_info::code_location::{FilePath, HPos, StmtStart};
use hakana_code_info::codebase_info::symbols::SymbolKind;
use hakana_code_info::codebase_info::{CodebaseInfo, Symbols};
use hakana_code_info::functionlike_identifier::FunctionLikeIdentifier;
use hakana_code_info::functionlike_info::FunctionLikeInfo;
use hakana_code_info::issue::{Issue, IssueKind};
use hakana_code_info::member_visibility::MemberVisibility;
use hakana_code_info::property_info::{PropertyInfo, PropertyKind};
use hakana_str::{Interner, StrId};
use rustc_hash::{FxHashMap, FxHashSet};

use std::sync::Arc;

use crate::cst_edits::{CstFile, child, child_token, item_value, list_items};
use crate::file::VirtualFileSystem;
use hakana_parser::cst::{Node, SyntaxKind};

pub(crate) fn find_unused_definitions(
    analysis_result: &mut AnalysisResult,
    config: &Arc<Config>,
    codebase: &mut CodebaseInfo,
    interner: &Interner,
    ignored_paths: &Option<FxHashSet<String>>,
    filter: Option<&str>,
    file_system: &mut VirtualFileSystem,
) {
    // don't show unused definitions if we have any invalid Hack files
    if analysis_result.has_invalid_hack_files {
        for file_path in &analysis_result.changed_during_analysis_files {
            if let Some(file_system_info) = file_system.file_hashes_and_times.get_mut(file_path) {
                // reset the file info so the AST gets recomputed
                *file_system_info = (0, 0);
            }

            if let Some(file_info) = codebase.files.get_mut(file_path) {
                for node in file_info.ast_nodes.iter_mut() {
                    if node.children.is_empty() {
                        node.body_hash = None;
                    } else {
                        for node_child in node.children.iter_mut() {
                            node_child.body_hash = None;
                        }
                    }
                }
            }
        }
        return;
    }

    let has_undefined_symbols = analysis_result
        .issue_counts
        .get(&IssueKind::NonExistentClass)
        .unwrap_or(&0)
        > &0
        || analysis_result
            .issue_counts
            .get(&IssueKind::NonExistentFunction)
            .unwrap_or(&0)
            > &0;

    // don't show unused definitions if there are undefined symbols
    if has_undefined_symbols {
        return;
    }

    check_enum_exclusivity(analysis_result, codebase, interner, config);
    crate::unused_call_results::check(analysis_result, config, codebase, interner, ignored_paths);

    let referenced_symbols_and_members = analysis_result.symbol_references.back_references();
    let mut test_symbols = codebase
        .classlike_infos
        .iter()
        .filter(|(_, c)| c.user_defined && !c.is_production_code)
        .map(|(k, _)| (*k, StrId::EMPTY))
        .collect::<FxHashSet<_>>();
    test_symbols.extend(
        codebase
            .functionlike_infos
            .iter()
            .filter(|(_, c)| c.user_defined && !c.is_production_code)
            .map(|(k, _)| *k),
    );

    let mut referenced_symbols_and_members_in_production = FxHashSet::default();

    for (k, v) in &referenced_symbols_and_members {
        if !v.is_subset(&test_symbols) {
            referenced_symbols_and_members_in_production.insert(*k);
        }
    }

    if config
        .issues_to_fix
        .contains(&IssueKind::MissingIndirectServiceCallsAttribute)
        && !config.add_fixmes
    {
        add_service_calls_attributes(
            analysis_result,
            codebase,
            &referenced_symbols_and_members,
            config,
        );
    }

    let referenced_symbols_and_members = referenced_symbols_and_members
        .into_keys()
        .collect::<FxHashSet<_>>();

    let referenced_overridden_class_members = analysis_result
        .symbol_references
        .get_referenced_overridden_class_members();

    let mut referenced_overridden_class_members_in_production = FxHashSet::default();

    for (k, v) in &referenced_overridden_class_members {
        if !v.is_subset(&test_symbols) {
            referenced_overridden_class_members_in_production.insert(*k);
        }
    }

    let referenced_overridden_class_members = referenced_overridden_class_members
        .into_keys()
        .collect::<FxHashSet<_>>();

    // declarations to remove, planned on each file's lossless tree at the end
    let mut member_removals: FxHashMap<FilePath, FxHashSet<MemberRemoval>> = FxHashMap::default();

    'outer1: for (functionlike_name, functionlike_info) in &codebase.functionlike_infos {
        if functionlike_name.1 == StrId::EMPTY
            && functionlike_info.user_defined
            && !functionlike_info.dynamically_callable
            && !functionlike_info.generated
        {
            let pos = functionlike_info.name_location.as_ref().unwrap();
            let file_path = interner.lookup(&pos.file_path.0);

            if let Some(ignored_paths) = ignored_paths {
                for ignored_path in ignored_paths {
                    if file_path.matches(ignored_path.as_str()).count() > 0 {
                        continue 'outer1;
                    }
                }
            }

            if !referenced_symbols_and_members.contains(functionlike_name) {
                if functionlike_info
                    .suppressed_issues
                    .iter()
                    .any(|(i, _)| i == &IssueKind::UnusedFunction)
                {
                    continue;
                }

                if !config.allow_issue_kind_in_file(&IssueKind::UnusedFunction, file_path) {
                    continue;
                }

                let issue = Issue::new(
                    IssueKind::UnusedFunction,
                    format!("Unused function {}", interner.lookup(&functionlike_name.0)),
                    *pos,
                    &Some(FunctionLikeIdentifier::Function(functionlike_name.0)),
                );

                if config.issues_to_fix.contains(&issue.kind) && !config.add_fixmes {
                    let meta_start = &functionlike_info.meta_start;
                    let def_pos = &functionlike_info.def_location;
                    analysis_result
                        .replacements
                        .entry(pos.file_path)
                        .or_default()
                        .insert(
                            (meta_start.start_offset, def_pos.end_offset),
                            Replacement::TrimPrecedingWhitespace(
                                meta_start.start_offset + 1 - meta_start.start_column as u32,
                            ),
                        );
                }

                if config.can_add_issue(&issue) {
                    *analysis_result
                        .issue_counts
                        .entry(issue.kind.clone())
                        .or_insert(0) += 1;
                    analysis_result
                        .emitted_definition_issues
                        .entry(pos.file_path)
                        .or_default()
                        .push(issue);
                }
            } else if functionlike_info.is_production_code
                && !referenced_symbols_and_members_in_production.contains(functionlike_name)
                && config.allow_issue_kind_in_file(&IssueKind::OnlyUsedInTests, file_path)
            {
                let issue = Issue::new(
                    IssueKind::OnlyUsedInTests,
                    format!(
                        "Production-code function {} is only used in tests — if this is deliberate add the <<Hakana\\TestOnly>> or <<Hakana\\OnlyUsedInTests>> attribute",
                        interner.lookup(&functionlike_name.0)
                    ),
                    *pos,
                    &Some(FunctionLikeIdentifier::Function(functionlike_name.0)),
                );

                add_testonly_issue(analysis_result, config, pos, functionlike_info, issue);
            }
        }
    }

    let mut promoted_candidates = vec![];

    'outer2: for (classlike_name, classlike_info) in &codebase.classlike_infos {
        if classlike_info.user_defined && !classlike_info.generated {
            let pos = &classlike_info.name_location;
            let file_path = interner.lookup(&pos.file_path.0);

            if let Some(ignored_paths) = ignored_paths {
                for ignored_path in ignored_paths {
                    if file_path.matches(ignored_path.as_str()).count() > 0 {
                        continue 'outer2;
                    }
                }
            }

            if !referenced_symbols_and_members.contains(&(*classlike_name, StrId::EMPTY)) {
                let issue_kind = match classlike_info.kind {
                    SymbolKind::Interface => IssueKind::UnusedInterface,
                    SymbolKind::Trait => IssueKind::UnusedTrait,
                    _ => IssueKind::UnusedClass,
                };

                if !config.allow_issue_kind_in_file(&issue_kind, file_path)
                    || classlike_info
                        .suppressed_issues
                        .iter()
                        .any(|(i, _)| i == &issue_kind)
                {
                    continue;
                }

                let mut issue = Issue::new(
                    issue_kind,
                    format!(
                        "Unused {} {}",
                        match classlike_info.kind {
                            SymbolKind::Interface => "interface",
                            SymbolKind::Trait => "trait",
                            _ => "class, interface or enum",
                        },
                        interner.lookup(classlike_name),
                    ),
                    *pos,
                    &Some(FunctionLikeIdentifier::Function(*classlike_name)),
                );

                if config.issues_to_fix.contains(&issue.kind) && !config.add_fixmes {
                    let meta_start = &classlike_info.meta_start;
                    let def_pos = &classlike_info.def_location;
                    analysis_result
                        .replacements
                        .entry(pos.file_path)
                        .or_default()
                        .insert(
                            (meta_start.start_offset, def_pos.end_offset),
                            Replacement::TrimPrecedingWhitespace(
                                meta_start.start_offset + 1 - meta_start.start_column as u32,
                            ),
                        );
                }

                issue.insertion_start = Some(StmtStart {
                    offset: classlike_info.def_location.start_offset,
                    line: classlike_info.def_location.start_line,
                    column: classlike_info.def_location.start_column,
                    add_newline: true,
                });

                if config.can_add_issue(&issue) {
                    if config.add_fixmes && config.issues_to_fix.contains(&issue.kind) {
                        analysis_result
                            .replacements
                            .entry(pos.file_path)
                            .or_default()
                            .insert(
                                (
                                    classlike_info.def_location.start_offset,
                                    classlike_info.def_location.start_offset,
                                ),
                                Replacement::Substitute(format!(
                                    "/* HAKANA_FIXME[{}] gen:{} */\n",
                                    issue.kind.to_string(),
                                    Utc::now().format("%y%m%d")
                                )),
                            );
                    } else {
                        *analysis_result
                            .issue_counts
                            .entry(issue.kind.clone())
                            .or_insert(0) += 1;
                        analysis_result
                            .emitted_definition_issues
                            .entry(pos.file_path)
                            .or_default()
                            .push(issue);
                    }
                }
            } else {
                let mut classlike_only_used_in_tests = false;

                if classlike_info.is_production_code
                    && classlike_name != &StrId::HAKANA_TEST_ONLY
                    && classlike_name != &StrId::HAKANA_ONLY_USED_IN_TESTS
                    && !referenced_symbols_and_members_in_production
                        .contains(&(*classlike_name, StrId::EMPTY))
                {
                    classlike_only_used_in_tests = true;

                    if config.allow_issue_kind_in_file(&IssueKind::OnlyUsedInTests, file_path) {
                        let issue = Issue::new(
                            IssueKind::OnlyUsedInTests,
                            format!(
                                "Production-code class {} is only used in tests — if this is deliberate add the <<Hakana\\TestOnly>> or <<Hakana\\OnlyUsedInTests>> attribute",
                                interner.lookup(classlike_name)
                            ),
                            *pos,
                            &Some(FunctionLikeIdentifier::Function(*classlike_name)),
                        );

                        if config.can_add_issue(&issue) {
                            *analysis_result
                                .issue_counts
                                .entry(issue.kind.clone())
                                .or_insert(0) += 1;
                            analysis_result
                                .emitted_definition_issues
                                .entry(pos.file_path)
                                .or_default()
                                .push(issue);
                        }
                    }
                }

                for method_name_ptr in &classlike_info.methods {
                    if *method_name_ptr != StrId::EMPTY {
                        let method_name = interner.lookup(method_name_ptr);

                        if method_name.starts_with("__") {
                            continue;
                        }
                    }

                    let pair = (*classlike_name, *method_name_ptr);

                    if !referenced_symbols_and_members.contains(&pair)
                        && !referenced_overridden_class_members.contains(&pair)
                    {
                        if is_method_referenced_somewhere_else(
                            classlike_name,
                            method_name_ptr,
                            codebase,
                            classlike_info,
                            &referenced_symbols_and_members,
                        ) {
                            continue;
                        }

                        let functionlike_storage = codebase
                            .functionlike_infos
                            .get(&(*classlike_name, *method_name_ptr))
                            .unwrap();

                        let method_storage = functionlike_storage.method_info.as_ref().unwrap();

                        if functionlike_storage.overriding
                            && implements_required_protected_declaration(
                                classlike_name,
                                method_name_ptr,
                                classlike_info,
                                codebase,
                                &referenced_symbols_and_members,
                                &referenced_overridden_class_members,
                            )
                        {
                            continue;
                        }

                        // allow one-liner private construct statements that prevent instantiation
                        if *method_name_ptr == StrId::CONSTRUCT
                            && matches!(method_storage.visibility, MemberVisibility::Private)
                        {
                            let stmt_pos = &functionlike_storage.def_location;
                            if let Some(name_pos) = &functionlike_storage.name_location
                                && stmt_pos.end_line - name_pos.start_line <= 1
                            {
                                continue;
                            }
                        }

                        let issue =
                            if matches!(method_storage.visibility, MemberVisibility::Private)
                                || (matches!(
                                    method_storage.visibility,
                                    MemberVisibility::Protected
                                ) && method_storage.is_final
                                    && !functionlike_storage.overriding)
                            {
                                Issue::new(
                                    IssueKind::UnusedPrivateMethod,
                                    format!(
                                        "Unused method {}::{}",
                                        interner.lookup(classlike_name),
                                        interner.lookup(method_name_ptr)
                                    ),
                                    functionlike_storage.name_location.unwrap(),
                                    &Some(FunctionLikeIdentifier::Method(
                                        *classlike_name,
                                        *method_name_ptr,
                                    )),
                                )
                            } else if functionlike_storage.overriding {
                                Issue::new(
                                    IssueKind::UnusedInheritedMethod,
                                    format!(
                                        "Unused inherited method {}::{}",
                                        interner.lookup(classlike_name),
                                        interner.lookup(method_name_ptr)
                                    ),
                                    functionlike_storage.name_location.unwrap(),
                                    &Some(FunctionLikeIdentifier::Method(
                                        *classlike_name,
                                        *method_name_ptr,
                                    )),
                                )
                            } else {
                                Issue::new(
                                    IssueKind::UnusedPublicOrProtectedMethod,
                                    format!(
                                        "Unused public or protected method {}::{}",
                                        interner.lookup(classlike_name),
                                        interner.lookup(method_name_ptr)
                                    ),
                                    functionlike_storage.name_location.unwrap(),
                                    &Some(FunctionLikeIdentifier::Method(
                                        *classlike_name,
                                        *method_name_ptr,
                                    )),
                                )
                            };

                        if functionlike_storage
                            .suppressed_issues
                            .iter()
                            .any(|(i, _)| i == &issue.kind)
                        {
                            continue;
                        }

                        let file_path = interner.lookup(&pos.file_path.0);

                        if !config.allow_issue_kind_in_file(&issue.kind, file_path) {
                            continue;
                        }

                        // Removing an implementation of an abstract (or interface) method
                        // also requires removing that declaration, see below.
                        let parent_declaration_fixes = if config.issues_to_fix.contains(&issue.kind)
                            && !config.add_fixmes
                            && issue.kind == IssueKind::UnusedInheritedMethod
                        {
                            plan_abstract_declaration_removal(
                                classlike_name,
                                method_name_ptr,
                                classlike_info,
                                codebase,
                                interner,
                                config,
                                ignored_paths,
                                &referenced_symbols_and_members,
                                &referenced_overridden_class_members,
                            )
                        } else {
                            Some(vec![])
                        };

                        if config.issues_to_fix.contains(&issue.kind)
                            && !config.add_fixmes
                            && let Some(parent_declaration_fixes) = parent_declaration_fixes
                            && let Some(name_location) = functionlike_storage.name_location
                        {
                            member_removals
                                .entry(pos.file_path)
                                .or_default()
                                .insert(MemberRemoval::Declaration(name_location.start_offset));
                            for (file_path, removal) in parent_declaration_fixes {
                                member_removals
                                    .entry(file_path)
                                    .or_default()
                                    .insert(removal);
                            }
                        } else if config.can_add_issue(&issue) {
                            *analysis_result
                                .issue_counts
                                .entry(issue.kind.clone())
                                .or_insert(0) += 1;
                            analysis_result
                                .emitted_definition_issues
                                .entry(pos.file_path)
                                .or_default()
                                .push(issue);
                        }
                    } else if !classlike_only_used_in_tests
                        && classlike_info.is_production_code
                        && config.allow_issue_kind_in_file(&IssueKind::OnlyUsedInTests, file_path)
                        && !classlike_info
                            .suppressed_issues
                            .iter()
                            .any(|(issue, _)| matches!(issue, IssueKind::OnlyUsedInTests))
                        && !referenced_symbols_and_members_in_production
                            .contains(&(*classlike_name, *method_name_ptr))
                        && !referenced_overridden_class_members_in_production.contains(&pair)
                        && !is_method_referenced_somewhere_else(
                            classlike_name,
                            method_name_ptr,
                            codebase,
                            classlike_info,
                            &referenced_symbols_and_members_in_production,
                        )
                    {
                        let functionlike_storage = codebase
                            .functionlike_infos
                            .get(&(*classlike_name, *method_name_ptr))
                            .unwrap();

                        if functionlike_storage.is_production_code {
                            let issue = Issue::new(
                                IssueKind::OnlyUsedInTests,
                                format!(
                                    "Production-code method {}::{} is only used in tests — if this is deliberate add the <<Hakana\\TestOnly>> or <<Hakana\\OnlyUsedInTests>> attribute",
                                    interner.lookup(classlike_name),
                                    interner.lookup(method_name_ptr)
                                ),
                                functionlike_storage.name_location.unwrap(),
                                &Some(FunctionLikeIdentifier::Method(
                                    *classlike_name,
                                    *method_name_ptr,
                                )),
                            );

                            add_testonly_issue(
                                analysis_result,
                                config,
                                pos,
                                functionlike_storage,
                                issue,
                            );
                        }
                    }
                }

                // the properties of an attribute class are read through reflection
                let is_attribute_class = classlike_info
                    .all_parent_interfaces
                    .iter()
                    .any(StrId::is_hh_attribute_interface);

                for (property_name_ptr, property_storage) in &classlike_info.properties {
                    if is_attribute_class {
                        continue;
                    }

                    let pair = (*classlike_name, *property_name_ptr);

                    if !referenced_symbols_and_members.contains(&pair)
                        && !referenced_overridden_class_members.contains(&pair)
                        && !is_property_referenced_in_ancestor(
                            classlike_info,
                            property_name_ptr,
                            property_storage,
                            codebase,
                            &referenced_symbols_and_members,
                        )
                    {
                        let issue =
                            if matches!(property_storage.visibility, MemberVisibility::Private) {
                                Issue::new(
                                    IssueKind::UnusedPrivateProperty,
                                    format!(
                                        "Unused private property {}::${}",
                                        interner.lookup(classlike_name),
                                        interner.lookup(property_name_ptr)
                                    ),
                                    property_storage.pos.unwrap(),
                                    &Some(FunctionLikeIdentifier::Method(
                                        *classlike_name,
                                        *property_name_ptr,
                                    )),
                                )
                            } else if let PropertyKind::XhpAttribute { .. } = property_storage.kind
                            {
                                Issue::new(
                                    IssueKind::UnusedXhpAttribute,
                                    format!(
                                        "Unused XHP attribute {} in class {}",
                                        interner.lookup(property_name_ptr),
                                        interner.lookup(classlike_name),
                                    ),
                                    property_storage.pos.unwrap(),
                                    &Some(FunctionLikeIdentifier::Method(
                                        *classlike_name,
                                        *property_name_ptr,
                                    )),
                                )
                            } else {
                                Issue::new(
                                    IssueKind::UnusedPublicOrProtectedProperty,
                                    format!(
                                        "Unused public or protected property {}::${}",
                                        interner.lookup(classlike_name),
                                        interner.lookup(property_name_ptr)
                                    ),
                                    property_storage.pos.unwrap(),
                                    &Some(FunctionLikeIdentifier::Method(
                                        *classlike_name,
                                        *property_name_ptr,
                                    )),
                                )
                            };

                        if property_storage
                            .suppressed_issues
                            .as_ref()
                            .is_some_and(|suppressed| suppressed.contains_key(&issue.kind))
                        {
                            continue;
                        }

                        let file_path = interner.lookup(&pos.file_path.0);

                        if !config.allow_issue_kind_in_file(&issue.kind, file_path) {
                            continue;
                        }

                        if config.issues_to_fix.contains(&issue.kind)
                            && !config.add_fixmes
                            && property_storage.is_promoted
                        {
                            promoted_candidates.push(crate::promoted_property_fixer::Candidate {
                                class: *classlike_name,
                                property: *property_name_ptr,
                                issue,
                            });
                        } else if config.issues_to_fix.contains(&issue.kind) && !config.add_fixmes {
                            if let Some(name_pos) = property_storage.pos {
                                member_removals
                                    .entry(name_pos.file_path)
                                    .or_default()
                                    .insert(MemberRemoval::ListMember(name_pos.start_offset));
                            }
                        } else if config.can_add_issue(&issue) {
                            *analysis_result
                                .issue_counts
                                .entry(issue.kind.clone())
                                .or_insert(0) += 1;
                            analysis_result
                                .emitted_definition_issues
                                .entry(pos.file_path)
                                .or_default()
                                .push(issue);
                        }
                    }
                }
            }
        }
    }

    apply_member_removals(analysis_result, member_removals, interner);

    if !promoted_candidates.is_empty() {
        let analyzed = |path: &str| {
            filter.is_none_or(|filter| path.contains(filter))
                && config.allow_issues_in_file(path)
                && !ignored_paths
                    .as_ref()
                    .is_some_and(|paths| paths.iter().any(|ignored| path.contains(ignored)))
        };
        let unanalyzed_files = file_system
            .file_hashes_and_times
            .keys()
            .filter(|file| {
                let path = interner.lookup(&file.0);
                !path.ends_with(".hhi") && !analyzed(path)
            })
            .copied()
            .collect();
        // Call sites in vendor or generated code (where these issues are ignored) must
        // not be edited: the change would be lost, or would break the generator's output.
        let is_editable = |file_path: FilePath| {
            let path = interner.lookup(&file_path.0);
            config.allow_issue_kind_in_file(&IssueKind::UnusedPrivateProperty, path)
                && config
                    .allow_issue_kind_in_file(&IssueKind::UnusedPublicOrProtectedProperty, path)
                && !ignored_paths
                    .as_ref()
                    .is_some_and(|paths| paths.iter().any(|p| path.contains(p.as_str())))
        };
        for issue in crate::promoted_property_fixer::fix(
            analysis_result,
            codebase,
            interner,
            promoted_candidates,
            unanalyzed_files,
            &is_editable,
        ) {
            if config.can_add_issue(&issue) {
                *analysis_result
                    .issue_counts
                    .entry(issue.kind.clone())
                    .or_insert(0) += 1;
                analysis_result
                    .emitted_definition_issues
                    .entry(issue.pos.file_path)
                    .or_default()
                    .push(issue);
            }
        }
    }

    'outer2: for (type_name, type_definition_info) in &codebase.type_definitions {
        if type_definition_info.user_defined && !type_definition_info.generated {
            let pos = &type_definition_info.location;
            let file_path = interner.lookup(&pos.file_path.0);

            if let Some(ignored_paths) = ignored_paths {
                for ignored_path in ignored_paths {
                    if file_path.matches(ignored_path.as_str()).count() > 0 {
                        continue 'outer2;
                    }
                }
            }

            if !config.allow_issue_kind_in_file(&IssueKind::UnusedTypeDefinition, file_path) {
                continue;
            }

            if !referenced_symbols_and_members.contains(&(*type_name, StrId::EMPTY)) {
                let issue = Issue::new(
                    IssueKind::UnusedTypeDefinition,
                    format!("Unused type definition {}", interner.lookup(type_name)),
                    *pos,
                    &Some(FunctionLikeIdentifier::Function(*type_name)),
                );

                if config
                    .issues_to_fix
                    .contains(&IssueKind::UnusedTypeDefinition)
                {
                    analysis_result
                        .replacements
                        .entry(pos.file_path)
                        .or_default()
                        .insert(
                            (pos.start_offset, pos.end_offset),
                            Replacement::TrimPrecedingWhitespace(
                                pos.start_offset - (pos.start_column as u32 - 1),
                            ),
                        );
                }

                if config.can_add_issue(&issue) {
                    *analysis_result
                        .issue_counts
                        .entry(issue.kind.clone())
                        .or_insert(0) += 1;
                    analysis_result
                        .emitted_definition_issues
                        .entry(pos.file_path)
                        .or_default()
                        .push(issue);
                }
            }
        }
    }
}

fn add_service_calls_attributes(
    analysis_result: &mut AnalysisResult,
    codebase: &CodebaseInfo,
    referenced_symbols_and_members: &FxHashMap<(StrId, StrId), FxHashSet<(StrId, StrId)>>,
    config: &Arc<Config>,
) {
    // Get all services that are referenced in CallsService and IndirectlyCallsService attributes
    let mut all_services = FxHashSet::default();

    for functionlike_info in codebase.functionlike_infos.values() {
        for service in &functionlike_info.service_calls {
            all_services.insert(service.clone());
        }
        for service in &functionlike_info.transitive_service_calls {
            all_services.insert(service.clone());
        }
    }

    // For each service, identify functions that need to have IndirectlyCallsService attributes
    for service in all_services {
        // Find functions that directly call the service
        let direct_callers = codebase
            .functionlike_infos
            .iter()
            .filter(|(_, c)| {
                c.user_defined && c.is_production_code && c.service_calls.contains(&service)
            })
            .map(|(k, _)| *k)
            .collect::<FxHashSet<_>>();

        // Start with direct callers
        let mut all_service_callers = direct_callers.clone();
        let mut next_new_caller_ids = direct_callers.into_iter().collect::<Vec<_>>();

        // Find functions that transitively call the service (exhaustively, until no new callers found)
        while !next_new_caller_ids.is_empty() {
            let mut new_caller_ids = next_new_caller_ids;
            next_new_caller_ids = vec![];
            while let Some(new_caller_id) = new_caller_ids.pop() {
                let Some(back_refs) = referenced_symbols_and_members.get(&new_caller_id) else {
                    continue;
                };
                let back_refs = back_refs
                    .iter()
                    .filter(|k| {
                        !all_service_callers.contains(k)
                            && match codebase.functionlike_infos.get(*k) {
                                Some(functionlike_info) => {
                                    functionlike_info.is_production_code
                                        && !functionlike_info.generated
                                }
                                None => false,
                            }
                    })
                    .copied()
                    .collect::<FxHashSet<_>>();
                next_new_caller_ids.extend(back_refs.clone());
                all_service_callers.extend(back_refs);
            }
        }

        // Add IndirectlyCallsService attributes to functions that need them
        for k in all_service_callers {
            if let Some(functionlike_info) = codebase.functionlike_infos.get(&k) {
                // Skip if function already has the necessary attribute
                if !functionlike_info
                    .transitive_service_calls
                    .contains(&service)
                    && !functionlike_info.service_calls.contains(&service)
                {
                    let def_pos = functionlike_info.def_location;

                    // Only apply fixes if the issue type is in issues_to_fix
                    if config
                        .issues_to_fix
                        .contains(&IssueKind::MissingIndirectServiceCallsAttribute)
                        && !config.add_fixmes
                    {
                        analysis_result
                            .replacements
                            .entry(def_pos.file_path)
                            .or_default()
                            .insert(
                                (def_pos.start_offset, def_pos.start_offset),
                                Replacement::Substitute(format!(
                                    "<<\\Hakana\\IndirectlyCallsService('{}')>>\n{}",
                                    service,
                                    &"\t".repeat((def_pos.start_column as usize) - 1)
                                )),
                            );
                    }
                }
            }
        }
    }
}

fn add_testonly_issue(
    analysis_result: &mut AnalysisResult,
    config: &Config,
    pos: &HPos,
    functionlike_storage: &FunctionLikeInfo,
    issue: Issue,
) {
    if config.issues_to_fix.contains(&issue.kind) && !config.add_fixmes {
        let now = Utc::now();
        let def_pos = functionlike_storage.def_location;
        analysis_result
            .replacements
            .entry(pos.file_path)
            .or_default()
            .insert(
                (def_pos.start_offset, def_pos.start_offset),
                Replacement::Substitute(format!(
                    "<<\\Hakana\\TestOnly{}>>\n{}",
                    if config.add_date_comments {
                        format!(
                            "('Added automatically on {}-{}-{}')",
                            now.year(),
                            now.month(),
                            now.day(),
                        )
                    } else {
                        "".to_string()
                    },
                    &"\t".repeat((def_pos.start_column as usize) - 1)
                )),
            );
    } else if config.can_add_issue(&issue) {
        *analysis_result
            .issue_counts
            .entry(issue.kind.clone())
            .or_insert(0) += 1;
        analysis_result
            .emitted_definition_issues
            .entry(pos.file_path)
            .or_default()
            .push(issue);
    }
}

/// A property that redeclares an ancestor's is read wherever the ancestor's
/// is: `$this->title` in the parent class sees the child's value. The ancestor
/// may have the property from a trait, which is then where it is read.
fn is_property_referenced_in_ancestor(
    classlike_info: &ClassLikeInfo,
    property_name_ptr: &StrId,
    property_storage: &PropertyInfo,
    codebase: &CodebaseInfo,
    referenced_symbols_and_members: &FxHashSet<(StrId, StrId)>,
) -> bool {
    // A property of the class that redeclares one of a trait it uses (typically a
    // promoted constructor parameter) is the one the trait's methods read.
    if classlike_info.used_traits.iter().any(|used_trait| {
        referenced_symbols_and_members.contains(&(*used_trait, *property_name_ptr))
    }) {
        return true;
    }

    if matches!(property_storage.visibility, MemberVisibility::Private) {
        return false;
    }

    classlike_info
        .all_parent_classes
        .iter()
        .any(|parent_classlike| {
            let Some(declaring_classlike) = codebase
                .classlike_infos
                .get(parent_classlike)
                .and_then(|parent_info| parent_info.declaring_property_ids.get(property_name_ptr))
            else {
                return false;
            };

            referenced_symbols_and_members.contains(&(*declaring_classlike, *property_name_ptr))
                && codebase
                    .classlike_infos
                    .get(declaring_classlike)
                    .and_then(|declaring_info| declaring_info.properties.get(property_name_ptr))
                    .is_some_and(|parent_property| {
                        !matches!(parent_property.visibility, MemberVisibility::Private)
                    })
        })
}

fn is_method_referenced_somewhere_else(
    classlike_name: &StrId,
    method_name_ptr: &StrId,
    codebase: &CodebaseInfo,
    classlike_info: &ClassLikeInfo,
    referenced_symbols_and_members: &FxHashSet<(StrId, StrId)>,
) -> bool {
    if has_upstream_method_call(
        classlike_info,
        method_name_ptr,
        referenced_symbols_and_members,
        codebase,
    ) {
        return true;
    }

    // A call on an ancestor that doesn't declare the method (a suppressed
    // NonExistentMethod) still reaches this class's method at runtime.
    if classlike_info
        .all_parent_classes
        .iter()
        .chain(classlike_info.all_parent_interfaces.iter())
        .any(|ancestor| referenced_symbols_and_members.contains(&(*ancestor, *method_name_ptr)))
    {
        return true;
    }

    // An override of a method no known ancestor declares may override a native
    // method that the stubs leave out, which the runtime can call.
    if codebase
        .functionlike_infos
        .get(&(*classlike_name, *method_name_ptr))
        .is_some_and(|method| method.overriding)
        && !classlike_info
            .overridden_method_ids
            .contains_key(method_name_ptr)
        && classlike_info
            .all_parent_classes
            .iter()
            .chain(classlike_info.all_parent_interfaces.iter())
            .any(|ancestor| {
                codebase
                    .classlike_infos
                    .get(ancestor)
                    .is_some_and(|info| !info.user_defined)
            })
    {
        return true;
    }

    for descendant_classlike in codebase.get_all_descendants(classlike_name) {
        if let Some(descendant_classlike_storage) =
            codebase.classlike_infos.get(&descendant_classlike)
        {
            for parent_interface in &descendant_classlike_storage.all_parent_interfaces {
                if referenced_symbols_and_members.contains(&(*parent_interface, *method_name_ptr)) {
                    return true;
                }
            }
        }
    }

    for trait_user in get_trait_users(
        classlike_name,
        &codebase.symbols,
        &codebase.all_classlike_descendants,
    ) {
        if let Some(trait_user_classlike_info) = codebase.classlike_infos.get(&trait_user)
            && has_upstream_method_call(
                trait_user_classlike_info,
                method_name_ptr,
                referenced_symbols_and_members,
                codebase,
            )
        {
            return true;
        }
    }

    false
}

fn has_upstream_method_call(
    classlike_info: &ClassLikeInfo,
    method_name_ptr: &StrId,
    referenced_class_members: &FxHashSet<(StrId, StrId)>,
    codebase: &CodebaseInfo,
) -> bool {
    if let Some(parent_elements) = classlike_info.overridden_method_ids.get(method_name_ptr) {
        for parent_element in parent_elements {
            if let Some(ClassLikeInfo {
                user_defined: false,
                ..
            }) = codebase.classlike_infos.get(parent_element)
            {
                return true;
            }

            if referenced_class_members.contains(&(*parent_element, *method_name_ptr)) {
                return true;
            }
        }
    }

    false
}

fn get_trait_users(
    classlike_name: &StrId,
    symbols: &Symbols,
    all_classlike_descendants: &FxHashMap<StrId, FxHashSet<StrId>>,
) -> FxHashSet<StrId> {
    let mut base_set = FxHashSet::default();
    let mut traits = vec![*classlike_name];

    // traits that use each other are an error, which must not hang this
    while let Some(trait_name) = traits.pop() {
        if let Some(SymbolKind::Trait) = symbols.all.get(&trait_name)
            && let Some(trait_users) = all_classlike_descendants.get(&trait_name)
        {
            for trait_user in trait_users {
                if base_set.insert(*trait_user) {
                    traits.push(*trait_user);
                }
            }
        }
    }

    base_set
}

fn check_enum_exclusivity(
    analysis_result: &mut AnalysisResult,
    codebase: &CodebaseInfo,
    interner: &Interner,
    config: &Config,
) {
    // First pass: collect all abstract class constants with enum types
    let mut abstract_enum_constants: FxHashSet<(StrId, StrId, StrId)> = FxHashSet::default();

    for (class_name, class_info) in &codebase.classlike_infos {
        if !class_info.is_abstract {
            continue;
        }

        if !class_info.is_production_code {
            continue;
        }

        for (const_name, const_info) in &class_info.constants {
            if !const_info.is_abstract || const_info.defining_class != *class_name {
                continue;
            }

            // Check if the constant has an enum type
            if let Some(provided_type) = &const_info.provided_type {
                for atomic_type in &provided_type.types {
                    if let hakana_code_info::t_atomic::TAtomic::TEnum {
                        name: enum_name, ..
                    } = atomic_type
                        && let Some(enum_info) = codebase.classlike_infos.get(enum_name)
                        && matches!(
                            enum_info.kind,
                            hakana_code_info::codebase_info::symbols::SymbolKind::Enum
                        )
                    {
                        // Check if the constant allows non-exclusive enum values
                        if const_info.allow_non_exclusive_enum_values {
                            // This constant explicitly allows non-exclusive values, skip checks
                            continue;
                        }

                        if const_info
                            .suppressed_issues
                            .iter()
                            .any(|(issue, _)| issue == &IssueKind::ExclusiveEnumValueReused)
                        {
                            continue;
                        }

                        // Track this for exclusivity checking (we already know it has the exclusive attribute)
                        abstract_enum_constants.insert((*enum_name, *class_name, *const_name));
                    }
                }
            }
        }
    }

    // Second pass: check for concrete implementations and detect exclusivity violations
    for (enum_name, abstract_class_name, abstract_const_name) in abstract_enum_constants {
        // Find all concrete implementations of this abstract constant
        let mut implementations: FxHashMap<StrId, Vec<(StrId, HPos)>> = FxHashMap::default();

        for (class_name, class_info) in &codebase.classlike_infos {
            if class_info.is_abstract {
                continue;
            }

            if !class_info.is_production_code {
                continue;
            }

            if !class_info.all_parent_classes.contains(&abstract_class_name) {
                continue;
            }

            if let Some(const_info) = class_info.constants.get(&abstract_const_name) {
                if const_info
                    .suppressed_issues
                    .iter()
                    .any(|(issue, _)| issue == &IssueKind::ExclusiveEnumValueReused)
                {
                    continue;
                }

                if const_info.is_abstract {
                    continue;
                }

                if let Some(inferred_type) = &const_info.inferred_type
                    && let hakana_code_info::t_atomic::TAtomic::TEnumLiteralCase {
                        enum_name: literal_enum_name,
                        member_name,
                        ..
                    } = inferred_type
                    && *literal_enum_name == enum_name
                {
                    implementations
                        .entry(*member_name)
                        .or_default()
                        .push((*class_name, const_info.pos));
                }
            }
        }

        // Check for exclusivity violations
        for (enum_value, using_classes) in &implementations {
            if using_classes.len() > 1 {
                for (class_name, pos) in using_classes {
                    let issue = Issue::new(
                        IssueKind::ExclusiveEnumValueReused,
                        format!(
                            "Enum value {}::{} is used in multiple child classes for exclusive constant {}::{}. This value is also used in: {}. If this is intentional, add the <<Hakana\\AllowNonExclusiveEnumValues>> attribute to the abstract constant definition.",
                            interner.lookup(&enum_name),
                            interner.lookup(enum_value),
                            interner.lookup(&abstract_class_name),
                            interner.lookup(&abstract_const_name),
                            using_classes
                                .iter()
                                .filter(|(other_class, _)| other_class != class_name)
                                .map(|(other_class, _)| interner.lookup(other_class))
                                .collect::<Vec<_>>()
                                .join(", ")
                        ),
                        *pos,
                        &None,
                    );

                    if config.can_add_issue(&issue) {
                        *analysis_result
                            .issue_counts
                            .entry(issue.kind.clone())
                            .or_insert(0) += 1;
                        analysis_result
                            .emitted_issues
                            .entry(pos.file_path)
                            .or_default()
                            .push(issue);
                    }
                }
            }
        }
    }
}

/// A declaration for a fix to remove, identified by the offset of its name.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum MemberRemoval {
    /// A method (or function) declaration.
    Declaration(u32),
    /// A property or XHP attribute: one item of a declaration that can declare
    /// several (`private int $a, $b;`, `attribute string a, int b;`).
    ListMember(u32),
    /// The `__Override` attribute of the method.
    OverrideAttribute(u32),
}

/// Plans the removals on each file's lossless tree.
fn apply_member_removals(
    analysis_result: &mut AnalysisResult,
    member_removals: FxHashMap<FilePath, FxHashSet<MemberRemoval>>,
    interner: &Interner,
) {
    for (file_path, removals) in member_removals {
        let path = interner.lookup(&file_path.0);
        let Some(file) = CstFile::read(path) else {
            log::debug!("Not fixing {path}: it has no lossless tree");
            continue;
        };

        let mut edits = vec![];
        // items to remove from each list-like declaration, by the declaration's offset
        let mut list_removals: FxHashMap<usize, (&Node, &Node, Vec<usize>)> = FxHashMap::default();

        for removal in &removals {
            match *removal {
                MemberRemoval::Declaration(offset) => {
                    if let Some((node, _)) = file
                        .enclosing(offset, SyntaxKind::MethodishDeclaration)
                        .or_else(|| file.enclosing(offset, SyntaxKind::FunctionDeclaration))
                        && let Some(edit) = file.remove_declaration(node)
                    {
                        edits.push(edit);
                    }
                }
                MemberRemoval::ListMember(offset) => {
                    let found = [
                        (SyntaxKind::PropertyDeclaration, "declarators"),
                        (SyntaxKind::XHPClassAttributeDeclaration, "attributes"),
                    ]
                    .iter()
                    .find_map(|(kind, field)| {
                        let (declaration, _) = file.enclosing(offset, *kind)?;
                        Some((declaration, child(declaration, field)?))
                    });
                    let Some((declaration, list)) = found else {
                        continue;
                    };
                    let Some(index) = list_items(list).iter().position(|item| {
                        item.first_token()
                            .is_some_and(|first| first.start() <= offset as usize)
                            && item
                                .last_token()
                                .is_some_and(|last| offset as usize <= last.end())
                    }) else {
                        continue;
                    };
                    let start = declaration.first_token().map(|t| t.start()).unwrap_or(0);
                    list_removals
                        .entry(start)
                        .or_insert_with(|| (declaration, list, vec![]))
                        .2
                        .push(index);
                }
                MemberRemoval::OverrideAttribute(offset) => {
                    let Some((method, _)) =
                        file.enclosing(offset, SyntaxKind::MethodishDeclaration)
                    else {
                        continue;
                    };
                    let Some(specification) = child(method, "attribute") else {
                        continue;
                    };
                    let Some(attributes) = child(specification, "attributes") else {
                        continue;
                    };
                    let items = list_items(attributes);
                    let Some(index) = items.iter().position(|item| {
                        item_value(item)
                            .and_then(|call| child_token(call, "type_"))
                            .is_some_and(|name| file.text(name) == "__Override")
                    }) else {
                        continue;
                    };
                    if items.len() == 1 {
                        edits.extend(file.remove_node_keeping_comments(specification));
                    } else {
                        edits.extend(
                            file.remove_list_items_and_comments(attributes, &[index], false)
                                .unwrap_or_default(),
                        );
                    }
                }
            }
        }

        for (declaration, list, mut indices) in list_removals.into_values() {
            indices.sort_unstable();
            indices.dedup();
            if indices.len() == list_items(list).len() {
                edits.extend(file.remove_declaration(declaration));
            } else {
                edits.extend(
                    file.remove_list_items_and_comments(list, &indices, false)
                        .unwrap_or_default(),
                );
            }
        }

        // neighbouring declarations can both claim the blank line between them
        edits.sort_by_key(|((start, end), _)| (*start, *end));
        let mut merged: Vec<((u32, u32), Replacement)> = vec![];
        for ((start, end), replacement) in edits {
            if let Some(((_, previous_end), Replacement::Remove)) = merged.last_mut()
                && matches!(replacement, Replacement::Remove)
                && start <= *previous_end
            {
                *previous_end = (*previous_end).max(end);
                continue;
            }
            merged.push(((start, end), replacement));
        }

        let replacements = analysis_result.replacements.entry(file_path).or_default();
        for (range, replacement) in merged {
            replacements.insert(range, replacement);
        }
    }
}

/// An unused override of an abstract (or interface) method can only be removed
/// together with that declaration, otherwise its class no longer implements it. The
/// declaration is removable when nothing calls the method through it, which is the case
/// here (the override would not be unused otherwise). The other implementations that
/// are kept lose their `<<__Override>>`.
///
/// Returns the extra removals, or `None` if the override cannot be removed safely.
/// Hack lets a class call a protected method on any object when the class
/// descends from the class that first declared the method. So when an abstract
/// class declares a protected method, its subclasses can call that method on
/// their sibling subclasses (`CryptoProvider` declares `getValue`, and `Crypto`
/// calls it on a `CryptoValue`). Those calls reference only the sibling's
/// implementation, but they still need the abstract declaration. And while the
/// declaration stays, every concrete subclass has to keep implementing it.
fn implements_required_protected_declaration(
    classlike_name: &StrId,
    method_name: &StrId,
    classlike_info: &ClassLikeInfo,
    codebase: &CodebaseInfo,
    referenced_symbols_and_members: &FxHashSet<(StrId, StrId)>,
    referenced_overridden_class_members: &FxHashSet<(StrId, StrId)>,
) -> bool {
    let Some(parent_classes) = classlike_info.overridden_method_ids.get(method_name) else {
        return false;
    };

    parent_classes.iter().any(|parent_class| {
        let Some(parent_method) = codebase
            .functionlike_infos
            .get(&(*parent_class, *method_name))
            .and_then(|f| f.method_info.as_ref())
        else {
            return false;
        };

        if !parent_method.is_abstract
            || !matches!(parent_method.visibility, MemberVisibility::Protected)
        {
            return false;
        }

        codebase
            .get_all_descendants(parent_class)
            .into_iter()
            .any(|descendant| {
                if descendant == *classlike_name {
                    return false;
                }

                let Some(descendant_info) = codebase.classlike_infos.get(&descendant) else {
                    return false;
                };

                codebase
                    .functionlike_infos
                    .get(&(descendant, *method_name))
                    .and_then(|f| f.method_info.as_ref())
                    .is_some_and(|m| !m.is_abstract)
                    && (referenced_symbols_and_members.contains(&(descendant, *method_name))
                        || referenced_overridden_class_members
                            .contains(&(descendant, *method_name))
                        || is_method_referenced_somewhere_else(
                            &descendant,
                            method_name,
                            codebase,
                            descendant_info,
                            referenced_symbols_and_members,
                        ))
            })
    })
}

fn plan_abstract_declaration_removal(
    classlike_name: &StrId,
    method_name: &StrId,
    classlike_info: &ClassLikeInfo,
    codebase: &CodebaseInfo,
    interner: &Interner,
    config: &Config,
    ignored_paths: &Option<FxHashSet<String>>,
    referenced_symbols_and_members: &FxHashSet<(StrId, StrId)>,
    referenced_overridden_class_members: &FxHashSet<(StrId, StrId)>,
) -> Option<Vec<(FilePath, MemberRemoval)>> {
    let Some(parent_classes) = classlike_info.overridden_method_ids.get(method_name) else {
        return Some(vec![]);
    };

    let is_fixable_file = |file_path: &FilePath| {
        let path = interner.lookup(&file_path.0);
        config.allow_issue_kind_in_file(&IssueKind::UnusedInheritedMethod, path)
            && !ignored_paths
                .as_ref()
                .is_some_and(|paths| paths.iter().any(|p| path.contains(p.as_str())))
    };

    let mut removals = vec![];

    for parent_class in parent_classes {
        let parent_class_info = codebase.classlike_infos.get(parent_class)?;
        let parent_method = codebase
            .functionlike_infos
            .get(&(*parent_class, *method_name))?;
        let is_abstract = matches!(parent_class_info.kind, SymbolKind::Interface)
            || parent_method
                .method_info
                .as_ref()
                .is_some_and(|method_info| method_info.is_abstract);

        if !is_abstract {
            // the class keeps the inherited implementation
            continue;
        }

        if !parent_class_info.user_defined
            || parent_class_info.generated
            || parent_method.overriding
            || parent_class_info
                .overridden_method_ids
                .contains_key(method_name)
            || referenced_symbols_and_members.contains(&(*parent_class, *method_name))
            || !is_fixable_file(&parent_method.def_location.file_path)
        {
            return None;
        }

        // every other implementation of the declaration
        for descendant in codebase.get_all_descendants(parent_class) {
            if descendant == *classlike_name {
                continue;
            }

            let Some(implementation) = codebase.functionlike_infos.get(&(descendant, *method_name))
            else {
                continue;
            };

            let descendant_info = codebase.classlike_infos.get(&descendant)?;

            if implementation
                .method_info
                .as_ref()
                .is_some_and(|method_info| method_info.is_abstract)
                || descendant_info.generated
                || !descendant_info.user_defined
                || !is_fixable_file(&implementation.def_location.file_path)
            {
                return None;
            }

            let other_parents = descendant_info
                .overridden_method_ids
                .get(method_name)
                .map(|parents| parents.iter().any(|parent| parent != parent_class))
                .unwrap_or(false);

            if other_parents || !implementation.overriding {
                continue;
            }

            let implementation_is_kept = referenced_symbols_and_members
                .contains(&(descendant, *method_name))
                || referenced_overridden_class_members.contains(&(descendant, *method_name))
                || is_method_referenced_somewhere_else(
                    &descendant,
                    method_name,
                    codebase,
                    descendant_info,
                    referenced_symbols_and_members,
                );

            if !implementation_is_kept {
                // removed as unused in its own right
                continue;
            }

            let name_location = implementation.name_location?;
            removals.push((
                name_location.file_path,
                MemberRemoval::OverrideAttribute(name_location.start_offset),
            ));
        }

        let name_location = parent_method.name_location?;
        removals.push((
            name_location.file_path,
            MemberRemoval::Declaration(name_location.start_offset),
        ));
    }

    Some(removals)
}
