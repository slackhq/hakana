use hakana_code_info::functionlike_identifier::FunctionLikeIdentifier;
use hakana_code_info::functionlike_info::FunctionLikeInfo;
use hakana_code_info::issue::IssueKind;
use hakana_code_info::symbol_references::{CallUsage, ConstructorCallSite};
use hakana_parser::aast;
use hakana_parser::aast::Pos;
use hakana_str::StrId;

use crate::{
    function_analysis_data::FunctionAnalysisData, scope::BlockContext,
    scope_analyzer::ScopeAnalyzer, statements_analyzer::StatementsAnalyzer,
};

use super::expression_identifier::get_static_functionlike_id_from_call;

/// Mark only the result being discarded, not argument/receiver expressions.
/// Await and join consume a wait handle but do not consume its resulting value.
pub(crate) fn mark_discarded(
    expr: &aast::Expr,
    sa: &StatementsAnalyzer,
    data: &mut FunctionAnalysisData,
) {
    match &expr.2 {
        aast::Expr_::Await(inner) | aast::Expr_::Delay(inner) => {
            mark_discarded(inner, sa, data);
        }
        aast::Expr_::Call(call) => {
            data.discarded_call_results.insert((
                expr.pos().start_offset() as u32,
                expr.pos().end_offset() as u32,
            ));
            if get_static_functionlike_id_from_call(
                call,
                sa.interner,
                sa.file_analyzer.resolved_names,
            ) == Some(FunctionLikeIdentifier::Function(StrId::ASIO_JOIN))
                && let Some(arg) = call.args.first()
            {
                mark_discarded(arg.to_expr_ref(), sa, data);
            }
        }
        aast::Expr_::Eif(parts) => {
            if let Some(if_true) = &parts.1 {
                mark_discarded(if_true, sa, data);
            }
            mark_discarded(&parts.2, sa, data);
        }
        aast::Expr_::Pipe(parts) => {
            mark_discarded(&parts.2, sa, data);
            if let aast::Expr_::Call(call) = &parts.2.2
                && get_static_functionlike_id_from_call(
                    call,
                    sa.interner,
                    sa.file_analyzer.resolved_names,
                ) == Some(FunctionLikeIdentifier::Function(StrId::ASIO_JOIN))
                && call
                    .args
                    .first()
                    .is_some_and(|arg| match &arg.to_expr_ref().2 {
                        aast::Expr_::Dollardollar(_) => true,
                        aast::Expr_::Lvar(var) => var.1.1 == "$$",
                        _ => false,
                    })
            {
                mark_discarded(&parts.1, sa, data);
            }
        }
        _ => {}
    }
}

pub(crate) fn record(
    sa: &StatementsAnalyzer,
    data: &mut FunctionAnalysisData,
    context: &BlockContext,
    callee: &FunctionLikeIdentifier,
    usage: CallUsage,
) {
    if !sa.get_config().find_unused_definitions {
        return;
    }
    let non_production = !sa.file_analyzer.file_source.is_production_code
        || context
            .function_context
            .get_functionlike_info(sa.codebase)
            .is_some_and(|info| !info.is_production_code)
        || context
            .function_context
            .calling_class
            .and_then(|class| sa.codebase.classlike_infos.get(&class))
            .is_some_and(|info| !info.is_production_code);
    let callee = match callee {
        FunctionLikeIdentifier::Function(name) => (*name, StrId::EMPTY),
        FunctionLikeIdentifier::Method(_, _) => {
            let method = sa
                .codebase
                .get_declaring_method_id(&callee.as_method_identifier().unwrap());
            (method.0, method.1)
        }
        FunctionLikeIdentifier::Closure(_, _) => return,
    };
    let caller = context
        .function_context
        .calling_functionlike_id
        .map(|id| id.to_ref())
        .unwrap_or((
            context
                .function_context
                .calling_class
                .unwrap_or(sa.get_file_path().0),
            StrId::EMPTY,
        ));
    let calls = if non_production {
        &mut data.symbol_references.non_production_call_usage
    } else {
        &mut data.symbol_references.production_call_usage
    };
    calls
        .entry(caller)
        .or_default()
        .entry(callee)
        .or_default()
        .extend(&usage);
}

pub(crate) fn record_call(
    sa: &StatementsAnalyzer,
    data: &mut FunctionAnalysisData,
    context: &BlockContext,
    callee: &FunctionLikeIdentifier,
    info: &FunctionLikeInfo,
    args: &[aast::Argument],
    has_unpack: bool,
    pos: &Pos,
) {
    if !info.user_defined || info.is_closure {
        return;
    }
    let mut usage = CallUsage {
        return_value_used: !data
            .discarded_call_results
            .contains(&(pos.start_offset() as u32, pos.end_offset() as u32)),
        unknown_args: has_unpack,
        ..Default::default()
    };
    for arg in args {
        if let aast::Argument::Anamed(name, _) = arg {
            if let Some(offset) = info.params.iter().position(|p| {
                sa.interner.lookup(&p.name.0).trim_start_matches('$')
                    == name.1.trim_start_matches('$')
            }) {
                usage.named_args.insert(offset);
            } else {
                usage.unknown_args = true;
            }
        } else {
            usage.max_positional_args += 1;
        }
    }
    record(sa, data, context, callee, usage);
}

/// Records a call that runs a constructor, for the unused promoted property fix
/// (which has to drop the argument a removed parameter received at every call).
pub(crate) fn record_constructor_call(
    sa: &StatementsAnalyzer,
    data: &mut FunctionAnalysisData,
    context: &BlockContext,
    class: StrId,
    dynamic: bool,
    args: &[aast::Argument],
    unpacked_arg: &Option<aast::Expr>,
) {
    let config = sa.get_config();
    if !config.find_unused_definitions
        || config.add_fixmes
        || !(config
            .issues_to_fix
            .contains(&IssueKind::UnusedPrivateProperty)
            || config
                .issues_to_fix
                .contains(&IssueKind::UnusedPublicOrProtectedProperty))
    {
        return;
    }
    let caller = context
        .function_context
        .calling_functionlike_id
        .map(|id| id.to_ref())
        .unwrap_or((
            context
                .function_context
                .calling_class
                .unwrap_or(sa.get_file_path().0),
            StrId::EMPTY,
        ));
    let mut site = ConstructorCallSite {
        class,
        dynamic,
        file: *sa.get_file_path(),
        args_offset: args
            .first()
            .map_or(0, |arg| arg.to_expr_ref().pos().start_offset() as u32),
        args: vec![],
        has_named_args: false,
        has_unpacked_args: unpacked_arg.is_some(),
    };
    for arg in args {
        match arg {
            aast::Argument::Anamed(..) => site.has_named_args = true,
            aast::Argument::Ainout(..) => site.args.push(false),
            aast::Argument::Anormal(expr) => site.args.push(is_droppable(expr)),
        }
    }
    data.symbol_references
        .constructor_call_sites
        .entry(caller)
        .or_default()
        .push(site);
}

/// Whether removing an argument expression cannot change what a program does:
/// it calls nothing, creates no objects and assigns nothing.
fn is_droppable(expr: &aast::Expr) -> bool {
    use aast::Expr_;
    match &expr.2 {
        Expr_::Null
        | Expr_::True
        | Expr_::False
        | Expr_::Int(_)
        | Expr_::Float(_)
        | Expr_::String(_)
        | Expr_::This
        | Expr_::Id(_)
        | Expr_::Lvar(_)
        | Expr_::Dollardollar(_)
        | Expr_::ClassConst(_)
        | Expr_::ClassGet(_)
        | Expr_::Nameof(_)
        | Expr_::EnumClassLabel(_)
        | Expr_::FunctionPointer(_)
        | Expr_::Efun(_)
        | Expr_::Lfun(_) => true,
        Expr_::String2(parts) | Expr_::Tuple(parts) => parts.iter().all(is_droppable),
        Expr_::PrefixedString(inner) => is_droppable(&inner.1),
        Expr_::ValCollection(inner) => inner.2.iter().all(is_droppable),
        Expr_::KeyValCollection(inner) => inner
            .2
            .iter()
            .all(|field| is_droppable(&field.0) && is_droppable(&field.1)),
        Expr_::Shape(fields) => fields.iter().all(|field| match field {
            aast::ShapeExprField::SFField(_, value) | aast::ShapeExprField::SFSplat(value) => {
                is_droppable(value)
            }
        }),
        Expr_::ArrayGet(inner) => {
            is_droppable(&inner.0) && inner.1.as_ref().is_none_or(is_droppable)
        }
        Expr_::ObjGet(inner) => {
            matches!(inner.3, aast::PropOrMethod::IsProp)
                && is_droppable(&inner.0)
                && matches!(inner.1.2, Expr_::Id(_))
        }
        Expr_::ReadonlyExpr(inner) => is_droppable(inner),
        Expr_::Upcast(inner) | Expr_::Is(inner) => is_droppable(&inner.0),
        Expr_::Cast(inner) => is_droppable(&inner.1),
        Expr_::Unop(inner) => {
            !matches!(
                inner.0,
                aast::Uop::Uincr | aast::Uop::Udecr | aast::Uop::Upincr | aast::Uop::Updecr
            ) && is_droppable(&inner.1)
        }
        Expr_::Binop(binop) => is_droppable(&binop.lhs) && is_droppable(&binop.rhs),
        Expr_::Eif(inner) => {
            is_droppable(&inner.0)
                && inner.1.as_ref().is_none_or(is_droppable)
                && is_droppable(&inner.2)
        }
        _ => false,
    }
}
