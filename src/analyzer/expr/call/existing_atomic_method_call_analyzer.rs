use std::rc::Rc;

use hakana_code_info::analysis_result::Replacement;
use hakana_code_info::function_context::FunctionLikeIdentifier;
use hakana_code_info::issue::{Issue, IssueKind};
use hakana_code_info::method_identifier::MethodIdentifier;
use hakana_code_info::t_atomic::{TDict, TNamedObject};
use hakana_code_info::ttype::get_null;
use hakana_code_info::ttype::template::TemplateBound;
use hakana_code_info::ttype::template::standin_type_replacer::{self, StandinOpts};
use hakana_code_info::ttype::{
    add_union_type, get_arraykey, get_dict, get_mixed_any, get_nothing,
    intersect_union_types_simple, template::TemplateResult,
};
use hakana_code_info::var_name::VarName;
use hakana_code_info::{EFFECT_WRITE_LOCAL, GenericParent, VarId};
use hakana_code_info::{
    assertion::Assertion,
    data_flow::{
        node::DataFlowNode,
        path::{ArrayDataKind, PathKind},
    },
    t_atomic::{DictKey, TAtomic},
    t_union::TUnion,
};
use hakana_parser::aast;
use hakana_parser::aast::Pos;
use hakana_str::StrId;
use indexmap::IndexMap;
use rustc_hash::FxHashMap;

use crate::expr::fetch::array_fetch_analyzer::{
    add_array_fetch_dataflow, get_array_access_type_given_offset,
};
use crate::stmt_analyzer::AnalysisError;
use crate::{
    expr::{
        call_analyzer::check_method_args, expression_identifier,
        fetch::array_fetch_analyzer::handle_array_access_on_dict,
    },
    function_analysis_data::FunctionAnalysisData,
    scope::BlockContext,
    scope_analyzer::ScopeAnalyzer,
    statements_analyzer::StatementsAnalyzer,
};

use super::function_call_analyzer::check_service_calls;
use super::{class_template_param_collector, method_call_return_type_fetcher};

pub(crate) fn analyze(
    statements_analyzer: &StatementsAnalyzer,
    mut classlike_name: StrId,
    method_name: &StrId,
    lhs_expr: Option<&aast::Expr>,
    call_expr: (&[aast::Targ], &[aast::Argument], &Option<aast::Expr>),
    lhs_type_part: &TAtomic,
    pos: &Pos,
    method_name_pos: Option<&Pos>,
    analysis_data: &mut FunctionAnalysisData,
    context: &mut BlockContext,
    lhs_var_id: Option<&String>,
    is_virtual: bool,
) -> Result<TUnion, AnalysisError> {
    analysis_data.symbol_references.add_reference_to_symbol(
        &context.function_context,
        classlike_name,
        false,
    );

    let codebase = statements_analyzer.codebase;

    if classlike_name == StrId::STATIC {
        classlike_name = context.function_context.calling_class.unwrap();
    }

    add_xhp_attribute_reference_for_accessor_call(
        statements_analyzer,
        classlike_name,
        method_name,
        call_expr.1,
        analysis_data,
        context,
    );

    if *method_name == StrId::CONSTRUCT {
        // `parent::__construct(...)` runs exactly the parent's constructor; a
        // virtual call or one on an object may run a subclass's.
        crate::expr::call_usage::record_constructor_call(
            statements_analyzer,
            analysis_data,
            context,
            classlike_name,
            is_virtual || lhs_expr.is_some(),
            call_expr.1,
            call_expr.2,
        );
    }

    let method_id = MethodIdentifier(classlike_name, *method_name);

    let declaring_method_id = codebase.get_declaring_method_id(&method_id);

    let classlike_storage = codebase.classlike_infos.get(&classlike_name).unwrap();

    analysis_data
        .symbol_references
        .add_reference_to_class_member(
            &context.function_context,
            (declaring_method_id.0, declaring_method_id.1),
            false,
        );

    // Track member definition location for go-to-definition support
    if statements_analyzer
        .get_config()
        .collect_goto_definition_locations
        && let Some(method_name_pos) = method_name_pos
    {
        analysis_data.definition_locations.insert(
            (
                method_name_pos.start_offset() as u32,
                method_name_pos.end_offset() as u32,
            ),
            (declaring_method_id.0, declaring_method_id.1),
        );
    }

    if method_id != declaring_method_id
        && codebase.class_or_trait_extends(&method_id.0, &declaring_method_id.0)
    {
        let mut child_storage = classlike_storage;
        let mut child_class_name = classlike_name;
        loop {
            analysis_data
                .symbol_references
                .add_reference_to_class_member(
                    &context.function_context,
                    (child_class_name, method_id.1),
                    false,
                );

            for used_trait in &child_storage.used_traits {
                analysis_data
                    .symbol_references
                    .add_reference_to_class_member(
                        &context.function_context,
                        (*used_trait, method_id.1),
                        false,
                    );
            }

            if let Some(parent_class) = child_storage.direct_parent_class {
                if parent_class == declaring_method_id.0 {
                    break;
                }

                if let Some(parent_class_storage) = codebase.classlike_infos.get(&parent_class) {
                    child_storage = parent_class_storage;
                    child_class_name = parent_class;
                } else {
                    break;
                }
            } else {
                // The declaring class is an ancestor via `require extends` rather than
                // actual inheritance (e.g. a trait whose required interface requires a
                // class), so the parent-class chain ends before reaching it.
                break;
            }
        }
    }

    if let Some(overridden_classlikes) = classlike_storage
        .overridden_method_ids
        .get(&declaring_method_id.1)
    {
        for overridden_classlike in overridden_classlikes {
            analysis_data
                .symbol_references
                .add_reference_to_overridden_class_member(
                    &context.function_context,
                    (*overridden_classlike, declaring_method_id.1),
                );
        }
    }

    let declaring_classlike_storage =
        if let Some(s) = codebase.classlike_infos.get(&declaring_method_id.0) {
            s
        } else {
            return Err(AnalysisError::InternalError(
                "could not load storage for declaring method".to_string(),
                statements_analyzer.get_hpos(pos),
            ));
        };

    let functionlike_storage = if let Some(s) = codebase.get_method(&declaring_method_id) {
        s
    } else {
        return Err(AnalysisError::InternalError(
            "could not load storage for declaring method".to_string(),
            statements_analyzer.get_hpos(pos),
        ));
    };

    // A static method called on a bare generic classname (e.g.
    // Filter::exclude(...)) has no bound class template params — solve them
    // from the arguments like function templates instead of fixing them to
    // their constraints. When the method is called through a subclass, the
    // class template params may be bound by inheritance, so the collector
    // handles them instead.
    let solve_class_templates_from_args = functionlike_storage
        .method_info
        .as_ref()
        .is_some_and(|method_info| method_info.is_static)
        && declaring_method_id.0 == classlike_name
        && !declaring_classlike_storage.template_types.is_empty()
        && matches!(
            lhs_type_part,
            TAtomic::TNamedObject(TNamedObject {
                type_params: None,
                is_this: false,
                ..
            })
        );

    let mut class_template_params = if solve_class_templates_from_args
        || (classlike_name == StrId::VECTOR && *method_name == StrId::FROM_ITEMS)
    {
        None
    } else {
        let receiver = super::atomic_static_call_analyzer::lookup_type(lhs_type_part);
        let receiver = match receiver {
            TAtomic::TObjectIntersection { types } => types
                .iter()
                .find(|ty| matches!(ty, TAtomic::TNamedObject(obj) if obj.name == classlike_name))
                .unwrap_or(receiver),
            _ => receiver,
        };
        class_template_param_collector::collect(
            codebase,
            declaring_classlike_storage,
            classlike_storage,
            Some(receiver),
        )
    };

    if !functionlike_storage.where_constraints.is_empty()
        && let Some(class_template_params) = &mut class_template_params
    {
        for (template_name, where_type) in &functionlike_storage.where_constraints {
            if where_type.has_template_types() {
                continue;
            }

            if let Some(template_map) = class_template_params.get_mut(template_name)
                && let Some(template_type) =
                    template_map.get_mut(&GenericParent::ClassLike(declaring_method_id.0))
            {
                *template_type = intersect_union_types_simple(template_type, where_type, codebase)
                    .unwrap_or(get_nothing());
            }
        }
    }

    let mut functionlike_template_types = functionlike_storage.template_types.clone();

    if solve_class_templates_from_args {
        for (template_name, type_map) in &declaring_classlike_storage.template_types {
            if !functionlike_template_types
                .iter()
                .any(|(existing_name, _)| existing_name == template_name)
            {
                functionlike_template_types.push((*template_name, type_map.clone()));
            }
        }
    }

    let mut template_result = TemplateResult::new(
        IndexMap::from_iter(functionlike_template_types),
        class_template_params.clone().unwrap_or(IndexMap::new()),
    );

    if !functionlike_storage.where_constraints.is_empty()
        && let Some(class_template_params) = &class_template_params
    {
        for (template_name, where_type) in &functionlike_storage.where_constraints {
            // Only process where constraints for class template parameters.
            // Method template parameters (like TItem in `where TItem as T`) are
            // handled during argument checking, not here.
            if let Some(template_map) = class_template_params.get(template_name)
                && let Some(template_type) =
                    template_map.get(&GenericParent::ClassLike(declaring_method_id.0))
            {
                // Constructor inference can leave the receiver's class argument
                // as a type variable. Match the constraint against its current
                // solution to infer the method parameters from its interfaces.
                let receiver_argument = hakana_code_info::ttype::type_variable::resolve(
                    template_type,
                    &analysis_data.type_variable_bounds,
                    codebase,
                );
                standin_type_replacer::replace(
                    where_type,
                    &mut template_result,
                    statements_analyzer.codebase,
                    statements_analyzer.interner,
                    statements_analyzer.get_file_path(),
                    &Some(&receiver_argument),
                    None,
                    None,
                    StandinOpts {
                        calling_class: None,
                        calling_function: context.function_context.calling_functionlike_id,
                        ..Default::default()
                    },
                );
            }
        }
    }

    let is_virtual = is_virtual
        && !classlike_storage.is_final
        && !functionlike_storage
            .method_info
            .as_ref()
            .is_some_and(|method| {
                method.is_final
                    || method.visibility
                        == hakana_code_info::member_visibility::MemberVisibility::Private
            });
    check_method_args(
        statements_analyzer,
        analysis_data,
        &method_id,
        functionlike_storage,
        call_expr,
        Some(lhs_type_part),
        &mut template_result,
        context,
        pos,
        method_name_pos,
        is_virtual,
    )?;

    if solve_class_templates_from_args {
        for (template_name, type_map) in &declaring_classlike_storage.template_types {
            let bounds_by_parent = template_result
                .lower_bounds
                .entry(*template_name)
                .or_default();
            for (generic_parent, constraint) in type_map {
                bounds_by_parent
                    .entry(*generic_parent)
                    .and_modify(|bounds| {
                        // the solved type becomes a mutable object's param, so
                        // literal-precise arg types (vec literals, literal
                        // strings/ints) are widened
                        for bound in bounds.iter_mut() {
                            bound.bound_type =
                                hakana_code_info::ttype::deep_generalize_template_bound(
                                    &bound.bound_type,
                                    codebase,
                                );
                        }
                    })
                    // class templates the arguments didn't bind (e.g.
                    // CacheResult::miss()) fall back to their constraints,
                    // matching the previous behaviour of fixing them up-front
                    .or_insert_with(|| {
                        vec![TemplateBound::new((**constraint).clone(), 0, None, None)]
                    });
            }
        }
    }

    // Check for ImplicitAsioJoin - methods that have async versions
    if let (Some(async_version), Some(method_name_pos)) =
        (functionlike_storage.async_version, method_name_pos)
        && let TAtomic::TNamedObject(TNamedObject { name, .. }) = lhs_type_part
        && !codebase.class_extends_or_implements(name, &StrId::XHP_CHILD)
    {
        super::function_call_analyzer::check_implicit_asio_join(
            statements_analyzer,
            pos,
            method_name_pos,
            analysis_data,
            context,
            FunctionLikeIdentifier::Method(method_id.0, method_id.1),
            async_version,
            false, // methods are not sub-expressions by default
            lhs_expr,
        );
    }

    check_service_calls(
        statements_analyzer,
        pos,
        analysis_data,
        context,
        codebase,
        functionlike_storage,
    );

    // .hhi for NumberFormatter was incorrect
    // or if we're calling parent::__construct, make sure we set correct write props effect
    if (method_id.0 == StrId::NUMBER_FORMATTER || method_id.1 == StrId::CONSTRUCT)
        && let Some(effects) = analysis_data
            .expr_effects
            .get_mut(&(pos.start_offset() as u32, pos.end_offset() as u32))
    {
        *effects |= EFFECT_WRITE_LOCAL;
    }

    if functionlike_storage.ignore_taints_if_true {
        analysis_data.if_true_assertions.insert(
            (pos.start_offset() as u32, pos.end_offset() as u32),
            FxHashMap::from_iter([("hakana taints".to_string(), vec![Assertion::IgnoreTaints])]),
        );
    }

    if method_id.0 == StrId::SHAPES
        && let Some(value) = handle_shapes_static_method(
            &method_id,
            call_expr,
            context,
            statements_analyzer,
            analysis_data,
            pos,
            codebase,
        )
    {
        return Ok(value);
    }

    let return_type_candidate = method_call_return_type_fetcher::fetch(
        statements_analyzer,
        analysis_data,
        context,
        lhs_expr,
        call_expr,
        &method_id,
        &declaring_method_id,
        lhs_type_part,
        lhs_var_id,
        functionlike_storage,
        classlike_storage,
        &template_result,
        pos,
        is_virtual,
    );

    // todo check method visibility

    // todo support if_this_is type

    // todo check for method call purity

    // todo apply assertions

    // todo dispatch after method call analysis events

    Ok(return_type_candidate)
}

fn handle_shapes_static_method(
    method_id: &MethodIdentifier,
    call_expr: (
        &[hakana_parser::aast::Targ],
        &[aast::Argument],
        &Option<hakana_parser::aast::Expr>,
    ),
    context: &mut BlockContext,
    statements_analyzer: &StatementsAnalyzer,
    analysis_data: &mut FunctionAnalysisData,
    pos: &Pos,
    codebase: &hakana_code_info::codebase_info::CodebaseInfo,
) -> Option<TUnion> {
    match method_id.1 {
        StrId::KEY_EXISTS => {
            if call_expr.1.len() == 2 {
                let expr_var_id = expression_identifier::get_var_id(
                    call_expr.1[0].to_expr_ref(),
                    context.function_context.calling_class,
                    statements_analyzer.file_analyzer.resolved_names,
                    Some((statements_analyzer.codebase, statements_analyzer.interner)),
                );

                let dim_var_id = expression_identifier::get_dim_id(
                    call_expr.1[1].to_expr_ref(),
                    None,
                    &FxHashMap::default(),
                );

                if let Some(expr_var_id) = expr_var_id
                    && let Some(mut dim_var_id) = dim_var_id
                {
                    if dim_var_id.starts_with('\'') {
                        dim_var_id = dim_var_id[1..(dim_var_id.len() - 1)].to_string();
                        analysis_data.if_true_assertions.insert(
                            (pos.start_offset() as u32, pos.end_offset() as u32),
                            FxHashMap::from_iter([(
                                expr_var_id,
                                vec![Assertion::HasArrayKey(DictKey::String(dim_var_id))],
                            )]),
                        );
                    } else {
                        analysis_data.if_true_assertions.insert(
                            (pos.start_offset() as u32, pos.end_offset() as u32),
                            FxHashMap::from_iter([(
                                format!("{}[{}]", expr_var_id, dim_var_id),
                                vec![Assertion::ArrayKeyExists],
                            )]),
                        );
                    }
                }
            }
        }

        StrId::REMOVE_KEY => {
            if call_expr.1.len() == 2 {
                let expr_var_id = expression_identifier::get_var_id(
                    call_expr.1[0].to_expr_ref(),
                    context.function_context.calling_class,
                    statements_analyzer.file_analyzer.resolved_names,
                    Some((statements_analyzer.codebase, statements_analyzer.interner)),
                );
                let dim_var_id = expression_identifier::get_dim_id(
                    call_expr.1[1].to_expr_ref(),
                    None,
                    &FxHashMap::default(),
                );

                analysis_data.expr_effects.insert(
                    (pos.start_offset() as u32, pos.end_offset() as u32),
                    EFFECT_WRITE_LOCAL,
                );

                if let (Some(expr_var_id), Some(dim_var_id)) = (expr_var_id, dim_var_id)
                    && let Some(expr_type) = context.locals.get(expr_var_id.as_str())
                {
                    let mut new_type = (**expr_type).clone();

                    let dim_var_id = dim_var_id[1..dim_var_id.len() - 1].to_string();

                    for atomic_type in new_type.types.iter_mut() {
                        if let TAtomic::TDict(TDict {
                            known_items: Some(known_items),
                            ..
                        }) = atomic_type
                        {
                            std::sync::Arc::make_mut(known_items)
                                .remove(&DictKey::String(dim_var_id.clone()));
                        }
                    }

                    let assignment_node = DataFlowNode::get_for_lvar(
                        VarId(statements_analyzer.interner.get(&expr_var_id).unwrap()),
                        statements_analyzer.get_hpos(call_expr.1[0].to_expr_ref().pos()),
                    );

                    for parent_node in &expr_type.parent_nodes {
                        analysis_data.data_flow_graph.add_path(
                            &parent_node.id,
                            &assignment_node.id,
                            PathKind::RemoveDictKey(dim_var_id.clone()),
                            vec![],
                            vec![],
                        );
                    }

                    new_type.parent_nodes = vec![assignment_node.clone()];

                    analysis_data.data_flow_graph.add_node(assignment_node);

                    context
                        .locals
                        .insert(VarName::new(expr_var_id), Rc::new(new_type));
                }
            }
        }
        StrId::PUT => {
            // Shapes::put($shape, 'key', $value) returns a new shape with 'key' set to $value
            if call_expr.1.len() == 3 {
                let expr_type = analysis_data
                    .get_rc_expr_type(call_expr.1[0].to_expr_ref().pos())
                    .cloned();
                let dim_var_id = expression_identifier::get_dim_id(
                    call_expr.1[1].to_expr_ref(),
                    None,
                    &FxHashMap::default(),
                );
                let value_type = analysis_data
                    .get_rc_expr_type(call_expr.1[2].to_expr_ref().pos())
                    .cloned();

                if let (Some(expr_type), Some(dim_var_id), Some(value_type)) =
                    (expr_type, dim_var_id, value_type)
                {
                    let mut new_type = (*expr_type).clone();
                    // Strip surrounding quotes from the key
                    let key_str = dim_var_id[1..dim_var_id.len() - 1].to_string();

                    for atomic_type in new_type.types.iter_mut() {
                        if let TAtomic::TDict(TDict { known_items, .. }) = atomic_type {
                            // Add or update the key in known_items
                            let known_items =
                                std::sync::Arc::make_mut(known_items.get_or_insert_with(|| {
                                    std::sync::Arc::new(std::collections::BTreeMap::new())
                                }));
                            known_items.insert(
                                DictKey::String(key_str.clone()),
                                (false, std::sync::Arc::new((*value_type).clone())),
                            );
                        }
                    }

                    let result_node =
                        DataFlowNode::get_for_array_assignment(statements_analyzer.get_hpos(pos));
                    analysis_data.data_flow_graph.add_node(result_node.clone());

                    // Old shape data flows through with Default path
                    for parent_node in &expr_type.parent_nodes {
                        analysis_data.data_flow_graph.add_path(
                            &parent_node.id,
                            &result_node.id,
                            PathKind::Default,
                            vec![],
                            vec![],
                        );
                    }

                    // New value flows through with ArrayAssignment path
                    for parent_node in &value_type.parent_nodes {
                        analysis_data.data_flow_graph.add_path(
                            &parent_node.id,
                            &result_node.id,
                            PathKind::ArrayAssignment(ArrayDataKind::ArrayValue, key_str.clone()),
                            vec![],
                            vec![],
                        );
                    }

                    new_type.parent_nodes = vec![result_node];

                    return Some(new_type);
                }
            }
        }
        StrId::IDX => {
            if call_expr.1.len() >= 2 {
                let dict_type = analysis_data
                    .get_rc_expr_type(call_expr.1[0].to_expr_ref().pos())
                    .cloned();
                let dim_type = analysis_data
                    .get_rc_expr_type(call_expr.1[1].to_expr_ref().pos())
                    .cloned();

                let mut expr_type = None;

                if let (Some(dict_type), Some(dim_type)) = (dict_type, dim_type) {
                    let mut has_valid_expected_offset = false;
                    let mut has_possibly_undefined = false;
                    let mut has_matching_dict_key = false;
                    let is_nullable = dict_type.is_nullable();

                    for atomic_type in &dict_type.types {
                        if let TAtomic::TDict(dict) = atomic_type {
                            let mut expr_type_inner = handle_array_access_on_dict(
                                statements_analyzer,
                                pos,
                                analysis_data,
                                context,
                                dict,
                                &dim_type,
                                false,
                                &mut has_valid_expected_offset,
                                true,
                                &mut has_possibly_undefined,
                                &mut has_matching_dict_key,
                            );

                            if !is_nullable && has_matching_dict_key {
                                if call_expr.1.len() == 2 {
                                    if has_possibly_undefined {
                                        expr_type_inner = add_union_type(
                                            expr_type_inner,
                                            &get_null(),
                                            codebase,
                                            false,
                                        );
                                    } else if !expr_type_inner.is_nothing() {
                                        if has_valid_expected_offset {
                                            handle_defined_shape_idx(
                                                call_expr,
                                                context,
                                                statements_analyzer,
                                                analysis_data,
                                                pos,
                                            );
                                        }
                                    } else {
                                        expr_type_inner = get_null();
                                    }
                                } else if !has_possibly_undefined && has_valid_expected_offset {
                                    handle_defined_shape_idx(
                                        call_expr,
                                        context,
                                        statements_analyzer,
                                        analysis_data,
                                        pos,
                                    );
                                }
                            } else if call_expr.1.len() == 2
                                && (is_nullable || !has_matching_dict_key)
                            {
                                expr_type_inner =
                                    add_union_type(expr_type_inner, &get_null(), codebase, false);
                            }

                            expr_type = Some(expr_type_inner);
                        }
                    }

                    if (is_nullable || has_possibly_undefined) && call_expr.1.len() > 2 {
                        let default_type =
                            analysis_data.get_expr_type(call_expr.1[2].to_expr_ref().pos());
                        expr_type = expr_type.map(|expr_type| {
                            if let Some(default_type) = default_type {
                                add_union_type(expr_type, default_type, codebase, false)
                            } else {
                                get_mixed_any()
                            }
                        });
                    }

                    if let Some(mut expr_type) = expr_type {
                        add_array_fetch_dataflow(
                            statements_analyzer,
                            call_expr.1[0].to_expr_ref().pos(),
                            analysis_data,
                            None,
                            &mut expr_type,
                            &mut (*dim_type).clone(),
                        );
                        return Some(expr_type);
                    }
                }

                return Some(expr_type.unwrap_or(get_mixed_any()));
            }
        }
        StrId::AT => {
            if call_expr.1.len() == 2 {
                let dict_type = analysis_data
                    .get_rc_expr_type(call_expr.1[0].to_expr_ref().pos())
                    .cloned();
                let dim_type = analysis_data
                    .get_rc_expr_type(call_expr.1[1].to_expr_ref().pos())
                    .cloned();

                if let (Some(dict_type), Some(dim_type)) = (dict_type, dim_type) {
                    let mut expr_type_inner = get_array_access_type_given_offset(
                        statements_analyzer,
                        analysis_data,
                        (
                            call_expr.1[0].to_expr_ref(),
                            Some(call_expr.1[1].to_expr_ref()),
                            pos,
                        ),
                        &dict_type,
                        &dim_type,
                        false,
                        &None,
                        context,
                    );

                    add_array_fetch_dataflow(
                        statements_analyzer,
                        call_expr.1[0].to_expr_ref().pos(),
                        analysis_data,
                        None,
                        &mut expr_type_inner,
                        &mut (*dim_type).clone(),
                    );

                    return Some(expr_type_inner);
                }

                return Some(get_mixed_any());
            }
        }
        StrId::TO_DICT | StrId::TO_ARRAY => {
            let arg_type = analysis_data
                .get_expr_type(call_expr.1[0].to_expr_ref().pos())
                .cloned();

            return Some(if let Some(mut arg_type) = arg_type {
                if arg_type.is_mixed() {
                    get_dict(get_arraykey(true), get_mixed_any())
                } else {
                    // Clear shape_name from TDict types since toDict/toArray converts shapes to dicts
                    for atomic_type in &mut arg_type.types {
                        if let TAtomic::TDict(dict_type) = atomic_type {
                            dict_type.shape_name = None;
                        }
                    }
                    arg_type
                }
            } else {
                get_mixed_any()
            });
        }
        _ => {}
    }

    None
}

fn handle_defined_shape_idx(
    call_expr: (&[aast::Targ], &[aast::Argument], &Option<aast::Expr>),
    context: &mut BlockContext,
    statements_analyzer: &StatementsAnalyzer,
    analysis_data: &mut FunctionAnalysisData,
    pos: &Pos,
) {
    if statements_analyzer
        .get_config()
        .issues_to_fix
        .contains(&IssueKind::UnnecessaryShapesIdx)
        && !statements_analyzer.get_config().add_fixmes
    {
        if !analysis_data.add_replacement(
            (
                pos.start_offset() as u32,
                call_expr.1[0].to_expr_ref().pos().start_offset() as u32,
            ),
            Replacement::Remove,
        ) {
            return;
        }

        if !analysis_data.add_replacement(
            (
                call_expr.1[0].to_expr_ref().pos().end_offset() as u32,
                call_expr.1[1].to_expr_ref().pos().start_offset() as u32,
            ),
            Replacement::Substitute("[".to_string()),
        ) {
            return;
        }

        analysis_data.add_replacement(
            (
                call_expr.1[1].to_expr_ref().pos().end_offset() as u32,
                pos.end_offset() as u32,
            ),
            Replacement::Substitute("]".to_string()),
        );

        return;
    }

    let expr_var_id = expression_identifier::get_var_id(
        call_expr.1[0].to_expr_ref(),
        context.function_context.calling_class,
        statements_analyzer.file_analyzer.resolved_names,
        Some((statements_analyzer.codebase, statements_analyzer.interner)),
    );

    let dim_var_id = expression_identifier::get_dim_id(
        call_expr.1[1].to_expr_ref(),
        None,
        &FxHashMap::default(),
    );

    if let (Some(expr_var_id), Some(dim_var_id)) = (expr_var_id, dim_var_id) {
        analysis_data.maybe_add_issue(
            Issue::new(
                IssueKind::UnnecessaryShapesIdx,
                format!(
                    "The field {} is always present on the shape -- consider using {}[{}] instead",
                    dim_var_id, expr_var_id, dim_var_id
                ),
                statements_analyzer.get_hpos(pos),
                &context.function_context.calling_functionlike_id,
            ),
            statements_analyzer.get_config(),
            &statements_analyzer
                .file_analyzer
                .file_source
                .file_path_actual,
        );
    }
}

/// `$xhp->getAttribute('name')`, `$xhp->setAttribute('name', ..)` and friends read or
/// write the XHP attribute `name` just like `$xhp->:name` or `<elem name=..>` do.
fn add_xhp_attribute_reference_for_accessor_call(
    statements_analyzer: &StatementsAnalyzer,
    classlike_name: StrId,
    method_name: &StrId,
    args: &[aast::Argument],
    analysis_data: &mut FunctionAnalysisData,
    context: &BlockContext,
) {
    let Some(aast::Argument::Anormal(aast::Expr(_, _, aast::Expr_::String(attribute_name)))) =
        args.first()
    else {
        return;
    };

    if !matches!(
        statements_analyzer.interner.lookup(method_name),
        "getAttribute" | "setAttribute" | "isAttributeSet" | "removeAttribute"
    ) {
        return;
    }

    let codebase = statements_analyzer.codebase;
    let Some(property_name) = statements_analyzer
        .interner
        .get(&format!(":{}", attribute_name))
    else {
        return;
    };

    if let Some(declaring_class) =
        codebase.get_declaring_class_for_property(&classlike_name, &property_name)
    {
        analysis_data
            .symbol_references
            .add_reference_to_class_member(
                &context.function_context,
                (declaring_class, property_name),
                false,
            );
    }
}
