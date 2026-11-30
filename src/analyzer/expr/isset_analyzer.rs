use crate::function_analysis_data::FunctionAnalysisData;
use crate::scope::BlockContext;
use crate::statements_analyzer::StatementsAnalyzer;
use crate::{expression_analyzer, stmt_analyzer::AnalysisError};
use hakana_code_info::ttype::get_bool;
use hakana_parser::aast;
use hakana_parser::aast::Pos;

pub(crate) fn analyze(
    statements_analyzer: &StatementsAnalyzer,
    expr: &aast::Expr,
    pos: &Pos,
    analysis_data: &mut FunctionAnalysisData,
    context: &mut BlockContext,
) -> Result<(), AnalysisError> {
    let was_inside_isset = context.inside_isset;
    context.inside_isset = true;
    let result =
        expression_analyzer::analyze(statements_analyzer, expr, analysis_data, context, true);
    context.inside_isset = was_inside_isset;
    result?;
    analysis_data.copy_effects(expr.pos(), pos);

    analysis_data.set_expr_type(pos, get_bool());
    Ok(())
}
