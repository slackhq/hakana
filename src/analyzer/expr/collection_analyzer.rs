use std::{collections::BTreeMap, rc::Rc, sync::Arc};

use hakana_code_info::t_atomic::{TNamedObject, TVec};
use hakana_code_info::ttype::{
    get_arraykey, get_keyset, get_literal_int, get_mixed_any, get_nothing, type_combiner,
    type_expander::{self, TypeExpansionOptions},
    wrap_atomic,
};
use hakana_code_info::{
    data_flow::{
        graph::{GraphKind, WholeProgramKind},
        node::DataFlowNode,
        path::{ArrayDataKind, PathKind},
    },
    t_atomic::{DictKey, TAtomic, TDict},
    t_union::{TUnion, populate_union_type},
};
use hakana_parser::aast::Expr;
use hakana_parser::aast::KvcKind;
use hakana_parser::aast::Pos;
use hakana_parser::aast::VcKind;
use hakana_reflector::typehint_resolver::get_type_from_hint;
use hakana_str::StrId;

use crate::expr::call::arguments_analyzer::can_use_expected_type;
use crate::expression_analyzer;
use crate::{function_analysis_data::FunctionAnalysisData, stmt_analyzer::AnalysisError};
use crate::{scope::BlockContext, statements_analyzer::StatementsAnalyzer};

#[derive(Debug)]
pub(crate) struct ArrayCreationInfo {
    item_key_atomic_types: Vec<TAtomic>,
    item_value_atomic_types: Vec<TAtomic>,
    known_items: Vec<(TAtomic, TUnion)>,
    parent_nodes: Vec<DataFlowNode>,
    effects: u8,
}

impl ArrayCreationInfo {
    pub fn new() -> Self {
        Self {
            item_key_atomic_types: Vec::new(),
            item_value_atomic_types: Vec::new(),
            parent_nodes: Vec::new(),
            known_items: Vec::new(),
            effects: 0,
        }
    }
}

fn get_vc_object_name(vc_kind: &VcKind) -> StrId {
    match vc_kind {
        VcKind::Vector => StrId::VECTOR,
        VcKind::ImmVector => StrId::IMM_VECTOR,
        VcKind::Set => StrId::SET,
        VcKind::ImmSet => StrId::IMM_SET,
        VcKind::Vec | VcKind::Keyset => unreachable!(),
    }
}

fn get_kvc_object_name(kvc_kind: &KvcKind) -> StrId {
    match kvc_kind {
        KvcKind::Map => StrId::MAP,
        KvcKind::ImmMap => StrId::IMM_MAP,
        KvcKind::Dict => unreachable!(),
    }
}

fn resolve_element_type(
    type_arg: &hakana_parser::aast::Targ,
    statements_analyzer: &StatementsAnalyzer,
    analysis_data: &mut FunctionAnalysisData,
    context: &BlockContext,
) -> TUnion {
    let mut ty = get_type_from_hint(
        type_arg.1.1,
        context.function_context.calling_class,
        statements_analyzer.get_type_resolution_context(),
        statements_analyzer.file_analyzer.resolved_names,
        *statements_analyzer.get_file_path(),
        type_arg.1.0.start_offset() as u32,
    )
    .unwrap();
    populate_union_type(
        &mut ty,
        &statements_analyzer.codebase.symbols,
        &context
            .function_context
            .get_reference_source(&statements_analyzer.get_file_path().0),
        &mut analysis_data.symbol_references,
        false,
    );
    type_expander::expand_union(
        statements_analyzer.codebase,
        &Some(statements_analyzer.interner),
        statements_analyzer.get_file_path(),
        &mut ty,
        &TypeExpansionOptions::default(),
        &mut analysis_data.data_flow_graph,
        &mut 0,
    );
    if ty.is_placeholder() {
        get_nothing()
    } else {
        ty
    }
}

pub(crate) fn analyze_vals(
    statements_analyzer: &StatementsAnalyzer,
    vc_kind: &hakana_parser::aast::VcKind,
    type_arg: Option<&hakana_parser::aast::Targ>,
    items: &[hakana_parser::aast::Expr],
    pos: &Pos,
    analysis_data: &mut FunctionAnalysisData,
    context: &mut BlockContext,
) -> Result<(), AnalysisError> {
    // if the array is empty, this special type allows us to match any other array type against it
    if items.is_empty() {
        // An explicit element type is still evidence when there are no values
        // to infer from. In particular, Ref(vec<T>[]) must retain T when the
        // collection is subsequently populated by a captured closure.
        let element_type = if let Some(type_arg) = type_arg {
            resolve_element_type(type_arg, statements_analyzer, analysis_data, context)
        } else {
            get_nothing()
        };
        match vc_kind {
            VcKind::Vec => {
                analysis_data.set_expr_type(
                    pos,
                    wrap_atomic(TAtomic::TVec(TVec {
                        known_items: None,
                        type_param: Box::new(element_type),
                        known_count: Some(0),
                        non_empty: false,
                        variadic_type: None,
                    })),
                );
            }
            VcKind::Keyset => {
                analysis_data.set_expr_type(pos, get_keyset(element_type));
            }
            VcKind::Vector | VcKind::ImmVector | VcKind::Set | VcKind::ImmSet => {
                analysis_data.set_expr_type(
                    pos,
                    wrap_atomic(TAtomic::TNamedObject(TNamedObject {
                        name: get_vc_object_name(vc_kind),
                        // empty mutable collections can later be populated with
                        // any type, so we can't assume nothing
                        type_params: Some(vec![if type_arg.is_some() {
                            element_type
                        } else if matches!(vc_kind, VcKind::Vector | VcKind::Set) {
                            get_mixed_any()
                        } else {
                            get_nothing()
                        }]),
                        is_this: false,
                        remapped_params: false,
                    })),
                );
            }
        }

        return Ok(());
    }

    let codebase = statements_analyzer.codebase;
    let mut array_creation_info = ArrayCreationInfo::new();

    // When the vec is expected to have a certain value type (e.g. it's passed
    // to a `vec<Foo<Bar>>` param), each item is expected to have that type
    if let VcKind::Vec = vc_kind
        && let Some(expected_type) = analysis_data
            .expected_arg_types
            .get(&(pos.start_offset() as u32, pos.end_offset() as u32))
        && expected_type.is_single()
        && let TAtomic::TVec(TVec {
            type_param,
            known_items: None,
            ..
        }) = expected_type.get_single()
        && !type_param.is_mixed()
    {
        let expected_item_type = Rc::new((**type_param).clone());

        for item in items.iter().filter(|item| can_use_expected_type(item)) {
            analysis_data.expected_arg_types.insert(
                (
                    item.pos().start_offset() as u32,
                    item.pos().end_offset() as u32,
                ),
                expected_item_type.clone(),
            );
        }
    }

    // Iterate through all of the items in this collection
    for (offset, item) in items.iter().enumerate() {
        // println!("item! {:?} ", item);
        analyze_vals_item(
            statements_analyzer,
            context,
            &mut array_creation_info,
            item,
            vc_kind,
            analysis_data,
            offset,
        )?;
    }

    match vc_kind {
        VcKind::Vec => {
            let mut known_items = BTreeMap::new();

            if array_creation_info.item_key_atomic_types.len() < 20 {
                for (offset, (key_type, value_type)) in
                    array_creation_info.known_items.into_iter().enumerate()
                {
                    if let TAtomic::TLiteralInt {
                        value: key_literal_value,
                        ..
                    } = key_type
                        && (offset as i64) == key_literal_value
                    {
                        known_items.insert(offset, (false, value_type));
                    }
                }
            }

            let mut new_vec = wrap_atomic(if !known_items.is_empty() {
                TAtomic::TVec(TVec {
                    known_count: Some(known_items.len()),
                    known_items: Some(known_items),
                    type_param: Box::new(get_nothing()),
                    non_empty: true,
                    variadic_type: None,
                })
            } else {
                TAtomic::TVec(TVec {
                    known_items: None,
                    type_param: Box::new(TUnion::new(type_combiner::combine(
                        array_creation_info.item_value_atomic_types.clone(),
                        codebase,
                        false,
                    ))),
                    known_count: None,
                    non_empty: true,
                    variadic_type: None,
                })
            });

            if !array_creation_info.parent_nodes.is_empty() {
                let vec_node = DataFlowNode::get_for_composition(statements_analyzer.get_hpos(pos));

                for child_node in array_creation_info.parent_nodes {
                    analysis_data.data_flow_graph.add_path(
                        &child_node.id,
                        &vec_node.id,
                        PathKind::Default,
                        vec![],
                        vec![],
                    );
                }

                analysis_data.data_flow_graph.add_node(vec_node.clone());

                new_vec.parent_nodes = vec![vec_node];
            }

            analysis_data.set_expr_type(pos, new_vec);
        }
        VcKind::Keyset => {
            let item_value_type = TUnion::new(type_combiner::combine(
                array_creation_info.item_value_atomic_types.clone(),
                codebase,
                false,
            ));

            let mut keyset = get_keyset(item_value_type);

            if !array_creation_info.parent_nodes.is_empty() {
                let keyset_node =
                    DataFlowNode::get_for_composition(statements_analyzer.get_hpos(pos));

                for child_node in array_creation_info.parent_nodes {
                    analysis_data.data_flow_graph.add_path(
                        &child_node.id,
                        &keyset_node.id,
                        PathKind::Default,
                        vec![],
                        vec![],
                    );
                }

                analysis_data.data_flow_graph.add_node(keyset_node.clone());

                keyset.parent_nodes = vec![keyset_node];
            }

            analysis_data.set_expr_type(pos, keyset);
        }
        VcKind::Vector | VcKind::ImmVector | VcKind::Set | VcKind::ImmSet => {
            let mut new_vec = wrap_atomic(TAtomic::TNamedObject(TNamedObject {
                name: get_vc_object_name(vc_kind),
                type_params: Some(vec![TUnion::new(type_combiner::combine(
                    array_creation_info.item_value_atomic_types.clone(),
                    codebase,
                    false,
                ))]),
                is_this: false,
                remapped_params: false,
            }));

            new_vec.parent_nodes = array_creation_info.parent_nodes;

            analysis_data.set_expr_type(pos, new_vec);
        }
    }

    analysis_data.expr_effects.insert(
        (pos.start_offset() as u32, pos.end_offset() as u32),
        array_creation_info.effects,
    );

    Ok(())
}

pub(crate) fn analyze_keyvals(
    statements_analyzer: &StatementsAnalyzer,
    kvc_kind: &hakana_parser::aast::KvcKind,
    type_args: Option<&(hakana_parser::aast::Targ, hakana_parser::aast::Targ)>,
    items: &[hakana_parser::aast::Field],
    pos: &Pos,
    analysis_data: &mut FunctionAnalysisData,
    context: &mut BlockContext,
) -> Result<(), AnalysisError> {
    // if the array is empty, this special type allows us to match any other array type against it
    if items.is_empty() {
        let type_params = type_args.map(|(key, value)| {
            (
                resolve_element_type(key, statements_analyzer, analysis_data, context),
                resolve_element_type(value, statements_analyzer, analysis_data, context),
            )
        });
        match kvc_kind {
            KvcKind::Dict => {
                analysis_data.set_expr_type(
                    pos,
                    wrap_atomic(TAtomic::TDict(TDict {
                        known_items: None,
                        params: type_params.map(|(key, value)| (Box::new(key), Box::new(value))),
                        non_empty: false,
                        shape_name: None,
                        is_shape: false,
                    })),
                );
            }
            KvcKind::Map | KvcKind::ImmMap => {
                // empty mutable collections can later be populated with
                // any type, so we can't assume nothing
                let type_param = if matches!(kvc_kind, KvcKind::Map) {
                    get_mixed_any()
                } else {
                    get_nothing()
                };

                analysis_data.set_expr_type(
                    pos,
                    wrap_atomic(TAtomic::TNamedObject(TNamedObject {
                        name: get_kvc_object_name(kvc_kind),
                        type_params: Some(if let Some((key, value)) = type_params {
                            vec![key, value]
                        } else {
                            vec![type_param.clone(), type_param]
                        }),
                        is_this: false,
                        remapped_params: false,
                    })),
                );
            }
        }
        return Ok(());
    }

    let codebase = statements_analyzer.codebase;
    let mut array_creation_info = ArrayCreationInfo::new();

    // When the dict is expected to have a certain value type, each value is
    // expected to have that type
    if let KvcKind::Dict = kvc_kind
        && let Some(expected_type) = analysis_data
            .expected_arg_types
            .get(&(pos.start_offset() as u32, pos.end_offset() as u32))
        && expected_type.is_single()
        && let TAtomic::TDict(TDict {
            params: Some((_, value_param)),
            known_items: None,
            ..
        }) = expected_type.get_single()
        && !value_param.is_mixed()
    {
        let expected_value_type = Rc::new((**value_param).clone());

        for hakana_parser::aast::Field(_, value) in
            items.iter().filter(|item| can_use_expected_type(&item.1))
        {
            analysis_data.expected_arg_types.insert(
                (
                    value.pos().start_offset() as u32,
                    value.pos().end_offset() as u32,
                ),
                expected_value_type.clone(),
            );
        }
    }

    // Iterate through all of the items in this collection
    for item in items {
        // println!("item! {:?} ", item);
        analyze_keyvals_item(
            statements_analyzer,
            context,
            &mut array_creation_info,
            item,
            kvc_kind,
            analysis_data,
        )?;
    }

    let mut new_dict = match kvc_kind {
        KvcKind::Map | KvcKind::ImmMap => wrap_atomic(TAtomic::TNamedObject(TNamedObject {
            name: get_kvc_object_name(kvc_kind),
            type_params: Some(vec![
                TUnion::new(type_combiner::combine(
                    array_creation_info.item_key_atomic_types.clone(),
                    codebase,
                    false,
                )),
                TUnion::new(type_combiner::combine(
                    array_creation_info.item_value_atomic_types.clone(),
                    codebase,
                    false,
                )),
            ]),
            is_this: false,
            remapped_params: false,
        })),
        KvcKind::Dict => {
            let mut known_items = BTreeMap::new();

            if array_creation_info.item_key_atomic_types.len() < 20 {
                for (key_type, value_type) in array_creation_info.known_items.into_iter() {
                    if let TAtomic::TLiteralString {
                        value: key_literal_value,
                        ..
                    } = key_type
                    {
                        known_items.insert(
                            DictKey::String(key_literal_value),
                            (false, Arc::new(value_type)),
                        );
                    }
                }
            }

            wrap_atomic(TAtomic::TDict(TDict {
                known_items: if !known_items.is_empty() {
                    Some(Arc::new(known_items))
                } else {
                    None
                },
                params: if array_creation_info.item_key_atomic_types.is_empty() {
                    None
                } else {
                    Some((
                        Box::new(TUnion::new(type_combiner::combine(
                            array_creation_info.item_key_atomic_types.clone(),
                            codebase,
                            false,
                        ))),
                        Box::new(TUnion::new(type_combiner::combine(
                            array_creation_info.item_value_atomic_types.clone(),
                            codebase,
                            false,
                        ))),
                    ))
                },
                non_empty: true,
                shape_name: None,
                is_shape: false,
            }))
        }
    };

    if !array_creation_info.parent_nodes.is_empty() {
        let dict_node = DataFlowNode::get_for_composition(statements_analyzer.get_hpos(pos));

        for child_node in array_creation_info.parent_nodes {
            analysis_data.data_flow_graph.add_path(
                &child_node.id,
                &dict_node.id,
                PathKind::Default,
                vec![],
                vec![],
            );
        }

        analysis_data.data_flow_graph.add_node(dict_node.clone());

        new_dict.parent_nodes = vec![dict_node];
    }

    analysis_data.set_expr_type(pos, new_dict);

    analysis_data.expr_effects.insert(
        (pos.start_offset() as u32, pos.end_offset() as u32),
        array_creation_info.effects,
    );

    Ok(())
}

fn analyze_vals_item(
    statements_analyzer: &StatementsAnalyzer,
    context: &mut BlockContext,
    array_creation_info: &mut ArrayCreationInfo,
    item_value: &Expr,
    container_type: &VcKind,
    analysis_data: &mut FunctionAnalysisData,
    offset: usize,
) -> Result<(), AnalysisError> {
    let key_item_type = get_literal_int(offset.try_into().unwrap());

    // Now check types of the values
    expression_analyzer::analyze(
        statements_analyzer,
        item_value,
        analysis_data,
        context,
        true,
    )?;

    array_creation_info.effects |= analysis_data
        .expr_effects
        .get(&(
            item_value.pos().start_offset() as u32,
            item_value.pos().end_offset() as u32,
        ))
        .unwrap_or(&0);

    let value_item_type = analysis_data
        .get_expr_type(item_value.pos())
        .cloned()
        .unwrap_or(get_mixed_any());

    if matches!(container_type, VcKind::Keyset) {
        add_array_key_dataflow(
            statements_analyzer,
            &value_item_type,
            analysis_data,
            item_value.pos(),
            array_creation_info,
        );
    }

    add_array_value_dataflow(
        statements_analyzer,
        &value_item_type,
        analysis_data,
        &key_item_type,
        item_value,
        array_creation_info,
    );

    if key_item_type.is_single() && key_item_type.has_int() && matches!(container_type, VcKind::Vec)
    {
        array_creation_info
            .known_items
            .push((key_item_type.get_single_owned(), value_item_type));
    } else {
        let key_type_values = key_item_type.types.clone();
        // This is a lot simpler than the PHP mess, the type here can be
        // either int or string, and no other weird behavior.
        array_creation_info
            .item_key_atomic_types
            .extend(key_type_values);
        array_creation_info
            .item_value_atomic_types
            .extend(value_item_type.types);
    }

    Ok(())
}

fn analyze_keyvals_item(
    statements_analyzer: &StatementsAnalyzer,
    context: &mut BlockContext,
    array_creation_info: &mut ArrayCreationInfo,
    item: &hakana_parser::aast::Field,
    container_type: &KvcKind,
    analysis_data: &mut FunctionAnalysisData,
) -> Result<(), AnalysisError> {
    let hakana_parser::aast::Field(key, value) = &item;
    // Analyze type for key
    expression_analyzer::analyze(statements_analyzer, key, analysis_data, context, true)?;

    array_creation_info.effects |= analysis_data
        .expr_effects
        .get(&(
            key.pos().start_offset() as u32,
            key.pos().end_offset() as u32,
        ))
        .unwrap_or(&0);

    let key_item_type = analysis_data
        .get_expr_type(key.pos())
        .cloned()
        .unwrap_or(get_arraykey(true));

    add_array_key_dataflow(
        statements_analyzer,
        &key_item_type,
        analysis_data,
        key.pos(),
        array_creation_info,
    );

    // Now check types of the values
    expression_analyzer::analyze(statements_analyzer, value, analysis_data, context, true)?;

    array_creation_info.effects |= analysis_data
        .expr_effects
        .get(&(
            value.pos().start_offset() as u32,
            value.pos().end_offset() as u32,
        ))
        .unwrap_or(&0);

    let value_item_type = analysis_data
        .get_expr_type(value.pos())
        .cloned()
        .unwrap_or(get_mixed_any());

    add_array_value_dataflow(
        statements_analyzer,
        &value_item_type,
        analysis_data,
        &key_item_type,
        value,
        array_creation_info,
    );

    if key_item_type.is_single()
        && matches!(key_item_type.get_single(), TAtomic::TLiteralString { .. })
        && matches!(container_type, KvcKind::Dict)
    {
        array_creation_info
            .known_items
            .push((key_item_type.get_single_owned(), value_item_type));
    } else {
        let key_type_values = key_item_type.types.clone();
        // This is a lot simpler than the PHP mess, the type here can be
        // either int or string, and no other weird behavior.
        array_creation_info
            .item_key_atomic_types
            .extend(key_type_values);
        array_creation_info
            .item_value_atomic_types
            .extend(value_item_type.types);
    }

    Ok(())
}

fn add_array_value_dataflow(
    statements_analyzer: &StatementsAnalyzer,
    value_type: &TUnion,
    analysis_data: &mut FunctionAnalysisData,
    key_item_type: &TUnion,
    value: &hakana_parser::aast::Expr,
    array_creation_info: &mut ArrayCreationInfo,
) {
    if value_type.parent_nodes.is_empty()
        || (matches!(
            &analysis_data.data_flow_graph.kind,
            GraphKind::WholeProgram(WholeProgramKind::Taint)
        ) && !value_type.has_taintable_value())
    {
        return;
    }

    let mut key_name = "".to_string();

    let key_item_single = if key_item_type.is_single() {
        Some(key_item_type.get_single())
    } else {
        None
    };

    if let Some(key_item_single) = key_item_single {
        if let TAtomic::TLiteralString { value, .. } = key_item_single {
            key_name.clone_from(value);
        } else if let TAtomic::TLiteralInt { value, .. } = key_item_single {
            key_name = value.to_string();
        }
    }

    let new_parent_node =
        DataFlowNode::get_for_array_item(key_name, statements_analyzer.get_hpos(value.pos()));
    analysis_data
        .data_flow_graph
        .add_node(new_parent_node.clone());

    // TODO add taint event dispatches

    for parent_node in value_type.parent_nodes.iter() {
        analysis_data.data_flow_graph.add_path(
            &parent_node.id,
            &new_parent_node.id,
            if let Some(key_item_single) = key_item_single {
                if let TAtomic::TLiteralInt {
                    value: key_value, ..
                } = key_item_single
                {
                    PathKind::ArrayAssignment(ArrayDataKind::ArrayValue, key_value.to_string())
                } else if let TAtomic::TLiteralString {
                    value: key_value, ..
                } = key_item_single
                {
                    PathKind::ArrayAssignment(ArrayDataKind::ArrayValue, key_value.clone())
                } else {
                    PathKind::UnknownArrayAssignment(ArrayDataKind::ArrayValue)
                }
            } else {
                PathKind::UnknownArrayAssignment(ArrayDataKind::ArrayValue)
            },
            vec![],
            value_type.scalar_taint_removals(),
        );
    }

    array_creation_info.parent_nodes.push(new_parent_node);
}

fn add_array_key_dataflow(
    statements_analyzer: &StatementsAnalyzer,
    key_item_type: &TUnion,
    analysis_data: &mut FunctionAnalysisData,
    item_key_pos: &Pos,
    array_creation_info: &mut ArrayCreationInfo,
) {
    if key_item_type.parent_nodes.is_empty()
        || (matches!(
            &analysis_data.data_flow_graph.kind,
            GraphKind::WholeProgram(WholeProgramKind::Taint)
        ) && !key_item_type.has_taintable_value())
    {
        return;
    }

    let node_name = "array".to_string();

    let new_parent_node =
        DataFlowNode::get_for_array_item(node_name, statements_analyzer.get_hpos(item_key_pos));
    analysis_data
        .data_flow_graph
        .add_node(new_parent_node.clone());

    // TODO add taint event dispatches

    let key_item_single = if key_item_type.is_single() {
        Some(key_item_type.get_single())
    } else {
        None
    };

    for parent_node in key_item_type.parent_nodes.iter() {
        analysis_data.data_flow_graph.add_path(
            &parent_node.id,
            &new_parent_node.id,
            if let Some(key_item_single) = key_item_single {
                if let TAtomic::TLiteralInt {
                    value: key_value, ..
                } = key_item_single
                {
                    PathKind::ArrayAssignment(ArrayDataKind::ArrayKey, key_value.to_string())
                } else if let TAtomic::TLiteralString {
                    value: key_value, ..
                } = key_item_single
                {
                    PathKind::ArrayAssignment(ArrayDataKind::ArrayKey, key_value.clone())
                } else {
                    PathKind::UnknownArrayAssignment(ArrayDataKind::ArrayKey)
                }
            } else {
                PathKind::UnknownArrayAssignment(ArrayDataKind::ArrayKey)
            },
            vec![],
            key_item_type.scalar_taint_removals(),
        );
    }

    array_creation_info.parent_nodes.push(new_parent_node);
}
