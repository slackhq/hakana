use std::sync::Arc;

use hakana_analyzer::config::Config;
use hakana_code_info::GenericParent;
use hakana_code_info::classlike_info::{ClassConstantType, ClassLikeInfo};
use hakana_code_info::codebase_info::symbols::SymbolKind;
use hakana_code_info::codebase_info::{CodebaseInfo, Symbols};
use hakana_code_info::functionlike_info::FunctionLikeInfo;
use hakana_code_info::member_visibility::MemberVisibility;
use hakana_code_info::property_info::PropertyKind;
use hakana_code_info::symbol_references::{ReferenceSource, SymbolReferences};
use hakana_code_info::t_atomic::{TAtomic, TGenericParam, TNamedObject, populate_atomic_type};
use hakana_code_info::t_union::{HasTypeNodes, TUnion, TypeNode, populate_union_type};
use hakana_str::{Interner, StrId};
use indexmap::IndexMap;
use rustc_hash::{FxHashMap, FxHashSet};

// as currently constructed this is not efficient memory-wise
pub fn populate_codebase(
    codebase: &mut CodebaseInfo,
    interner: &Interner,
    symbol_references: &mut SymbolReferences,
    safe_symbols: FxHashSet<StrId>,
    safe_symbol_members: FxHashSet<(StrId, StrId)>,
    config: &Config,
) {
    let new_classlike_names = codebase
        .classlike_infos
        .iter()
        .filter(|(name, storage)| {
            !storage.is_populated || (storage.user_defined && !safe_symbols.contains(name))
        })
        .map(|(k, _)| *k)
        .collect::<Vec<_>>();

    for k in &new_classlike_names {
        if let Some(classlike_info) = codebase.classlike_infos.get_mut(k) {
            classlike_info.is_populated = false;
            classlike_info.declaring_property_ids = FxHashMap::default();
            classlike_info.appearing_property_ids = FxHashMap::default();
            classlike_info.declaring_method_ids = FxHashMap::default();
            classlike_info.appearing_method_ids = FxHashMap::default();
        }
    }

    for k in &new_classlike_names {
        populate_classlike_storage(k, codebase, symbol_references, &safe_symbols);
    }

    // A required class may itself use the requiring trait. Resolve that
    // edge after composition so the trait sees members from every sibling.
    for name in &new_classlike_names {
        if let Some(host) = codebase.classlike_infos[name].required_class {
            let mut storage = codebase.classlike_infos.swap_remove(name).unwrap();
            populate_data_from_parent_classlike(
                &mut storage,
                codebase,
                &host,
                symbol_references,
                &safe_symbols,
            );
            codebase.classlike_infos.insert(*name, storage);
        }
    }

    for (name, v) in codebase.functionlike_infos.iter_mut() {
        populate_functionlike_storage(
            v,
            &codebase.symbols,
            &if name.1 == StrId::EMPTY || v.is_closure {
                ReferenceSource::Symbol(true, name.0)
            } else {
                ReferenceSource::ClasslikeMember(true, name.0, name.1)
            },
            symbol_references,
            v.user_defined && !safe_symbols.contains(&name.0),
            config,
        );
    }

    for (name, storage) in codebase.classlike_infos.iter_mut() {
        let userland_force_repopulation = storage.user_defined && !safe_symbols.contains(name);

        for (prop_name, v) in storage.properties.iter_mut() {
            populate_union_type(
                &mut v.type_,
                &codebase.symbols,
                &ReferenceSource::ClasslikeMember(true, *name, *prop_name),
                symbol_references,
                userland_force_repopulation,
            );
        }

        for (_, map) in storage.template_extended_params.iter_mut() {
            for (_, v) in map {
                if v.needs_population() || userland_force_repopulation {
                    populate_union_type(
                        Arc::make_mut(v),
                        &codebase.symbols,
                        &ReferenceSource::Symbol(true, *name),
                        symbol_references,
                        userland_force_repopulation,
                    );
                }
            }
        }

        for (_, map) in storage.template_types.iter_mut() {
            for (_, v) in map {
                if v.needs_population() || userland_force_repopulation {
                    populate_union_type(
                        Arc::make_mut(v),
                        &codebase.symbols,
                        &ReferenceSource::Symbol(true, *name),
                        symbol_references,
                        userland_force_repopulation,
                    );
                }
            }
        }

        for (constant_name, constant) in storage.constants.iter_mut() {
            if let Some(provided_type) = constant.provided_type.as_mut() {
                populate_union_type(
                    provided_type,
                    &codebase.symbols,
                    &ReferenceSource::ClasslikeMember(true, *name, *constant_name),
                    symbol_references,
                    userland_force_repopulation,
                );
            }

            if let Some(inferred_type) = constant.inferred_type.as_mut() {
                populate_atomic_type(
                    inferred_type,
                    &codebase.symbols,
                    &ReferenceSource::ClasslikeMember(true, *name, *constant_name),
                    symbol_references,
                    userland_force_repopulation,
                );
            }
        }

        for (constant_name, type_constant_info) in storage.type_constants.iter_mut() {
            match type_constant_info {
                ClassConstantType::Concrete(type_) | ClassConstantType::Abstract(Some(type_)) => {
                    populate_union_type(
                        type_,
                        &codebase.symbols,
                        &ReferenceSource::ClasslikeMember(true, *name, *constant_name),
                        symbol_references,
                        userland_force_repopulation,
                    );
                }
                _ => {}
            }
        }

        if let Some(ref mut enum_type) = storage.enum_underlying_type {
            populate_atomic_type(
                enum_type,
                &codebase.symbols,
                &ReferenceSource::Symbol(true, *name),
                symbol_references,
                userland_force_repopulation,
            );
        }

        if let Some(ref mut enum_constraint) = storage.enum_as_type {
            populate_atomic_type(
                enum_constraint,
                &codebase.symbols,
                &ReferenceSource::Symbol(true, *name),
                symbol_references,
                userland_force_repopulation,
            );
        }
    }

    for (name, type_alias) in codebase.type_definitions.iter_mut() {
        // Expansions remembered by an earlier analysis were derived from the
        // codebase as it was then.
        type_alias.expansions = Default::default();

        for attribute_info in &type_alias.attributes {
            symbol_references.add_symbol_reference_to_symbol(*name, attribute_info.name, true);
        }

        populate_union_type(
            &mut type_alias.actual_type,
            &codebase.symbols,
            &ReferenceSource::Symbol(true, *name),
            symbol_references,
            type_alias.user_defined,
        );

        if let Some(ref mut as_type) = type_alias.as_type {
            populate_union_type(
                as_type,
                &codebase.symbols,
                &ReferenceSource::Symbol(true, *name),
                symbol_references,
                type_alias.user_defined,
            );
        }
    }

    mark_recursive_type_aliases(codebase);

    for (name, constant) in codebase.constant_infos.iter_mut() {
        if let Some(provided_type) = constant.provided_type.as_mut() {
            populate_union_type(
                provided_type,
                &codebase.symbols,
                &ReferenceSource::Symbol(true, *name),
                symbol_references,
                !safe_symbols.contains(name),
            );
        }

        if let Some(inferred_type) = constant.inferred_type.as_mut() {
            populate_atomic_type(
                inferred_type,
                &codebase.symbols,
                &ReferenceSource::Symbol(true, *name),
                symbol_references,
                !safe_symbols.contains(name),
            );
        }
    }

    let mut direct_classlike_descendants = FxHashMap::default();

    let mut all_classlike_descendants = FxHashMap::default();

    for (classlike_name, classlike_storage) in &codebase.classlike_infos {
        for parent_interface in &classlike_storage.all_parent_interfaces {
            all_classlike_descendants
                .entry(*parent_interface)
                .or_insert_with(FxHashSet::default)
                .insert(*classlike_name);
        }

        for parent_interface in &classlike_storage.direct_parent_interfaces {
            direct_classlike_descendants
                .entry(*parent_interface)
                .or_insert_with(FxHashSet::default)
                .insert(*classlike_name);
        }

        for parent_class in &classlike_storage.all_parent_classes {
            all_classlike_descendants
                .entry(*parent_class)
                .or_insert_with(FxHashSet::default)
                .insert(*classlike_name);
        }

        for used_trait in &classlike_storage.used_traits {
            all_classlike_descendants
                .entry(*used_trait)
                .or_default()
                .insert(*classlike_name);
        }

        if let Some(parent_class) = classlike_storage.direct_parent_class {
            direct_classlike_descendants
                .entry(parent_class)
                .or_insert_with(FxHashSet::default)
                .insert(*classlike_name);
        }
    }

    all_classlike_descendants.retain(|k, _| !interner.lookup(k).starts_with("HH\\"));
    direct_classlike_descendants.retain(|k, _| !interner.lookup(k).starts_with("HH\\"));

    codebase.all_classlike_descendants = all_classlike_descendants;
    codebase.direct_classlike_descendants = direct_classlike_descendants;
    codebase.safe_symbols = safe_symbols;
    codebase.safe_symbol_members = safe_symbol_members;
}

fn populate_functionlike_storage(
    storage: &mut FunctionLikeInfo,
    codebase_symbols: &Symbols,
    reference_source: &ReferenceSource,
    symbol_references: &mut SymbolReferences,
    force_type_population: bool,
    config: &Config,
) {
    if storage.is_populated && !force_type_population {
        return;
    }

    storage.is_populated = true;

    if !storage.user_defined
        && !storage.is_closure
        && let ReferenceSource::Symbol(true, function_id) = reference_source
        && let Some(banned_message) = config.banned_builtin_functions.get(function_id)
    {
        storage.banned_function_message = Some(*banned_message);
    }

    for attribute_info in &storage.attributes {
        match reference_source {
            ReferenceSource::Symbol(_, a) => {
                symbol_references.add_symbol_reference_to_symbol(*a, attribute_info.name, true)
            }
            ReferenceSource::ClasslikeMember(_, a, b) => symbol_references
                .add_class_member_reference_to_symbol((*a, *b), attribute_info.name, true),
        }
    }

    if let Some(ref mut return_type) = storage.return_type {
        populate_union_type(
            return_type,
            codebase_symbols,
            reference_source,
            symbol_references,
            force_type_population,
        );
    }

    for param in storage.params.iter_mut() {
        if let Some(ref mut param_type) = param.signature_type {
            populate_union_type(
                param_type,
                codebase_symbols,
                reference_source,
                symbol_references,
                force_type_population,
            );
        }

        for attribute_info in &param.attributes {
            match reference_source {
                ReferenceSource::Symbol(in_signature, a) => symbol_references
                    .add_symbol_reference_to_symbol(*a, attribute_info.name, *in_signature),
                ReferenceSource::ClasslikeMember(in_signature, a, b) => symbol_references
                    .add_class_member_reference_to_symbol(
                        (*a, *b),
                        attribute_info.name,
                        *in_signature,
                    ),
            }
        }
    }

    for (_, type_param_map) in storage.template_types.iter_mut() {
        for (_, v) in type_param_map {
            if force_type_population || v.needs_population() {
                populate_union_type(
                    Arc::make_mut(v),
                    codebase_symbols,
                    reference_source,
                    symbol_references,
                    force_type_population,
                );
            }
        }
    }

    if let Some(ref mut type_resolution_context) = storage.type_resolution_context
        && !type_resolution_context.template_type_map.is_empty()
    {
        let type_resolution_context = Arc::make_mut(type_resolution_context);
        for (_, type_param_map) in type_resolution_context.template_type_map.iter_mut() {
            for (_, v) in type_param_map {
                if force_type_population || v.needs_population() {
                    populate_union_type(
                        Arc::make_mut(v),
                        codebase_symbols,
                        reference_source,
                        symbol_references,
                        force_type_population,
                    );
                }
            }
        }
    }

    for (_, where_type) in storage.where_constraints.iter_mut() {
        populate_union_type(
            where_type,
            codebase_symbols,
            reference_source,
            symbol_references,
            force_type_population,
        );
    }
}

fn populate_classlike_storage(
    classlike_name: &StrId,
    codebase: &mut CodebaseInfo,
    symbol_references: &mut SymbolReferences,
    safe_symbols: &FxHashSet<StrId>,
) {
    let mut storage = match codebase.classlike_infos.swap_remove(classlike_name) {
        Some(storage) => storage,
        _ => return,
    };

    if storage.is_populated {
        codebase.classlike_infos.insert(*classlike_name, storage);
        return;
    }

    for attribute_info in &storage.attributes {
        symbol_references.add_symbol_reference_to_symbol(storage.name, attribute_info.name, true);
    }

    for (property_name, property_info) in &storage.properties {
        for attribute in &property_info.attributes {
            symbol_references.add_class_member_reference_to_symbol(
                (storage.name, *property_name),
                *attribute,
                true,
            );
        }
    }

    for property_id in storage.properties.keys() {
        storage
            .declaring_property_ids
            .insert(*property_id, *classlike_name);
        storage
            .appearing_property_ids
            .insert(*property_id, *classlike_name);
    }

    for method_name in &storage.methods {
        storage
            .declaring_method_ids
            .insert(*method_name, *classlike_name);
        storage
            .appearing_method_ids
            .insert(*method_name, *classlike_name);
    }

    for (_, param_types) in storage.template_extended_offsets.iter_mut() {
        for param_type in param_types {
            populate_union_type(
                Arc::make_mut(param_type),
                &codebase.symbols,
                &ReferenceSource::Symbol(true, *classlike_name),
                symbol_references,
                !safe_symbols.contains(classlike_name),
            );
        }
    }

    if matches!(storage.kind, SymbolKind::Trait) {
        for trait_name in &storage.used_traits.clone() {
            populate_data_from_trait(
                &mut storage,
                codebase,
                trait_name,
                symbol_references,
                safe_symbols,
            );
        }
    } else if let Some(parent_classname) = &storage.direct_parent_class.clone() {
        populate_data_from_parent_classlike(
            &mut storage,
            codebase,
            parent_classname,
            symbol_references,
            safe_symbols,
        );
    }

    for direct_enum_extends in &storage.enum_class_extends.clone() {
        populate_data_from_included_enum(
            &mut storage,
            codebase,
            direct_enum_extends,
            symbol_references,
            safe_symbols,
        );
    }

    for xhp_attribute_use in &storage.xhp_attribute_uses.clone() {
        populate_xhp_attributes_from_attribute_use(
            &mut storage,
            codebase,
            xhp_attribute_use,
            symbol_references,
            safe_symbols,
        );
    }

    for direct_parent_interface in &storage.direct_parent_interfaces.clone() {
        populate_interface_data_from_parent_interface(
            &mut storage,
            codebase,
            direct_parent_interface,
            symbol_references,
            safe_symbols,
        );
    }

    // todo add file references for cache invalidation

    if storage.immutable {
        for (_, property_storage) in storage.properties.iter_mut() {
            if !property_storage.is_static {
                property_storage.soft_readonly = true;
            }
        }
    }

    if storage.specialize_instance {
        for method_name in &storage.methods {
            let functionlike_storage = codebase
                .functionlike_infos
                .get_mut(&(storage.name, *method_name))
                .unwrap();
            if let Some(method_storage) = &functionlike_storage.method_info
                && !method_storage.is_static
            {
                functionlike_storage.specialize_call = true;
            }
        }
    }

    storage.is_populated = true;

    // Exact class requirements are populated after all hosts compose their traits.
    if matches!(storage.kind, SymbolKind::Trait) {
        if let Some(parent_classname) = storage.direct_parent_class
            && Some(parent_classname) != storage.required_class
        {
            codebase
                .classlike_infos
                .insert(*classlike_name, storage.clone());

            populate_data_from_parent_classlike(
                &mut storage,
                codebase,
                &parent_classname,
                symbol_references,
                safe_symbols,
            );
        }
    } else if !storage.used_traits.is_empty() {
        codebase
            .classlike_infos
            .insert(*classlike_name, storage.clone());

        for trait_name in &storage.used_traits.clone() {
            populate_data_from_trait(
                &mut storage,
                codebase,
                trait_name,
                symbol_references,
                safe_symbols,
            );
        }
    }

    storage.all_parent_interfaces.shrink_to_fit();
    storage.all_parent_classes.shrink_to_fit();
    storage.direct_parent_interfaces.shrink_to_fit();
    storage.appearing_method_ids.shrink_to_fit();
    storage.declaring_method_ids.shrink_to_fit();
    storage.appearing_property_ids.shrink_to_fit();
    storage.declaring_property_ids.shrink_to_fit();
    storage.methods.shrink_to_fit();

    codebase.classlike_infos.insert(*classlike_name, storage);
}

fn populate_interface_data_from_parent_or_implemented_interface(
    storage: &mut ClassLikeInfo,
    interface_storage: &ClassLikeInfo,
) {
    for (k, v) in &interface_storage.constants {
        if !storage.constants.contains_key(k) {
            storage.constants.insert(*k, v.clone());
        }
    }

    storage
        .invalid_dependencies
        .extend(interface_storage.invalid_dependencies.clone());

    extend_template_params(storage, interface_storage);

    // todo update dependent classlikes
}

fn populate_interface_data_from_parent_interface(
    storage: &mut ClassLikeInfo,
    codebase: &mut CodebaseInfo,
    parent_storage_interface: &StrId,
    symbol_references: &mut SymbolReferences,
    safe_symbols: &FxHashSet<StrId>,
) {
    populate_classlike_storage(
        parent_storage_interface,
        codebase,
        symbol_references,
        safe_symbols,
    );

    symbol_references.add_symbol_reference_to_symbol(storage.name, *parent_storage_interface, true);

    let parent_interface_storage = if let Some(parent_interface_storage) =
        codebase.classlike_infos.get(parent_storage_interface)
    {
        parent_interface_storage
    } else {
        storage.invalid_dependencies.push(*parent_storage_interface);
        return;
    };

    populate_interface_data_from_parent_or_implemented_interface(storage, parent_interface_storage);

    inherit_methods_from_parent(codebase, storage, parent_interface_storage);

    storage
        .all_parent_interfaces
        .extend(parent_interface_storage.all_parent_interfaces.clone());

    // interfaces inherit `require extends` classes from parent interfaces —
    // these are stored in all_parent_classes (see handle_reqs in the scanner)
    storage
        .all_parent_classes
        .extend(parent_interface_storage.all_parent_classes.clone());
}

fn populate_data_from_parent_classlike(
    storage: &mut ClassLikeInfo,
    codebase: &mut CodebaseInfo,
    parent_storage_class: &StrId,
    symbol_references: &mut SymbolReferences,
    safe_symbols: &FxHashSet<StrId>,
) {
    populate_classlike_storage(
        parent_storage_class,
        codebase,
        symbol_references,
        safe_symbols,
    );

    symbol_references.add_symbol_reference_to_symbol(storage.name, *parent_storage_class, true);

    let parent_storage = codebase.classlike_infos.get(parent_storage_class);

    let parent_storage = if let Some(parent_storage) = parent_storage {
        parent_storage
    } else {
        storage.invalid_dependencies.push(*parent_storage_class);
        return;
    };

    storage
        .all_parent_classes
        .extend(parent_storage.all_parent_classes.clone());

    extend_template_params(storage, parent_storage);

    inherit_methods_from_parent(codebase, storage, parent_storage);
    inherit_properties_from_parent(storage, parent_storage);

    storage
        .all_parent_interfaces
        .extend(parent_storage.all_parent_interfaces.clone());
    storage
        .invalid_dependencies
        .extend(parent_storage.invalid_dependencies.clone());

    if parent_storage.has_visitor_issues {
        storage.has_visitor_issues = true;
    }

    if matches!(storage.kind, SymbolKind::Trait) {
        storage
            .used_traits
            .extend(parent_storage.used_traits.clone());
    }

    storage
        .inherited_traits
        .extend(parent_storage.used_traits.clone());
    storage
        .inherited_traits
        .extend(parent_storage.inherited_traits.clone());

    for (k, v) in &parent_storage.constants {
        if !storage.constants.contains_key(k) {
            storage.constants.insert(*k, v.clone());
        }
    }

    // Don't inherit type constants for traits from their required_classlikes.
    // The actual class using the trait will inherit type constants from its own parent,
    // which may override the abstract type constant with a concrete one.
    let is_trait_with_required_parent = matches!(storage.kind, SymbolKind::Trait)
        && storage.required_classlikes.contains(parent_storage_class);

    if !is_trait_with_required_parent {
        for (name, type_info) in &parent_storage.type_constants {
            if !storage.type_constants.contains_key(name) {
                storage.type_constants.insert(*name, type_info.clone());
            }
        }
    }

    if parent_storage.preserve_constructor_signature {
        storage.preserve_constructor_signature = true;
    }

    // todo update parent storage dependent classlikes maybe?
}

/// `attribute :other:element;` makes every attribute of that class, including those it
/// inherits or itself imports, an attribute of this class. Attributes this class declares
/// itself, or inherits from its parents, take precedence.
fn populate_xhp_attributes_from_attribute_use(
    storage: &mut ClassLikeInfo,
    codebase: &mut CodebaseInfo,
    used_class: &StrId,
    symbol_references: &mut SymbolReferences,
    safe_symbols: &FxHashSet<StrId>,
) {
    populate_classlike_storage(used_class, codebase, symbol_references, safe_symbols);
    symbol_references.add_symbol_reference_to_symbol(storage.name, *used_class, true);

    let Some(used_storage) = codebase.classlike_infos.get(used_class) else {
        storage.invalid_dependencies.push(*used_class);
        return;
    };

    for (property_name, declaring_classlike) in &used_storage.declaring_property_ids {
        if storage.declaring_property_ids.contains_key(property_name) {
            continue;
        }

        let is_xhp_attribute = codebase
            .classlike_infos
            .get(declaring_classlike)
            .and_then(|declaring_storage| declaring_storage.properties.get(property_name))
            .is_some_and(|property| matches!(property.kind, PropertyKind::XhpAttribute { .. }));

        if !is_xhp_attribute {
            continue;
        }

        storage
            .declaring_property_ids
            .insert(*property_name, *declaring_classlike);
        storage
            .appearing_property_ids
            .entry(*property_name)
            .or_insert(*declaring_classlike);
        storage
            .inheritable_property_ids
            .entry(*property_name)
            .or_insert(*declaring_classlike);
    }

    storage
        .invalid_dependencies
        .extend(used_storage.invalid_dependencies.clone());
}

fn populate_data_from_included_enum(
    storage: &mut ClassLikeInfo,
    codebase: &mut CodebaseInfo,
    included_enum: &StrId,
    symbol_references: &mut SymbolReferences,
    safe_symbols: &FxHashSet<StrId>,
) {
    populate_classlike_storage(included_enum, codebase, symbol_references, safe_symbols);
    symbol_references.add_symbol_reference_to_symbol(storage.name, *included_enum, true);

    let Some(included_storage) = codebase.classlike_infos.get(included_enum) else {
        storage.invalid_dependencies.push(*included_enum);
        return;
    };

    // Enum inclusion imports constants, not the included enum's inheritance.
    // In particular, keep BuiltinEnum<ThisEnum> for getValues/assert/coerce.
    for (name, constant) in &included_storage.constants {
        storage
            .constants
            .entry(*name)
            .or_insert_with(|| constant.clone());
    }
    for (name, type_constant) in &included_storage.type_constants {
        storage
            .type_constants
            .entry(*name)
            .or_insert_with(|| type_constant.clone());
    }
    storage
        .invalid_dependencies
        .extend(included_storage.invalid_dependencies.clone());
    storage.has_visitor_issues |= included_storage.has_visitor_issues;
}

fn populate_data_from_trait(
    storage: &mut ClassLikeInfo,
    codebase: &mut CodebaseInfo,
    trait_name: &StrId,
    symbol_references: &mut SymbolReferences,
    safe_symbols: &FxHashSet<StrId>,
) {
    populate_classlike_storage(trait_name, codebase, symbol_references, safe_symbols);

    symbol_references.add_symbol_reference_to_symbol(storage.name, *trait_name, true);

    let trait_storage = codebase.classlike_infos.get(trait_name);

    let trait_storage = if let Some(trait_storage) = trait_storage {
        trait_storage
    } else {
        storage.invalid_dependencies.push(*trait_name);
        return;
    };

    for (k, v) in &trait_storage.constants {
        if !storage.constants.contains_key(k) {
            storage.constants.insert(*k, v.clone());
        }
    }

    storage
        .all_parent_interfaces
        .extend(trait_storage.direct_parent_interfaces.clone());

    // Also inherit all_parent_interfaces from the trait (includes require implements interfaces)
    storage
        .all_parent_interfaces
        .extend(trait_storage.all_parent_interfaces.clone());

    // Inherit required_classlikes from used traits
    // This ensures that when trait A uses trait B which has "require implements I",
    // trait A also gets access to methods from interface I
    for required in &trait_storage.required_classlikes {
        if !storage.required_classlikes.contains(required) {
            storage.required_classlikes.push(*required);
            // Also add to direct_parent_interfaces so methods are inherited
            // Only do this for required_classlikes (not regular interface implements)
            // to avoid template parameter issues
            if !storage.direct_parent_interfaces.contains(required) {
                storage.direct_parent_interfaces.push(*required);
            }
        }
    }

    for (name, type_info) in &trait_storage.type_constants {
        if let Some(ClassConstantType::Concrete(_)) = storage.type_constants.get(name) {
            // do nothing
        } else {
            storage.type_constants.insert(*name, type_info.clone());
        }
    }

    extend_template_params(storage, trait_storage);

    inherit_methods_from_parent(codebase, storage, trait_storage);
    inherit_properties_from_parent(storage, trait_storage);
}

#[allow(clippy::needless_borrow)]
fn inherit_methods_from_parent(
    codebase: &CodebaseInfo,
    storage: &mut ClassLikeInfo,
    parent_storage: &ClassLikeInfo,
) {
    let classlike_name = &storage.name;

    for (method_name, appearing_classlike) in &parent_storage.appearing_method_ids {
        // Avoid inserting own trait methods when resolving a trait with a `require class` or `require extends` constraint,
        // e.g. trait T1 require extends C -> C use T1
        if appearing_classlike == classlike_name {
            continue;
        }
        if storage.appearing_method_ids.contains_key(method_name) {
            continue;
        }

        let is_trait = matches!(storage.kind, SymbolKind::Trait);

        storage.appearing_method_ids.insert(
            *method_name,
            if is_trait {
                *classlike_name
            } else {
                *appearing_classlike
            },
        );
    }

    for (method_name, declaring_class) in &parent_storage.inheritable_method_ids {
        // Avoid inserting own trait methods when resolving a trait with a `require class` or `require extends` constraint,
        // e.g. trait T1 require extends C -> C use T1
        if declaring_class == classlike_name {
            continue;
        }

        if *method_name != StrId::EMPTY || parent_storage.preserve_constructor_signature {
            storage
                .overridden_method_ids
                .entry(*method_name)
                .or_default()
                .insert(*declaring_class);

            if let Some(map) = storage.overridden_method_ids.get_mut(method_name) {
                map.extend(
                    parent_storage
                        .overridden_method_ids
                        .get(method_name)
                        .cloned()
                        .unwrap_or(FxHashSet::default()),
                );
            }
        }

        // A trait method may override an existing method inherited from a parent class
        // (but thankfully not from an earlier trait as that's a type error)
        if let Some(existing_declaring_class) = storage.declaring_method_ids.get(method_name) {
            // the class's (or outer trait's) own methods always win over
            // methods brought in by used traits
            if existing_declaring_class == classlike_name {
                continue;
            }

            // For interfaces and traits, members declared by a class are
            // synthesized from `require extends`. Hack's OverridePrecedence
            // lets a real (non-synthesized) declaration from the interface
            // hierarchy beat a synthesized abstract one.
            if matches!(storage.kind, SymbolKind::Interface | SymbolKind::Trait)
                && matches!(parent_storage.kind, SymbolKind::Interface)
                && codebase
                    .classlike_infos
                    .get(existing_declaring_class)
                    .is_some_and(|s| matches!(s.kind, SymbolKind::Class))
                && codebase
                    .functionlike_infos
                    .get(&(*existing_declaring_class, *method_name))
                    .is_some_and(|f| {
                        f.method_info
                            .as_ref()
                            .is_some_and(|method_info| method_info.is_abstract)
                    })
            {
                // fall through to overwrite the synthesized entry
            } else if !matches!(parent_storage.kind, SymbolKind::Trait)
                || codebase
                    .classlike_infos
                    .get(declaring_class)
                    .map(|declaring_classlike_storage| {
                        !matches!(declaring_classlike_storage.kind, SymbolKind::Trait)
                    })
                    .unwrap_or(true)
            {
                continue;
            }
        }

        storage
            .declaring_method_ids
            .insert(*method_name, *declaring_class);

        // traits can pass down methods from other traits,
        // but not from their require extends/implements parents
        if !matches!(storage.kind, SymbolKind::Trait)
            || !storage.required_classlikes.contains(&parent_storage.name)
        {
            storage
                .inheritable_method_ids
                .insert(*method_name, *declaring_class);
        }
    }
}

fn inherit_properties_from_parent(storage: &mut ClassLikeInfo, parent_storage: &ClassLikeInfo) {
    let classlike_name = &storage.name;

    // A trait with an exact host can access that host's private properties.
    let include_private = matches!(parent_storage.kind, SymbolKind::Trait)
        || storage.required_class == Some(parent_storage.name);

    // register where they appear (can never be in a trait)
    for (property_name, appearing_classlike) in &parent_storage.appearing_property_ids {
        if classlike_name == appearing_classlike {
            continue;
        }

        if storage.appearing_property_ids.contains_key(property_name) {
            continue;
        }

        if !include_private
            && let Some(parent_property_storage) = parent_storage.properties.get(property_name)
            && matches!(
                parent_property_storage.visibility,
                MemberVisibility::Private
            )
        {
            continue;
        }

        let is_trait = matches!(storage.kind, SymbolKind::Trait);

        storage.appearing_property_ids.insert(
            *property_name,
            if is_trait {
                *classlike_name
            } else {
                *appearing_classlike
            },
        );
    }

    // register where they're declared
    for (property_name, declaring_classlike) in &parent_storage.declaring_property_ids {
        if classlike_name == declaring_classlike {
            continue;
        }
        if storage.declaring_property_ids.contains_key(property_name) {
            continue;
        }

        if !include_private
            && let Some(parent_property_storage) = parent_storage.properties.get(property_name)
            && matches!(
                parent_property_storage.visibility,
                MemberVisibility::Private
            )
        {
            continue;
        }

        storage
            .declaring_property_ids
            .insert(*property_name, *declaring_classlike);
    }

    // register inheritance
    for (property_name, inheritable_classlike) in &parent_storage.inheritable_property_ids {
        if !matches!(parent_storage.kind, SymbolKind::Trait) {
            if let Some(parent_property_storage) = parent_storage.properties.get(property_name)
                && matches!(
                    parent_property_storage.visibility,
                    MemberVisibility::Private
                )
            {
                continue;
            }

            storage
                .overridden_property_ids
                .entry(*property_name)
                .or_default()
                .push(*inheritable_classlike);
        }

        storage
            .inheritable_property_ids
            .insert(*property_name, *inheritable_classlike);
    }
}

fn extend_template_params(storage: &mut ClassLikeInfo, parent_storage: &ClassLikeInfo) {
    if !parent_storage.template_types.is_empty() {
        // Only initialize if not already populated from a more specific source
        // (e.g., from a subclass that already resolved the type params through traits)
        storage
            .template_extended_params
            .entry(parent_storage.name)
            .or_default();

        if let Some(parent_offsets) = storage.template_extended_offsets.get(&parent_storage.name) {
            for (i, extended_type) in parent_offsets.iter().enumerate() {
                let parent_template_type_names = parent_storage
                    .template_types
                    .iter()
                    .map(|(k, _)| k)
                    .collect::<Vec<_>>();

                let mapped_name = parent_template_type_names.get(i).cloned();

                if let Some(mapped_name) = mapped_name {
                    let param_map = storage
                        .template_extended_params
                        .get_mut(&parent_storage.name)
                        .unwrap();
                    param_map.insert(*mapped_name, extended_type.clone());
                }
            }

            for (t_storage_class, type_map) in &parent_storage.template_extended_params {
                let existing = storage.template_extended_params.clone();
                for (i, type_) in type_map {
                    storage
                        .template_extended_params
                        .entry(*t_storage_class)
                        .or_default()
                        .insert(*i, extend_type(type_, &existing));
                }
            }
        } else {
            // Extend with parent's extended params, but don't overwrite existing entries
            for (key, value) in &parent_storage.template_extended_params {
                if !storage.template_extended_params.contains_key(key) {
                    storage.template_extended_params.insert(*key, value.clone());
                }
            }
        }
    } else {
        storage
            .template_extended_params
            .extend(parent_storage.template_extended_params.clone());
    }
}

fn extend_type(
    type_: &Arc<TUnion>,
    template_extended_params: &FxHashMap<StrId, IndexMap<StrId, Arc<TUnion>>>,
) -> Arc<TUnion> {
    if !type_.has_template_types() {
        return type_.clone();
    }

    Arc::new(extend_type_inner(type_, template_extended_params))
}

// substitutes ancestor template params recursively — like Hack's
// Decl_instantiate, nested occurrences (e.g. the T in Result<BaseLookupResult<T>>)
// are replaced too
fn extend_type_inner(
    type_: &TUnion,
    template_extended_params: &FxHashMap<StrId, IndexMap<StrId, Arc<TUnion>>>,
) -> TUnion {
    let mut extended_types = Vec::new();

    let mut cloned = type_.types.clone();

    while let Some(mut atomic_type) = cloned.pop() {
        if let TAtomic::TGenericParam(TGenericParam {
            defining_entity: GenericParent::ClassLike(defining_entity),
            param_name,
            ..
        }) = &atomic_type
            && let Some(ex) = template_extended_params.get(defining_entity)
            && let Some(referenced_type) = ex.get(param_name)
        {
            extended_types.extend(referenced_type.types.clone());
            continue;
        }

        match &mut atomic_type {
            TAtomic::TNamedObject(hakana_code_info::t_atomic::TNamedObject {
                type_params: Some(type_params),
                ..
            }) => {
                for type_param in type_params {
                    if type_param.has_template_types() {
                        *type_param = extend_type_inner(type_param, template_extended_params);
                    }
                }
            }
            TAtomic::TTypeAlias {
                type_params: Some(type_params),
                ..
            } => {
                for type_param in type_params {
                    if type_param.has_template_types() {
                        *type_param = extend_type_inner(type_param, template_extended_params);
                    }
                }
            }
            TAtomic::TVec(vec) => {
                if vec.type_param.has_template_types() {
                    *vec.type_param = extend_type_inner(&vec.type_param, template_extended_params);
                }
                if let Some(known_items) = &mut vec.known_items {
                    for (_, item_type) in known_items.values_mut() {
                        if item_type.has_template_types() {
                            *item_type = extend_type_inner(item_type, template_extended_params);
                        }
                    }
                }
            }
            TAtomic::TDict(dict) => {
                if let Some(params) = &mut dict.params {
                    if params.0.has_template_types() {
                        *params.0 = extend_type_inner(&params.0, template_extended_params);
                    }
                    if params.1.has_template_types() {
                        *params.1 = extend_type_inner(&params.1, template_extended_params);
                    }
                }
                if let Some(known_items) = &mut dict.known_items {
                    for (_, item_type) in Arc::make_mut(known_items).values_mut() {
                        if item_type.has_template_types() {
                            *item_type =
                                Arc::new(extend_type_inner(item_type, template_extended_params));
                        }
                    }
                }
            }
            TAtomic::TKeyset { type_param, .. } => {
                if type_param.has_template_types() {
                    **type_param = extend_type_inner(type_param, template_extended_params);
                }
            }
            TAtomic::TAwaitable { value } => {
                if value.has_template_types() {
                    **value = extend_type_inner(value, template_extended_params);
                }
            }
            _ => {}
        }

        extended_types.push(atomic_type);
    }

    TUnion::new(extended_types)
}

/// Finds the type aliases whose definitions refer back to themselves
/// (`case type Tree = vec<Tree> | int`), directly or through other aliases
/// and type constants. Type expansion has to know them: it would never finish
/// expanding one.
fn mark_recursive_type_aliases(codebase: &mut CodebaseInfo) {
    // Few aliases mention another alias at all, so most never reach the graph
    let mut referenced_aliases: FxHashMap<StrId, Vec<StrId>> = FxHashMap::default();

    for (name, type_alias) in &codebase.type_definitions {
        let mut references = vec![];
        let mut seen_type_constants = FxHashSet::default();

        collect_alias_references(
            &type_alias.actual_type,
            codebase,
            &mut references,
            &mut seen_type_constants,
        );

        if !references.is_empty() {
            referenced_aliases.insert(*name, references);
        }
    }

    let mut recursive_aliases = FxHashSet::default();

    // Tarjan's strongly connected components, without recursion: an alias is
    // recursive if its component has another member, or if it names itself.
    let mut next_index = 0usize;
    let mut indexes: FxHashMap<StrId, (usize, usize)> = FxHashMap::default();
    let mut component_stack: Vec<StrId> = vec![];
    let mut on_component_stack: FxHashSet<StrId> = FxHashSet::default();

    for root in referenced_aliases.keys() {
        if indexes.contains_key(root) {
            continue;
        }

        let mut work: Vec<(StrId, usize)> = vec![(*root, 0)];

        while let Some((alias, next_reference)) = work.pop() {
            if next_reference == 0 {
                indexes.insert(alias, (next_index, next_index));
                next_index += 1;
                component_stack.push(alias);
                on_component_stack.insert(alias);
            }

            let references = referenced_aliases
                .get(&alias)
                .map(|references| references.as_slice())
                .unwrap_or_default();

            if let Some(reference) = references.get(next_reference) {
                work.push((alias, next_reference + 1));

                if let Some((reference_index, _)) = indexes.get(reference).copied() {
                    if on_component_stack.contains(reference) {
                        let entry = indexes.get_mut(&alias).unwrap();
                        entry.1 = entry.1.min(reference_index);
                    }
                } else {
                    work.push((*reference, 0));
                }

                continue;
            }

            let (index, low_link) = indexes[&alias];

            if let Some((parent, _)) = work.last() {
                let entry = indexes.get_mut(parent).unwrap();
                entry.1 = entry.1.min(low_link);
            }

            if low_link == index {
                let mut component = vec![];

                while let Some(member) = component_stack.pop() {
                    on_component_stack.remove(&member);
                    component.push(member);

                    if member == alias {
                        break;
                    }
                }

                if component.len() > 1 || references.contains(&alias) {
                    recursive_aliases.extend(component);
                }
            }
        }
    }

    for (name, type_alias) in codebase.type_definitions.iter_mut() {
        type_alias.is_recursive = recursive_aliases.contains(name);
    }
}

/// The type aliases a type mentions, at any depth, looking through the type
/// constants it mentions (`case type Lst = ?Cons::T`).
fn collect_alias_references(
    union: &TUnion,
    codebase: &CodebaseInfo,
    references: &mut Vec<StrId>,
    seen_type_constants: &mut FxHashSet<(StrId, StrId)>,
) {
    let mut nodes = vec![TypeNode::Union(union)];

    while let Some(node) = nodes.pop() {
        if let TypeNode::Atomic(atomic) = &node {
            match atomic {
                TAtomic::TTypeAlias { name, .. } | TAtomic::TReference { name, .. } => {
                    if codebase.type_definitions.contains_key(name) && !references.contains(name) {
                        references.push(*name);
                    }
                }
                TAtomic::TClassTypeConstant {
                    class_type,
                    member_name,
                    ..
                } => {
                    if let TAtomic::TNamedObject(TNamedObject {
                        name: class_name, ..
                    })
                    | TAtomic::TReference {
                        name: class_name, ..
                    } = &**class_type
                        && seen_type_constants.insert((*class_name, *member_name))
                        && let Some(
                            ClassConstantType::Concrete(constant_type)
                            | ClassConstantType::Abstract(Some(constant_type)),
                        ) = codebase
                            .classlike_infos
                            .get(class_name)
                            .and_then(|classlike_info| {
                                classlike_info.type_constants.get(member_name)
                            })
                    {
                        collect_alias_references(
                            constant_type,
                            codebase,
                            references,
                            seen_type_constants,
                        );
                    }
                }
                _ => {}
            }
        }

        match node {
            TypeNode::Union(union) => union.push_child_nodes(&mut nodes),
            TypeNode::Atomic(atomic) => atomic.push_child_nodes(&mut nodes),
        }
    }
}
