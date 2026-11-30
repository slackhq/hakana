use std::rc::Rc;

use hakana_code_info::codebase_info::CodebaseInfo;
use hakana_code_info::functionlike_identifier::FunctionLikeIdentifier;
use hakana_code_info::taint::SinkType;
use hakana_code_info::ttype::get_mixed;
use hakana_code_info::var_name::VarName;
use hakana_code_info::{ExprId, GenericParent, VarId};
use hakana_parser::aast;
use hakana_str::{Interner, StrId};
use rustc_hash::FxHashMap;

use hakana_code_info::classlike_info::ClassLikeInfo;
use hakana_code_info::data_flow::graph::GraphKind;
use hakana_code_info::data_flow::node::{DataFlowNode, DataFlowNodeKind};
use hakana_code_info::data_flow::path::PathKind;
use hakana_code_info::method_identifier::MethodIdentifier;
use hakana_code_info::t_atomic::{TAtomic, TGenericParam, TNamedObject};
use hakana_code_info::t_union::TUnion;
use hakana_code_info::ttype::{
    get_mixed_any, get_nothing, get_string, template,
    type_expander::{self, TypeExpansionOptions},
};
use hakana_parser::aast::Pos;

use crate::expr::expression_identifier::get_expr_id;
use crate::function_analysis_data::FunctionAnalysisData;
use crate::scope::BlockContext;
use crate::statements_analyzer::StatementsAnalyzer;
use hakana_code_info::functionlike_info::{FnEffect, FunctionLikeInfo};
use hakana_code_info::ttype::template::{TemplateBound, TemplateResult};

use super::function_call_return_type_fetcher::add_special_param_dataflow;

pub(crate) fn fetch(
    statements_analyzer: &StatementsAnalyzer,
    analysis_data: &mut FunctionAnalysisData,
    context: &mut BlockContext,
    lhs_expr: Option<&aast::Expr>,
    call_expr: (&[aast::Targ], &[aast::Argument], &Option<aast::Expr>),
    method_id: &MethodIdentifier,
    declaring_method_id: &MethodIdentifier,
    lhs_type_part: &TAtomic,
    lhs_var_id: Option<&String>,
    functionlike_storage: &FunctionLikeInfo,
    classlike_storage: &ClassLikeInfo,
    template_result: &TemplateResult,
    call_pos: &Pos,
    is_virtual: bool,
) -> TUnion {
    let codebase = statements_analyzer.codebase;

    // Get the calling function's where constraints to apply to the return type
    let calling_where_constraints = context
        .function_context
        .get_functionlike_info(codebase)
        .map(|info| &info.where_constraints)
        .filter(|c| !c.is_empty());

    let mut return_type_candidate = if let Some(return_type) = get_special_method_return(
        method_id,
        functionlike_storage,
        statements_analyzer.interner,
    ) {
        return_type
    } else {
        functionlike_storage.return_type.clone().unwrap_or(
            if method_id.1 == statements_analyzer.interner.get("__toString").unwrap() {
                get_string()
            } else {
                get_mixed_any()
            },
        )
    };

    let method_storage = &functionlike_storage.method_info.as_ref().unwrap();

    let mut template_result = template_result.clone();

    if !functionlike_storage.template_types.is_empty() {
        for (template_name, _) in &functionlike_storage.template_types {
            template_result
                .lower_bounds
                .entry(*template_name)
                .or_insert(FxHashMap::from_iter([(
                    GenericParent::FunctionLike(declaring_method_id.1),
                    vec![TemplateBound::new(get_nothing(), 1, None, None)],
                )]));
        }
    }

    if !template_result.lower_bounds.is_empty() {
        type_expander::expand_union(
            codebase,
            &Some(statements_analyzer.interner),
            statements_analyzer.get_file_path(),
            &mut return_type_candidate,
            &TypeExpansionOptions {
                self_class: Some(method_id.0),
                parent_class: classlike_storage.direct_parent_class,
                function_is_final: method_storage.is_final,
                expand_generic: true,
                ..Default::default()
            },
            &mut analysis_data.data_flow_graph,
            &mut 0,
        );

        return_type_candidate = template::inferred_type_replacer::replace(
            &return_type_candidate,
            &template_result,
            codebase,
        );
    }

    type_expander::expand_union(
        codebase,
        &Some(statements_analyzer.interner),
        &statements_analyzer.file_analyzer.file_source.file_path,
        &mut return_type_candidate,
        &TypeExpansionOptions {
            self_class: Some(method_id.0),
            static_class_type: match lhs_type_part {
                TAtomic::TNamedObject(TNamedObject { .. })
                | TAtomic::TGenericParam(TGenericParam { .. })
                | TAtomic::TObjectIntersection { .. } => {
                    type_expander::StaticClassType::Object(lhs_type_part)
                }
                TAtomic::TGenericClassname { as_type, .. }
                | TAtomic::TClassname { as_type }
                | TAtomic::TGenericClassPtr { as_type, .. }
                | TAtomic::TClassPtr { as_type } => type_expander::StaticClassType::Object(as_type),
                TAtomic::TLiteralClassname { name } | TAtomic::TLiteralClassPtr { name } => {
                    type_expander::StaticClassType::Name(*name)
                }
                _ => type_expander::StaticClassType::None,
            },
            parent_class: classlike_storage.direct_parent_class,
            function_is_final: method_storage.is_final,
            expand_generic: true,
            // Apply calling function's where constraints to narrow class template params
            where_constraints: calling_where_constraints,
            ..Default::default()
        },
        &mut analysis_data.data_flow_graph,
        &mut 0,
    );

    if return_type_candidate.is_nothing() && context.function_context.ignore_noreturn_calls {
        return_type_candidate = get_mixed();
    }

    add_dataflow(
        statements_analyzer,
        return_type_candidate,
        context,
        lhs_expr,
        call_expr,
        method_id,
        declaring_method_id,
        lhs_var_id,
        functionlike_storage,
        analysis_data,
        call_pos,
        is_virtual,
    )
}

fn get_special_method_return(
    method_id: &MethodIdentifier,
    functionlike_storage: &FunctionLikeInfo,
    interner: &Interner,
) -> Option<TUnion> {
    match method_id.0 {
        StrId::DATE_TIME | StrId::DATE_TIME_IMMUTABLE => {
            if interner.lookup(&method_id.1) == "createFromFormat" {
                let mut false_or_datetime = TUnion::new(vec![
                    TAtomic::TNamedObject(TNamedObject {
                        name: method_id.0,
                        type_params: None,
                        is_this: false,
                        remapped_params: false,
                    }),
                    TAtomic::TFalse,
                ]);
                false_or_datetime.ignore_falsable_issues = true;
                return Some(false_or_datetime);
            }
        }
        StrId::DOMDOCUMENT => {
            if interner.lookup(&method_id.1) == "createElement" {
                let mut false_or_domelement = TUnion::new(vec![
                    TAtomic::TNamedObject(TNamedObject {
                        name: interner.get("DOMElement").unwrap(),
                        type_params: None,
                        is_this: false,
                        remapped_params: false,
                    }),
                    TAtomic::TFalse,
                ]);
                false_or_domelement.ignore_falsable_issues = true;
                return Some(false_or_domelement);
            }
        }
        StrId::DOMNAMED_NODE_MAP => {
            let method_name = interner.lookup(&method_id.1);
            if matches!(method_name, "item" | "getNamedItem") {
                // The hhi declares these as returning `Tnode`, but at runtime they
                // return null when there is no such item (and false if the DOM
                // object cannot be created). Keep the declared `Tnode` so that it
                // is resolved against the map's type argument (e.g. `DOMAttr` for
                // `DOMNode::$attributes`), and add the missing null/false.
                let mut return_type =
                    functionlike_storage.return_type.clone().unwrap_or_else(|| {
                        TUnion::new(vec![TAtomic::TNamedObject(TNamedObject {
                            name: StrId::DOMNODE,
                            type_params: None,
                            is_this: false,
                            remapped_params: false,
                        })])
                    });
                return_type.types.push(TAtomic::TFalse);
                return_type.types.push(TAtomic::TNull);
                return_type.ignore_falsable_issues = true;
                return Some(return_type);
            }
        }
        StrId::SIMPLE_XML_ELEMENT => match interner.lookup(&method_id.1) {
            "children" | "attributes" | "addChild" => {
                let null_or_simplexmlelement = TUnion::new(vec![
                    TAtomic::TNamedObject(TNamedObject {
                        name: interner.get("SimpleXMLElement").unwrap(),
                        type_params: None,
                        is_this: false,
                        remapped_params: false,
                    }),
                    TAtomic::TNull,
                ]);
                return Some(null_or_simplexmlelement);
            }
            _ => {}
        },
        StrId::MESSAGE_FORMATTER => {
            if method_id.1 == StrId::FORMAT_MESSAGE {
                let mut u = TUnion::new(vec![TAtomic::TString, TAtomic::TFalse]);
                u.ignore_falsable_issues = true;
                return Some(u);
            }
        }
        _ => {}
    }

    None
}

fn add_dataflow(
    statements_analyzer: &StatementsAnalyzer,
    mut return_type_candidate: TUnion,
    context: &mut BlockContext,
    lhs_expr: Option<&aast::Expr>,
    call_expr: (&[aast::Targ], &[aast::Argument], &Option<aast::Expr>),
    method_id: &MethodIdentifier,
    declaring_method_id: &MethodIdentifier,
    lhs_var_id: Option<&String>,
    functionlike_storage: &FunctionLikeInfo,
    analysis_data: &mut FunctionAnalysisData,
    call_pos: &Pos,
    is_virtual: bool,
) -> TUnion {
    // todo dispatch AddRemoveTaintsEvent

    let added_taints = vec![];
    let removed_taints = vec![];

    if let GraphKind::WholeProgram(_) = &analysis_data.data_flow_graph.kind
        && !context.allow_taints
    {
        return return_type_candidate;
    }

    let codebase = statements_analyzer.codebase;

    let method_call_node;
    let exact_method = functionlike_storage
        .method_info
        .as_ref()
        .is_some_and(|method| {
            method.is_final
                || method.visibility
                    == hakana_code_info::member_visibility::MemberVisibility::Private
        })
        || codebase
            .classlike_infos
            .get(&method_id.0)
            .is_some_and(|class| class.is_final);
    return_type_candidate.uri_prefix = (matches!(
        analysis_data.data_flow_graph.kind,
        GraphKind::WholeProgram(_)
    ) && exact_method
        && functionlike_storage.user_defined
        && return_type_candidate
            .types
            .iter()
            .all(|ty| ty.is_string() || ty.is_string_subtype())
        && !functionlike_storage.is_async
        && !functionlike_storage.ignore_taint_path
        && functionlike_storage.taint_source_types.is_empty())
    .then(|| {
        hakana_code_info::data_flow::uri_prefix::UriPrefix::returning(
            FunctionLikeIdentifier::Method(declaring_method_id.0, declaring_method_id.1),
        )
    });

    if let GraphKind::WholeProgram(_) = &analysis_data.data_flow_graph.kind {
        let suppress_source = !functionlike_storage.not_source_when.is_empty()
            && functionlike_storage.suppresses_taint_source(
                &call_expr
                    .1
                    .iter()
                    .map(|arg| analysis_data.get_expr_type(arg.to_expr_ref().pos()))
                    .collect::<Vec<_>>(),
            );
        method_call_node = get_tainted_method_node(
            statements_analyzer,
            context,
            lhs_expr,
            method_id,
            declaring_method_id,
            lhs_var_id,
            functionlike_storage,
            analysis_data,
            call_pos,
            added_taints,
            removed_taints,
            codebase,
            suppress_source,
            is_virtual,
        );
    } else {
        method_call_node = DataFlowNode::get_for_method_return(
            &FunctionLikeIdentifier::Method(method_id.0, method_id.1),
            functionlike_storage.return_type_location,
            if functionlike_storage.specialize_call {
                Some(statements_analyzer.get_hpos(call_pos))
            } else {
                None
            },
        );

        if let Some(lhs_expr) = lhs_expr
            && let Some(expr_type) = analysis_data.expr_types.get(&(
                lhs_expr.pos().start_offset() as u32,
                lhs_expr.pos().end_offset() as u32,
            ))
        {
            let lhs_expr_parent_nodes = &expr_type.parent_nodes;

            if matches!(functionlike_storage.effects, FnEffect::Pure) {
                for parent_node in lhs_expr_parent_nodes {
                    analysis_data.data_flow_graph.add_path(
                        &parent_node.id,
                        &method_call_node.id,
                        PathKind::StringTransform,
                        vec![],
                        vec![],
                    );
                }
            } else {
                let sink_node = DataFlowNode::get_for_unlabelled_sink(
                    statements_analyzer.get_hpos(lhs_expr.pos()),
                );

                for parent_node in lhs_expr_parent_nodes {
                    analysis_data.data_flow_graph.add_path(
                        &parent_node.id,
                        &sink_node.id,
                        PathKind::Default,
                        vec![],
                        vec![],
                    );
                }

                analysis_data.data_flow_graph.add_node(sink_node);
            }
        }
    }

    if matches!(
        analysis_data.data_flow_graph.kind,
        GraphKind::WholeProgram(_)
    ) && method_id.1 == StrId::CONSTRUCT
    {
        let exception_args = super::new_analyzer::native_exception_args(
            statements_analyzer,
            Some(functionlike_storage),
            declaring_method_id,
            call_expr.1,
            analysis_data,
        );
        if !exception_args.is_empty() {
            let receiver = DataFlowNode::get_for_this_after_method(
                method_id,
                functionlike_storage.return_type_location,
                Some(statements_analyzer.get_hpos(call_pos)),
            );
            for (field, parents) in exception_args {
                for parent in parents {
                    analysis_data.data_flow_graph.add_path(
                        &parent.id,
                        &receiver.id,
                        PathKind::PropertyAssignment(
                            method_id.0,
                            statements_analyzer.interner.get(field).unwrap(),
                        ),
                        vec![],
                        vec![],
                    );
                }
            }
            analysis_data.data_flow_graph.add_node(receiver);
        }
    }

    if matches!(
        analysis_data.data_flow_graph.kind,
        GraphKind::WholeProgram(_)
    ) && !functionlike_storage.user_defined
        && matches!(
            statements_analyzer.interner.lookup(&declaring_method_id.0),
            "Exception"
                | "Error"
                | "Throwable"
                | "IExceptionWithPureGetMessage"
                | "ExceptionWithPureGetMessageTrait"
        )
        && let Some(lhs) = lhs_expr
    {
        let field = match statements_analyzer.interner.lookup(&method_id.1) {
            "getMessage" => Some("message"),
            "getCode" => Some("code"),
            "getPrevious" => Some("previous"),
            _ => None,
        };
        let path = field
            .map(|field| {
                PathKind::PropertyFetch(
                    declaring_method_id.0,
                    statements_analyzer.interner.get(field).unwrap(),
                )
            })
            .or_else(|| {
                matches!(
                    statements_analyzer.interner.lookup(&method_id.1),
                    "__toString" | "toString"
                )
                .then_some(PathKind::Serialize)
            });
        if let Some(path) = path {
            let parents = analysis_data
                .get_expr_type(lhs.pos())
                .map(|ty| ty.parent_nodes.clone())
                .unwrap_or_default();
            for parent in parents {
                analysis_data.data_flow_graph.add_path(
                    &parent.id,
                    &method_call_node.id,
                    path.clone(),
                    vec![],
                    vec![],
                );
            }
        }
    }

    if method_id.0 == StrId::SHAPES && method_id.1 == StrId::KEY_EXISTS {
        add_special_param_dataflow(
            statements_analyzer,
            &FunctionLikeIdentifier::Method(method_id.0, method_id.1),
            true,
            0,
            statements_analyzer.get_hpos(call_expr.1[0].to_expr_ref().pos()),
            call_pos,
            &FxHashMap::default(),
            &mut analysis_data.data_flow_graph,
            &method_call_node,
            PathKind::Aggregate,
        );
    } else if method_id.0 == StrId::MESSAGE_FORMATTER && method_id.1 == StrId::FORMAT_MESSAGE {
        add_special_param_dataflow(
            statements_analyzer,
            &FunctionLikeIdentifier::Method(method_id.0, method_id.1),
            true,
            0,
            statements_analyzer.get_hpos(call_expr.1[0].to_expr_ref().pos()),
            call_pos,
            &FxHashMap::default(),
            &mut analysis_data.data_flow_graph,
            &method_call_node,
            PathKind::Aggregate,
        );
        add_special_param_dataflow(
            statements_analyzer,
            &FunctionLikeIdentifier::Method(method_id.0, method_id.1),
            true,
            1,
            statements_analyzer.get_hpos(call_expr.1[1].to_expr_ref().pos()),
            call_pos,
            &FxHashMap::default(),
            &mut analysis_data.data_flow_graph,
            &method_call_node,
            PathKind::StringTransform,
        );
        add_special_param_dataflow(
            statements_analyzer,
            &FunctionLikeIdentifier::Method(method_id.0, method_id.1),
            true,
            2,
            statements_analyzer.get_hpos(call_expr.1[2].to_expr_ref().pos()),
            call_pos,
            &FxHashMap::default(),
            &mut analysis_data.data_flow_graph,
            &method_call_node,
            PathKind::UnknownArrayFetch(
                hakana_code_info::data_flow::path::ArrayDataKind::ArrayValue,
            ),
        );
    }

    for (param_offset, param) in functionlike_storage.params.iter().enumerate() {
        if param.propagate_taint
            && let Some(arg) = call_expr.1.get(param_offset)
        {
            let arg_pos = statements_analyzer.get_hpos(arg.to_expr_ref().pos());

            add_special_param_dataflow(
                statements_analyzer,
                &FunctionLikeIdentifier::Method(method_id.0, method_id.1),
                functionlike_storage.specialize_call,
                param_offset,
                arg_pos,
                call_pos,
                &FxHashMap::default(),
                &mut analysis_data.data_flow_graph,
                &method_call_node,
                PathKind::Default,
            );
        }
    }

    analysis_data
        .data_flow_graph
        .add_node(method_call_node.clone());

    if let Some(encoding) = functionlike_storage.return_value_encoding {
        let formatted_node = DataFlowNode::get_for_local_string(
            "HTML-safe JSON expression".to_string(),
            statements_analyzer.get_hpos(call_pos),
        );
        analysis_data.data_flow_graph.add_path(
            &method_call_node.id,
            &formatted_node.id,
            PathKind::Encode(encoding),
            vec![],
            vec![],
        );
        analysis_data
            .data_flow_graph
            .add_node(formatted_node.clone());
        return_type_candidate.parent_nodes = vec![formatted_node];
    } else {
        return_type_candidate.parent_nodes = vec![method_call_node.clone()];
    }

    return_type_candidate
}

fn get_tainted_method_node(
    statements_analyzer: &StatementsAnalyzer<'_>,
    context: &mut BlockContext,
    lhs_expr: Option<&aast::Expr>,
    method_id: &MethodIdentifier,
    declaring_method_id: &MethodIdentifier,
    lhs_var_id: Option<&String>,
    functionlike_storage: &FunctionLikeInfo,
    analysis_data: &mut FunctionAnalysisData,
    call_pos: &Pos,
    added_taints: Vec<SinkType>,
    removed_taints: Vec<SinkType>,
    codebase: &CodebaseInfo,
    suppress_source: bool,
    is_virtual: bool,
) -> DataFlowNode {
    let data_flow_graph = &mut analysis_data.data_flow_graph;
    let mut targets = std::collections::BTreeMap::from([(*declaring_method_id, vec![method_id.0])]);
    if is_virtual || lhs_expr.is_some() {
        for descendant in codebase.get_all_descendants(&method_id.0) {
            if codebase.method_exists(&descendant, &method_id.1) {
                let target = if is_virtual {
                    codebase.get_declaring_method_id(&MethodIdentifier(descendant, method_id.1))
                } else {
                    *declaring_method_id
                };
                targets.entry(target).or_default().push(descendant);
            }
        }
    }
    let has_receiver_variants =
        targets.len() > 1 || targets.values().any(|receivers| receivers.len() > 1);
    let method_call_node = if has_receiver_variants {
        DataFlowNode::get_for_local_string(
            format!(
                "call to {}",
                method_id.to_string(statements_analyzer.interner)
            ),
            statements_analyzer.get_hpos(call_pos),
        )
    } else {
        DataFlowNode::get_for_method_return(
            &FunctionLikeIdentifier::Method(method_id.0, method_id.1),
            functionlike_storage.return_type_location,
            functionlike_storage
                .specialize_call
                .then(|| statements_analyzer.get_hpos(call_pos)),
        )
    };
    let caller = if lhs_var_id.is_some_and(|name| name == "$this") {
        context
            .function_context
            .calling_functionlike_id
            .and_then(|function| function.as_method_identifier())
            .filter(|caller| {
                codebase
                    .all_classlike_descendants
                    .get(&caller.0)
                    .is_some_and(|descendants| !descendants.is_empty())
            })
            .map(|caller| {
                let mut classes = codebase
                    .get_all_descendants(&caller.0)
                    .into_iter()
                    .collect::<Vec<_>>();
                classes.push(caller.0);
                classes.sort_unstable();
                classes.dedup();
                (caller, std::sync::Arc::new(classes))
            })
    } else {
        None
    };
    for (target, mut receivers) in targets {
        receivers.sort_unstable();
        receivers.dedup();
        let target_storage = codebase.get_method(&target).unwrap_or(functionlike_storage);
        let target_node = DataFlowNode::get_for_method_return(
            &FunctionLikeIdentifier::Method(target.0, target.1),
            target_storage.return_type_location,
            target_storage
                .specialize_call
                .then(|| statements_analyzer.get_hpos(call_pos)),
        );
        if target_node.id != method_call_node.id {
            data_flow_graph.add_node(target_node.clone());
            data_flow_graph.add_path(
                &target_node.id,
                &method_call_node.id,
                PathKind::MethodReturn(std::sync::Arc::new(
                    hakana_code_info::data_flow::path::MethodReceiver {
                        callee: target,
                        caller: caller.clone(),
                        classes: receivers,
                    },
                )),
                added_taints.clone(),
                removed_taints.clone(),
            );
        }
    }

    if method_id.1 == StrId::CONSTRUCT
        && let Some(var_type) = context.locals.get_mut("$this")
    {
        let before_construct_node = DataFlowNode::get_for_this_before_method(
            method_id,
            functionlike_storage.return_type_location,
            Some(statements_analyzer.get_hpos(call_pos)),
        );

        for this_parent_node in &var_type.parent_nodes {
            data_flow_graph.add_path(
                &this_parent_node.id,
                &before_construct_node.id,
                PathKind::Default,
                vec![],
                vec![],
            )
        }

        data_flow_graph.add_node(before_construct_node);

        let after_construct_node = DataFlowNode::get_for_this_after_method(
            method_id,
            functionlike_storage.return_type_location,
            Some(statements_analyzer.get_hpos(call_pos)),
        );

        let mut var_type_inner = (**var_type).clone();

        var_type_inner.parent_nodes = vec![after_construct_node.clone()];

        data_flow_graph.add_node(after_construct_node);

        *var_type = Rc::new(var_type_inner);
    }

    if let (Some(lhs_expr), Some(lhs_var_id)) = (lhs_expr, lhs_var_id)
        && functionlike_storage.specialize_call
        && let Some(context_type) = &analysis_data
            .expr_types
            .get(&(
                lhs_expr.pos().start_offset() as u32,
                lhs_expr.pos().end_offset() as u32,
            ))
            .cloned()
    {
        let lhs_var_expr_id = get_expr_id(lhs_expr, statements_analyzer);

        let var_node = match lhs_var_expr_id {
            Some(ExprId::Var(id)) => {
                DataFlowNode::get_for_lvar(VarId(id), statements_analyzer.get_hpos(lhs_expr.pos()))
            }
            Some(ExprId::InstanceProperty(lhs_expr, name_pos, rhs_expr)) => {
                DataFlowNode::get_for_local_property_fetch(lhs_expr, rhs_expr, name_pos)
            }
            None => DataFlowNode::get_for_instance_method_call(
                statements_analyzer.get_hpos(lhs_expr.pos()),
            ),
        };

        let this_before_method_node = DataFlowNode::get_for_this_before_method(
            declaring_method_id,
            functionlike_storage.name_location,
            Some(statements_analyzer.get_hpos(call_pos)),
        );

        for parent_node in &context_type.parent_nodes {
            data_flow_graph.add_path(
                &parent_node.id,
                &this_before_method_node.id,
                PathKind::Default,
                vec![],
                vec![],
            );
        }

        let this_after_method_node = DataFlowNode::get_for_this_after_method(
            declaring_method_id,
            functionlike_storage.name_location,
            Some(statements_analyzer.get_hpos(call_pos)),
        );

        data_flow_graph.add_path(
            &this_after_method_node.id,
            &var_node.id,
            PathKind::Default,
            vec![],
            vec![],
        );

        let mut context_type_inner = (**context_type).clone();

        context_type_inner.parent_nodes = vec![var_node.clone()];

        context.locals.insert(
            VarName::new(lhs_var_id.clone()),
            Rc::new(context_type_inner),
        );

        data_flow_graph.add_node(var_node);
        data_flow_graph.add_node(this_before_method_node);
        data_flow_graph.add_node(this_after_method_node);
    }

    if !functionlike_storage.taint_source_types.is_empty() && !suppress_source {
        let method_call_node_source = DataFlowNode {
            id: method_call_node.id.clone(),
            kind: DataFlowNodeKind::TaintSource {
                pos: method_call_node.get_pos(),
                types: functionlike_storage.taint_source_types.clone(),
            },
        };
        data_flow_graph.add_node(method_call_node_source);
    }

    method_call_node
}
