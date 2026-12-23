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

/// Maximum number of literal-string alternatives kept across a concatenation's
/// Cartesian product. Above this count, the result widens to
/// `TStringWithFlags(nonempty, true)` (preserving literal-origin and any
/// already-proved `safe_uri_prefix`).
const MAX_LITERAL_CONCAT_VALUES: usize = 4_096;

/// Maximum total string payload bytes kept in one product vector. During a step,
/// the previous and next product vectors coexist, so live payload across one step
/// is at most ~2x this bound.
const MAX_LITERAL_CONCAT_BYTES: usize = 4 * 1024 * 1024;

/// Builds the Cartesian product of `existing` prefixes and `operand_literals`
/// suffixes in suffix-major order (matching the original nested loops),
/// returning `None` before allocating if the product would exceed
/// `MAX_LITERAL_CONCAT_VALUES` or `MAX_LITERAL_CONCAT_BYTES`.
fn extend_literal_concat_values(
    existing: &[String],
    operand_literals: &[&str],
) -> Option<Vec<String>> {
    let product_count = existing.len().checked_mul(operand_literals.len())?;
    if product_count == 0 || product_count > MAX_LITERAL_CONCAT_VALUES {
        return None;
    }
    let existing_bytes: usize = existing.iter().map(String::len).sum();
    let operand_bytes: usize = operand_literals.iter().map(|s| s.len()).sum();
    let total_bytes = existing_bytes
        .checked_mul(operand_literals.len())?
        .checked_add(operand_bytes.checked_mul(existing.len())?)?;
    if total_bytes > MAX_LITERAL_CONCAT_BYTES {
        return None;
    }
    let mut next = Vec::with_capacity(product_count);
    for suffix in operand_literals {
        for prefix in existing {
            let mut combined = String::with_capacity(prefix.len() + suffix.len());
            combined.push_str(prefix);
            combined.push_str(suffix);
            next.push(combined);
        }
    }
    Some(next)
}

struct LiteralConcatState {
    values: Option<Vec<String>>,
    literal_uri_prefix: bool,
    safe_uri_prefix: Option<UriPrefix>,
    all_literals: bool,
    nonempty_string: bool,
}

impl LiteralConcatState {
    fn new() -> Self {
        Self {
            values: Some(vec![String::new()]),
            literal_uri_prefix: true,
            safe_uri_prefix: None,
            all_literals: true,
            nonempty_string: false,
        }
    }

    fn check_uri_prefix(&mut self) {
        // Once a literal prefix has fixed the authority, every later operand is
        // still in its path/query/fragment, even after dynamic path segments.
        // Losing the full literal value does not lose this narrower guarantee.
        if self.literal_uri_prefix
            && self.values.as_ref().is_some_and(|values| {
                !values.is_empty() && values.iter().all(|value| has_fixed_authority(value))
            })
        {
            self.safe_uri_prefix = Some(UriPrefix::default());
        }
    }

    fn push_simple_string(&mut self, value: &str) {
        self.values = self
            .values
            .as_deref()
            .and_then(|existing| extend_literal_concat_values(existing, &[value]));
        if !value.is_empty() {
            self.nonempty_string = true;
        }
    }

    fn finish_operand_literals(&mut self, operand_literals: &[&str], local_nonempty_string: bool) {
        self.values = self
            .values
            .as_deref()
            .and_then(|existing| extend_literal_concat_values(existing, operand_literals));
        if local_nonempty_string {
            self.nonempty_string = true;
        }
    }

    fn into_result_type(self) -> TUnion {
        if self.all_literals {
            if let Some(values) = self.values {
                TUnion::new(
                    values
                        .into_iter()
                        .map(|s| TAtomic::TLiteralString { value: s })
                        .collect(),
                )
            } else {
                wrap_atomic(TAtomic::TStringWithFlags(self.nonempty_string, true))
            }
        } else {
            get_string()
        }
    }
}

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
    let decision_node = DataFlowNode::get_for_composition(statements_analyzer.get_hpos(stmt_pos));

    let mut state = LiteralConcatState::new();
    for (offset, concat_node) in concat_nodes.iter().enumerate() {
        state.check_uri_prefix();

        if let aast::Expr_::String(simple_string) = &concat_node.2 {
            let s = simple_string.to_string();
            state.push_simple_string(s.as_str());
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
                state.literal_uri_prefix &= expr_type
                    .types
                    .iter()
                    .all(|t| matches!(t, TAtomic::TLiteralString { .. }));
                let mut local_nonempty_string = true;
                let mut operand_literals: Vec<&str> = Vec::new();
                for t in &expr_type.types {
                    match t {
                        TAtomic::TLiteralString { value, .. } => {
                            if value.is_empty() {
                                local_nonempty_string = false;
                            }

                            if state.values.is_some() {
                                operand_literals.push(value.as_str());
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
                            state.values = None;
                            local_nonempty_string = false;
                        }
                        TAtomic::TLiteralClassPtr { .. } => {
                            state.values = None;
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
                            state.all_literals = false;
                            state.values = None;
                        }
                    }
                }

                state.finish_operand_literals(&operand_literals, local_nonempty_string);

                let mut removed_taints = expr_type.scalar_taint_removals();
                if state
                    .safe_uri_prefix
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
                        state
                            .safe_uri_prefix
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
                if offset == 0 && state.safe_uri_prefix.is_none() {
                    state.safe_uri_prefix = expr_type.uri_prefix();
                }
            } else {
                state.literal_uri_prefix = false;
                state.nonempty_string = false;
                state.all_literals = false;
                state.values = None;
            }
        }
    }

    let safe_uri_prefix = state.safe_uri_prefix.clone();
    let mut result_type = state.into_result_type();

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn literal_concat_preserves_suffix_major_order() {
        let prefixes = vec!["b".to_string(), "a".to_string()];
        let suffixes = ["pp", "z"];
        // Original nested loops iterate suffixes outside prefixes: "app" must precede "bz".
        assert_eq!(
            extend_literal_concat_values(&prefixes, &suffixes).unwrap(),
            vec!["bpp", "app", "bz", "az"]
        );

        let mut values = Some(vec![String::new()]);
        for operand in [&["a", "b"][..], &["-"][..], &["1", "2", "3"][..]] {
            values = values
                .as_deref()
                .and_then(|v| extend_literal_concat_values(v, operand));
        }
        assert_eq!(
            values.unwrap(),
            vec!["a-1", "b-1", "a-2", "b-2", "a-3", "b-3"]
        );
    }

    #[test]
    fn literal_concat_crosses_cap_deterministically() {
        let mut state = LiteralConcatState::new();
        let first = ["one", "two", "three"];
        let optional = [" x", ""];
        let repeated = ["aa/bb", "aa", "bb"];

        state.finish_operand_literals(&first, true);
        assert_eq!(state.values.as_ref().unwrap().len(), 3);
        state.finish_operand_literals(&optional, false);
        assert_eq!(state.values.as_ref().unwrap().len(), 6);

        // 6 * 3^k: 18, 54, 162, 486, 1458 survive; step 6 (4374 > 4096) widens to None.
        let expected_before_crossing = [18usize, 54, 162, 486, 1458];
        for i in 0..12 {
            state.push_simple_string(" -> ");
            state.finish_operand_literals(&repeated, true);
            if let Some(values) = &state.values {
                assert!(values.len() <= MAX_LITERAL_CONCAT_VALUES);
                let total_bytes: usize = values.iter().map(String::len).sum();
                assert!(total_bytes <= MAX_LITERAL_CONCAT_BYTES);
                assert_eq!(values.len(), expected_before_crossing[i]);
            } else {
                assert!(i >= expected_before_crossing.len());
            }
        }
        assert!(state.values.is_none());
        let result = state.into_result_type();
        assert_eq!(result.types, vec![TAtomic::TStringWithFlags(true, true)]);
    }

    #[test]
    fn literal_concat_exact_count_and_byte_boundaries() {
        // Count boundary: 4,096 survives, 4,097 widens.
        let prefixes_64: Vec<String> = (0..64).map(|i| format!("{i:02}")).collect();
        let suffixes_64: Vec<String> = (0..64).map(|i| format!("{i:02}")).collect();
        let suffixes_64_refs: Vec<&str> = suffixes_64.iter().map(String::as_str).collect();
        let exact = extend_literal_concat_values(&prefixes_64, &suffixes_64_refs).unwrap();
        assert_eq!(exact.len(), MAX_LITERAL_CONCAT_VALUES);

        let prefixes_241: Vec<String> = (0..241).map(|i| format!("{i}")).collect();
        let suffixes_17: Vec<&str> = vec!["a"; 17];
        assert_eq!(241 * 17, MAX_LITERAL_CONCAT_VALUES + 1);
        assert!(extend_literal_concat_values(&prefixes_241, &suffixes_17).is_none());

        // Byte boundary: 4 MiB exact survives, 4 MiB + 1 widens.
        let chunk_4095 = "x".repeat(4_095);
        let existing_1024: Vec<String> = (0..1_024).map(|_| chunk_4095.clone()).collect();
        let exact_bytes = extend_literal_concat_values(&existing_1024, &["y"]).unwrap();
        let total_bytes: usize = exact_bytes.iter().map(String::len).sum();
        assert_eq!(total_bytes, MAX_LITERAL_CONCAT_BYTES);

        let one_4mib = vec!["x".repeat(MAX_LITERAL_CONCAT_BYTES)];
        assert!(extend_literal_concat_values(&one_4mib, &["a"]).is_none());

        // Multi-suffix byte boundary: exercises the prefix-byte * suffix-count multiplier.
        // Two 1 MiB prefixes x two 1-byte suffixes = 4 MiB + 4 bytes -> widens.
        let one_mib = "x".repeat(1024 * 1024);
        let two_1mib = vec![one_mib.clone(), one_mib];
        assert_eq!(
            extend_literal_concat_values(&two_1mib, &["", ""])
                .unwrap()
                .iter()
                .map(String::len)
                .sum::<usize>(),
            MAX_LITERAL_CONCAT_BYTES
        );
        assert!(extend_literal_concat_values(&two_1mib, &["a", "b"]).is_none());
    }

    #[test]
    fn literal_concat_nonempty_flag_above_cap() {
        // 13 optional-empty operands (2^13 = 8,192 > 4,096): result is NOT nonempty.
        let mut all_optional = LiteralConcatState::new();
        for _ in 0..13 {
            all_optional.finish_operand_literals(&["", "x"], false);
        }
        assert!(all_optional.values.is_none());
        assert_eq!(
            all_optional.into_result_type().types,
            vec![TAtomic::TStringWithFlags(false, true)]
        );

        // Same 13 optional-empty operands plus one always-nonempty operand: result IS nonempty.
        let mut with_nonempty = LiteralConcatState::new();
        for _ in 0..13 {
            with_nonempty.finish_operand_literals(&["", "x"], false);
        }
        with_nonempty.finish_operand_literals(&["a", "b"], true);
        assert!(with_nonempty.values.is_none());
        assert_eq!(
            with_nonempty.into_result_type().types,
            vec![TAtomic::TStringWithFlags(true, true)]
        );
    }

    #[test]
    fn literal_concat_safe_uri_prefix_before_and_after_crossing() {
        // Proof made BEFORE the crossing survives: 'https://example.org/' + 13 * ('a'|'b') + $path.
        let mut proved_before = LiteralConcatState::new();
        proved_before.check_uri_prefix();
        proved_before.push_simple_string("https://example.org/");
        for _ in 0..13 {
            proved_before.check_uri_prefix();
            proved_before.finish_operand_literals(&["a", "b"], true);
        }
        proved_before.check_uri_prefix();
        proved_before.literal_uri_prefix = false;
        proved_before.all_literals = false;
        proved_before.values = None;
        assert_eq!(proved_before.safe_uri_prefix, Some(UriPrefix::default()));

        // Crossing BEFORE the slash: 'https://' . $p . '.example.org/' . $path where $p crosses
        // the cap before '.example.org/' arrives. Because values widens to None before the slash,
        // has_fixed_authority cannot verify the authority and safe_uri_prefix stays None.
        let mut crossed_before_slash = LiteralConcatState::new();
        crossed_before_slash.check_uri_prefix();
        crossed_before_slash.push_simple_string("https://");
        for _ in 0..13 {
            crossed_before_slash.check_uri_prefix();
            crossed_before_slash.finish_operand_literals(&["a", "b"], true);
        }
        assert!(crossed_before_slash.values.is_none());
        crossed_before_slash.check_uri_prefix();
        crossed_before_slash.push_simple_string(".example.org/");
        crossed_before_slash.check_uri_prefix();
        crossed_before_slash.literal_uri_prefix = false;
        crossed_before_slash.all_literals = false;
        crossed_before_slash.values = None;
        assert_eq!(crossed_before_slash.safe_uri_prefix, None);
    }
}
