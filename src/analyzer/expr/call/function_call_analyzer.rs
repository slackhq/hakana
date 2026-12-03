use hakana_code_info::analysis_result::Replacement;
use hakana_code_info::codebase_info::CodebaseInfo;
use hakana_code_info::functionlike_info::FunctionLikeInfo;
use hakana_code_info::member_visibility::MemberVisibility;
use hakana_code_info::method_identifier::MethodIdentifier;
use hakana_code_info::t_atomic::{DictKey, TAtomic, TGenericParam, TNamedObject};
use hakana_code_info::t_union::TUnion;
use hakana_code_info::ttype::comparison::union_type_comparator;
use hakana_code_info::ttype::{get_int, get_void};
use hakana_code_info::{EFFECT_WRITE_LOCAL, EFFECT_WRITE_PROPS, VarId};
use hakana_str::StrId;
use rustc_hash::{FxHashMap, FxHashSet};
use std::rc::Rc;

use crate::expr::call::arguments_analyzer;
use crate::expr::call_analyzer::{apply_effects, check_template_result, test_only_call_issue};
use crate::expr::{echo_analyzer, exit_analyzer, expression_identifier, isset_analyzer};
use crate::function_analysis_data::FunctionAnalysisData;
use crate::reconciler;
use crate::scope::BlockContext;
use crate::scope::control_action::ControlAction;
use crate::scope_analyzer::ScopeAnalyzer;
use crate::statements_analyzer::StatementsAnalyzer;
use crate::stmt_analyzer::AnalysisError;
use crate::{expression_analyzer, formula_generator};
use hakana_code_info::assertion::Assertion;
use hakana_code_info::data_flow::graph::GraphKind;
use hakana_code_info::functionlike_identifier::FunctionLikeIdentifier;
use hakana_code_info::issue::{Issue, IssueKind};
use hakana_code_info::taint::SinkType;
use hakana_code_info::ttype::template::TemplateResult;
use hakana_parser::aast;
use hakana_parser::aast::Pos;
use indexmap::IndexMap;

use super::function_call_return_type_fetcher;

pub(crate) fn analyze(
    statements_analyzer: &StatementsAnalyzer,
    expr: (
        (&Pos, &aast::Id_),
        &[aast::Targ],
        &[aast::Argument],
        &Option<aast::Expr>,
    ),
    pos: &Pos,
    analysis_data: &mut FunctionAnalysisData,
    context: &mut BlockContext,
    is_sub_expression: bool,
) -> Result<(), AnalysisError> {
    let name = expr.0.1;

    let resolved_names = statements_analyzer.file_analyzer.resolved_names;

    // we special-case this because exit is used in
    // `as` ternaries where the positions may be fake
    if name == "exit" || name == "die" {
        exit_analyzer::analyze(statements_analyzer, expr.2, pos, analysis_data, context)?;
        return Ok(());
    }

    // we special-case this because isset is used in
    // null coalesce ternaries where the positions may be fake
    if name == "isset" && !expr.2.is_empty() {
        for arg in expr.2.iter() {
            isset_analyzer::analyze(
                statements_analyzer,
                arg.to_expr_ref(),
                pos,
                analysis_data,
                context,
            )?;
        }

        return Ok(());
    }

    if (name == "unset" || name == "\\unset") && !expr.2.is_empty() {
        let first_arg = &expr.2.first().unwrap().to_expr_ref();
        context.inside_unset = true;
        expression_analyzer::analyze(statements_analyzer, first_arg, analysis_data, context, true)?;
        context.inside_unset = false;
        analysis_data.expr_effects.insert(
            (pos.start_offset() as u32, pos.end_offset() as u32),
            EFFECT_WRITE_LOCAL,
        );
        analysis_data.combine_effects(first_arg.pos(), pos, pos);
        analysis_data.set_expr_type(pos, get_void());

        return Ok(());
    }

    if name == "echo" {
        return echo_analyzer::analyze(statements_analyzer, expr.2, pos, analysis_data, context);
    }

    let name = if name == "\\in_array" {
        StrId::IN_ARRAY
    } else if let Some(fq_name) = resolved_names.get(&(expr.0.0.start_offset() as u32)) {
        *fq_name
    } else {
        return Err(AnalysisError::InternalError(
            "Cannot resolve function name".to_string(),
            statements_analyzer.get_hpos(pos),
        ));
    };

    let codebase = statements_analyzer.codebase;

    let function_storage =
        if let Some(function_storage) = codebase.functionlike_infos.get(&(name, StrId::EMPTY)) {
            function_storage
        } else {
            let interned_name = statements_analyzer.interner.lookup(&name);

            // ignore non-existent functions that are in HH\
            // as these can differ between Hakana and hh_server
            if !interned_name.starts_with("HH\\") && !interned_name.starts_with("xhprof_") {
                analysis_data.maybe_add_issue(
                    Issue::new(
                        IssueKind::NonExistentFunction,
                        format!("Function {} is not defined", interned_name),
                        statements_analyzer.get_hpos(expr.0.0),
                        &context.function_context.calling_functionlike_id,
                    ),
                    statements_analyzer.get_config(),
                    statements_analyzer.get_file_path_actual(),
                );

                analysis_data.symbol_references.add_reference_to_symbol(
                    &context.function_context,
                    name,
                    false,
                );
            }

            return Ok(());
        };

    if function_storage.user_defined {
        analysis_data.symbol_references.add_reference_to_symbol(
            &context.function_context,
            name,
            false,
        );

        if statements_analyzer
            .get_config()
            .collect_goto_definition_locations
        {
            analysis_data.definition_locations.insert(
                (expr.0.0.start_offset() as u32, expr.0.0.end_offset() as u32),
                (name, StrId::EMPTY),
            );
        }
    }

    let mut template_result = TemplateResult::new(IndexMap::new(), IndexMap::new());

    if !function_storage.template_types.is_empty() {
        template_result
            .template_types
            .extend(function_storage.template_types.clone());
    }

    let functionlike_id = FunctionLikeIdentifier::Function(name);

    let param_types = arguments_analyzer::check_arguments_match(
        statements_analyzer,
        expr.1,
        expr.2,
        expr.3,
        &functionlike_id,
        function_storage,
        // idx's HHI return omits the null/default arm added by its
        // argument-dependent specialization.
        if name == StrId::IDX_FN {
            None
        } else {
            function_storage.return_type.as_ref()
        },
        None,
        analysis_data,
        context,
        &mut template_result,
        pos,
        Some(expr.0.0),
    )?;

    apply_effects(
        functionlike_id,
        function_storage,
        analysis_data,
        pos,
        expr.2,
    );

    if let Some(effects) = analysis_data
        .expr_effects
        .get(&(pos.start_offset() as u32, pos.end_offset() as u32))
        && effects > &EFFECT_WRITE_PROPS
    {
        context.remove_mutable_object_vars();
    }

    if function_storage.ignore_taints_if_true {
        analysis_data.if_true_assertions.insert(
            (pos.start_offset() as u32, pos.end_offset() as u32),
            FxHashMap::from_iter([("hakana taints".to_string(), vec![Assertion::IgnoreTaints])]),
        );
    }

    check_template_result(
        statements_analyzer,
        &mut template_result,
        pos,
        &functionlike_id,
    );

    if let Some(banned_message) = function_storage.banned_function_message {
        analysis_data.maybe_add_issue(
            Issue::new(
                IssueKind::BannedFunction,
                statements_analyzer
                    .interner
                    .lookup(&banned_message)
                    .to_string(),
                statements_analyzer.get_hpos(pos),
                &context.function_context.calling_functionlike_id,
            ),
            statements_analyzer.get_config(),
            statements_analyzer.get_file_path_actual(),
        );
    }

    if !function_storage.is_production_code
        && function_storage.user_defined
        && context.function_context.is_production(codebase)
    {
        analysis_data.maybe_add_issue(
            test_only_call_issue(
                statements_analyzer.interner.lookup(&name).to_string(),
                (!function_storage.is_test_only_code)
                    .then(|| statements_analyzer.interner.lookup(&name).to_string()),
                statements_analyzer.get_hpos(pos),
                &context.function_context.calling_functionlike_id,
            ),
            statements_analyzer.get_config(),
            statements_analyzer.get_file_path_actual(),
        )
    }

    check_service_calls(
        statements_analyzer,
        pos,
        analysis_data,
        context,
        codebase,
        function_storage,
    );

    check_php_standard_library(statements_analyzer, pos, analysis_data, context, name);

    if name == StrId::FIXME_UNSAFE_CAST {
        super::unsafe_cast_analyzer::check(
            statements_analyzer,
            expr.1,
            expr.2,
            &template_result,
            analysis_data,
            context,
        );
    }

    let stmt_type = function_call_return_type_fetcher::fetch(
        statements_analyzer,
        expr,
        pos,
        &functionlike_id,
        function_storage,
        template_result,
        analysis_data,
        context,
    );

    analysis_data.set_expr_type(pos, stmt_type.clone());

    if stmt_type.is_nothing() && !context.inside_loop {
        context.has_returned = true;
        context.control_actions.insert(ControlAction::End);
        return Ok(());
    }

    match name {
        StrId::GET_OBJECT_VARS if expr.2.len() == 1 => {
            add_get_object_vars_references(
                statements_analyzer,
                expr.2[0].to_expr_ref(),
                analysis_data,
                context,
            );
        }
        StrId::LEGACY_IS_TRUTHY if expr.2.len() == 1 => {
            crate::truthiness::check_legacy_is_truthy(
                statements_analyzer,
                analysis_data,
                context,
                expr.2[0].to_expr_ref(),
                pos,
            );
        }
        StrId::INVARIANT => {
            if let Some(first_arg) = &expr.2.first() {
                process_invariant(
                    first_arg.to_expr_ref(),
                    context,
                    statements_analyzer,
                    analysis_data,
                );
            }
        }
        StrId::LIB_STR_IS_EMPTY => {
            super::str_is_empty_analyzer::check(
                statements_analyzer,
                expr.2,
                expr.3,
                pos,
                analysis_data,
                context,
            );
        }
        StrId::LIB_C_IS_EMPTY => {
            let expr_var_id = expression_identifier::get_var_id(
                expr.2[0].to_expr_ref(),
                context.function_context.calling_class,
                resolved_names,
                Some((statements_analyzer.codebase, statements_analyzer.interner)),
            );
            if let Some(expr_var_id) = expr_var_id {
                analysis_data.if_true_assertions.insert(
                    (pos.start_offset() as u32, pos.end_offset() as u32),
                    FxHashMap::from_iter([(expr_var_id, vec![Assertion::EmptyCountable])]),
                );
            }
        }
        StrId::LIB_C_CONTAINS
        | StrId::LIB_C_CONTAINS_KEY
        | StrId::LIB_DICT_CONTAINS
        | StrId::LIB_DICT_CONTAINS_KEY => {
            if matches!(
                name,
                StrId::LIB_C_CONTAINS_KEY | StrId::LIB_DICT_CONTAINS_KEY
            ) && expr.2.len() >= 2
            {
                check_vec_key_lookup(
                    statements_analyzer,
                    expr.2[0].to_expr_ref(),
                    expr.2[1].to_expr_ref(),
                    name,
                    analysis_data,
                    context,
                );
            }

            let expr_var_id = expression_identifier::get_var_id(
                expr.2[0].to_expr_ref(),
                context.function_context.calling_class,
                resolved_names,
                Some((statements_analyzer.codebase, statements_analyzer.interner)),
            );

            if matches!(name, StrId::LIB_C_CONTAINS_KEY | StrId::LIB_DICT_CONTAINS_KEY)
                && expr.2.len() >= 2
                && let Some(expr_var_id) = expr_var_id
                && let Some(second_arg_type) =
                    analysis_data.get_expr_type(expr.2[1].to_expr_ref().pos())
                && let Some(param_type) = param_types.get(&1)
                // Incompatible arguments already have an argument diagnostic.
                // Only add key assertions when the lookup can succeed.
                && union_type_comparator::can_expression_types_be_identical(
                    codebase,
                    statements_analyzer.get_file_path(),
                    second_arg_type,
                    param_type,
                    true,
                )
            {
                if let aast::Expr_::String(boxed) = &expr.2[1].to_expr_ref().2 {
                    let dim_var_id = boxed.to_string();
                    analysis_data.if_true_assertions.insert(
                        (pos.start_offset() as u32, pos.end_offset() as u32),
                        FxHashMap::from_iter([(
                            expr_var_id.clone(),
                            vec![Assertion::HasArrayKey(DictKey::String(dim_var_id))],
                        )]),
                    );
                } else if let aast::Expr_::Int(boxed) = &expr.2[1].to_expr_ref().2 {
                    analysis_data.if_true_assertions.insert(
                        (pos.start_offset() as u32, pos.end_offset() as u32),
                        FxHashMap::from_iter([(
                            expr_var_id.clone(),
                            vec![Assertion::HasArrayKey(DictKey::Int(
                                boxed.parse::<u64>().unwrap(),
                            ))],
                        )]),
                    );
                } else if let Some(dim_var_id) = expression_identifier::get_dim_id(
                    expr.2[1].to_expr_ref(),
                    Some((statements_analyzer.codebase, statements_analyzer.interner)),
                    resolved_names,
                ) {
                    analysis_data.if_true_assertions.insert(
                        (pos.start_offset() as u32, pos.end_offset() as u32),
                        FxHashMap::from_iter([(
                            format!("{}[{}]", expr_var_id, dim_var_id),
                            vec![Assertion::ArrayKeyExists],
                        )]),
                    );
                }
            }

            if let GraphKind::WholeProgram(_) = &analysis_data.data_flow_graph.kind {
                let second_arg_var_id = expression_identifier::get_var_id(
                    expr.2[1].to_expr_ref(),
                    context.function_context.calling_class,
                    resolved_names,
                    Some((statements_analyzer.codebase, statements_analyzer.interner)),
                );

                if let Some(expr_var_id) = second_arg_var_id
                    && let Some(expr_var_interned_id) =
                        statements_analyzer.interner.get(&expr_var_id)
                {
                    analysis_data.if_true_assertions.insert(
                        (pos.start_offset() as u32, pos.end_offset() as u32),
                        FxHashMap::from_iter([(
                            "hakana taints".to_string(),
                            vec![Assertion::RemoveTaints(
                                VarId(expr_var_interned_id),
                                SinkType::user_controllable_taints(),
                            )],
                        )]),
                    );
                }
            }
        }
        StrId::LIB_STR_STARTS_WITH => {
            if expr.2.len() == 2
                && let GraphKind::WholeProgram(_) = &analysis_data.data_flow_graph.kind
            {
                let expr_var_id = expression_identifier::get_var_id(
                    expr.2[0].to_expr_ref(),
                    context.function_context.calling_class,
                    resolved_names,
                    Some((statements_analyzer.codebase, statements_analyzer.interner)),
                );

                let second_arg_type = analysis_data.get_expr_type(expr.2[1].to_expr_ref().pos());

                // if we have a HH\Lib\Str\starts_with($foo, "/something") check
                // we can remove url-specific taints
                if let (Some(expr_var_id), Some(second_arg_type)) = (expr_var_id, second_arg_type)
                    && let Some(str) = second_arg_type.get_single_literal_string_value()
                    && str.len() > 1
                    && str != "http://"
                    && str != "https://"
                    && let Some(id) = statements_analyzer.interner.get(&expr_var_id)
                {
                    analysis_data.if_true_assertions.insert(
                        (pos.start_offset() as u32, pos.end_offset() as u32),
                        FxHashMap::from_iter([(
                            "hakana taints".to_string(),
                            vec![Assertion::RemoveTaints(
                                VarId(id),
                                vec![
                                    SinkType::HtmlAttributeUri,
                                    SinkType::CurlUri,
                                    SinkType::RedirectUri,
                                ],
                            )],
                        )]),
                    );
                }
            }
        }
        StrId::LIB_REGEX_MATCHES => {
            if expr.2.len() == 2
                && let GraphKind::WholeProgram(_) = &analysis_data.data_flow_graph.kind
            {
                let expr_var_id = expression_identifier::get_var_id(
                    expr.2[0].to_expr_ref(),
                    context.function_context.calling_class,
                    resolved_names,
                    Some((statements_analyzer.codebase, statements_analyzer.interner)),
                );

                let second_arg_type = analysis_data.get_expr_type(expr.2[1].to_expr_ref().pos());

                // if we have a HH\Lib\Str\starts_with($foo, "/something") check
                // we can remove url-specific taints
                if let (Some(expr_var_id), Some(second_arg_type)) = (expr_var_id, second_arg_type)
                    && let Some(str) = second_arg_type.get_single_literal_string_value()
                {
                    let mut hashes_to_remove = vec![];

                    if str.starts_with('^')
                        && str != "^http:\\/\\/"
                        && str != "^https:\\/\\/"
                        && str != "^https?:\\/\\/"
                    {
                        hashes_to_remove.extend([
                            SinkType::HtmlAttributeUri,
                            SinkType::CurlUri,
                            SinkType::RedirectUri,
                        ]);

                        if str.ends_with('$') && !str.contains(".*") && !str.contains(".+") {
                            hashes_to_remove.extend([
                                SinkType::HtmlTag,
                                SinkType::CurlHeader,
                                SinkType::CurlUri,
                                SinkType::HtmlAttribute,
                            ]);
                        }
                    }

                    if !hashes_to_remove.is_empty()
                        && let Some(id) = statements_analyzer.interner.get(&expr_var_id)
                    {
                        analysis_data.if_true_assertions.insert(
                            (pos.start_offset() as u32, pos.end_offset() as u32),
                            FxHashMap::from_iter([(
                                "hakana taints".to_string(),
                                vec![Assertion::RemoveTaints(VarId(id), hashes_to_remove)],
                            )]),
                        );
                    }
                }
            }
        }
        StrId::ASIO_JOIN => {
            if context.inside_async {
                let issue = Issue::new(
                    IssueKind::NoJoinInAsyncFunction,
                    "Prefer to use the await keyword instead of blocking by calling HH\\Asio\\join() inside an async function.".to_string(),
                    statements_analyzer.get_hpos(pos),
                    &context.function_context.calling_functionlike_id,
                );

                if statements_analyzer.should_autofix(context, analysis_data, &issue) {
                    analysis_data.add_replacement(
                        (pos.start_offset() as u32, expr.0.0.end_offset() as u32 + 1),
                        Replacement::Substitute(format!(
                            "{}await ",
                            if is_sub_expression { "(" } else { "" }
                        )),
                    );

                    if !is_sub_expression {
                        analysis_data.add_replacement(
                            (pos.end_offset() as u32 - 1, pos.end_offset() as u32),
                            Replacement::Substitute("".to_string()),
                        );
                    }
                } else {
                    analysis_data.maybe_add_issue(
                        issue,
                        statements_analyzer.get_config(),
                        statements_analyzer.get_file_path_actual(),
                    );
                }
            }
        }
        _ => {
            // Check for ImplicitAsioJoin - functions that have async versions
            if let Some(async_version) = function_storage.async_version {
                check_implicit_asio_join(
                    statements_analyzer,
                    pos,
                    expr.0.0,
                    analysis_data,
                    context,
                    functionlike_id,
                    async_version,
                    is_sub_expression,
                    None,
                );
            }
        }
    }

    Ok(())
}

pub(crate) fn check_service_calls(
    statements_analyzer: &StatementsAnalyzer<'_>,
    pos: &Pos,
    analysis_data: &mut FunctionAnalysisData,
    context: &mut BlockContext,
    codebase: &CodebaseInfo,
    function_storage: &FunctionLikeInfo,
) {
    // Check service calls
    if function_storage.is_production_code
        && function_storage.user_defined
        && context.function_context.is_production(codebase)
    {
        let mut expected_service_calls = function_storage.service_calls.iter().collect::<Vec<_>>();
        expected_service_calls.extend(function_storage.transitive_service_calls.iter());

        for service in expected_service_calls {
            // Add each transitive service call to the actual_service_calls set
            analysis_data.actual_service_calls.insert(service.clone());

            if !context
                .function_context
                .can_transitively_call_service(codebase, service)
            {
                analysis_data.maybe_add_issue(
                    Issue::new(
                        IssueKind::MissingIndirectServiceCallsAttribute,
                        format!(
                            "This function transitively calls service '{}' but lacks the <<Hakana\\IndirectlyCallsService('{}')>> attribute",
                            service, service
                        ),
                        statements_analyzer.get_hpos(pos),
                        &context.function_context.calling_functionlike_id,
                    ),
                    statements_analyzer.get_config(),
                    statements_analyzer.get_file_path_actual(),
                );
            }
        }
    }
}

fn check_vec_key_lookup(
    statements_analyzer: &StatementsAnalyzer,
    container: &aast::Expr,
    key: &aast::Expr,
    function_name: StrId,
    analysis_data: &mut FunctionAnalysisData,
    context: &BlockContext,
) {
    let Some(container_type) = analysis_data.get_expr_type(container.pos()) else {
        return;
    };
    if !contains_vec_for_key_lookup(container_type, true)
        || classify_vec_key(key) != VecKeyKind::Value
    {
        return;
    }
    let Some(key_type) = analysis_data.get_expr_type(key.pos()) else {
        return;
    };
    // Incompatible key types already get an argument diagnostic. This heuristic
    // catches likely IDs and values that are type-compatible with vec indexes.
    // An unfamiliar name alone is not evidence of a value lookup.
    if !union_type_comparator::can_expression_types_be_identical(
        statements_analyzer.codebase,
        statements_analyzer.get_file_path(),
        key_type,
        &get_int(),
        true,
    ) {
        return;
    }

    analysis_data.maybe_add_issue(
        Issue::new(
            IssueKind::InvalidContainsCheck,
            format!(
                "{} checks vec indexes, but argument 2 looks like a value lookup; use HH\\Lib\\C\\contains to check values",
                statements_analyzer.interner.lookup(&function_name),
            ),
            statements_analyzer.get_hpos(key.pos()),
            &context.function_context.calling_functionlike_id,
        ),
        statements_analyzer.get_config(),
        statements_analyzer.get_file_path_actual(),
    );
}

fn contains_vec_for_key_lookup(type_: &TUnion, allow_empty: bool) -> bool {
    // An empty vec in a union is often a fallback for a keyed collection. It
    // cannot contribute any keys, so do not warn about that branch.
    let allow_empty = allow_empty && type_.types.len() == 1;
    type_.types.iter().any(|atomic| match atomic {
        TAtomic::TVec(vec) => {
            allow_empty
                || !vec.type_param.is_nothing()
                || vec
                    .known_items
                    .as_ref()
                    .is_some_and(|items| !items.is_empty())
        }
        TAtomic::TGenericParam(TGenericParam { as_type, .. })
        | TAtomic::TTypeAlias {
            as_type: Some(as_type),
            ..
        }
        | TAtomic::TClassTypeConstant { as_type, .. } => {
            contains_vec_for_key_lookup(as_type, allow_empty)
        }
        _ => false,
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum VecKeyKind {
    Index,
    Value,
    Unknown,
}

fn classify_vec_key(expr: &aast::Expr) -> VecKeyKind {
    match &expr.2 {
        aast::Expr_::Int(_) => VecKeyKind::Index,
        aast::Expr_::Lvar(var) => classify_vec_key_name(var.1.1),
        aast::Expr_::Id(id) => classify_vec_key_name(id.1.rsplit('\\').next().unwrap_or(id.1)),
        aast::Expr_::ObjGet(member) => {
            // Mutable loop indexes are sometimes stored in Ref<int>.
            if member.3 == aast::PropOrMethod::IsProp
                && matches!(&member.1.2, aast::Expr_::Id(id) if id.1 == "value")
                && classify_vec_key(&member.0) == VecKeyKind::Index
            {
                VecKeyKind::Index
            } else if let aast::Expr_::Id(id) = &member.1.2 {
                classify_vec_key_name(id.1)
            } else {
                VecKeyKind::Unknown
            }
        }
        aast::Expr_::ClassConst(constant) => classify_vec_key_name(constant.1.1),
        aast::Expr_::ArrayGet(access) => {
            if let Some(key) = &access.1
                && let aast::Expr_::String(name) = &key.2
            {
                classify_vec_key_name(&name.to_string())
            } else {
                VecKeyKind::Unknown
            }
        }
        aast::Expr_::Call(call) => classify_vec_key(&call.func),
        aast::Expr_::Cast(cast) => classify_vec_key(&cast.1),
        aast::Expr_::As(assertion) => classify_vec_key(&assertion.expr),
        aast::Expr_::Upcast(cast) => classify_vec_key(&cast.0),
        aast::Expr_::Binop(binop)
            if matches!(
                binop.bop,
                aast::Bop::Plus | aast::Bop::Minus | aast::Bop::Star | aast::Bop::Percent
            ) =>
        {
            match (classify_vec_key(&binop.lhs), classify_vec_key(&binop.rhs)) {
                (VecKeyKind::Index, VecKeyKind::Index) => VecKeyKind::Index,
                (VecKeyKind::Value, _) | (_, VecKeyKind::Value) => VecKeyKind::Value,
                _ => VecKeyKind::Unknown,
            }
        }
        aast::Expr_::Unop(unop)
            if matches!(
                unop.0,
                aast::Uop::Uplus
                    | aast::Uop::Uminus
                    | aast::Uop::Uincr
                    | aast::Uop::Udecr
                    | aast::Uop::Upincr
                    | aast::Uop::Updecr
            ) =>
        {
            classify_vec_key(&unop.1)
        }
        _ => VecKeyKind::Unknown,
    }
}

fn classify_vec_key_name(name: &str) -> VecKeyKind {
    if is_index_name(name) {
        return VecKeyKind::Index;
    }

    let name = name
        .trim_start_matches('$')
        .trim_end_matches(|c: char| c.is_ascii_digit());
    if [("id", "Id"), ("value", "Value"), ("timestamp", "Timestamp")]
        .iter()
        .any(|(lower, camel)| {
            name.rsplit('_')
                .next()
                .is_some_and(|part| part.eq_ignore_ascii_case(lower))
                || name.ends_with(camel)
        })
    {
        VecKeyKind::Value
    } else {
        VecKeyKind::Unknown
    }
}

fn is_index_name(name: &str) -> bool {
    let name = name
        .trim_start_matches('$')
        .trim_end_matches(|c: char| c.is_ascii_digit());
    if matches!(name, "i" | "j" | "k" | "n") {
        return true;
    }
    [
        ("idx", "Idx"),
        ("index", "Index"),
        ("key", "Key"),
        ("offset", "Offset"),
        ("pos", "Pos"),
        ("position", "Position"),
        ("pointer", "Pointer"),
        ("cursor", "Cursor"),
        ("row", "Row"),
        ("col", "Col"),
        ("column", "Column"),
    ]
    .iter()
    .any(|(lower, camel)| {
        name.rsplit('_')
            .next()
            .is_some_and(|part| part.eq_ignore_ascii_case(lower))
            || name.ends_with(camel)
    })
}

fn process_invariant(
    first_arg: &aast::Expr,
    context: &mut BlockContext,
    statements_analyzer: &StatementsAnalyzer,
    analysis_data: &mut FunctionAnalysisData,
) {
    let assertion_context = statements_analyzer.get_assertion_context(
        context.function_context.calling_class,
        context.function_context.calling_functionlike_id,
    );
    // todo support $a = !($b || $c)
    let var_object_id = (
        first_arg.pos().start_offset() as u32,
        first_arg.pos().end_offset() as u32,
    );
    let assert_clauses = formula_generator::get_formula(
        var_object_id,
        var_object_id,
        first_arg,
        &assertion_context,
        analysis_data,
        true,
        false,
    );
    if let Ok(assert_clauses) = assert_clauses {
        let simplified_clauses = hakana_algebra::simplify_cnf({
            let mut c = context.clauses.iter().map(|v| &**v).collect::<Vec<_>>();
            c.extend(assert_clauses.iter());
            c
        });

        let (assert_type_assertions, active_type_assertions) =
            hakana_algebra::get_truths_from_formula(
                simplified_clauses.iter().collect(),
                None,
                &mut FxHashSet::default(),
            );

        let mut changed_var_ids = FxHashSet::default();

        if !assert_type_assertions.is_empty() {
            reconciler::reconcile_keyed_types(
                &assert_type_assertions,
                active_type_assertions,
                context,
                &mut changed_var_ids,
                &assert_type_assertions.keys().cloned().collect(),
                statements_analyzer,
                analysis_data,
                first_arg.pos(),
                true,
                false,
                &FxHashMap::default(),
            );
        }

        context.clauses = if !changed_var_ids.is_empty() {
            BlockContext::remove_reconciled_clauses(&simplified_clauses, &changed_var_ids).0
        } else {
            simplified_clauses
        }
        .into_iter()
        .map(Rc::new)
        .collect();
    }
}

pub(crate) fn check_implicit_asio_join(
    statements_analyzer: &StatementsAnalyzer,
    pos: &Pos,
    name_pos: &Pos,
    analysis_data: &mut FunctionAnalysisData,
    context: &BlockContext,
    functionlike_id: FunctionLikeIdentifier,
    async_version: FunctionLikeIdentifier,
    is_sub_expression: bool,
    lhs_expr: Option<&aast::Expr>,
) {
    let issue = Issue::new(
        IssueKind::ImplicitAsioJoin,
        format!(
            "Call to a {} {} that just wraps an async version {}",
            if let FunctionLikeIdentifier::Method(_, _) = functionlike_id {
                "method"
            } else {
                "function"
            },
            functionlike_id.to_string(statements_analyzer.interner),
            get_async_version_name(
                async_version,
                functionlike_id,
                lhs_expr,
                context,
                statements_analyzer.interner,
                false
            )
            .unwrap_or_else(|| "unknown".to_string())
        ),
        statements_analyzer.get_hpos(pos),
        &context.function_context.calling_functionlike_id,
    );

    let config = statements_analyzer.get_config();

    // If the candidate method is not callable from the current context, report an issue but don't autofix,
    // to make the optimization possibility known without emitting invalid code.
    if statements_analyzer.should_autofix(context, analysis_data, &issue)
        && !(context.inside_async && context.inside_short_circuit)
        && can_call_async_version(
            statements_analyzer,
            context,
            functionlike_id,
            async_version,
            lhs_expr.is_some(),
        )
    {
        if let Some(replacement_fn) = get_async_version_name(
            async_version,
            functionlike_id,
            lhs_expr,
            context,
            statements_analyzer.interner,
            true,
        ) {
            // The await expression emitted by autofixing a sync wrapper may be part of an expression chain.
            // Try to account for this by seeing if the end of the current call also lines up with
            // the end of the current statement.
            let should_wrap_await = if let Some(current_stmt_end) = analysis_data.current_stmt_end {
                // offset by one to account for statement-closing comma
                is_sub_expression || (1 + pos.end_offset() as u32) != current_stmt_end
            } else {
                is_sub_expression
            };

            let await_or_join = if context.inside_async {
                format!("{}await ", if should_wrap_await { "(" } else { "" },)
            } else {
                "Asio\\join(".into()
            };

            // Call analysis may run more than once for a given invocation,
            // such as a variable of base type T that may be assigned subtype T' or T"
            // in alternate loop branches. Guard against duplicate inserts resulting from this.
            let await_or_join_insert_offset = pos.start_offset() as u32;
            let should_insert = match analysis_data.insertions.get(&await_or_join_insert_offset) {
                Some(existing_insertions) => !existing_insertions.contains(&await_or_join),
                _ => true,
            };

            if should_insert {
                analysis_data.insert_at(await_or_join_insert_offset, await_or_join);
            }

            // Instance methods may be invoked on an arbitrary left-hand side expression,
            // e.g. (new FooClass()). Ensure we leave this untouched when converting the method call.
            if lhs_expr.is_some() {
                analysis_data.add_replacement(
                    (name_pos.start_offset() as u32, name_pos.end_offset() as u32),
                    Replacement::Substitute(replacement_fn),
                );
            } else {
                analysis_data.add_replacement(
                    (pos.start_offset() as u32, name_pos.end_offset() as u32),
                    Replacement::Substitute(replacement_fn),
                );
            }

            if should_wrap_await || !context.inside_async {
                analysis_data.add_replacement(
                    (pos.end_offset() as u32, pos.end_offset() as u32),
                    Replacement::Substitute(")".to_string()),
                );
            }
        }
    } else {
        analysis_data.maybe_add_issue(issue, config, statements_analyzer.get_file_path_actual());
    }
}

fn get_async_version_name(
    async_version: FunctionLikeIdentifier,
    functionlike_id: FunctionLikeIdentifier,
    lhs_expr: Option<&aast::Expr>,
    context: &BlockContext,
    interner: &hakana_str::Interner,
    localize_string: bool,
) -> Option<String> {
    match async_version {
        FunctionLikeIdentifier::Function(id) => Some(
            if localize_string {
                "\\".to_string()
            } else {
                "".to_string()
            } + interner.lookup(&id),
        ),
        FunctionLikeIdentifier::Method(mut class_name, method_name) => Some({
            // When autofixing instance method calls, we need to preserve the original LHS expression
            // that the method is being invoked on, so only return the target method name.
            if lhs_expr.is_some() && localize_string {
                return Some(interner.lookup(&method_name).into());
            }

            let mut is_local = false;

            if let FunctionLikeIdentifier::Method(existing_class_name, _) = functionlike_id
                && (class_name == StrId::SELF || class_name == StrId::STATIC)
            {
                if context.function_context.calling_class != Some(existing_class_name) {
                    class_name = existing_class_name;
                } else {
                    is_local = true;
                }
            }

            format!(
                "{}{}::{}",
                if !is_local && localize_string {
                    "\\"
                } else {
                    ""
                },
                interner.lookup(&class_name),
                interner.lookup(&method_name)
            )
        }),
        _ => None,
    }
}

/// Check whether the possible async version of a sync function
/// is callable (visible) from the current context.
fn can_call_async_version(
    statements_analyzer: &StatementsAnalyzer,
    context: &BlockContext,
    sync_version: FunctionLikeIdentifier,
    async_version: FunctionLikeIdentifier,
    is_instance_call: bool,
) -> bool {
    // If the async version is a method, consider whether it's visible from the calling context.
    if let Some(method_id) = async_version.as_method_identifier() {
        // The sync method may have been called via a relative reference
        // such as self/static/parent. Consult the sync version to determine what class this corresponds to.
        let invocation_target_class = match method_id {
            MethodIdentifier(StrId::SELF | StrId::STATIC, _) => sync_version
                .as_method_identifier()
                .map(|MethodIdentifier(cls, _)| cls),
            MethodIdentifier(StrId::PARENT, _) => sync_version
                .as_method_identifier()
                .map(|MethodIdentifier(cls, _)| cls)
                .and_then(|cls| statements_analyzer.codebase.classlike_infos.get(&cls))
                .and_then(|cls| cls.direct_parent_class),
            MethodIdentifier(declaring_class, _) => Some(declaring_class),
        };
        let MethodIdentifier(_, method_name) = method_id;

        invocation_target_class
            .and_then(|appearing_class| {
                statements_analyzer
                    .codebase
                    .classlike_infos
                    .get(&appearing_class)
            })
            .and_then(|cls| cls.appearing_method_ids.get(&method_name))
            .and_then(|declaring_class| {
                let resolved_async_version_id = MethodIdentifier(*declaring_class, method_name);
                let method_info = statements_analyzer
                    .codebase
                    .get_method(&resolved_async_version_id)
                    .and_then(|method| method.method_info.as_ref())?;

                // Replacing only the method name preserves the original receiver.
                // A wrapper delegating to a static method requires a different
                // receiver, whose evaluation we cannot safely remove here.
                if is_instance_call && method_info.is_static {
                    return None;
                }

                let calling_class = context.function_context.calling_class;

                match method_info.visibility {
                    MemberVisibility::Private => calling_class.map(|cls| cls.eq(declaring_class)),
                    MemberVisibility::Protected => calling_class.map(|cls| {
                        statements_analyzer
                            .codebase
                            .class_extends_or_implements(&cls, declaring_class)
                    }),
                    MemberVisibility::Public => Some(true),
                }
            })
            .unwrap_or(false)
    } else {
        !is_instance_call
    }
}

fn check_php_standard_library(
    statements_analyzer: &StatementsAnalyzer,
    pos: &Pos,
    analysis_data: &mut FunctionAnalysisData,
    context: &BlockContext,
    name: StrId,
) {
    let interner = statements_analyzer.interner;

    let replacement = match name {
        // String functions
        StrId::UCWORDS => Some("HH\\Lib\\Str\\capitalize_words"),
        StrId::UCFIRST => Some("HH\\Lib\\Str\\capitalize"),
        StrId::STRTOLOWER => Some("HH\\Lib\\Str\\lowercase"),
        StrId::STRTOUPPER => Some("HH\\Lib\\Str\\uppercase"),
        StrId::STR_REPLACE => Some("HH\\Lib\\Str\\replace"),
        StrId::STR_IREPLACE => Some("HH\\Lib\\Str\\replace_ci"),
        StrId::STRPOS => Some("HH\\Lib\\Str\\search"),
        StrId::STRIPOS => Some("HH\\Lib\\Str\\search_ci"),
        StrId::STRRPOS => Some("HH\\Lib\\Str\\search_last"),
        StrId::IMPLODE => Some("HH\\Lib\\Str\\join"),
        StrId::JOIN => Some("HH\\Lib\\Str\\join"),
        StrId::SUBSTR_REPLACE => Some("HH\\Lib\\Str\\splice"),
        StrId::SUBSTR => Some(
            "HH\\Lib\\Str\\slice or one of Str\\{starts_with, ends_with, strip_prefix, strip_suffix}",
        ),
        StrId::STR_REPEAT => Some("HH\\Lib\\Str\\repeat"),
        StrId::TRIM => Some("HH\\Lib\\Str\\trim"),
        StrId::LTRIM => Some("HH\\Lib\\Str\\trim_left"),
        StrId::RTRIM => Some("HH\\Lib\\Str\\trim_right"),
        StrId::STRLEN => Some("HH\\Lib\\Str\\length"),
        StrId::SPRINTF => Some("HH\\Lib\\Str\\format"),
        StrId::STR_SPLIT => Some("HH\\Lib\\Str\\chunk"),
        StrId::STRCMP => Some("HH\\Lib\\Str\\compare"),
        StrId::STRCASECMP => Some("HH\\Lib\\Str\\compare_ci"),
        StrId::NUMBER_FORMAT => Some("HH\\Lib\\Str\\format_number"),

        // Math functions
        StrId::ROUND => Some("HH\\Lib\\Math\\round"),
        StrId::CEIL => Some("HH\\Lib\\Math\\ceil"),
        StrId::FLOOR => Some("HH\\Lib\\Math\\floor"),
        StrId::ARRAY_SUM => Some("HH\\Lib\\Math\\sum"),
        StrId::INTDIV => Some("HH\\Lib\\Math\\int_div"),
        StrId::EXP => Some("HH\\Lib\\Math\\exp"),
        StrId::ABS => Some("HH\\Lib\\Math\\abs"),
        StrId::BASE_CONVERT => Some("HH\\Lib\\Math\\base_convert"),
        StrId::COS => Some("HH\\Lib\\Math\\cos"),
        StrId::SIN => Some("HH\\Lib\\Math\\sin"),
        StrId::TAN => Some("HH\\Lib\\Math\\tan"),
        StrId::SQRT => Some("HH\\Lib\\Math\\sqrt"),
        StrId::LOG => Some("HH\\Lib\\Math\\log"),
        StrId::MIN => Some("HH\\Lib\\Math\\min"),
        StrId::MAX => Some("HH\\Lib\\Math\\max"),

        // Container functions
        StrId::COUNT => Some("HH\\Lib\\C\\count"),

        _ => None,
    };

    if let Some(replacement) = replacement {
        analysis_data.maybe_add_issue(
            Issue::new(
                IssueKind::PHPStandardLibrary,
                format!("Use {} instead of {}", replacement, interner.lookup(&name)),
                statements_analyzer.get_hpos(pos),
                &context.function_context.calling_functionlike_id,
            ),
            statements_analyzer.get_config(),
            statements_analyzer.get_file_path_actual(),
        );
    }
}

/// `get_object_vars($object)` reads every property of `$object` the calling
/// scope can see, of whichever class it turns out to be: the public and
/// protected properties of its class and of every subclass, and the private
/// ones of the calling class. A property read only that way (such as a job
/// handler's `$args`, which `JobHandler` reads through `get_object_vars($this)`)
/// is used.
fn add_get_object_vars_references(
    statements_analyzer: &StatementsAnalyzer,
    object_expr: &aast::Expr,
    analysis_data: &mut FunctionAnalysisData,
    context: &BlockContext,
) {
    let Some(object_type) = analysis_data.get_expr_type(object_expr.pos()).cloned() else {
        return;
    };
    let codebase = statements_analyzer.codebase;
    let calling_class = context.function_context.calling_class;

    for atomic in &object_type.types {
        let TAtomic::TNamedObject(TNamedObject { name, .. }) = atomic else {
            continue;
        };
        let mut classes = codebase.get_all_descendants(name);
        classes.insert(*name);

        for class in classes {
            let Some(classlike_info) = codebase.classlike_infos.get(&class) else {
                continue;
            };
            for (property_name, property_info) in &classlike_info.properties {
                if property_info.is_static
                    || (matches!(property_info.visibility, MemberVisibility::Private)
                        && calling_class != Some(class))
                {
                    continue;
                }
                analysis_data
                    .symbol_references
                    .add_reference_to_class_property(
                        &context.function_context,
                        (class, *property_name),
                        false,
                    );
            }
        }
    }
}
