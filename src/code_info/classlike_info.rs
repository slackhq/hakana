use std::sync::Arc;

use hakana_str::StrId;
use rustc_hash::{FxHashMap, FxHashSet};

use crate::{
    GenericParent, code_location::HPos, codebase_info::symbols::SymbolKind,
    functionlike_info::MetaStart, issue::IssueKind, t_atomic::TAtomic, t_union::TUnion,
};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

use crate::{
    attribute_info::AttributeInfo, class_constant_info::ConstantInfo, property_info::PropertyInfo,
};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "memory-profile", derive(allocative::Allocative))]
pub enum Variance {
    Invariant,
    Covariant,
    Contravariant,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "memory-profile", derive(allocative::Allocative))]
pub enum ClassConstantType {
    Abstract(Option<TUnion>),
    Concrete(TUnion),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "memory-profile", derive(allocative::Allocative))]
pub struct ClassLikeInfo {
    #[cfg_attr(feature = "memory-profile", allocative(visit = hakana_str::memory_profile::index_map))]
    pub constants: IndexMap<StrId, ConstantInfo>,

    pub is_populated: bool,

    pub is_stubbed: bool,

    pub is_deprecated: bool,

    pub internal_to: Option<String>,

    pub name: StrId,

    /**
     * All direct parent or implemented interfaces declared on the class/interface
     */
    pub direct_parent_interfaces: Vec<StrId>,

    /**
     * All parent interfaces
     */
    pub all_parent_interfaces: Vec<StrId>,

    /**
     * There can only be one parent class
     */
    pub direct_parent_class: Option<StrId>,

    /**
     * A trait can require extending classes and interfaces
     */
    pub required_classlikes: Vec<StrId>,

    /// The exact host named by a trait's `require class` clause.
    pub required_class: Option<StrId>,

    /**
     * A trait can require extending classes and interfaces
     */
    pub enum_class_extends: Vec<StrId>,

    /**
     * Parent classes
     */
    pub all_parent_classes: Vec<StrId>,

    pub def_location: HPos,

    pub name_location: HPos,

    pub meta_start: MetaStart,

    pub is_abstract: bool,

    pub is_final: bool,

    pub kind: SymbolKind,

    #[cfg_attr(feature = "memory-profile", allocative(visit = hakana_str::memory_profile::hash_set))]
    pub used_traits: FxHashSet<StrId>,

    #[cfg_attr(feature = "memory-profile", allocative(visit = hakana_str::memory_profile::hash_set))]
    pub inherited_traits: FxHashSet<StrId>,

    /// XHP classes named in an attribute-use clause (`attribute :foo:bar;`), whose
    /// attributes (own and inherited) become attributes of this class.
    pub xhp_attribute_uses: Vec<StrId>,

    pub immutable: bool,

    pub specialize_instance: bool,

    pub methods: Vec<StrId>,

    #[cfg_attr(feature = "memory-profile", allocative(visit = hakana_str::memory_profile::hash_map))]
    pub declaring_method_ids: FxHashMap<StrId, StrId>,

    #[cfg_attr(feature = "memory-profile", allocative(visit = hakana_str::memory_profile::hash_map))]
    pub appearing_method_ids: FxHashMap<StrId, StrId>,

    /**
     * Map from lowercase method name to list of declarations in order from parent, to grandparent, to
     * great-grandparent, etc **including traits and interfaces**. Ancestors that don't have their own declaration are
     * skipped.
     */
    #[cfg_attr(feature = "memory-profile", allocative(visit = hakana_str::memory_profile::hash_map_of_sets))]
    pub overridden_method_ids: FxHashMap<StrId, FxHashSet<StrId>>,

    #[cfg_attr(feature = "memory-profile", allocative(visit = hakana_str::memory_profile::hash_map))]
    pub inheritable_method_ids: FxHashMap<StrId, StrId>,

    #[cfg_attr(feature = "memory-profile", allocative(visit = hakana_str::memory_profile::hash_map))]
    pub properties: FxHashMap<StrId, PropertyInfo>,

    #[cfg_attr(feature = "memory-profile", allocative(visit = hakana_str::memory_profile::hash_map))]
    pub appearing_property_ids: FxHashMap<StrId, StrId>,

    #[cfg_attr(feature = "memory-profile", allocative(visit = hakana_str::memory_profile::hash_map))]
    pub declaring_property_ids: FxHashMap<StrId, StrId>,

    #[cfg_attr(feature = "memory-profile", allocative(visit = hakana_str::memory_profile::hash_map))]
    pub inheritable_property_ids: FxHashMap<StrId, StrId>,

    #[cfg_attr(feature = "memory-profile", allocative(visit = hakana_str::memory_profile::hash_map))]
    pub overridden_property_ids: FxHashMap<StrId, Vec<StrId>>,

    /**
     * An array holding the class template "as" types.
     *
     * It's the de-facto list of all templates on a given class.
     *
     * The name of the template is the first key. The nested array is keyed by the defining class
     * (i.e. the same as the class name). This allows operations with the same-named template defined
     * across multiple classes to not run into trouble.
     */
    pub template_types: Vec<(StrId, Vec<(GenericParent, Arc<TUnion>)>)>,

    /*
     * A list of all the templates that are only written in the constructor.
     *
     * This list is used to limit the creation of type variables to only the classes that warrant them.
     */
    #[cfg_attr(feature = "memory-profile", allocative(visit = hakana_str::memory_profile::hash_set))]
    pub template_readonly: FxHashSet<StrId>,

    #[cfg_attr(feature = "memory-profile", allocative(visit = hakana_str::memory_profile::hash_map))]
    pub generic_variance: FxHashMap<usize, Variance>,

    /**
     * A map of which generic classlikes are extended or implemented by this class or interface.
     *
     * This is only used in the populator, which poulates the $template_extended_params property below.
     *
     * @internal
     */
    #[cfg_attr(feature = "memory-profile", allocative(visit = hakana_str::memory_profile::hash_map))]
    pub template_extended_offsets: FxHashMap<StrId, Vec<Arc<TUnion>>>,

    /**
     * A map of which generic classlikes are extended or implemented by this class or interface.
     *
     * The annotation "@extends Traversable<SomeClass, SomeOtherClass>" would generate an entry of
     *
     * [
     *     "Traversable" => [
     *         "TKey" => new Union([new TNamedObject("SomeClass")]),
     *         "TValue" => new Union([new TNamedObject("SomeOtherClass")])
     *     ]
     * ]
     */
    #[cfg_attr(feature = "memory-profile", allocative(visit = hakana_str::memory_profile::hash_map_of_index_maps))]
    pub template_extended_params: FxHashMap<StrId, IndexMap<StrId, Arc<TUnion>>>,

    pub template_extended_count: u32,

    #[cfg_attr(feature = "memory-profile", allocative(visit = hakana_str::memory_profile::hash_map))]
    pub template_type_implements_count: FxHashMap<String, u32>,

    #[cfg_attr(feature = "memory-profile", allocative(visit = hakana_str::memory_profile::hash_map))]
    pub template_type_uses_count: FxHashMap<String, u32>,

    pub initialized_properties: Vec<StrId>,

    pub invalid_dependencies: Vec<StrId>,

    /**
     * A hash of the source file's name, contents, and this file's modified on date
     */
    pub hash: Option<String>,

    pub has_visitor_issues: bool,

    pub preserve_constructor_signature: bool,

    pub enforce_template_inheritance: bool,

    pub attributes: Vec<AttributeInfo>,

    // Only enums use these fields; other classes need only the nullable pointer.
    pub enum_underlying_type: Option<Box<TAtomic>>,
    pub enum_as_type: Option<Box<TAtomic>>,

    #[cfg_attr(feature = "memory-profile", allocative(visit = hakana_str::memory_profile::hash_map))]
    pub type_constants: FxHashMap<StrId, ClassConstantType>,

    pub user_defined: bool,

    pub generated: bool,

    #[cfg_attr(feature = "memory-profile", allocative(visit = hakana_str::memory_profile::option_hash_set))]
    pub child_classlikes: Option<FxHashSet<StrId>>,

    pub uses_position: Option<(usize, usize)>,
    pub namespace_position: Option<(usize, usize)>,

    pub is_production_code: bool,

    /// Whether this was written for tests: it's in a test file or marked <<Hakana\TestOnly>>.
    /// Code that isn't production code but isn't test-only code is production code marked
    /// <<Hakana\OnlyUsedInTests>>.
    pub is_test_only_code: bool,

    pub suppressed_issues: Vec<(IssueKind, HPos)>,
}

impl ClassLikeInfo {
    pub fn new(
        name: StrId,
        def_location: HPos,
        meta_start: MetaStart,
        name_location: HPos,
    ) -> ClassLikeInfo {
        ClassLikeInfo {
            meta_start,
            constants: IndexMap::new(),
            is_populated: false,
            is_stubbed: false,
            is_deprecated: false,
            is_abstract: false,
            is_final: false,
            kind: SymbolKind::Class,
            immutable: false,
            specialize_instance: false,
            has_visitor_issues: false,
            preserve_constructor_signature: false,
            enforce_template_inheritance: false,
            enum_class_extends: vec![],

            direct_parent_interfaces: vec![],
            all_parent_classes: vec![],
            appearing_method_ids: FxHashMap::default(),
            attributes: Vec::new(),
            all_parent_interfaces: vec![],
            declaring_method_ids: FxHashMap::default(),
            appearing_property_ids: FxHashMap::default(),
            declaring_property_ids: FxHashMap::default(),
            direct_parent_class: None,
            required_classlikes: vec![],
            required_class: None,
            inheritable_method_ids: FxHashMap::default(),
            enum_underlying_type: None,
            enum_as_type: None,
            hash: None,
            inheritable_property_ids: FxHashMap::default(),
            initialized_properties: vec![],
            internal_to: None,
            invalid_dependencies: Vec::new(),
            def_location,
            name_location,
            methods: vec![],
            overridden_method_ids: FxHashMap::default(),
            overridden_property_ids: FxHashMap::default(),
            properties: FxHashMap::default(),
            generic_variance: FxHashMap::default(),
            template_extended_count: 0,
            template_extended_params: FxHashMap::default(),
            template_extended_offsets: FxHashMap::default(),
            template_type_implements_count: FxHashMap::default(),
            template_type_uses_count: FxHashMap::default(),
            template_types: vec![],
            used_traits: FxHashSet::default(),
            inherited_traits: FxHashSet::default(),
            xhp_attribute_uses: vec![],
            name,
            type_constants: FxHashMap::default(),
            user_defined: false,
            generated: false,
            child_classlikes: None,
            uses_position: None,
            namespace_position: None,
            is_production_code: true,
            is_test_only_code: false,
            template_readonly: FxHashSet::default(),
            suppressed_issues: vec![],
        }
    }
}
