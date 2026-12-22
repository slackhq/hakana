use crate::function_analysis_data::FunctionAnalysisData;
use crate::scope::BlockContext;
use crate::scope_analyzer::ScopeAnalyzer;
use crate::statements_analyzer::StatementsAnalyzer;
use crate::{expression_analyzer, stmt_analyzer::AnalysisError};
use hakana_code_info::analysis_result::Replacement;
use hakana_code_info::data_flow::uri_prefix::{UriPrefix, has_fixed_authority};
use hakana_code_info::issue::{Issue, IssueKind};
use hakana_code_info::t_atomic::TGenericParam;
use hakana_code_info::t_union::TUnion;
use hakana_code_info::ttype::template::TemplateBound;
use hakana_code_info::ttype::{get_arraykey, get_string, wrap_atomic};
use hakana_code_info::{
    data_flow::{node::DataFlowNode, path::PathKind},
    t_atomic::TAtomic,
    taint::SinkType,
};
use hakana_parser::aast;

pub(crate) fn analyze<'expr>(
    statements_analyzer: &StatementsAnalyzer,
    stmt_pos: &aast::Pos,
    left: &'expr aast::Expr,
    right: &'expr aast::Expr,
    analysis_data: &mut FunctionAnalysisData,
    context: &mut BlockContext,
) -> Result<(), AnalysisError> {
    let mut concat_nodes = get_concat_nodes(left);
    concat_nodes.push(right);

    for concat_node in &concat_nodes {
        expression_analyzer::analyze(
            statements_analyzer,
            concat_node,
            analysis_data,
            context,
            true,
        )?;
    }

    let result_type = analyze_concat_nodes(
        concat_nodes,
        statements_analyzer,
        analysis_data,
        context,
        stmt_pos,
        false,
    );

    // todo handle more string type combinations

    analysis_data.set_expr_type(stmt_pos, result_type);

    Ok(())
}

pub(crate) fn analyze_concat_nodes(
    concat_nodes: Vec<&aast::Expr>,
    statements_analyzer: &StatementsAnalyzer<'_>,
    analysis_data: &mut FunctionAnalysisData,
    context: &mut BlockContext,
    stmt_pos: &aast::Pos,
    from_format: bool,
) -> TUnion {
    let mut all_literals = true;

    let decision_node = DataFlowNode::get_for_composition(statements_analyzer.get_hpos(stmt_pos));

    let mut nonempty_string = false;

    let mut existing_literal_string_values: Option<Vec<String>> = Some(vec!["".to_string()]);
    let mut literal_uri_prefix = true;
    let mut safe_uri_prefix: Option<UriPrefix> = None;
    for (offset, concat_node) in concat_nodes.iter().enumerate() {
        // Once a literal prefix has fixed the authority, every later operand is
        // still in its path/query/fragment, even after dynamic path segments.
        // Losing the full literal value does not lose this narrower guarantee.
        if literal_uri_prefix
            && existing_literal_string_values
                .as_ref()
                .is_some_and(|values| {
                    !values.is_empty() && values.iter().all(|value| has_fixed_authority(value))
                })
        {
            safe_uri_prefix = Some(UriPrefix::default());
        }
        let mut new_literal_string_values = vec![];

        if let aast::Expr_::String(simple_string) = &concat_node.2 {
            if let Some(existing_literal_string_values) = &existing_literal_string_values {
                for val in existing_literal_string_values {
                    new_literal_string_values
                        .push(val.clone() + simple_string.to_string().as_str());
                }
            }

            if !simple_string.is_empty() {
                nonempty_string = true;
            }
        } else {
            let expr_type = analysis_data
                .expr_types
                .get(&(
                    concat_node.pos().start_offset() as u32,
                    concat_node.pos().end_offset() as u32,
                ))
                .cloned();

            if let Some(expr_type) = expr_type {
                // A literal alternative alongside an unknown string cannot
                // establish a prefix. Keep this proof separate from type inference.
                literal_uri_prefix &= expr_type
                    .types
                    .iter()
                    .all(|t| matches!(t, TAtomic::TLiteralString { .. }));
                let mut local_nonempty_string = true;
                for t in &expr_type.types {
                    match t {
                        TAtomic::TLiteralString { value, .. } => {
                            if value.is_empty() {
                                local_nonempty_string = false;
                            }

                            if let Some(existing_literal_string_values) =
                                &existing_literal_string_values
                            {
                                for val in existing_literal_string_values {
                                    new_literal_string_values.push(val.clone() + value);
                                }
                            }
                        }
                        TAtomic::TStringWithFlags(is_nonempty, true) => {
                            if !is_nonempty {
                                local_nonempty_string = false;
                            }
                        }
                        TAtomic::TLiteralInt { .. }
                        | TAtomic::TEnumLiteralCase { .. }
                        | TAtomic::TEnum { .. } => {
                            existing_literal_string_values = None;
                            local_nonempty_string = false;
                        }
                        TAtomic::TLiteralClassPtr { .. } => {
                            existing_literal_string_values = None;
                        }
                        TAtomic::TNothing => analysis_data.maybe_add_issue(
                            Issue::new(
                                IssueKind::NoValue,
                                "Expected string or int in concatenation, nothing type provided"
                                    .to_string(),
                                statements_analyzer.get_hpos(concat_node.pos()),
                                &context.function_context.calling_functionlike_id,
                            ),
                            statements_analyzer.get_config(),
                            statements_analyzer.get_file_path_actual(),
                        ),
                        _ => {
                            // Every type the operand can have is checked. To
                            // stop at the first one that is not a literal
                            // would let `string` hide the `null` of `?string`,
                            // or not, depending on which of them came first.
                            if !can_be_coerced_to_string(
                                statements_analyzer,
                                analysis_data,
                                concat_node,
                                t,
                                from_format,
                            ) {
                                concat_non_string(
                                    statements_analyzer,
                                    context,
                                    analysis_data,
                                    concat_node,
                                    t,
                                );
                            }
                            local_nonempty_string = false;
                            all_literals = false;
                            existing_literal_string_values = None;
                        }
                    }
                }

                if local_nonempty_string {
                    nonempty_string = true;
                }

                let mut removed_taints = expr_type.scalar_taint_removals();
                if safe_uri_prefix
                    .as_ref()
                    .is_some_and(|prefix| prefix.dependencies.is_empty())
                {
                    removed_taints.extend([
                        SinkType::HtmlAttributeUri,
                        SinkType::CurlUri,
                        SinkType::RedirectUri,
                    ]);
                }
                for old_parent_node in &expr_type.parent_nodes {
                    analysis_data.data_flow_graph.add_path(
                        &old_parent_node.id,
                        &decision_node.id,
                        safe_uri_prefix
                            .as_ref()
                            .filter(|prefix| !prefix.dependencies.is_empty())
                            .map_or(PathKind::StringComposition, |prefix| {
                                PathKind::UriSuffix(prefix.clone())
                            }),
                        vec![],
                        removed_taints.clone(),
                    );
                }
                // Do not sanitize the prefix's own edge. Only later operands
                // can benefit from the whole-value guarantee.
                if offset == 0 && safe_uri_prefix.is_none() {
                    safe_uri_prefix = expr_type.uri_prefix();
                }
            } else {
                literal_uri_prefix = false;
                nonempty_string = false;
                all_literals = false;
                existing_literal_string_values = None;
            }
        }

        if existing_literal_string_values.is_some() && !new_literal_string_values.is_empty() {
            existing_literal_string_values = Some(new_literal_string_values);
        } else {
            existing_literal_string_values = None;
        }
    }

    let mut result_type = if all_literals {
        if let Some(existing_literal_string_values) = existing_literal_string_values {
            TUnion::new(
                existing_literal_string_values
                    .into_iter()
                    .map(|s| TAtomic::TLiteralString { value: s })
                    .collect(),
            )
        } else {
            wrap_atomic(TAtomic::TStringWithFlags(nonempty_string, true))
        }
    } else {
        get_string()
    };

    result_type.parent_nodes.push(decision_node.clone());
    if matches!(
        analysis_data.data_flow_graph.kind,
        hakana_code_info::data_flow::graph::GraphKind::WholeProgram(_)
    ) {
        result_type.uri_prefix = safe_uri_prefix;
    }

    analysis_data.data_flow_graph.add_node(decision_node);

    result_type
}

pub(crate) fn get_concat_nodes<'a>(expr: &'a aast::Expr<'a>) -> Vec<&'a aast::Expr<'a>> {
    match &expr.2 {
        aast::Expr_::Binop(x) => {
            let (binop, e1, e2) = (&x.bop, &x.lhs, &x.rhs);
            match binop {
                hakana_parser::aast::Bop::Dot => {
                    let mut concat_nodes = get_concat_nodes(e1);
                    concat_nodes.push(e2);
                    concat_nodes
                }
                _ => vec![expr],
            }
        }
        _ => vec![expr],
    }
}

fn can_be_coerced_to_string(
    statements_analyzer: &StatementsAnalyzer<'_>,
    analysis_data: &mut FunctionAnalysisData,
    expr: &aast::Expr,
    t: &TAtomic,
    from_format: bool,
) -> bool {
    match t {
        TAtomic::TStringWithFlags(..)
        | TAtomic::TString
        | TAtomic::TArraykey { .. }
        | TAtomic::TLiteralInt { .. }
        | TAtomic::TLiteralString { .. }
        | TAtomic::TEnum { .. }
        | TAtomic::TEnumLiteralCase { .. }
        | TAtomic::TClassname { .. }
        | TAtomic::TGenericClassname { .. }
        | TAtomic::TTypename { .. }
        | TAtomic::TGenericTypename { .. }
        | TAtomic::TLiteralClassname { .. }
        | TAtomic::TInt => true,

        TAtomic::TFloat => from_format,

        TAtomic::TTypeVariable { name } => {
            if let Some(bounds) = analysis_data.type_variable_bounds.get_mut(name) {
                bounds.upper_bounds.push(TemplateBound {
                    bound_type: get_arraykey(false),
                    appearance_depth: 0,
                    arg_offset: None,
                    equality_bound_classlike: None,
                    equal_or_nullable: false,
                    pos: Some(statements_analyzer.get_hpos(expr.pos())),
                });
            }
            true
        }

        TAtomic::TMixedWithFlags(true, _) => true,

        // This generally comes from json_encode and is unlikely
        TAtomic::TFalse => true,

        TAtomic::TTypeAlias {
            as_type: Some(as_type),
            ..
        }
        | TAtomic::TGenericParam(TGenericParam { as_type, .. }) => {
            // each type is looked at, whatever the others turn out to be:
            // looking at a type variable gives it a bound
            as_type.types.iter().fold(true, |can_be_coerced, t| {
                can_be_coerced_to_string(statements_analyzer, analysis_data, expr, t, false)
                    && can_be_coerced
            })
        }

        _ => false,
    }
}

fn concat_non_string(
    statements_analyzer: &StatementsAnalyzer<'_>,
    context: &BlockContext,
    analysis_data: &mut FunctionAnalysisData,
    expr: &aast::Expr,
    t: &TAtomic,
) {
    let pos = expr.pos();
    let issue = Issue::new(
        IssueKind::ImplicitStringCast,
        format!(
            "Cannot convert {} to type string implicitly",
            t.get_id(Some(statements_analyzer.interner))
        ),
        statements_analyzer.get_hpos(pos),
        &context.function_context.calling_functionlike_id,
    );

    let config = statements_analyzer.get_config();

    if statements_analyzer.should_autofix(context, analysis_data, &issue) {
        analysis_data.add_replacement(
            (pos.start_offset() as u32, pos.start_offset() as u32),
            Replacement::Substitute("((string)".to_string()),
        );
        analysis_data.add_replacement(
            (pos.end_offset() as u32, pos.end_offset() as u32),
            Replacement::Substitute(")".to_string()),
        );
    } else {
        analysis_data.maybe_add_issue(issue, config, statements_analyzer.get_file_path_actual());
    }
}
