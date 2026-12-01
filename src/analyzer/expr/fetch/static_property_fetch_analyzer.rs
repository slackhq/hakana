use super::atomic_property_fetch_analyzer::add_unspecialized_property_fetch_dataflow;
use super::instance_property_fetch_analyzer;
use crate::function_analysis_data::FunctionAnalysisData;
use crate::stmt_analyzer::AnalysisError;
use crate::{expression_analyzer, scope_analyzer::ScopeAnalyzer};
use crate::{scope::BlockContext, statements_analyzer::StatementsAnalyzer};
use hakana_code_info::EFFECT_READ_PROPS;
use hakana_code_info::ast::get_id_name;
use hakana_code_info::data_flow::node::DataFlowNode;
use hakana_code_info::issue::{Issue, IssueKind};
use hakana_code_info::t_atomic::{TAtomic, TNamedObject};
use hakana_code_info::ttype::type_expander::TypeExpansionOptions;
use hakana_code_info::ttype::{
    get_named_object,
    type_expander::{self, StaticClassType},
};
use hakana_code_info::var_name::VarName;
use hakana_parser::aast;
use hakana_parser::aast::ClassId;
use hakana_parser::aast::Pos;
use std::rc::Rc;

pub(crate) fn analyze(
    statements_analyzer: &StatementsAnalyzer,
    expr: (&ClassId, &aast::Pstring),
    pos: &Pos,
    analysis_data: &mut FunctionAnalysisData,
    context: &mut BlockContext,
) -> Result<(), AnalysisError> {
    let codebase = statements_analyzer.codebase;
    let stmt_class = expr.0;
    let stmt_name = expr.1;

    let classlike_name = match &stmt_class.2 {
        aast::ClassId_::CIexpr(lhs_expr) => {
            if let aast::Expr_::Id(id) = &lhs_expr.2 {
                let mut is_static = false;
                get_id_name(
                    id,
                    &context.function_context.calling_class,
                    context.function_context.calling_class_final,
                    codebase,
                    &mut is_static,
                    statements_analyzer.file_analyzer.resolved_names,
                )
                .ok_or_else(|| {
                    AnalysisError::InternalError(
                        "Unable to resolve static classlike name".to_string(),
                        statements_analyzer.get_hpos(pos),
                    )
                })?
            } else {
                analyze_variable_static_property_fetch(
                    statements_analyzer,
                    expr,
                    pos,
                    analysis_data,
                    context,
                )?;
                return Ok(());
            }
        }
        aast::ClassId_::CIreified(id) => get_id_name(
            id,
            &context.function_context.calling_class,
            context.function_context.calling_class_final,
            codebase,
            &mut false,
            statements_analyzer.file_analyzer.resolved_names,
        )
        .ok_or_else(|| {
            AnalysisError::InternalError(
                "Unable to resolve static classlike name".to_string(),
                statements_analyzer.get_hpos(pos),
            )
        })?,
        aast::ClassId_::CIself => context.function_context.calling_class.ok_or_else(|| {
            AnalysisError::InternalError(
                "Unable to resolve static classlike name".to_string(),
                statements_analyzer.get_hpos(pos),
            )
        })?,
        _ => {
            panic!("got unexpected expression: {:?}", stmt_class.2);
        }
    };

    if !codebase.class_exists(&classlike_name) && !codebase.trait_exists(&classlike_name) {
        analysis_data.symbol_references.add_reference_to_symbol(
            &context.function_context,
            classlike_name,
            false,
        );

        analysis_data.maybe_add_issue(
            Issue::new(
                IssueKind::NonExistentClass,
                format!(
                    "Cannot access property on undefined class {}",
                    statements_analyzer.interner.lookup(&classlike_name)
                ),
                statements_analyzer.get_hpos(pos),
                &context.function_context.calling_functionlike_id,
            ),
            statements_analyzer.get_config(),
            statements_analyzer.get_file_path_actual(),
        );

        return Ok(());
    }

    analysis_data.expr_effects.insert(
        (pos.start_offset() as u32, pos.end_offset() as u32),
        EFFECT_READ_PROPS,
    );

    let type_resolution_context = statements_analyzer.get_type_resolution_context();
    analysis_data.set_expr_type(
        &stmt_class.1,
        get_named_object(classlike_name, Some(type_resolution_context)),
    );

    let (prop_name, name_pos) = (stmt_name.1[1..].to_string(), &stmt_name.0);

    let var_id = VarName::new(format!(
        "{}::${}",
        statements_analyzer.interner.lookup(&classlike_name),
        prop_name
    ));

    let prop_name_id = statements_analyzer.interner.get(&prop_name);

    let property_id = if let Some(prop_name_id) = prop_name_id {
        (classlike_name, prop_name_id)
    } else {
        analysis_data.symbol_references.add_reference_to_symbol(
            &context.function_context,
            classlike_name,
            false,
        );

        analysis_data.maybe_add_issue(
            Issue::new(
                IssueKind::NonExistentProperty,
                format!(
                    "Property {}::${} is undefined",
                    statements_analyzer.interner.lookup(&classlike_name),
                    prop_name,
                ),
                statements_analyzer.get_hpos(pos),
                &context.function_context.calling_functionlike_id,
            ),
            statements_analyzer.get_config(),
            statements_analyzer.get_file_path_actual(),
        );

        return Err(AnalysisError::UserError);
    };

    analysis_data
        .symbol_references
        .add_reference_to_class_property(
            &context.function_context,
            (property_id.0, property_id.1),
            false,
        );

    // `static::$prop` in a class that inherits the property reads the inherited one
    if let Some(declaring_property_class) =
        codebase.get_declaring_class_for_property(&property_id.0, &property_id.1)
        && declaring_property_class != property_id.0
    {
        analysis_data
            .symbol_references
            .add_reference_to_class_property(
                &context.function_context,
                (declaring_property_class, property_id.1),
                false,
            );
    }

    // Track member definition location for go-to-definition support
    if statements_analyzer
        .get_config()
        .collect_goto_definition_locations
    {
        analysis_data.definition_locations.insert(
            (name_pos.start_offset() as u32, name_pos.end_offset() as u32),
            (property_id.0, property_id.1),
        );
    }

    // Handle scoped property fetches
    if context.has_variable(&var_id) {
        let mut stmt_type = (**context.locals.get(&var_id).unwrap()).clone();

        stmt_type = add_unspecialized_property_fetch_dataflow(
            DataFlowNode::get_for_localized_property(
                property_id,
                statements_analyzer.get_hpos(pos),
            ),
            &property_id,
            analysis_data,
            false,
            stmt_type,
        );

        // we don't need to check anything since this variable is known in this scope
        analysis_data.set_expr_type(pos, stmt_type);

        return Ok(());
    }

    let declaring_property_class = if let Some(declaring_property_class) =
        codebase.get_declaring_class_for_property(&property_id.0, &property_id.1)
    {
        declaring_property_class
    } else {
        analysis_data.maybe_add_issue(
            Issue::new(
                IssueKind::NonExistentProperty,
                format!(
                    "Property {}::{} is undefined",
                    statements_analyzer.interner.lookup(&classlike_name),
                    statements_analyzer.interner.lookup(&property_id.1)
                ),
                statements_analyzer.get_hpos(pos),
                &context.function_context.calling_functionlike_id,
            ),
            statements_analyzer.get_config(),
            statements_analyzer.get_file_path_actual(),
        );

        return Err(AnalysisError::UserError);
    };

    // TODO AtomicPropertyFetchAnalyzer::checkPropertyDeprecation
    // TODO ClassLikeAnalyzer::checkPropertyVisibility
    // TODO if ($codebase->alter_code) {

    // let's do getClassPropertyType
    let property_type = codebase.get_property_type(&property_id.0, &property_id.1);

    if let Some(property_type) = property_type {
        let declaring_class_storage = codebase
            .classlike_infos
            .get(&declaring_property_class)
            .unwrap();
        let parent_class = declaring_class_storage.direct_parent_class;

        let mut inserted_type = property_type.clone();
        type_expander::expand_union(
            codebase,
            &Some(statements_analyzer.interner),
            statements_analyzer.get_file_path(),
            &mut inserted_type,
            &TypeExpansionOptions {
                self_class: Some(declaring_class_storage.name),
                static_class_type: StaticClassType::Name(declaring_class_storage.name),
                parent_class,
                ..Default::default()
            },
            &mut analysis_data.data_flow_graph,
            &mut 0,
        );

        inserted_type = add_unspecialized_property_fetch_dataflow(
            DataFlowNode::get_for_localized_property(
                property_id,
                statements_analyzer.get_hpos(pos),
            ),
            &property_id,
            analysis_data,
            false,
            inserted_type,
        );

        let rc = Rc::new(inserted_type.clone());

        context.locals.insert(var_id.to_owned(), rc.clone());

        analysis_data.set_rc_expr_type(pos, rc)
    }

    Ok(())
}

/**
 * Handle cases where the class in a static property access is a variable
 * expression (e.g. $model::$title where $model is an instance of A2).
 * Resolves the class name from the variable's type and looks up the
 * static property directly.
 */
fn analyze_variable_static_property_fetch(
    statements_analyzer: &StatementsAnalyzer,
    expr: (&ClassId, &aast::Pstring),
    pos: &Pos,
    analysis_data: &mut FunctionAnalysisData,
    context: &mut BlockContext,
) -> Result<(), AnalysisError> {
    let codebase = statements_analyzer.codebase;

    let stmt_class_type = if let aast::ClassId_::CIexpr(stmt_class_expr) = &expr.0.2 {
        let was_inside_general_use = context.inside_general_use;
        context.inside_general_use = true;

        expression_analyzer::analyze(
            statements_analyzer,
            stmt_class_expr,
            analysis_data,
            context,
            true,
        )?;

        context.inside_general_use = was_inside_general_use;
        analysis_data.get_expr_type(stmt_class_expr.pos()).cloned()
    } else {
        None
    };

    let Some(stmt_class_type) = stmt_class_type else {
        return Ok(());
    };

    // Extract classlike name from the expression type
    let classlike_name = stmt_class_type.types.iter().find_map(|t| match t {
        TAtomic::TNamedObject(TNamedObject { name, .. }) => Some(*name),
        // `$class::$prop`, where `$class` is a `class<Foo>` or a `classname<Foo>`
        TAtomic::TClassname { as_type }
        | TAtomic::TClassPtr { as_type }
        | TAtomic::TGenericClassname { as_type, .. }
        | TAtomic::TGenericClassPtr { as_type, .. } => match &**as_type {
            TAtomic::TNamedObject(TNamedObject { name, .. }) => Some(*name),
            _ => None,
        },
        TAtomic::TLiteralClassname { name } | TAtomic::TLiteralClassPtr { name } => Some(*name),
        _ => None,
    });

    // If we can't extract a classlike name or the class doesn't exist,
    // fall back to the old instance_property_fetch_analyzer approach
    let classlike_name = match classlike_name {
        Some(name) if codebase.class_exists(&name) || codebase.trait_exists(&name) => name,
        _ => {
            return analyze_variable_static_property_fetch_fallback(
                statements_analyzer,
                expr,
                pos,
                &stmt_class_type,
                analysis_data,
                context,
            );
        }
    };

    let (prop_name, name_pos) = (expr.1.1[1..].to_string(), &expr.1.0);

    let prop_name_id = if let Some(id) = statements_analyzer.interner.get(&prop_name) {
        id
    } else {
        analysis_data.maybe_add_issue(
            Issue::new(
                IssueKind::NonExistentProperty,
                format!(
                    "Cannot access undefined property {}::${}",
                    statements_analyzer.interner.lookup(&classlike_name),
                    prop_name,
                ),
                statements_analyzer.get_hpos(pos),
                &context.function_context.calling_functionlike_id,
            ),
            statements_analyzer.get_config(),
            statements_analyzer.get_file_path_actual(),
        );
        return Ok(());
    };

    let property_id = (classlike_name, prop_name_id);

    let declaring_property_class = if let Some(c) =
        codebase.get_declaring_class_for_property(&property_id.0, &property_id.1)
    {
        c
    } else {
        analysis_data.maybe_add_issue(
            Issue::new(
                IssueKind::NonExistentProperty,
                format!(
                    "Cannot access undefined property {}::${}",
                    statements_analyzer.interner.lookup(&classlike_name),
                    statements_analyzer.interner.lookup(&prop_name_id),
                ),
                statements_analyzer.get_hpos(pos),
                &context.function_context.calling_functionlike_id,
            ),
            statements_analyzer.get_config(),
            statements_analyzer.get_file_path_actual(),
        );
        return Ok(());
    };

    analysis_data
        .symbol_references
        .add_reference_to_class_property(
            &context.function_context,
            (property_id.0, property_id.1),
            false,
        );

    if statements_analyzer
        .get_config()
        .collect_goto_definition_locations
    {
        analysis_data.definition_locations.insert(
            (name_pos.start_offset() as u32, name_pos.end_offset() as u32),
            (property_id.0, property_id.1),
        );
    }

    let property_type = codebase.get_property_type(&property_id.0, &property_id.1);

    if let Some(property_type) = property_type {
        let declaring_class_storage = codebase
            .classlike_infos
            .get(&declaring_property_class)
            .unwrap();
        let parent_class = declaring_class_storage.direct_parent_class;

        let mut inserted_type = property_type.clone();
        type_expander::expand_union(
            codebase,
            &Some(statements_analyzer.interner),
            statements_analyzer.get_file_path(),
            &mut inserted_type,
            &TypeExpansionOptions {
                self_class: Some(declaring_class_storage.name),
                static_class_type: StaticClassType::Name(declaring_class_storage.name),
                parent_class,
                ..Default::default()
            },
            &mut analysis_data.data_flow_graph,
            &mut 0,
        );

        inserted_type = add_unspecialized_property_fetch_dataflow(
            DataFlowNode::get_for_localized_property(
                property_id,
                statements_analyzer.get_hpos(pos),
            ),
            &property_id,
            analysis_data,
            false,
            inserted_type,
        );

        let var_id = VarName::new(format!(
            "{}::${}",
            statements_analyzer.interner.lookup(&classlike_name),
            prop_name
        ));

        let rc = Rc::new(inserted_type);

        context.locals.insert(var_id, rc.clone());

        analysis_data.set_rc_expr_type(pos, rc);
    }

    Ok(())
}

fn analyze_variable_static_property_fetch_fallback<'ast>(
    statements_analyzer: &StatementsAnalyzer<'ast>,
    expr: (&ClassId<'ast>, &aast::Pstring<'ast>),
    pos: &Pos,
    stmt_class_type: &hakana_code_info::t_union::TUnion,
    analysis_data: &mut FunctionAnalysisData,
    context: &mut BlockContext,
) -> Result<(), AnalysisError> {
    let arena = statements_analyzer.arena();
    let fake_var_name =
        "__fake_var_".to_string() + &pos.line(statements_analyzer.lines()).to_string();
    context.locals.insert(
        VarName::new(&fake_var_name),
        Rc::new(stmt_class_type.clone()),
    );

    let lhs = &aast::Expr(
        (),
        *pos,
        aast::Expr_::Lvar(&*arena.alloc(hakana_parser::aast::Lid(
            *pos,
            (
                fake_var_name.len().try_into().unwrap(),
                &*arena.alloc_str(&fake_var_name),
            ),
        ))),
    );

    let rhs = aast::Expr(
        (),
        expr.1.0,
        aast::Expr_::Id(&*arena.alloc(aast::Id(expr.1.0, &expr.1.1[1..]))),
    );

    instance_property_fetch_analyzer::analyze(
        statements_analyzer,
        (lhs, &rhs),
        pos,
        analysis_data,
        context,
        context.inside_assignment,
        false,
    )?;

    let stmt_type = analysis_data.get_expr_type(pos).unwrap();

    analysis_data.set_expr_type(pos, stmt_type.clone());

    Ok(())
}
