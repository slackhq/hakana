use crate::classlike_analyzer::ClassLikeAnalyzer;
use crate::custom_hook::AfterDefAnalysisData;
use crate::file_analyzer::InternalError;
use crate::function_analysis_data::FunctionAnalysisData;
use crate::functionlike_analyzer::FunctionLikeAnalyzer;
use crate::scope::BlockContext;
use crate::scope::loop_scope::LoopScope;
use crate::scope_analyzer::ScopeAnalyzer;
use crate::statements_analyzer::StatementsAnalyzer;
use crate::stmt_analyzer::AnalysisError;
use crate::{expression_analyzer, stmt_analyzer};
use hakana_code_info::analysis_result::AnalysisResult;
use hakana_code_info::classlike_info::ClassConstantType;
use hakana_code_info::codebase_info::CodebaseInfo;
use hakana_code_info::function_context::FunctionContext;
use hakana_code_info::issue::{Issue, IssueKind};
use hakana_code_info::t_atomic::{TAtomic, TNamedObject};
use hakana_code_info::t_union::TUnion;
use hakana_parser::aast;
use hakana_reflector::typehint_resolver::get_type_references_from_hint;
use hakana_str::StrId;
use rustc_hash::FxHashSet;

pub(crate) fn analyze(
    scope_analyzer: &dyn ScopeAnalyzer,
    statements_analyzer: &StatementsAnalyzer,
    def: &aast::Def,
    context: &mut BlockContext,
    loop_scope: &mut Option<LoopScope>,
    analysis_data: &mut FunctionAnalysisData,
    analysis_result: &mut AnalysisResult,
) -> Result<(), InternalError> {
    if statements_analyzer.get_config().in_codegen
        && !statements_analyzer.get_config().hooks.iter().any(|hook| {
            hook.can_codegen_def(
                statements_analyzer.interner,
                statements_analyzer.codebase,
                statements_analyzer.file_analyzer.resolved_names,
                def,
            )
        })
    {
        return Ok(());
    }

    match def {
        aast::Def::Fun(_) => {
            let file_analyzer = scope_analyzer.get_file_analyzer();
            let mut function_analyzer = FunctionLikeAnalyzer::new(file_analyzer);
            if let Err(AnalysisError::InternalError(error, pos)) =
                function_analyzer.analyze_fun(def.as_fun().unwrap(), analysis_result)
            {
                return Err(InternalError(error, pos));
            }
        }
        aast::Def::Class(boxed) => {
            let file_analyzer = scope_analyzer.get_file_analyzer();
            let mut class_analyzer = ClassLikeAnalyzer::new(file_analyzer);
            if let Err(AnalysisError::InternalError(error, pos)) =
                class_analyzer.analyze(boxed, statements_analyzer, analysis_result)
            {
                return Err(InternalError(error, pos));
            }
        }
        aast::Def::Typedef(boxed) => {
            let codebase = statements_analyzer.codebase;

            // `case type A = ?A`: a case type may refer to itself inside
            // another type (`vec<A>`, a shape, a tuple), which is something a
            // value can be checked for. As one of its own members it is not.
            if let Some(type_name) = statements_analyzer
                .file_analyzer
                .resolved_names
                .get(&(boxed.name.pos().start_offset() as u32))
                && let Some(type_definition) = codebase.type_definitions.get(type_name)
                && type_definition.is_case_type
                && type_definition.is_recursive
                && is_member_of_itself(codebase, type_name, &type_definition.actual_type)
            {
                analysis_data.maybe_add_issue(
                    Issue::new(
                        IssueKind::InvalidRecursiveType,
                        format!(
                            "This recursive case type is not supported. {} should not be at the top-level.",
                            statements_analyzer.interner.lookup(type_name)
                        ),
                        statements_analyzer.get_hpos(boxed.name.pos()),
                        &None,
                    ),
                    statements_analyzer.get_config(),
                    statements_analyzer.get_file_path_actual(),
                );
            }

            // Collect goto-definition locations for types referenced in the typedef
            if statements_analyzer
                .get_config()
                .collect_goto_definition_locations
            {
                let resolved_names = statements_analyzer.file_analyzer.resolved_names;
                let file_path = *statements_analyzer.get_file_path();
                let file_def_locations = analysis_result
                    .definition_locations
                    .entry(file_path)
                    .or_default();

                let type_refs = get_type_references_from_hint(&boxed.runtime_type, resolved_names);
                for (name, start_offset, end_offset) in type_refs {
                    file_def_locations.insert(
                        (start_offset as u32, end_offset as u32),
                        (name, StrId::EMPTY),
                    );
                }
            }
        }
        aast::Def::NamespaceUse(_) => {
            // already handled
        }
        aast::Def::Stmt(boxed) => {
            if let Err(AnalysisError::InternalError(error, pos)) = stmt_analyzer::analyze(
                statements_analyzer,
                boxed,
                analysis_data,
                context,
                loop_scope,
            ) {
                return Err(InternalError(error, pos));
            }
        }
        aast::Def::Constant(boxed) => {
            let mut function_context = FunctionContext::new();
            function_context.calling_class = Some(
                if let Some(resolved_name) = statements_analyzer
                    .file_analyzer
                    .resolved_names
                    .get(&(boxed.name.pos().start_offset() as u32))
                {
                    *resolved_name
                } else {
                    return Err(InternalError(
                        "Could not resolve constant name".to_string(),
                        statements_analyzer.get_hpos(boxed.name.pos()),
                    ));
                },
            );

            let mut context = BlockContext::new(function_context);

            if let Err(AnalysisError::InternalError(error, pos)) = expression_analyzer::analyze(
                statements_analyzer,
                &boxed.value,
                analysis_data,
                &mut context,
                true,
            ) {
                return Err(InternalError(error, pos));
            }
        }
        aast::Def::Namespace(_) => {
            // already handled?
        }
        aast::Def::FileAttributes(_) => {
            // not sure
        }
        aast::Def::Module(_) => {
            // a module declaration has nothing to analyse
        }
        aast::Def::ClassAlias(boxed) => {
            analysis_data.maybe_add_issue(
                Issue::new(
                    IssueKind::UnrecognizedStatement,
                    "Class alias analysis is not supported".to_string(),
                    statements_analyzer.get_hpos(boxed.name.pos()),
                    &None,
                ),
                statements_analyzer.get_config(),
                statements_analyzer.get_file_path_actual(),
            );
        }
        aast::Def::SetModule(_) => {
            // `module foo;` – module membership is not something Hakana checks
        }
    }

    for hook in &statements_analyzer.get_config().hooks {
        hook.after_def_analysis(
            analysis_data,
            analysis_result,
            AfterDefAnalysisData {
                statements_analyzer,
                def,
                context,
            },
        );
    }

    Ok(())
}

/// Whether a type alias is one of the types its own definition is a union
/// of, looking through the aliases and type constants that are.
fn is_member_of_itself(codebase: &CodebaseInfo, type_name: &StrId, definition: &TUnion) -> bool {
    let mut seen_aliases = FxHashSet::default();
    let mut seen_type_constants = FxHashSet::default();
    let mut members = definition.types.iter().collect::<Vec<_>>();

    while let Some(member) = members.pop() {
        match member {
            TAtomic::TTypeAlias { name, .. } | TAtomic::TReference { name, .. } => {
                if name == type_name {
                    return true;
                }

                if seen_aliases.insert(*name)
                    && let Some(member_definition) = codebase.type_definitions.get(name)
                {
                    members.extend(member_definition.actual_type.types.iter());
                }
            }
            TAtomic::TClassTypeConstant {
                class_type,
                member_name,
                ..
            } => {
                if let TAtomic::TNamedObject(TNamedObject {
                    name: class_name, ..
                })
                | TAtomic::TReference {
                    name: class_name, ..
                } = &**class_type
                    && seen_type_constants.insert((*class_name, *member_name))
                    && let Some(
                        ClassConstantType::Concrete(constant_type)
                        | ClassConstantType::Abstract(Some(constant_type)),
                    ) = codebase
                        .classlike_infos
                        .get(class_name)
                        .and_then(|classlike_info| classlike_info.type_constants.get(member_name))
                {
                    members.extend(constant_type.types.iter());
                }
            }
            _ => {}
        }
    }

    false
}
