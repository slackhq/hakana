use crate::expression_analyzer;
use crate::function_analysis_data::FunctionAnalysisData;
use crate::scope::BlockContext;
use crate::scope_analyzer::ScopeAnalyzer;
use crate::statements_analyzer::StatementsAnalyzer;
use crate::stmt_analyzer::AnalysisError;
use hakana_code_info::EFFECT_IMPURE;
use hakana_code_info::EFFECT_PURE;
use hakana_code_info::codebase_info::CodebaseInfo;
use hakana_code_info::data_flow::graph::GraphKind;
use hakana_code_info::data_flow::node::DataFlowNode;
use hakana_code_info::data_flow::node::DataFlowNodeKind;
use hakana_code_info::data_flow::path::PathKind;
use hakana_code_info::issue::Issue;
use hakana_code_info::issue::IssueKind;
use hakana_code_info::property_info::PropertyKind;
use hakana_code_info::t_atomic::TAtomic;
use hakana_code_info::t_atomic::TNamedObject;
use hakana_code_info::t_union::TUnion;
use hakana_code_info::taint::SinkType;
use hakana_code_info::ttype::get_named_object;
use hakana_parser::aast;
use hakana_parser::aast::Pos;
use hakana_str::StrId;
use itertools::Itertools;
use rustc_hash::FxHashMap;
use rustc_hash::FxHashSet;
use std::rc::Rc;

use super::assignment::instance_property_assignment_analyzer::add_unspecialized_property_assignment_dataflow;
use super::call::argument_analyzer::get_removed_taints_in_comments;
use super::fetch::atomic_property_fetch_analyzer;

mod attribute_security;
use attribute_security::{AttributeContext, attribute_sinks, is_escaped_value};

pub(crate) fn analyze(
    context: &mut BlockContext,
    parts: &(aast::Id, &[aast::XhpAttribute], &[aast::Expr]),
    pos: &Pos,
    statements_analyzer: &StatementsAnalyzer,
    analysis_data: &mut FunctionAnalysisData,
) -> Result<(), AnalysisError> {
    let resolved_names = statements_analyzer.file_analyzer.resolved_names;
    let xhp_class_name =
        if let Some(resolved_name) = resolved_names.get(&(parts.0.0.start_offset() as u32)) {
            resolved_name
        } else {
            return Err(AnalysisError::InternalError(
                "could not resolve XML name".to_string(),
                statements_analyzer.get_hpos(pos),
            ));
        };

    analysis_data.symbol_references.add_reference_to_symbol(
        &context.function_context,
        *xhp_class_name,
        false,
    );

    if statements_analyzer
        .get_config()
        .collect_goto_definition_locations
    {
        analysis_data.definition_locations.insert(
            (
                parts.0.0.start_offset() as u32,
                parts.0.0.end_offset() as u32,
            ),
            (*xhp_class_name, StrId::EMPTY),
        );
    }

    let was_inside_general_use = context.inside_general_use;
    context.inside_general_use = true;

    let mut used_attributes = FxHashSet::default();

    let codebase = statements_analyzer.codebase;
    let attribute_context = AttributeContext::new(parts.1);

    for attribute in parts.1.iter() {
        match attribute {
            aast::XhpAttribute::XhpSimple(xhp_simple) => {
                let attribute_name = get_attribute_name(
                    statements_analyzer,
                    xhp_simple,
                    resolved_names,
                    analysis_data,
                    context,
                    xhp_class_name,
                )?;

                used_attributes.insert(attribute_name);

                analyze_xhp_attribute_assignment(
                    statements_analyzer,
                    attribute_name,
                    xhp_class_name,
                    xhp_simple,
                    analysis_data,
                    context,
                    &attribute_context,
                )?;
            }
            aast::XhpAttribute::XhpSpread(xhp_expr) => {
                used_attributes.extend(handle_attribute_spread(
                    statements_analyzer,
                    xhp_expr,
                    xhp_class_name,
                    analysis_data,
                    context,
                    codebase,
                    &attribute_context,
                )?);
            }
        }
    }

    if let Some(classlike_info) = codebase.classlike_infos.get(xhp_class_name) {
        // Every attribute the class has, whether declared, inherited from a parent or
        // imported with `attribute :other:element;`.
        let mut required_attributes = classlike_info
            .declaring_property_ids
            .iter()
            .filter(|(property_name, declaring_class)| {
                codebase
                    .classlike_infos
                    .get(*declaring_class)
                    .and_then(|declaring_info| declaring_info.properties.get(*property_name))
                    .is_some_and(|property| {
                        matches!(
                            property.kind,
                            PropertyKind::XhpAttribute { is_required: true }
                        )
                    })
            })
            .map(|(property_name, _)| property_name)
            .collect::<FxHashSet<_>>();

        required_attributes.retain(|attr| !used_attributes.contains(attr));

        if !required_attributes.is_empty() {
            analysis_data.maybe_add_issue(
                Issue::new(
                    IssueKind::MissingRequiredXhpAttribute,
                    format!(
                        "XHP class {} is missing {}: {}",
                        statements_analyzer.interner.lookup(xhp_class_name),
                        if required_attributes.len() == 1 {
                            "a required attribute"
                        } else {
                            "some required attributes"
                        },
                        required_attributes
                            .iter()
                            .map(|attr| statements_analyzer.interner.lookup(attr)[1..].to_string())
                            .join(", ")
                    ),
                    statements_analyzer.get_hpos(pos),
                    &context.function_context.calling_functionlike_id,
                ),
                statements_analyzer.get_config(),
                statements_analyzer.get_file_path_actual(),
            );
        }
    } else {
        analysis_data.maybe_add_issue(
            Issue::new(
                IssueKind::NonExistentClass,
                format!(
                    "Unknown XHP class {}",
                    statements_analyzer.interner.lookup(xhp_class_name)
                ),
                statements_analyzer.get_hpos(pos),
                &context.function_context.calling_functionlike_id,
            ),
            statements_analyzer.get_config(),
            statements_analyzer.get_file_path_actual(),
        );
        return Ok(());
    };

    let element_name = statements_analyzer.interner.lookup(xhp_class_name);
    let accepts_html_safe_json = context
        .function_context
        .get_functionlike_info(codebase)
        .is_some_and(|info| info.accepts_html_safe_json);

    analysis_data.expr_effects.insert(
        (pos.start_offset() as u32, pos.end_offset() as u32),
        if element_name.starts_with("Facebook\\XHP\\HTML\\") {
            EFFECT_PURE
        } else {
            EFFECT_IMPURE
        },
    );

    for inner_expr in parts.2.iter() {
        let was_inside_string_fragment = context.inside_string_fragment;
        context.inside_string_fragment |= matches!(inner_expr.2, aast::Expr_::String(_));
        expression_analyzer::analyze(
            statements_analyzer,
            inner_expr,
            analysis_data,
            context,
            true,
        )?;
        context.inside_string_fragment = was_inside_string_fragment;

        analysis_data.combine_effects(inner_expr.pos(), pos, pos);

        if let Some(expr_type) = analysis_data.expr_types.get(&(
            inner_expr.pos().start_offset() as u32,
            inner_expr.pos().end_offset() as u32,
        )) {
            let sink_types = match element_name {
                "Facebook\\XHP\\HTML\\a" | "Facebook\\XHP\\HTML\\p" => Some(vec![SinkType::Output]),
                "Facebook\\XHP\\HTML\\script" => Some(vec![SinkType::JavaScript, SinkType::Output]),
                "Facebook\\XHP\\HTML\\style" => Some(vec![SinkType::Css, SinkType::Output]),
                _ => None,
            };

            if let Some(types) = sink_types {
                // Sinks describe this element, not every instance of its class.
                let sink_pos = statements_analyzer.get_hpos(pos);
                let mut xml_body_taint =
                    DataFlowNode::get_for_local_string(element_name.to_string(), sink_pos);
                xml_body_taint.kind = DataFlowNodeKind::TaintSink {
                    pos: sink_pos,
                    types,
                };

                for parent_node in &expr_type.parent_nodes {
                    analysis_data.data_flow_graph.add_path(
                        &parent_node.id,
                        &xml_body_taint.id,
                        if element_name == "Facebook\\XHP\\HTML\\script" && accepts_html_safe_json {
                            PathKind::AcceptHtmlSafeJson
                        } else {
                            PathKind::Default
                        },
                        vec![],
                        vec![],
                    );
                }

                analysis_data.data_flow_graph.add_node(xml_body_taint);
            }
        }
    }
    context.inside_general_use = was_inside_general_use;

    analysis_data.expr_types.insert(
        (pos.start_offset() as u32, pos.end_offset() as u32),
        Rc::new(get_named_object(*xhp_class_name, None)),
    );

    Ok(())
}

fn handle_attribute_spread(
    statements_analyzer: &StatementsAnalyzer,
    xhp_expr: &aast::Expr,
    element_name: &StrId,
    analysis_data: &mut FunctionAnalysisData,
    context: &mut BlockContext,
    codebase: &CodebaseInfo,
    attribute_context: &AttributeContext,
) -> Result<FxHashSet<StrId>, AnalysisError> {
    expression_analyzer::analyze(statements_analyzer, xhp_expr, analysis_data, context, true)?;

    let mut used_attributes = FxHashSet::default();

    if let Some(expr_type) = analysis_data
        .expr_types
        .get(&(
            xhp_expr.pos().start_offset() as u32,
            xhp_expr.pos().end_offset() as u32,
        ))
        .cloned()
    {
        for expr_type_atomic in &expr_type.types {
            if let TAtomic::TNamedObject(TNamedObject {
                name: spread_xhp_class,
                ..
            }) = expr_type_atomic
                && let Some(spread_class_info) = codebase.classlike_infos.get(spread_xhp_class)
            {
                // every attribute of the spread object, including inherited ones
                let all_attributes = spread_class_info
                    .declaring_property_ids
                    .iter()
                    .filter(|(name, declaring_class)| {
                        codebase
                            .classlike_infos
                            .get(*declaring_class)
                            .and_then(|info| info.properties.get(*name))
                            .is_some_and(|p| matches!(p.kind, PropertyKind::XhpAttribute { .. }))
                    })
                    .collect::<Vec<_>>();

                for spread_attribute in all_attributes {
                    // the element receives the attribute, as if it were written out
                    if let Some(target_declaring_class) =
                        codebase.get_declaring_class_for_property(element_name, spread_attribute.0)
                    {
                        analysis_data
                            .symbol_references
                            .add_reference_to_class_property(
                                &context.function_context,
                                (target_declaring_class, *spread_attribute.0),
                                false,
                            );
                    }

                    // This position doubles as the receiver and fetched value.
                    // The receiver type is supplied explicitly below; do not
                    // union the receiver (or previous attribute) into the value.
                    analysis_data.expr_types.remove(&(
                        xhp_expr.pos().start_offset() as u32,
                        xhp_expr.pos().end_offset() as u32,
                    ));
                    atomic_property_fetch_analyzer::analyze(
                        statements_analyzer,
                        (xhp_expr, xhp_expr),
                        xhp_expr.pos(),
                        analysis_data,
                        context,
                        false,
                        expr_type_atomic.clone(),
                        statements_analyzer.interner.lookup(spread_attribute.0),
                        &None,
                    )?;

                    used_attributes.insert(*spread_attribute.0);

                    if let Some(property_fetch_type) = analysis_data
                        .expr_types
                        .get(&(
                            xhp_expr.pos().start_offset() as u32,
                            xhp_expr.pos().end_offset() as u32,
                        ))
                        .cloned()
                    {
                        // There is no individual attribute-access AST (or lhs
                        // variable ID) here, so explicitly read shared storage.
                        let property_fetch_type =
                            atomic_property_fetch_analyzer::add_unspecialized_property_fetch_dataflow(
                                DataFlowNode::get_for_local_string(
                                    format!(
                                        "spread {}::{}",
                                        statements_analyzer.interner.lookup(spread_xhp_class),
                                        statements_analyzer
                                            .interner
                                            .lookup(spread_attribute.0)
                                            .trim_start_matches(':'),
                                    ),
                                    statements_analyzer.get_hpos(xhp_expr.pos()),
                                ),
                                &(*spread_xhp_class, *spread_attribute.0),
                                analysis_data,
                                false,
                                (*property_fetch_type).clone(),
                            );
                        if element_name == spread_xhp_class {
                            // The source and destination already share storage.
                            // Writing the fetched value back adds no information
                            // and would introduce a fetch/assignment cycle.
                            add_xml_attribute_dataflow(
                                statements_analyzer,
                                codebase,
                                xhp_expr.pos(),
                                element_name,
                                (*element_name, *spread_attribute.0),
                                statements_analyzer.interner.lookup(spread_attribute.0),
                                &property_fetch_type,
                                analysis_data,
                                attribute_context,
                            );
                        } else {
                            add_all_dataflow(
                                analysis_data,
                                statements_analyzer,
                                (*element_name, *spread_attribute.0),
                                xhp_expr.pos(),
                                xhp_expr.pos(),
                                Rc::new(property_fetch_type),
                                statements_analyzer.interner.lookup(spread_attribute.0),
                                attribute_context,
                            );
                        }
                    }
                }
            }
        }

        analysis_data.expr_types.insert(
            (
                xhp_expr.pos().start_offset() as u32,
                xhp_expr.pos().end_offset() as u32,
            ),
            expr_type,
        );
    }

    Ok(used_attributes)
}

fn analyze_xhp_attribute_assignment(
    statements_analyzer: &StatementsAnalyzer,
    attribute_name: StrId,
    element_name: &StrId,
    attribute_info: &aast::XhpSimple,
    analysis_data: &mut FunctionAnalysisData,
    context: &mut BlockContext,
    attribute_context: &AttributeContext,
) -> Result<(), AnalysisError> {
    expression_analyzer::analyze(
        statements_analyzer,
        &attribute_info.expr,
        analysis_data,
        context,
        true,
    )?;

    let property_id = (*element_name, attribute_name);

    let attribute_value_type = analysis_data
        .expr_types
        .get(&(
            attribute_info.expr.pos().start_offset() as u32,
            attribute_info.expr.pos().end_offset() as u32,
        ))
        .cloned();

    let attribute_name_pos = &attribute_info.name.0;
    let codebase = statements_analyzer.codebase;

    if let Some(classlike_info) = codebase.classlike_infos.get(element_name)
        && attribute_name != StrId::DATA_ATTRIBUTE
        && attribute_name != StrId::ARIA_ATTRIBUTE
        && !classlike_info
            .appearing_property_ids
            .contains_key(&attribute_name)
    {
        analysis_data.maybe_add_issue(
            Issue::new(
                IssueKind::NonExistentXhpAttribute,
                format!(
                    "XHP attribute {} is not defined on {}",
                    statements_analyzer.interner.lookup(&attribute_name),
                    statements_analyzer.interner.lookup(element_name)
                ),
                statements_analyzer.get_hpos(attribute_name_pos),
                &context.function_context.calling_functionlike_id,
            ),
            statements_analyzer.get_config(),
            statements_analyzer.get_file_path_actual(),
        );
    }

    let attribute_value_pos = attribute_info.expr.pos();

    if let Some(attribute_value_type) = attribute_value_type {
        add_all_dataflow(
            analysis_data,
            statements_analyzer,
            property_id,
            attribute_name_pos,
            attribute_value_pos,
            attribute_value_type,
            attribute_info.name.1,
            attribute_context,
        );
    }

    Ok(())
}

fn add_all_dataflow(
    analysis_data: &mut FunctionAnalysisData,
    statements_analyzer: &StatementsAnalyzer,
    property_id: (StrId, StrId),
    attribute_name_pos: &Pos,
    attribute_value_pos: &Pos,
    attribute_value_type: Rc<TUnion>,
    attribute_name: &str,
    attribute_context: &AttributeContext,
) {
    if let GraphKind::WholeProgram(_) = &analysis_data.data_flow_graph.kind {
        let codebase = statements_analyzer.codebase;

        add_unspecialized_property_assignment_dataflow(
            statements_analyzer,
            &property_id,
            attribute_name_pos,
            Some(attribute_value_pos),
            analysis_data,
            &attribute_value_type,
            codebase,
            &property_id.0,
            property_id.1,
        );

        add_xml_attribute_dataflow(
            statements_analyzer,
            codebase,
            attribute_value_pos,
            &property_id.0,
            property_id,
            attribute_name,
            &attribute_value_type,
            analysis_data,
            attribute_context,
        );
    }
}

fn get_attribute_name(
    statements_analyzer: &StatementsAnalyzer,
    attribute_info: &hakana_parser::aast::XhpSimple,
    resolved_names: &FxHashMap<u32, StrId>,
    analysis_data: &mut FunctionAnalysisData,
    context: &BlockContext,
    element_name: &StrId,
) -> Result<StrId, AnalysisError> {
    if attribute_info.name.1.starts_with("data-") {
        Ok(StrId::DATA_ATTRIBUTE)
    } else if attribute_info.name.1.starts_with("aria-") {
        Ok(StrId::ARIA_ATTRIBUTE)
    } else {
        let attribute_name = if let Some(resolved_name) =
            resolved_names.get(&(attribute_info.name.0.start_offset() as u32))
        {
            *resolved_name
        } else {
            return Err(AnalysisError::InternalError(
                "could not resolve XML name".to_string(),
                statements_analyzer.get_hpos(&attribute_info.name.0),
            ));
        };

        // The attribute may be declared by a parent class, or imported with
        // `attribute :other;`: the declaring class's attribute is the one used.
        let declaring_class = statements_analyzer
            .codebase
            .get_declaring_class_for_property(element_name, &attribute_name)
            .unwrap_or(*element_name);

        analysis_data
            .symbol_references
            .add_reference_to_class_property(
                &context.function_context,
                (declaring_class, attribute_name),
                false,
            );

        if declaring_class != *element_name {
            analysis_data
                .symbol_references
                .add_reference_to_class_property(
                    &context.function_context,
                    (*element_name, attribute_name),
                    false,
                );
        }

        // Track member definition location for go-to-definition support
        if statements_analyzer
            .get_config()
            .collect_goto_definition_locations
        {
            analysis_data.definition_locations.insert(
                (
                    attribute_info.name.0.start_offset() as u32,
                    attribute_info.name.0.end_offset() as u32,
                ),
                (*element_name, attribute_name),
            );
        }

        Ok(attribute_name)
    }
}

fn add_xml_attribute_dataflow(
    statements_analyzer: &StatementsAnalyzer,
    codebase: &CodebaseInfo,
    attribute_value_pos: &Pos,
    element_name: &StrId,
    property_id: (StrId, StrId),
    name: &str,
    attribute_value_type: &TUnion,
    analysis_data: &mut FunctionAnalysisData,
    attribute_context: &AttributeContext,
) {
    if let Some(classlike_storage) = codebase.classlike_infos.get(element_name) {
        let element_name = statements_analyzer.interner.lookup(element_name);
        // Spread attributes use stored property names such as ":action".
        let name = name.strip_prefix(':').unwrap_or(name);
        let renderer = statements_analyzer
            .get_config()
            .hooks
            .iter()
            .find_map(|hook| hook.get_xhp_attribute_renderer(element_name, name));
        if element_name.starts_with("Facebook\\XHP\\HTML\\")
            || property_id.1 == StrId::DATA_ATTRIBUTE
            || property_id.1 == StrId::ARIA_ATTRIBUTE
            || renderer.is_some()
        {
            let taints = if classlike_storage
                .appearing_property_ids
                .contains_key(&property_id.1)
                || property_id.1 == StrId::DATA_ATTRIBUTE
                || property_id.1 == StrId::ARIA_ATTRIBUTE
            {
                attribute_sinks(
                    renderer.unwrap_or(element_name),
                    name,
                    attribute_context,
                    is_escaped_value(attribute_value_type),
                )
            } else {
                vec![SinkType::Output]
            };

            let sink_pos = statements_analyzer.get_hpos(attribute_value_pos);
            let mut xml_attribute_taint =
                DataFlowNode::get_for_local_string(format!("{}::{}", element_name, name), sink_pos);
            xml_attribute_taint.kind = DataFlowNodeKind::TaintSink {
                pos: sink_pos,
                types: taints,
            };

            // Keep shared property storage for subsequent reads, but connect a
            // rendering sink only to the value supplied at this occurrence.
            let removed_taints =
                get_removed_taints_in_comments(statements_analyzer, attribute_value_pos);
            for parent_node in &attribute_value_type.parent_nodes {
                analysis_data.data_flow_graph.add_path(
                    &parent_node.id,
                    &xml_attribute_taint.id,
                    PathKind::Default,
                    vec![],
                    removed_taints.clone(),
                );
            }

            analysis_data.data_flow_graph.add_node(xml_attribute_taint);
        }
    }
}
