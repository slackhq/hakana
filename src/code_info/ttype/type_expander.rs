use std::sync::Arc;

use crate::{
    classlike_info::ClassConstantType,
    code_location::FilePath,
    codebase_info::{CodebaseInfo, symbols::SymbolKind},
    data_flow::{
        graph::{DataFlowGraph, GraphKind},
        node::{DataFlowNode, DataFlowNodeId, DataFlowNodeKind},
        path::{ArrayDataKind, PathKind},
    },
    functionlike_info::FunctionLikeInfo,
    functionlike_parameter::FnParameter,
    t_atomic::{DictKey, TAtomic, TClosure, TDict, TGenericParam, TNamedObject, TVec},
    t_union::TUnion,
    ttype::intersect_union_types_simple,
    type_definition_info::{ExpandedAlias, TypeDefinitionInfo},
};
use crate::{functionlike_identifier::FunctionLikeIdentifier, method_identifier::MethodIdentifier};
use hakana_str::{Interner, StrId};
use indexmap::IndexMap;
use rustc_hash::{FxHashMap, FxHashSet};

use crate::ttype::{extend_dataflow_uniquely, get_nothing, template, type_combiner, wrap_atomic};

#[derive(Debug)]
pub enum StaticClassType<'b> {
    None,
    Name(StrId),
    Object(&'b TAtomic),
}

#[derive(Debug)]
pub struct TypeExpansionOptions<'a> {
    pub self_class: Option<StrId>,
    pub static_class_type: StaticClassType<'a>,
    pub parent_class: Option<StrId>,

    pub evaluate_class_constants: bool,
    pub evaluate_conditional_types: bool,
    pub function_is_final: bool,
    pub expand_generic: bool,
    pub expand_templates: bool,
    pub expand_hakana_types: bool,
    pub force_alias_expansion: bool,
    pub expand_type_aliases: bool,
    pub where_constraints: Option<&'a Vec<(StrId, TUnion)>>,
}

impl Default for TypeExpansionOptions<'_> {
    fn default() -> Self {
        Self {
            self_class: None,
            static_class_type: StaticClassType::None,
            parent_class: None,
            evaluate_class_constants: true,
            evaluate_conditional_types: false,
            function_is_final: false,
            expand_generic: false,
            expand_templates: true,
            expand_hakana_types: true,
            force_alias_expansion: false,
            expand_type_aliases: true,
            where_constraints: None,
        }
    }
}

/// What an expansion depended on besides the codebase and the options a
/// cached alias expansion is keyed by. It decides whether the expansion of a
/// type alias can be remembered, and where a remembered one may be reused.
#[derive(Default)]
struct ExpansionTrace {
    /// The result depended on the caller (`this`, where constraints, being
    /// inside a newtype's own file) or had side effects on the data flow graph
    uncacheable: bool,
    /// Files of the newtypes that stayed opaque because the expansion happened
    /// outside them. Inside one of these files the result would differ.
    opaque_newtype_files: Vec<FilePath>,
    /// Where the type being expanded sits. Only a recursive alias cares.
    position: Position,
    /// The aliases whose definitions are being expanded, outermost first
    alias_stack: Vec<StrId>,
    /// The outermost entry of `alias_stack` that a reference was resolved
    /// against. The expansions of the aliases inside it depended on it.
    recursion_target: Option<usize>,
    /// The result depended on `position.top_level`
    position_dependent: bool,
}

/// A recursive alias (`case type Tree = vec<Tree> | int`) has no finite
/// expansion. It is unrolled once where a type starts and stays a reference
/// to the alias anywhere inside another type: `Tree` becomes
/// `vec<Tree> | int` and `dict<string, Tree>` stays as it is. Whatever takes
/// a value out of such a type unrolls the reference it gets (see
/// [`unroll_alias_references`]).
#[derive(Clone, Copy, Default)]
struct Position {
    /// Nothing but aliases and type constants between the type handed to
    /// [`expand_union`] and this one
    top_level: bool,
    /// The same, counting from the definition of the innermost alias
    alias_top_level: bool,
}

impl ExpansionTrace {
    fn add_opaque_newtype_file(&mut self, file_path: FilePath) {
        if !self.opaque_newtype_files.contains(&file_path) {
            self.opaque_newtype_files.push(file_path);
        }
    }

    fn note_recursion_target(&mut self, stack_position: usize) {
        if self
            .recursion_target
            .is_none_or(|target| stack_position < target)
        {
            self.recursion_target = Some(stack_position);
        }
    }
}

pub fn expand_union(
    codebase: &CodebaseInfo,
    // interner is only used for data_flow_graph addition, so it's optional
    interner: &Option<&Interner>,
    file_path: &FilePath,
    return_type: &mut TUnion,
    options: &TypeExpansionOptions,
    data_flow_graph: &mut DataFlowGraph,
    cost: &mut u32,
) {
    expand_union_traced(
        codebase,
        interner,
        file_path,
        return_type,
        options,
        data_flow_graph,
        cost,
        &mut ExpansionTrace {
            position: Position {
                top_level: true,
                alias_top_level: true,
            },
            ..Default::default()
        },
    );
}

fn expand_union_traced(
    codebase: &CodebaseInfo,
    interner: &Option<&Interner>,
    file_path: &FilePath,
    return_type: &mut TUnion,
    options: &TypeExpansionOptions,
    data_flow_graph: &mut DataFlowGraph,
    cost: &mut u32,
    trace: &mut ExpansionTrace,
) {
    let mut overall_extra_data_flow_nodes = vec![];

    // Most unions contain one atomic type. Expand it in place so recursive
    // expansion does not allocate a replacement vector at every level.
    if let [atomic] = return_type.types.as_mut_slice() {
        let mut skip_atomic = false;
        let mut replacements = Vec::new();
        expand_atomic(
            atomic,
            codebase,
            interner,
            file_path,
            options,
            data_flow_graph,
            cost,
            &mut skip_atomic,
            &mut replacements,
            &mut overall_extra_data_flow_nodes,
            trace,
        );

        if skip_atomic {
            return_type.types = if replacements.len() > 1 {
                type_combiner::combine(replacements, codebase, false)
            } else {
                replacements
            };
        }

        extend_dataflow_uniquely(&mut return_type.parent_nodes, overall_extra_data_flow_nodes);
        return;
    }

    let mut overall_new_atomic_types = Vec::with_capacity(return_type.types.len());

    // Take ownership of the types to process them one by one.
    let original_types = std::mem::take(&mut return_type.types);

    for mut current_atomic_being_processed in original_types {
        let mut skip_this_atomic = false;
        // This vector will receive replacements if current_atomic_being_processed is skipped.
        let mut replacements_for_current_atomic = Vec::new();

        expand_atomic(
            &mut current_atomic_being_processed, // Modified in-place if not skipped
            codebase,
            interner,
            file_path,
            options,
            data_flow_graph,
            cost,
            &mut skip_this_atomic, // expand_atomic sets this to true if it wants to replace
            &mut replacements_for_current_atomic, // expand_atomic pushes replacements here
            &mut overall_extra_data_flow_nodes, // expand_atomic can still add global extras
            trace,
        );

        if skip_this_atomic {
            // current_atomic_being_processed is discarded, use replacements
            overall_new_atomic_types.extend(replacements_for_current_atomic);
        } else {
            // current_atomic_being_processed was modified in-place, keep it.
            // replacements_for_current_atomic should be empty in this case.
            overall_new_atomic_types.push(current_atomic_being_processed);
        }
    }

    if overall_new_atomic_types.len() > 1 {
        return_type.types = type_combiner::combine(overall_new_atomic_types, codebase, false);
    } else {
        return_type.types = overall_new_atomic_types;
    }

    extend_dataflow_uniquely(&mut return_type.parent_nodes, overall_extra_data_flow_nodes);
}

fn expand_atomic(
    return_type_part: &mut TAtomic,
    codebase: &CodebaseInfo,
    interner: &Option<&Interner>,
    file_path: &FilePath,
    options: &TypeExpansionOptions,
    data_flow_graph: &mut DataFlowGraph,
    cost: &mut u32,
    skip_key: &mut bool,
    new_return_type_parts: &mut Vec<TAtomic>,
    extra_data_flow_nodes: &mut Vec<DataFlowNode>,
    trace: &mut ExpansionTrace,
) {
    // Whatever this type contains is inside it. The few types that stand for
    // another one (an alias, a type constant) put the position back.
    let position = std::mem::take(&mut trace.position);

    expand_atomic_at(
        return_type_part,
        codebase,
        interner,
        file_path,
        options,
        data_flow_graph,
        cost,
        skip_key,
        new_return_type_parts,
        extra_data_flow_nodes,
        trace,
        position,
    );

    trace.position = position;
}

fn expand_atomic_at(
    return_type_part: &mut TAtomic,
    codebase: &CodebaseInfo,
    interner: &Option<&Interner>,
    file_path: &FilePath,
    options: &TypeExpansionOptions,
    data_flow_graph: &mut DataFlowGraph,
    cost: &mut u32,
    skip_key: &mut bool,
    new_return_type_parts: &mut Vec<TAtomic>,
    extra_data_flow_nodes: &mut Vec<DataFlowNode>,
    trace: &mut ExpansionTrace,
    position: Position,
) {
    *cost += 1;

    if let TAtomic::TDict(TDict {
        known_items,
        params,
        shape_name,
        ..
    }) = return_type_part
    {
        if let Some(params) = params {
            expand_union_traced(
                codebase,
                interner,
                file_path,
                &mut params.0,
                options,
                data_flow_graph,
                cost,
                trace,
            );
            expand_union_traced(
                codebase,
                interner,
                file_path,
                &mut params.1,
                options,
                data_flow_graph,
                cost,
                trace,
            );
        }

        if let Some(known_items) = known_items {
            // Shape keys that are constants of regular classes (not enum cases)
            // are stored symbolically at scan time because constant values
            // aren't known yet — resolve them to their literal values here so
            // they compare equal to literal-keyed shapes.
            let keys_to_normalize = known_items
                .keys()
                .filter(|k| {
                    if let DictKey::Enum(class_name, _) = k {
                        !matches!(
                            codebase.symbols.all.get(class_name),
                            Some(SymbolKind::Enum | SymbolKind::EnumClass)
                        )
                    } else {
                        false
                    }
                })
                .cloned()
                .collect::<Vec<_>>();

            if !keys_to_normalize.is_empty() {
                let map = Arc::make_mut(known_items);
                for key in keys_to_normalize {
                    let DictKey::Enum(class_name, member_name) = &key else {
                        continue;
                    };
                    let new_key = match codebase
                        .get_class_constant_type(
                            class_name,
                            false,
                            member_name,
                            FxHashSet::default(),
                        )
                        .filter(|t| t.is_single())
                        .map(|t| t.get_single_owned())
                    {
                        Some(TAtomic::TLiteralString { value }) => Some(DictKey::String(value)),
                        Some(TAtomic::TLiteralInt { value }) => Some(DictKey::Int(value as u64)),
                        _ => None,
                    };
                    if let Some(new_key) = new_key
                        && let Some(value) = map.remove(&key)
                    {
                        map.insert(new_key, value);
                    }
                }
            }

            // Avoid copy-on-write of the (possibly shared) map — and per-entry
            // union clones — when no entry can be changed by expansion.
            let mut inert_cost = 0;
            let needs_expansion = known_items
                .values()
                .any(|(_, item_type)| union_needs_expansion(item_type, options, &mut inert_cost));

            if !needs_expansion {
                // Match the cost accounting expansion would have performed.
                *cost += inert_cost;
            } else {
                for (_, item_type) in Arc::make_mut(known_items).values_mut() {
                    let mut scratch = 0;
                    if union_needs_expansion(item_type, options, &mut scratch) {
                        expand_union_traced(
                            codebase,
                            interner,
                            file_path,
                            Arc::make_mut(item_type),
                            options,
                            data_flow_graph,
                            cost,
                            trace,
                        );
                    } else {
                        *cost += scratch;
                    }
                }
            }
        }

        if options.force_alias_expansion {
            *shape_name = None;
        }
    } else if let TAtomic::TVec(TVec {
        known_items,
        type_param,
        ..
    }) = return_type_part
    {
        expand_union_traced(
            codebase,
            interner,
            file_path,
            type_param,
            options,
            data_flow_graph,
            cost,
            trace,
        );

        if let Some(known_items) = known_items {
            for (_, item_type) in known_items.values_mut() {
                expand_union_traced(
                    codebase,
                    interner,
                    file_path,
                    item_type,
                    options,
                    data_flow_graph,
                    cost,
                    trace,
                );
            }
        }
    } else if let TAtomic::TKeyset { type_param, .. } = return_type_part {
        expand_union_traced(
            codebase,
            interner,
            file_path,
            type_param,
            options,
            data_flow_graph,
            cost,
            trace,
        );
    } else if let TAtomic::TAwaitable { value } = return_type_part {
        expand_union_traced(
            codebase,
            interner,
            file_path,
            value,
            options,
            data_flow_graph,
            cost,
            trace,
        );
    } else if let TAtomic::TNamedObject(TNamedObject {
        name,
        type_params,
        is_this,
        ..
    }) = return_type_part
    {
        if *name == StrId::THIS || *is_this {
            // what `this` stands for is the caller's business
            trace.uncacheable = true;
        }

        if *name == StrId::THIS {
            *name = match options.static_class_type {
                StaticClassType::None => StrId::THIS,
                StaticClassType::Name(this_name) => this_name,
                StaticClassType::Object(obj) => {
                    *skip_key = true;
                    new_return_type_parts.push(obj.clone());
                    return;
                }
            };

            // `this` can only be collapsed to the concrete class when the
            // class itself is final — a final method may still be called on
            // a subclass instance
            if options.function_is_final
                && let Some(classlike_info) = codebase.classlike_infos.get(name)
                && classlike_info.is_final
            {
                *is_this = false;
            }
        } else if *is_this
            && let StaticClassType::Object(obj) = options.static_class_type
            && let TAtomic::TNamedObject(TNamedObject {
                name: new_this_name,
                ..
            }) = obj
            && codebase.class_extends_or_implements(new_this_name, name)
        {
            *skip_key = true;
            new_return_type_parts.push(obj.clone());
            return;
        };

        if let Some(type_params) = type_params {
            for param_type in type_params {
                expand_union_traced(
                    codebase,
                    interner,
                    file_path,
                    param_type,
                    options,
                    data_flow_graph,
                    cost,
                    trace,
                );
            }
        }
    } else if let TAtomic::TClosure(closure) = return_type_part {
        if let Some(ref mut return_type) = closure.return_type {
            expand_union_traced(
                codebase,
                interner,
                file_path,
                return_type,
                options,
                data_flow_graph,
                cost,
                trace,
            );
        }

        for param in closure.params.iter_mut() {
            if let Some(ref mut param_type) = param.signature_type {
                expand_union_traced(
                    codebase,
                    interner,
                    file_path,
                    param_type,
                    options,
                    data_flow_graph,
                    cost,
                    trace,
                );
            }
        }
    } else if let TAtomic::TGenericParam(TGenericParam {
        param_name,
        as_type,
        ..
    }) = return_type_part
    {
        // where constraints belong to the caller
        trace.uncacheable = true;

        let mut constrained = false;
        if let Some(where_constraints) = options.where_constraints {
            for (_, constraint_type) in where_constraints.iter().filter(|(k, _)| k == param_name) {
                **as_type = intersect_union_types_simple(as_type, constraint_type, codebase)
                    .unwrap_or(get_nothing());
                constrained = true;
            }
        }
        // A constraint can mention the param it constrains
        // (`where T as Model<T>`), so it's applied once, not to its own result
        let unconstrained_options;
        let options = if constrained {
            unconstrained_options = TypeExpansionOptions {
                self_class: options.self_class,
                static_class_type: match options.static_class_type {
                    StaticClassType::None => StaticClassType::None,
                    StaticClassType::Name(name) => StaticClassType::Name(name),
                    StaticClassType::Object(obj) => StaticClassType::Object(obj),
                },
                parent_class: options.parent_class,
                where_constraints: None,
                ..*options
            };
            &unconstrained_options
        } else {
            options
        };
        expand_union_traced(
            codebase,
            interner,
            file_path,
            as_type,
            options,
            data_flow_graph,
            cost,
            trace,
        );
    } else if let TAtomic::TGenericClassPtr {
        param_name,
        as_type,
        ..
    }
    | TAtomic::TGenericClassname {
        param_name,
        as_type,
        ..
    } = return_type_part
        && let Some(constraints) = options.where_constraints
    {
        trace.uncacheable = true;
        for (_, constraint) in constraints.iter().filter(|(name, _)| name == param_name) {
            let bound = intersect_union_types_simple(
                &wrap_atomic((**as_type).clone()),
                constraint,
                codebase,
            )
            .unwrap_or(get_nothing());
            if bound.is_single() {
                **as_type = bound.get_single_owned();
            }
        }
    } else if let TAtomic::TClassname { as_type, .. }
    | TAtomic::TTypename { as_type, .. }
    | TAtomic::TClassPtr { as_type } = return_type_part
    {
        let mut atomic_return_type_parts = vec![];
        expand_atomic(
            as_type,
            codebase,
            interner,
            file_path,
            options,
            data_flow_graph,
            cost,
            &mut false,
            &mut atomic_return_type_parts,
            extra_data_flow_nodes,
            trace,
        );

        if !atomic_return_type_parts.is_empty() {
            **as_type = atomic_return_type_parts.remove(0);
        }
    } else if let &mut TAtomic::TEnumLiteralCase {
        ref enum_name,
        ref mut as_type,
        ref mut underlying_type,
        ..
    }
    | &mut TAtomic::TEnum {
        name: ref enum_name,
        ref mut as_type,
        ref mut underlying_type,
        ..
    } = return_type_part
    {
        if let Some(enum_storage) = codebase.classlike_infos.get(enum_name) {
            if let Some(storage_as_type) = enum_storage.enum_as_type.as_deref() {
                let mut as_type_union = wrap_atomic(storage_as_type.clone());
                expand_union_traced(
                    codebase,
                    interner,
                    file_path,
                    &mut as_type_union,
                    options,
                    data_flow_graph,
                    cost,
                    trace,
                );
                *as_type = Some(Arc::new(as_type_union.get_single_owned()));
            }

            if let Some(storage_underlying_type) = enum_storage.enum_underlying_type.as_deref() {
                let mut underlying_type_union = wrap_atomic(storage_underlying_type.clone());
                expand_union_traced(
                    codebase,
                    interner,
                    file_path,
                    &mut underlying_type_union,
                    options,
                    data_flow_graph,
                    cost,
                    trace,
                );
                *underlying_type = Some(Arc::new(underlying_type_union.get_single_owned()));
            }
        }
    } else if let &mut TAtomic::TMemberReference {
        ref classlike_name,
        ref member_name,
    } = return_type_part
    {
        *skip_key = true;

        if let Some(literal_value) =
            codebase.get_classconst_literal_value(classlike_name, member_name)
        {
            let mut literal_value = literal_value.clone();

            expand_atomic(
                &mut literal_value,
                codebase,
                interner,
                file_path,
                options,
                data_flow_graph,
                cost,
                skip_key,
                new_return_type_parts,
                extra_data_flow_nodes,
                trace,
            );

            new_return_type_parts.push(literal_value);
        } else {
            let const_type = codebase.get_class_constant_type(
                classlike_name,
                false,
                member_name,
                FxHashSet::default(),
            );

            if let Some(mut const_type) = const_type {
                expand_union_traced(
                    codebase,
                    interner,
                    file_path,
                    &mut const_type,
                    options,
                    data_flow_graph,
                    cost,
                    trace,
                );

                new_return_type_parts.extend(const_type.types);
            } else {
                new_return_type_parts.push(TAtomic::TMixed);
            }
        }
    } else if let TAtomic::TTypeAlias {
        name: type_name,
        type_params,
        as_type,
        ..
    } = return_type_part
    {
        if !options.expand_type_aliases {
            return;
        }

        let type_definition = if let Some(t) = codebase.type_definitions.get(type_name) {
            t
        } else {
            *skip_key = true;
            new_return_type_parts.push(TAtomic::TMixedWithFlags(true, false));
            return;
        };

        let can_expand_type =
            options.force_alias_expansion || can_expand_type_in_file(file_path, type_definition);

        if type_definition.is_literal_string && options.expand_hakana_types {
            *skip_key = true;
            new_return_type_parts.push(TAtomic::TStringWithFlags(false, true));
            return;
        }

        if !options.force_alias_expansion
            && let Some(newtype_file) = type_definition.newtype_file
        {
            // a newtype is only transparent inside its own file
            if newtype_file == *file_path {
                trace.uncacheable = true;
            } else {
                trace.add_opaque_newtype_file(newtype_file);
            }
        }

        let stack_position = if can_expand_type {
            trace
                .alias_stack
                .iter()
                .position(|expanding| expanding == type_name)
        } else {
            None
        };

        let is_reference = if !can_expand_type {
            false
        } else if type_definition.is_recursive {
            if position.alias_top_level {
                trace.position_dependent = true;
            }

            if !position.top_level {
                true
            } else if let Some(stack_position) = stack_position {
                // `case type A = ?A`: the alias itself is one of its own
                // members, and adds nothing to the others.
                trace.note_recursion_target(stack_position);
                *skip_key = true;
                new_return_type_parts.push(TAtomic::TNothing);
                return;
            } else {
                false
            }
        } else if let Some(stack_position) = stack_position {
            // A cycle that `populate_codebase` did not see
            trace.note_recursion_target(stack_position);
            true
        } else {
            false
        };

        if is_reference {
            // unrolled where a value of this type is used
        } else if can_expand_type {
            *skip_key = true;

            // What a non-generic alias expands to depends on little besides
            // the codebase, so it is worked out once and shared from then on:
            // big shape aliases are used in thousands of signatures, and
            // expanding one means copying it, level by level.
            let cache_slot =
                if type_params.is_none() && type_definition.shape_field_taints.is_none() {
                    Some(
                        (options.force_alias_expansion as usize)
                            | ((options.expand_hakana_types as usize) << 1),
                    )
                } else {
                    None
                };

            if let Some(cache_slot) = cache_slot
                && let Some(expanded) = type_definition.expansions.get(cache_slot)
                && !expanded.opaque_newtype_files.contains(file_path)
            {
                *cost += expanded.cost;
                for newtype_file in &expanded.opaque_newtype_files {
                    trace.add_opaque_newtype_file(*newtype_file);
                }
                new_return_type_parts.extend(expanded.types.iter().cloned());
                return;
            }

            let cost_before = *cost;
            let outer_trace = &mut *trace;
            let mut alias_stack = std::mem::take(&mut outer_trace.alias_stack);
            let stack_depth = alias_stack.len();
            alias_stack.push(*type_name);
            let mut alias_trace = ExpansionTrace {
                position: Position {
                    top_level: position.top_level,
                    alias_top_level: true,
                },
                alias_stack,
                ..Default::default()
            };
            let trace = &mut alias_trace;

            let mut actual_type = if let Some(type_params) = type_params {
                let mut new_template_types = IndexMap::new();

                for (i, (k, v)) in type_definition.template_types.iter().enumerate() {
                    if i < type_params.len() {
                        let mut h = FxHashMap::default();
                        for (kk, _) in v {
                            h.insert(*kk, type_params[i].clone());
                        }

                        new_template_types.insert(*k, h);
                    }
                }

                template::inferred_type_replacer::replace(
                    &type_definition.actual_type,
                    &template::TemplateResult::new(IndexMap::new(), new_template_types),
                    codebase,
                )
            } else {
                type_definition.actual_type.clone()
            };

            expand_union_traced(
                codebase,
                interner,
                file_path,
                &mut actual_type,
                options,
                data_flow_graph,
                cost,
                trace,
            );

            let expanded_types = actual_type
                .types
                .into_iter()
                .map(|mut v| {
                    if type_params.is_none()
                        && let TAtomic::TDict(TDict {
                            is_shape: true,
                            ref mut shape_name,
                            ..
                        }) = v
                    {
                        if let (Some(shape_field_taints), Some(interner)) =
                            (&type_definition.shape_field_taints, interner)
                        {
                            let shape_node =
                                DataFlowNode::get_for_type(type_name, type_definition.location);

                            for (field_name, taints) in shape_field_taints {
                                let field_name_str = field_name.to_string(Some(interner));

                                let field_node = DataFlowNode {
                                    id: DataFlowNodeId::ShapeFieldAccess(
                                        *type_name,
                                        field_name_str,
                                    ),
                                    kind: DataFlowNodeKind::TaintSource {
                                        pos: Some(taints.0),
                                        types: taints.1.clone(),
                                    },
                                };

                                data_flow_graph.add_path(
                                    &field_node.id,
                                    &shape_node.id,
                                    PathKind::ArrayAssignment(
                                        ArrayDataKind::ArrayValue,
                                        match field_name {
                                            DictKey::Int(i) => i.to_string(),
                                            DictKey::String(k) => k.clone(),
                                            DictKey::Enum(_, _) => todo!(),
                                        },
                                    ),
                                    vec![],
                                    vec![],
                                );

                                data_flow_graph.add_node(field_node);
                            }

                            extra_data_flow_nodes.push(shape_node.clone());

                            data_flow_graph.add_node(shape_node);

                            // the nodes above are added on every use
                            trace.uncacheable = true;
                        }

                        if !options.force_alias_expansion {
                            *shape_name = Some((*type_name, None));
                        }
                    };
                    v
                })
                .collect::<Vec<_>>();

            alias_trace.alias_stack.pop();
            outer_trace.alias_stack = std::mem::take(&mut alias_trace.alias_stack);

            // An expansion that stopped at an alias further out, or that
            // depended on where this alias was written, is not the expansion
            // another use of the alias would get.
            let depends_on_outer_alias = alias_trace
                .recursion_target
                .is_some_and(|target| target < stack_depth);

            if depends_on_outer_alias {
                outer_trace.note_recursion_target(alias_trace.recursion_target.unwrap());
            }

            if alias_trace.position_dependent && position.alias_top_level {
                outer_trace.position_dependent = true;
            }

            // (a recursive alias is only ever expanded where a type starts)
            if let Some(cache_slot) = cache_slot
                && !alias_trace.uncacheable
                && !depends_on_outer_alias
                && (!alias_trace.position_dependent || type_definition.is_recursive)
            {
                type_definition.expansions.set(
                    cache_slot,
                    ExpandedAlias {
                        types: expanded_types.clone(),
                        cost: *cost - cost_before,
                        opaque_newtype_files: alias_trace.opaque_newtype_files.clone(),
                    },
                );
            }

            outer_trace.uncacheable |= alias_trace.uncacheable;
            for newtype_file in alias_trace.opaque_newtype_files {
                outer_trace.add_opaque_newtype_file(newtype_file);
            }

            new_return_type_parts.extend(expanded_types);
        } else if let Some(definition_as_type) = &type_definition.as_type {
            let mut definition_as_type = if let Some(type_params) = type_params {
                let mut new_template_types = IndexMap::new();

                for (i, (k, v)) in type_definition.template_types.iter().enumerate() {
                    let mut h = FxHashMap::default();
                    for (kk, _) in v {
                        h.insert(
                            *kk,
                            if let Some(t) = type_params.get(i) {
                                t.clone()
                            } else {
                                get_nothing()
                            },
                        );
                    }

                    new_template_types.insert(*k, h);
                }

                template::inferred_type_replacer::replace(
                    definition_as_type,
                    &template::TemplateResult::new(IndexMap::new(), new_template_types),
                    codebase,
                )
            } else {
                definition_as_type.clone()
            };

            expand_union_traced(
                codebase,
                interner,
                file_path,
                &mut definition_as_type,
                options,
                data_flow_graph,
                cost,
                trace,
            );

            *as_type = Some(Box::new(definition_as_type));
        }

        if let Some(type_params) = type_params {
            for param_type in type_params {
                expand_union_traced(
                    codebase,
                    interner,
                    file_path,
                    param_type,
                    options,
                    data_flow_graph,
                    cost,
                    trace,
                );
            }
        }
    } else if let TAtomic::TClassTypeConstant {
        class_type,
        member_name,
        as_type,
    } = return_type_part
    {
        let mut atomic_return_type_parts = vec![];
        expand_atomic(
            class_type,
            codebase,
            interner,
            file_path,
            options,
            data_flow_graph,
            cost,
            &mut false,
            &mut atomic_return_type_parts,
            extra_data_flow_nodes,
            trace,
        );

        if !atomic_return_type_parts.is_empty() {
            **class_type = atomic_return_type_parts.remove(0);
        }

        // Collect class names to check - either a single class or all classes in an intersection
        // If class_type is `this` (StrId::THIS), try to resolve it first via static_class_type
        let classes_to_check: Vec<&StrId> = match class_type.as_ref() {
            TAtomic::TNamedObject(TNamedObject {
                name,
                is_this: true,
                ..
            }) if *name == StrId::THIS => {
                // When we have `this::TypeConstant`, resolve `this` to the static class type
                if let StaticClassType::Name(static_name) = &options.static_class_type {
                    vec![static_name]
                } else if let StaticClassType::Object(TAtomic::TNamedObject(TNamedObject {
                    name: static_name,
                    ..
                })) = &options.static_class_type
                {
                    vec![static_name]
                } else if let StaticClassType::Object(TAtomic::TObjectIntersection { types }) =
                    &options.static_class_type
                {
                    types
                        .iter()
                        .filter_map(|t| {
                            if let TAtomic::TNamedObject(TNamedObject { name, .. }) = t {
                                Some(name)
                            } else {
                                None
                            }
                        })
                        .collect()
                } else {
                    vec![name]
                }
            }
            TAtomic::TNamedObject(TNamedObject { name, .. }) => vec![name],
            TAtomic::TObjectIntersection { types } => types
                .iter()
                .filter_map(|t| {
                    if let TAtomic::TNamedObject(TNamedObject { name, .. }) = t {
                        Some(name)
                    } else {
                        None
                    }
                })
                .collect(),
            _ => {
                *skip_key = true;
                new_return_type_parts.push(TAtomic::TMixedWithFlags(true, false));
                return;
            }
        };

        // Track if we have is_this on any of the class types
        let is_this = match class_type.as_ref() {
            TAtomic::TNamedObject(TNamedObject { is_this, .. }) => *is_this,
            TAtomic::TObjectIntersection { types } => types.iter().any(|t| {
                if let TAtomic::TNamedObject(TNamedObject { is_this, .. }) = t {
                    *is_this
                } else {
                    false
                }
            }),
            _ => false,
        };

        // `this::T` written in an inherited signature should be resolved
        // against the concrete class being analyzed or called, since it may
        // override the type constant with a concrete type
        let mut classes_to_check = classes_to_check;

        if is_this {
            let static_name: Option<&StrId> = match &options.static_class_type {
                StaticClassType::Name(name) => Some(name),
                StaticClassType::Object(TAtomic::TNamedObject(TNamedObject { name, .. })) => {
                    Some(name)
                }
                _ => None,
            };

            if let Some(static_name) = static_name
                && !classes_to_check.contains(&static_name)
                && classes_to_check
                    .iter()
                    .any(|c| codebase.class_extends_or_implements(static_name, c))
            {
                // The concrete class declares or inherits every type constant
                // of the classes it extends, and its own is the narrower one:
                // theirs have nothing to add to it.
                if codebase
                    .classlike_infos
                    .get(static_name)
                    .is_some_and(|static_info| static_info.type_constants.contains_key(member_name))
                {
                    classes_to_check
                        .retain(|c| !codebase.class_extends_or_implements(static_name, c));
                }

                classes_to_check.insert(0, static_name);
            }
        }

        // Collect resolved type constants from all classes
        let mut resolved_types: Vec<TUnion> = Vec::new();
        let mut found_any = false;

        for check_class in &classes_to_check {
            if let Some(classlike_storage) = codebase.classlike_infos.get(*check_class)
                && let Some(type_const) = classlike_storage.type_constants.get(member_name)
            {
                found_any = true;
                match type_const {
                    ClassConstantType::Concrete(type_) => {
                        resolved_types.push(type_.clone());
                    }
                    ClassConstantType::Abstract(Some(type_)) => {
                        resolved_types.push(type_.clone());
                    }
                    ClassConstantType::Abstract(None) => {
                        // Abstract with no constraint - don't add anything specific
                    }
                }
            }
        }

        if !found_any {
            *skip_key = true;
            new_return_type_parts.push(TAtomic::TMixedWithFlags(true, false));
            return;
        }

        // Intersect all the resolved type constants
        let type_constant_result = if resolved_types.is_empty() {
            // All were abstract with no constraints
            None
        } else if resolved_types.len() == 1 {
            Some(resolved_types.remove(0))
        } else {
            // Intersect all resolved types
            let mut result = resolved_types.remove(0);
            for other_type in resolved_types {
                if let Some(intersected) =
                    intersect_union_types_simple(&result, &other_type, codebase)
                {
                    result = intersected;
                }
                // If intersection is empty/nothing, keep the last result
            }
            Some(result)
        };

        // Get the first class name for shape tracking
        let first_class_name = classes_to_check.first().copied();

        let mut is_this = is_this;

        if is_this {
            if let StaticClassType::Object(obj) = options.static_class_type {
                if let TAtomic::TNamedObject(TNamedObject {
                    name: new_this_name,
                    ..
                }) = obj
                {
                    // Check if new_this extends any of the classes in the intersection
                    let extends_any = classes_to_check.iter().any(|class_name| {
                        codebase.class_extends_or_implements(new_this_name, class_name)
                    });
                    if !extends_any {
                        is_this = false
                    }
                }
            } else {
                is_this = false;
            }
        }

        if let Some(mut resolved_type) = type_constant_result {
            if !is_this {
                // the constant's type takes this type's place
                trace.position = position;

                expand_union_traced(
                    codebase,
                    interner,
                    file_path,
                    &mut resolved_type,
                    options,
                    data_flow_graph,
                    cost,
                    trace,
                );

                *skip_key = true;
                new_return_type_parts.extend(resolved_type.types.into_iter().map(|mut v| {
                    if let TAtomic::TDict(TDict {
                        known_items: Some(_),
                        ref mut shape_name,
                        ..
                    }) = v
                        && !options.force_alias_expansion
                        && let Some(class_name) = first_class_name
                    {
                        *shape_name = Some((*class_name, Some(*member_name)));
                    };
                    v
                }));
            } else {
                // is_this is true - keep as abstract type constant
                expand_union_traced(
                    codebase,
                    interner,
                    file_path,
                    &mut resolved_type,
                    options,
                    data_flow_graph,
                    cost,
                    trace,
                );

                **as_type = resolved_type;
            }
        }
    } else if let TAtomic::TClosureAlias { id, .. } = &return_type_part {
        if let Some(value) = get_closure_from_id_traced(
            id,
            codebase,
            interner,
            file_path,
            data_flow_graph,
            cost,
            trace,
        ) {
            *skip_key = true;
            new_return_type_parts.push(value);
        }
    } else if let TAtomic::TObjectIntersection { types } = return_type_part {
        // Expand each type within the intersection
        for intersection_type in types.iter_mut() {
            let mut inner_skip_key = false;
            let mut inner_new_parts = Vec::new();
            expand_atomic(
                intersection_type,
                codebase,
                interner,
                file_path,
                options,
                data_flow_graph,
                cost,
                &mut inner_skip_key,
                &mut inner_new_parts,
                extra_data_flow_nodes,
                trace,
            );
            // If expand_atomic wants to replace the inner type, use the first replacement
            if inner_skip_key && !inner_new_parts.is_empty() {
                *intersection_type = inner_new_parts.remove(0);
            }
        }
    }
}

/// Conservative, read-only check of whether `expand_atomic` could change this
/// union. Mirrors the recursion in `expand_atomic` above — if an arm is added
/// there, this must be updated (the default arm returns true, so new variants
/// are safe but unoptimised). `cost` is incremented once per atomic visited,
/// matching the accounting `expand_atomic` performs for types it cannot change;
/// callers should only apply it when this returns false.
fn union_needs_expansion(union: &TUnion, options: &TypeExpansionOptions, cost: &mut u32) -> bool {
    union
        .types
        .iter()
        .any(|t| atomic_needs_expansion(t, options, cost))
}

fn atomic_needs_expansion(
    atomic: &TAtomic,
    options: &TypeExpansionOptions,
    cost: &mut u32,
) -> bool {
    *cost += 1;

    match atomic {
        TAtomic::TArraykey { .. }
        | TAtomic::TBool
        | TAtomic::TFalse
        | TAtomic::TFloat
        | TAtomic::TInt
        | TAtomic::TLiteralClassname { .. }
        | TAtomic::TLiteralClassPtr { .. }
        | TAtomic::TLiteralInt { .. }
        | TAtomic::TLiteralString { .. }
        | TAtomic::TMixed
        | TAtomic::TMixedFromLoopIsset
        | TAtomic::TMixedWithFlags(..)
        | TAtomic::TNothing
        | TAtomic::TNull
        | TAtomic::TNum
        | TAtomic::TObject
        | TAtomic::TReference { .. }
        | TAtomic::TScalar
        | TAtomic::TString
        | TAtomic::TStringWithFlags(..)
        | TAtomic::TTrue
        | TAtomic::TTypeVariable { .. } => false,
        TAtomic::TDict(TDict {
            known_items,
            params,
            shape_name,
            ..
        }) => {
            (options.force_alias_expansion && shape_name.is_some())
                || params.as_ref().is_some_and(|params| {
                    union_needs_expansion(&params.0, options, cost)
                        || union_needs_expansion(&params.1, options, cost)
                })
                || known_items.as_ref().is_some_and(|known_items| {
                    // conservative: class-constant keys may need resolving to
                    // their literal values (no codebase access here to check)
                    known_items.keys().any(|k| matches!(k, DictKey::Enum(..)))
                        || known_items
                            .values()
                            .any(|(_, t)| union_needs_expansion(t, options, cost))
                })
        }
        TAtomic::TVec(TVec {
            known_items,
            type_param,
            ..
        }) => {
            union_needs_expansion(type_param, options, cost)
                || known_items.as_ref().is_some_and(|known_items| {
                    known_items
                        .values()
                        .any(|(_, t)| union_needs_expansion(t, options, cost))
                })
        }
        TAtomic::TKeyset { type_param, .. } => union_needs_expansion(type_param, options, cost),
        TAtomic::TAwaitable { value } => union_needs_expansion(value, options, cost),
        TAtomic::TNamedObject(TNamedObject {
            name,
            type_params,
            is_this,
            ..
        }) => {
            *name == StrId::THIS
                || *is_this
                || type_params.as_ref().is_some_and(|type_params| {
                    type_params
                        .iter()
                        .any(|t| union_needs_expansion(t, options, cost))
                })
        }
        TAtomic::TClosure(closure) => {
            closure
                .return_type
                .as_ref()
                .is_some_and(|t| union_needs_expansion(t, options, cost))
                || closure.params.iter().any(|param| {
                    param
                        .signature_type
                        .as_ref()
                        .is_some_and(|t| union_needs_expansion(t, options, cost))
                })
        }
        TAtomic::TGenericParam(TGenericParam { as_type, .. }) => {
            options.where_constraints.is_some() || union_needs_expansion(as_type, options, cost)
        }
        TAtomic::TClassname { as_type, .. }
        | TAtomic::TTypename { as_type, .. }
        | TAtomic::TClassPtr { as_type } => atomic_needs_expansion(as_type, options, cost),
        TAtomic::TObjectIntersection { types } => types
            .iter()
            .any(|t| atomic_needs_expansion(t, options, cost)),
        // TTypeAlias, TEnum, TEnumLiteralCase, TMemberReference,
        // TClassTypeConstant, TClosureAlias, TGenericClassname/Typename/ClassPtr
        // and any future variants: assume expansion is needed.
        _ => true,
    }
}

/// Whether this is a reference to a type alias that stands for the alias's
/// definition: what expansion leaves of a recursive alias inside another type.
#[inline]
pub fn is_alias_reference(atomic: &TAtomic) -> bool {
    matches!(
        atomic,
        TAtomic::TTypeAlias {
            newtype: false,
            as_type: None,
            ..
        }
    )
}

/// What a reference to a recursive alias stands for, one level down: for
/// `case type Tree = vec<Tree> | int`, `Tree` gives `vec<Tree> | int`.
///
/// Nothing if the type is not such a reference.
pub fn unroll_alias_reference(
    codebase: &CodebaseInfo,
    file_path: &FilePath,
    atomic: &TAtomic,
) -> Option<TUnion> {
    let TAtomic::TTypeAlias {
        name,
        newtype: false,
        as_type: None,
        ..
    } = atomic
    else {
        return None;
    };

    let type_definition = codebase.type_definitions.get(name)?;

    if !can_expand_type_in_file(file_path, type_definition) {
        return None;
    }

    let mut unrolled = wrap_atomic(atomic.clone());

    expand_union(
        codebase,
        &None,
        file_path,
        &mut unrolled,
        &TypeExpansionOptions::default(),
        &mut DataFlowGraph::new(GraphKind::FunctionBody),
        &mut 0,
    );

    // still there: whoever asked would only ask again
    let is_same_alias = |unrolled_atomic: &TAtomic| matches!(unrolled_atomic, TAtomic::TTypeAlias { name: unrolled_name, .. } if unrolled_name == name);

    if unrolled.types.iter().any(is_same_alias) {
        return None;
    }

    Some(unrolled)
}

/// Unrolls the references to recursive aliases among a union's own types.
/// The type of an expression or a variable never keeps one: everything that
/// looks at a type expects to see what it is made of.
pub fn unroll_alias_references(
    codebase: &CodebaseInfo,
    file_path: &FilePath,
    union: &TUnion,
) -> Option<TUnion> {
    if !union.types.iter().any(is_alias_reference) {
        return None;
    }

    let mut types = Vec::with_capacity(union.types.len());
    let mut unrolled_any = false;

    for atomic in &union.types {
        if let Some(unrolled) = unroll_alias_reference(codebase, file_path, atomic) {
            unrolled_any = true;
            types.extend(unrolled.types);
        } else {
            types.push(atomic.clone());
        }
    }

    if !unrolled_any {
        return None;
    }

    let mut unrolled = union.clone();
    unrolled.types = if types.len() > 1 {
        type_combiner::combine(types, codebase, false)
    } else {
        types
    };

    Some(unrolled)
}

/// What two types are being unrolled for (see [`UnrollingGuard`])
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum UnrollingFor {
    Containment,
    Overlap,
    Intersection,
}

thread_local! {
    static UNROLLING: std::cell::RefCell<Vec<(UnrollingFor, Vec<TAtomic>, Vec<TAtomic>)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Relating two recursive types means unrolling them, and unrolling them
/// leads back to the question that was asked: is `A` contained by `B`, when
/// `A = vec<A> | int` and `B = vec<B> | int`? This remembers the questions
/// being answered. Meeting one again means nothing has contradicted it, and
/// the caller answers it the way that goes on being true (contained, can
/// overlap) rather than unrolling for ever. It is how HHVM decides subtyping
/// between recursive case types too.
pub struct UnrollingGuard(());

impl UnrollingGuard {
    /// Types whose arguments grow as they unroll never repeat a question
    const MAX_DEPTH: usize = 32;

    /// Nothing if this question is already being answered
    pub fn enter(purpose: UnrollingFor, left: &[TAtomic], right: &[TAtomic]) -> Option<Self> {
        UNROLLING.with_borrow_mut(|unrolling| {
            if unrolling.len() >= Self::MAX_DEPTH
                || unrolling.iter().any(|(unrolling_for, l, r)| {
                    *unrolling_for == purpose && l == left && r == right
                })
            {
                None
            } else {
                unrolling.push((purpose, left.to_vec(), right.to_vec()));
                Some(Self(()))
            }
        })
    }
}

impl Drop for UnrollingGuard {
    fn drop(&mut self) {
        UNROLLING.with_borrow_mut(|unrolling| {
            unrolling.pop();
        });
    }
}

pub fn can_expand_type_in_file(file_path: &FilePath, type_definition: &TypeDefinitionInfo) -> bool {
    if let Some(type_file_path) = &type_definition.newtype_file {
        file_path == type_file_path
    } else {
        true
    }
}

pub fn get_closure_from_id(
    id: &FunctionLikeIdentifier,
    codebase: &CodebaseInfo,
    interner: &Option<&Interner>,
    file_path: &FilePath,
    data_flow_graph: &mut DataFlowGraph,
    cost: &mut u32,
) -> Option<TAtomic> {
    get_closure_from_id_traced(
        id,
        codebase,
        interner,
        file_path,
        data_flow_graph,
        cost,
        &mut ExpansionTrace::default(),
    )
}

fn get_closure_from_id_traced(
    id: &FunctionLikeIdentifier,
    codebase: &CodebaseInfo,
    interner: &Option<&Interner>,
    file_path: &FilePath,
    data_flow_graph: &mut DataFlowGraph,
    cost: &mut u32,
    trace: &mut ExpansionTrace,
) -> Option<TAtomic> {
    match id {
        FunctionLikeIdentifier::Function(name) => {
            if let Some(functionlike_info) = codebase.functionlike_infos.get(&(*name, StrId::EMPTY))
            {
                return Some(get_expanded_closure(
                    functionlike_info,
                    codebase,
                    interner,
                    file_path,
                    data_flow_graph,
                    &TypeExpansionOptions::default(),
                    cost,
                    trace,
                ));
            }
        }
        FunctionLikeIdentifier::Method(classlike_name, method_name) => {
            let declaring_method_id =
                codebase.get_declaring_method_id(&MethodIdentifier(*classlike_name, *method_name));

            if let Some(functionlike_info) = codebase.get_method(&declaring_method_id) {
                return Some(get_expanded_closure(
                    functionlike_info,
                    codebase,
                    interner,
                    file_path,
                    data_flow_graph,
                    &TypeExpansionOptions {
                        self_class: Some(*classlike_name),
                        static_class_type: StaticClassType::Name(*classlike_name),
                        ..Default::default()
                    },
                    cost,
                    trace,
                ));
            }
        }
        _ => {
            panic!()
        }
    }
    None
}

fn get_expanded_closure(
    functionlike_info: &FunctionLikeInfo,
    codebase: &CodebaseInfo,
    interner: &Option<&Interner>,
    file_path: &FilePath,
    data_flow_graph: &mut DataFlowGraph,
    options: &TypeExpansionOptions,
    cost: &mut u32,
    trace: &mut ExpansionTrace,
) -> TAtomic {
    TAtomic::TClosure(Box::new(TClosure {
        params: functionlike_info
            .params
            .iter()
            .map(|param| FnParameter {
                signature_type: if let Some(t) = &param.signature_type {
                    let mut t = t.clone();
                    expand_union_traced(
                        codebase,
                        interner,
                        file_path,
                        &mut t,
                        options,
                        data_flow_graph,
                        cost,
                        trace,
                    );
                    Some(Box::new(t))
                } else {
                    None
                },
                is_inout: param.is_inout,
                is_variadic: param.is_variadic,
                is_optional: param.is_optional,
            })
            .collect(),
        return_type: if let Some(return_type) = &functionlike_info.return_type {
            let mut return_type = return_type.clone();
            expand_union_traced(
                codebase,
                interner,
                file_path,
                &mut return_type,
                options,
                data_flow_graph,
                cost,
                trace,
            );
            Some(return_type)
        } else {
            None
        },
        effects: functionlike_info.effects.to_u8(),
        closure_id: (
            functionlike_info.def_location.file_path,
            functionlike_info.def_location.start_offset,
        ),
    }))
}
