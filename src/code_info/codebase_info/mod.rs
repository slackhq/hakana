pub mod symbols;

use std::{hash::BuildHasherDefault, sync::Arc};

use self::symbols::SymbolKind;
pub use self::symbols::Symbols;
use crate::classlike_info::ClassLikeInfo;
use crate::code_location::HPos;
use crate::file_info::FileInfo;
use crate::function_context::FunctionLikeIdentifier;
use crate::functionlike_info::FunctionLikeInfo;
use crate::method_identifier::MethodIdentifier;
use crate::property_info::PropertyInfo;
use crate::t_atomic::TAtomic;
use crate::t_union::TUnion;
use crate::type_definition_info::TypeDefinitionInfo;
use crate::{class_constant_info::ConstantInfo, code_location::FilePath};
use hakana_str::StrId;
use indexmap::IndexMap;
use rustc_hash::{FxHashMap, FxHashSet, FxHasher};
use serde::{Deserialize, Serialize};

/// Dense records with a compact hash index. Unlike a HashMap of large values,
/// unused hash buckets do not reserve space for an entire class or function.
/// Callers must use swap_remove: declaration order is not part of the contract.
pub type FxIndexMap<K, V> = IndexMap<K, V, BuildHasherDefault<FxHasher>>;

#[derive(Clone, Serialize, Deserialize, Debug)]
#[cfg_attr(feature = "memory-profile", derive(allocative::Allocative))]
pub struct CodebaseInfo {
    #[cfg_attr(feature = "memory-profile", allocative(visit = hakana_str::memory_profile::index_map))]
    pub classlike_infos: FxIndexMap<StrId, ClassLikeInfo>,
    #[cfg_attr(feature = "memory-profile", allocative(visit = hakana_str::memory_profile::index_map))]
    pub functionlike_infos: FxIndexMap<(StrId, StrId), FunctionLikeInfo>,
    #[cfg_attr(feature = "memory-profile", allocative(visit = hakana_str::memory_profile::hash_map))]
    pub type_definitions: FxHashMap<StrId, TypeDefinitionInfo>,
    pub symbols: Symbols,
    pub infer_types_from_usage: bool,
    #[cfg_attr(feature = "memory-profile", allocative(visit = hakana_str::memory_profile::hash_map))]
    pub constant_infos: FxHashMap<StrId, ConstantInfo>,
    #[cfg_attr(feature = "memory-profile", allocative(visit = hakana_str::memory_profile::hash_map_of_sets))]
    pub all_classlike_descendants: FxHashMap<StrId, FxHashSet<StrId>>,
    #[cfg_attr(feature = "memory-profile", allocative(visit = hakana_str::memory_profile::hash_map_of_sets))]
    pub direct_classlike_descendants: FxHashMap<StrId, FxHashSet<StrId>>,
    #[cfg_attr(feature = "memory-profile", allocative(visit = hakana_str::memory_profile::hash_map))]
    pub files: FxHashMap<FilePath, FileInfo>,

    /* Symbols that have already been checked on a previous Hakana run */
    #[cfg_attr(feature = "memory-profile", allocative(visit = hakana_str::memory_profile::hash_set))]
    pub safe_symbols: FxHashSet<StrId>,
    /* Symbol members that have already been checked on a previous Hakana run */
    #[cfg_attr(feature = "memory-profile", allocative(visit = hakana_str::memory_profile::hash_set))]
    pub safe_symbol_members: FxHashSet<(StrId, StrId)>,

    /* Track duplicate definitions across files for error reporting */
    #[cfg_attr(feature = "memory-profile", allocative(visit = hakana_str::memory_profile::hash_map))]
    pub classlike_infos_defs: FxHashMap<StrId, Vec<FilePath>>,
    #[cfg_attr(feature = "memory-profile", allocative(visit = hakana_str::memory_profile::hash_map))]
    pub functionlike_infos_defs: FxHashMap<(StrId, StrId), Vec<FilePath>>,
    #[cfg_attr(feature = "memory-profile", allocative(visit = hakana_str::memory_profile::hash_map))]
    pub type_definitions_defs: FxHashMap<StrId, Vec<FilePath>>,
    #[cfg_attr(feature = "memory-profile", allocative(visit = hakana_str::memory_profile::hash_map))]
    pub constant_infos_defs: FxHashMap<StrId, Vec<FilePath>>,
}

impl Default for CodebaseInfo {
    fn default() -> Self {
        Self::new()
    }
}

impl CodebaseInfo {
    pub fn new() -> Self {
        Self {
            classlike_infos: FxIndexMap::default(),
            functionlike_infos: FxIndexMap::default(),
            symbols: Symbols::new(),
            type_definitions: FxHashMap::default(),
            infer_types_from_usage: false,
            constant_infos: FxHashMap::default(),
            all_classlike_descendants: FxHashMap::default(),
            direct_classlike_descendants: FxHashMap::default(),
            files: FxHashMap::default(),
            safe_symbols: FxHashSet::default(),
            safe_symbol_members: FxHashSet::default(),
            classlike_infos_defs: FxHashMap::default(),
            functionlike_infos_defs: FxHashMap::default(),
            type_definitions_defs: FxHashMap::default(),
            constant_infos_defs: FxHashMap::default(),
        }
    }

    #[inline]
    pub fn class_or_interface_exists(&self, fq_class_name: &StrId) -> bool {
        matches!(
            self.symbols.all.get(fq_class_name),
            Some(SymbolKind::Class | SymbolKind::EnumClass | SymbolKind::Interface)
        )
    }

    #[inline]
    pub fn class_or_interface_or_enum_exists(&self, fq_class_name: &StrId) -> bool {
        matches!(
            self.symbols.all.get(fq_class_name),
            Some(
                SymbolKind::Class
                    | SymbolKind::EnumClass
                    | SymbolKind::Interface
                    | SymbolKind::Enum,
            )
        )
    }

    #[inline]
    pub fn class_or_interface_or_enum_or_trait_exists(&self, fq_class_name: &StrId) -> bool {
        matches!(
            self.symbols.all.get(fq_class_name),
            Some(
                SymbolKind::Class
                    | SymbolKind::EnumClass
                    | SymbolKind::Interface
                    | SymbolKind::Enum
                    | SymbolKind::Trait,
            )
        )
    }

    #[inline]
    pub fn class_exists(&self, fq_class_name: &StrId) -> bool {
        matches!(
            self.symbols.all.get(fq_class_name),
            Some(SymbolKind::Class | SymbolKind::EnumClass)
        )
    }

    #[inline]
    pub fn trait_exists(&self, fq_class_name: &StrId) -> bool {
        matches!(self.symbols.all.get(fq_class_name), Some(SymbolKind::Trait))
    }

    #[inline]
    pub fn class_or_trait_exists(&self, fq_class_name: &StrId) -> bool {
        matches!(
            self.symbols.all.get(fq_class_name),
            Some(SymbolKind::Class | SymbolKind::EnumClass | SymbolKind::Trait)
        )
    }

    #[inline]
    pub fn interface_exists(&self, fq_class_name: &StrId) -> bool {
        matches!(
            self.symbols.all.get(fq_class_name),
            Some(SymbolKind::Interface)
        )
    }

    #[inline]
    pub fn enum_exists(&self, fq_class_name: &StrId) -> bool {
        matches!(self.symbols.all.get(fq_class_name), Some(SymbolKind::Enum))
    }

    #[inline]
    pub fn typedef_exists(&self, fq_alias_name: &StrId) -> bool {
        matches!(
            self.symbols.all.get(fq_alias_name),
            Some(SymbolKind::TypeDefinition | SymbolKind::NewtypeDefinition)
        )
    }

    pub fn class_or_trait_extends(&self, child_class: &StrId, parent_class: &StrId) -> bool {
        if let Some(classlike_storage) = self.classlike_infos.get(child_class) {
            return classlike_storage.all_parent_classes.contains(parent_class);
        }
        false
    }

    pub fn class_extends_or_implements(&self, child_class: &StrId, parent_class: &StrId) -> bool {
        if let Some(classlike_storage) = self.classlike_infos.get(child_class) {
            return classlike_storage.all_parent_classes.contains(parent_class)
                || classlike_storage
                    .all_parent_interfaces
                    .contains(parent_class);
        }
        false
    }

    pub fn can_intersect_interface(&self, fq_class_name: &StrId) -> bool {
        match self.symbols.all.get(fq_class_name) {
            Some(SymbolKind::Class) => {
                if let Some(classlike_storage) = self.classlike_infos.get(fq_class_name) {
                    !classlike_storage.is_final
                } else {
                    false
                }
            }
            _ => true,
        }
    }

    pub fn class_or_interface_can_use_trait(
        &self,
        child_class: &StrId,
        parent_trait: &StrId,
    ) -> bool {
        if let Some(classlike_storage) = self.classlike_infos.get(child_class) {
            if classlike_storage.used_traits.contains(parent_trait)
                || classlike_storage.inherited_traits.contains(parent_trait)
            {
                return true;
            }

            if let Some(parent_trait_storage) = self.classlike_infos.get(parent_trait) {
                for trait_parent_interface in &parent_trait_storage.direct_parent_interfaces {
                    if self.interface_extends(child_class, trait_parent_interface) {
                        return true;
                    }
                }
            }
        }
        false
    }

    pub fn interface_extends(&self, child_class: &StrId, parent_class: &StrId) -> bool {
        if let Some(classlike_storage) = self.classlike_infos.get(child_class) {
            return classlike_storage
                .all_parent_interfaces
                .contains(parent_class)
                || classlike_storage.all_parent_classes.contains(parent_class);
        }
        false
    }

    pub fn class_or_trait_implements(&self, child_class: &StrId, parent_class: &StrId) -> bool {
        if let Some(classlike_storage) = self.classlike_infos.get(child_class) {
            return classlike_storage
                .all_parent_interfaces
                .contains(parent_class);
        }
        false
    }

    pub fn get_class_constant_type(
        &self,
        fq_class_name: &StrId,
        is_this: bool,
        const_name: &StrId,
        _visited_constant_ids: FxHashSet<String>,
    ) -> Option<TUnion> {
        if let Some(classlike_storage) = self.classlike_infos.get(fq_class_name) {
            if matches!(classlike_storage.kind, SymbolKind::Enum) {
                Some(TUnion::new(vec![TAtomic::TEnumLiteralCase {
                    enum_name: classlike_storage.name,
                    member_name: *const_name,
                    as_type: classlike_storage
                        .enum_as_type
                        .as_deref()
                        .map(|t| Arc::new(t.clone())),
                    underlying_type: classlike_storage
                        .enum_underlying_type
                        .as_deref()
                        .map(|t| Arc::new(t.clone())),
                }]))
            } else if let Some(constant_storage) = classlike_storage.constants.get(const_name) {
                if matches!(classlike_storage.kind, SymbolKind::EnumClass) {
                    let mut provided_type = constant_storage.provided_type.clone();

                    // an enum class member inherited from a parent enum class
                    // is typed by the class it's accessed through
                    if let Some(ref mut provided_type) = provided_type {
                        for atomic in provided_type.types.iter_mut() {
                            if let TAtomic::TTypeAlias {
                                name: StrId::MEMBER_OF,
                                type_params: Some(type_params),
                                ..
                            } = atomic
                                && let Some(first_param) = type_params.first_mut()
                            {
                                for first_atomic in first_param.types.iter_mut() {
                                    if let TAtomic::TNamedObject(crate::t_atomic::TNamedObject {
                                        name,
                                        ..
                                    })
                                    | TAtomic::TReference { name, .. } = first_atomic
                                    {
                                        *name = *fq_class_name;
                                    }
                                }
                            }
                        }
                    }

                    provided_type
                } else if let Some(provided_type) = &constant_storage.provided_type {
                    if provided_type.types.iter().all(|v| v.is_boring_scalar()) && !is_this {
                        if let Some(inferred_type) = &constant_storage.inferred_type {
                            Some(TUnion::new(vec![inferred_type.clone()]))
                        } else {
                            Some(provided_type.clone())
                        }
                    } else {
                        Some(provided_type.clone())
                    }
                } else if let Some(inferred_type) = &constant_storage.inferred_type {
                    if !is_this {
                        Some(TUnion::new(vec![inferred_type.clone()]))
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        }
    }

    pub fn get_classconst_literal_value(
        &self,
        fq_class_name: &StrId,
        const_name: &StrId,
    ) -> Option<&TAtomic> {
        if let Some(classlike_storage) = self.classlike_infos.get(fq_class_name) {
            if let Some(constant_storage) = classlike_storage.constants.get(const_name) {
                constant_storage.inferred_type.as_ref()
            } else {
                None
            }
        } else {
            None
        }
    }

    pub fn property_exists(&self, classlike_name: &StrId, property_name: &StrId) -> bool {
        if let Some(classlike_info) = self.classlike_infos.get(classlike_name) {
            classlike_info
                .declaring_property_ids
                .contains_key(property_name)
        } else {
            false
        }
    }

    pub fn method_exists(&self, classlike_name: &StrId, method_name: &StrId) -> bool {
        if self
            .functionlike_infos
            .contains_key(&(*classlike_name, *method_name))
        {
            return true;
        }

        if let Some(classlike_info) = self.classlike_infos.get(classlike_name) {
            classlike_info
                .declaring_method_ids
                .contains_key(method_name)
        } else {
            false
        }
    }

    pub fn declaring_method_exists(&self, classlike_name: &StrId, method_name: &StrId) -> bool {
        if let Some(classlike_info) = self.classlike_infos.get(classlike_name) {
            if let Some(declaring_class) = classlike_info.declaring_method_ids.get(method_name) {
                declaring_class == classlike_name
            } else {
                false
            }
        } else {
            false
        }
    }

    /// The class whose property list to consult for `$obj->prop` where `$obj` is a
    /// `classlike_name`. Private properties are not inherited, but code in the
    /// declaring class may access them on an instance of a subclass, so in that
    /// case the calling class is returned.
    pub fn get_property_lookup_class(
        &self,
        classlike_name: StrId,
        property_name: &StrId,
        calling_class: Option<StrId>,
    ) -> StrId {
        if let Some(calling_class) = calling_class
            && calling_class != classlike_name
            && !self.property_exists(&classlike_name, property_name)
            && self.class_extends_or_implements(&classlike_name, &calling_class)
            && self.get_declaring_class_for_property(&calling_class, property_name)
                == Some(calling_class)
        {
            return calling_class;
        }

        classlike_name
    }

    pub fn get_declaring_class_for_property(
        &self,
        fq_class_name: &StrId,
        property_name: &StrId,
    ) -> Option<StrId> {
        if let Some(classlike_storage) = self.classlike_infos.get(fq_class_name) {
            return classlike_storage
                .declaring_property_ids
                .get(property_name)
                .copied();
        }

        None
    }

    pub fn get_property_storage(
        &self,
        fq_class_name: &StrId,
        property_name: &StrId,
    ) -> Option<&PropertyInfo> {
        if let Some(classlike_storage) = self.classlike_infos.get(fq_class_name) {
            classlike_storage.properties.get(property_name)
        } else {
            None
        }
    }

    pub fn get_property_type(
        &self,
        fq_class_name: &StrId,
        property_name: &StrId,
    ) -> Option<TUnion> {
        if let Some(classlike_storage) = self.classlike_infos.get(fq_class_name) {
            let declaring_property_class =
                classlike_storage.declaring_property_ids.get(property_name);

            let storage = if let Some(declaring_property_class) = declaring_property_class {
                let declaring_classlike_storage =
                    self.classlike_infos.get(declaring_property_class).unwrap();
                declaring_classlike_storage.properties.get(property_name)
            } else {
                None
            };

            if let Some(storage) = storage {
                return Some(storage.type_.clone());
            }
        }

        None
    }

    pub fn get_declaring_method_id(&self, method_id: &MethodIdentifier) -> MethodIdentifier {
        if let Some(classlike_storage) = self.classlike_infos.get(&method_id.0) {
            let classlike_name = classlike_storage
                .declaring_method_ids
                .get(&method_id.1)
                .cloned()
                .unwrap_or(method_id.0);
            return MethodIdentifier(classlike_name, method_id.1);
        }

        *method_id
    }

    pub fn get_appearing_method_id(&self, method_id: &MethodIdentifier) -> MethodIdentifier {
        if let Some(classlike_storage) = self.classlike_infos.get(&method_id.0) {
            let classlike_name = classlike_storage
                .appearing_method_ids
                .get(&method_id.1)
                .cloned()
                .unwrap_or(method_id.0);
            return MethodIdentifier(classlike_name, method_id.1);
        }

        *method_id
    }

    pub fn get_symbol_pos(&self, classlike_name: &StrId, member_name: &StrId) -> Option<HPos> {
        let classlike_info = self.classlike_infos.get(classlike_name);

        if *member_name == StrId::EMPTY
            && let Some(classlike_info) = classlike_info
        {
            return Some(classlike_info.name_location);
        }

        if let Some(classlike_info) = classlike_info {
            if let Some(property_info) = classlike_info.properties.get(member_name)
                && let Some(property_pos) = property_info.pos
            {
                return Some(property_pos);
            }

            if let Some(constant_info) = classlike_info.constants.get(member_name) {
                return Some(constant_info.pos);
            }
        } else if let Some(type_info) = self.type_definitions.get(classlike_name) {
            return Some(type_info.location);
        }

        let functionlike_info = self
            .functionlike_infos
            .get(&(*classlike_name, *member_name));

        if let Some(functionlike_info) = functionlike_info
            && let Some(name_pos) = functionlike_info.name_location
        {
            return Some(name_pos);
        }

        // Fall back to top-level/global constants (e.g. `NS\SOME_CONST`).
        if *member_name == StrId::EMPTY
            && let Some(constant_info) = self.constant_infos.get(classlike_name)
        {
            return Some(constant_info.pos);
        }

        None
    }

    pub fn get_functionlike(
        &self,
        functionlike_id: &FunctionLikeIdentifier,
    ) -> Option<&FunctionLikeInfo> {
        match functionlike_id {
            FunctionLikeIdentifier::Function(function_name) => {
                self.functionlike_infos.get(&(*function_name, StrId::EMPTY))
            }
            FunctionLikeIdentifier::Method(fq_classlike_name, method_name) => self
                .functionlike_infos
                .get(&(*fq_classlike_name, *method_name)),
            _ => None,
        }
    }

    #[inline]
    pub fn get_method(&self, method_id: &MethodIdentifier) -> Option<&FunctionLikeInfo> {
        self.functionlike_infos.get(&(method_id.0, method_id.1))
    }

    pub fn get_all_descendants(&self, classlike_name: &StrId) -> FxHashSet<StrId> {
        let mut base_set = FxHashSet::default();
        let mut classlikes = vec![*classlike_name];

        // A trait is among the descendants of the class it requires, and the
        // class among those of the trait it uses, so this can come full circle
        while let Some(classlike) = classlikes.pop() {
            if let Some(classlike_descendants) = self.all_classlike_descendants.get(&classlike) {
                for classlike_descendant in classlike_descendants {
                    if base_set.insert(*classlike_descendant) {
                        classlikes.push(*classlike_descendant);
                    }
                }
            }
        }

        base_set
    }

    #[inline]
    pub fn get_declaring_method(&self, method_id: &MethodIdentifier) -> Option<&FunctionLikeInfo> {
        self.get_method(&self.get_declaring_method_id(method_id))
    }

    pub fn extend(&mut self, other: CodebaseInfo) {
        for (name, file_paths) in other.classlike_infos_defs {
            let defs = self.classlike_infos_defs.entry(name).or_default();
            for file_path in file_paths {
                if !defs.contains(&file_path) {
                    defs.push(file_path);
                }
            }
        }

        for (key, file_paths) in other.functionlike_infos_defs {
            let defs = self.functionlike_infos_defs.entry(key).or_default();
            for file_path in file_paths {
                if !defs.contains(&file_path) {
                    defs.push(file_path);
                }
            }
        }

        for (name, file_paths) in other.type_definitions_defs {
            let defs = self.type_definitions_defs.entry(name).or_default();
            for file_path in file_paths {
                if !defs.contains(&file_path) {
                    defs.push(file_path);
                }
            }
        }

        for (name, file_paths) in other.constant_infos_defs {
            let defs = self.constant_infos_defs.entry(name).or_default();
            for file_path in file_paths {
                if !defs.contains(&file_path) {
                    defs.push(file_path);
                }
            }
        }

        // Track classlike definitions and detect duplicates
        for (name, info) in other.classlike_infos {
            let file_path = info.def_location.file_path;
            let defs = self.classlike_infos_defs.entry(name).or_default();
            // Only add if this file_path isn't already tracked
            if !defs.contains(&file_path) {
                defs.push(file_path);
            }
            self.classlike_infos.entry(name).or_insert(info);
        }

        // Track functionlike definitions and detect duplicates (only top-level functions)
        for (key, info) in other.functionlike_infos {
            // Only track top-level functions (where second part is StrId::EMPTY)
            // Methods are keyed by (class_name, method_name) where method_name != EMPTY
            if key.1 == StrId::EMPTY {
                let file_path = info.def_location.file_path;
                let defs = self.functionlike_infos_defs.entry(key).or_default();
                // Only add if this file_path isn't already tracked
                if !defs.contains(&file_path) {
                    defs.push(file_path);
                }
                self.functionlike_infos.entry(key).or_insert(info);
            } else {
                self.functionlike_infos.insert(key, info);
            }
        }

        // Track type definitions and detect duplicates
        for (name, info) in other.type_definitions {
            let file_path = info.location.file_path;
            let defs = self.type_definitions_defs.entry(name).or_default();
            // Only add if this file_path isn't already tracked
            if !defs.contains(&file_path) {
                defs.push(file_path);
            }
            self.type_definitions.entry(name).or_insert(info);
        }

        // Track constant definitions and detect duplicates
        for (name, info) in other.constant_infos {
            let file_path = info.pos.file_path;
            let defs = self.constant_infos_defs.entry(name).or_default();
            // Only add if this file_path isn't already tracked
            if !defs.contains(&file_path) {
                defs.push(file_path);
            }
            self.constant_infos.entry(name).or_insert(info);
        }

        self.symbols.all.extend(other.symbols.all);
        self.files.extend(other.files);
    }

    /// Returns true if there are any duplicate definitions in the codebase
    pub fn has_duplicates(&self) -> bool {
        self.classlike_infos_defs.values().any(|v| v.len() > 1)
            || self.functionlike_infos_defs.values().any(|v| v.len() > 1)
            || self.type_definitions_defs.values().any(|v| v.len() > 1)
            || self.constant_infos_defs.values().any(|v| v.len() > 1)
    }

    /// Insert a classlike info, tracking the definition location for duplicate detection.
    /// Returns true if this was the first definition (successfully inserted),
    /// false if this is a duplicate.
    pub fn insert_classlike_info(&mut self, name: StrId, info: ClassLikeInfo) -> bool {
        let file_path = info.def_location.file_path;

        let is_duplicate = self.classlike_infos.contains_key(&name);

        let defs = self.classlike_infos_defs.entry(name).or_default();
        // Only add if this file_path isn't already tracked
        if !defs.contains(&file_path) {
            defs.push(file_path);
        }

        if is_duplicate {
            // Duplicate - don't insert
            false
        } else {
            self.classlike_infos.insert(name, info);
            true
        }
    }

    /// Insert a functionlike info, tracking the definition location for duplicate detection.
    /// Only tracks duplicates for top-level functions (not methods).
    pub fn insert_functionlike_info(
        &mut self,
        key: (StrId, StrId),
        info: FunctionLikeInfo,
    ) -> bool {
        // Only track top-level functions (where second part is StrId::EMPTY)
        if key.1 == StrId::EMPTY {
            let file_path = info.def_location.file_path;
            let defs = self.functionlike_infos_defs.entry(key).or_default();
            // Only add if this file_path isn't already tracked
            if !defs.contains(&file_path) {
                defs.push(file_path);
            }

            if self.functionlike_infos.contains_key(&key) {
                // Duplicate - don't insert
                return false;
            }
        }
        self.functionlike_infos.insert(key, info);
        true
    }

    /// Insert a type definition, tracking the definition location for duplicate detection.
    pub fn insert_type_definition(&mut self, name: StrId, info: TypeDefinitionInfo) -> bool {
        let file_path = info.location.file_path;
        let defs = self.type_definitions_defs.entry(name).or_default();
        // Only add if this file_path isn't already tracked
        if !defs.contains(&file_path) {
            defs.push(file_path);
        }

        if let std::collections::hash_map::Entry::Vacant(e) = self.type_definitions.entry(name) {
            e.insert(info);
            true
        } else {
            // Duplicate - don't insert
            false
        }
    }

    /// Insert a constant info, tracking the definition location for duplicate detection.
    pub fn insert_constant_info(&mut self, name: StrId, info: ConstantInfo) -> bool {
        let file_path = info.pos.file_path;
        let defs = self.constant_infos_defs.entry(name).or_default();
        // Only add if this file_path isn't already tracked
        if !defs.contains(&file_path) {
            defs.push(file_path);
        }

        if let std::collections::hash_map::Entry::Vacant(e) = self.constant_infos.entry(name) {
            e.insert(info);
            true
        } else {
            // Duplicate - don't insert
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extend_preserves_duplicate_definition_paths_from_one_scanner() {
        let symbol = StrId(100);
        let first_file = FilePath(StrId(101));
        let second_file = FilePath(StrId(102));
        let mut scanned_codebase = CodebaseInfo::new();
        scanned_codebase
            .classlike_infos_defs
            .insert(symbol, vec![first_file, second_file]);

        let mut codebase = CodebaseInfo::new();
        codebase.extend(scanned_codebase);

        assert_eq!(
            codebase.classlike_infos_defs.get(&symbol),
            Some(&vec![first_file, second_file])
        );
    }
}
