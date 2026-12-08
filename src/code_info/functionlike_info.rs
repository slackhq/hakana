use std::sync::Arc;

use hakana_str::StrId;
use serde::{Deserialize, Serialize};

use crate::{
    EFFECT_PURE, GenericParent,
    attribute_info::AttributeInfo,
    code_location::HPos,
    codebase_info::{CodebaseInfo, symbols::SymbolKind},
    function_context::{FunctionContext, FunctionLikeIdentifier},
    functionlike_parameter::FunctionLikeParameter,
    issue::IssueKind,
    member_visibility::MemberVisibility,
    method_info::MethodInfo,
    t_union::TUnion,
    taint::{SinkType, SourceType},
    type_resolution::TypeResolutionContext,
};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[cfg_attr(feature = "memory-profile", derive(allocative::Allocative))]
pub enum FnEffect {
    Unknown,
    Pure,
    Arg(u8),
    Some(u8),
}

/// Audited synchronous HTTP response wrapper contracts.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(feature = "memory-profile", derive(allocative::Allocative))]
pub enum ResponseEffect {
    Header,
    Output,
}

impl FnEffect {
    pub fn to_u8(&self) -> Option<u8> {
        match self {
            FnEffect::Unknown => None,
            FnEffect::Pure => Some(EFFECT_PURE),
            FnEffect::Arg(_) => None,
            FnEffect::Some(effects) => Some(*effects),
        }
    }

    pub fn from_u8(effects: &Option<u8>) -> Self {
        if let Some(effects) = effects {
            if effects == &0 {
                FnEffect::Pure
            } else {
                FnEffect::Some(*effects)
            }
        } else {
            FnEffect::Unknown
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[cfg_attr(feature = "memory-profile", derive(allocative::Allocative))]
pub struct MetaStart {
    pub start_offset: u32,
    pub start_line: u32,
    pub start_column: u16,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "memory-profile", derive(allocative::Allocative))]
pub struct FunctionLikeInfo {
    /// HPos for the whole definition
    pub def_location: HPos,

    /**
    The start of the function's docblock(s)
    This allows us to remove that data when removing the function itself.
    */
    pub meta_start: MetaStart,

    /// The location of the function name. This is None for Closures
    pub name_location: Option<HPos>,

    pub params: Vec<FunctionLikeParameter>,
    pub first_statement_offset: Option<u32>,

    pub return_type: Option<TUnion>,

    /// The location of the return type (which can be empty)
    pub return_type_location: Option<HPos>,

    /// Whether or not the populator has calculated inheritance for this function.
    pub is_populated: bool,

    /// All the issues we're suppressing at the function level
    pub suppressed_issues: Vec<(IssueKind, HPos)>,
    pub invalid_security_annotations: Vec<(HPos, String)>,

    /// Parameter offset and generic type checked by <<Hakana\TypeAssertion>>.
    /// The asserted type excludes any null returned when the assertion fails.
    pub type_assertion: Option<Box<(usize, TUnion)>>,
    pub invalid_type_assertion_annotation: Option<Box<(HPos, String)>>,

    /// Whether this function is deprecated
    pub deprecated: bool,

    /**
    An array holding the class template "as" types.

    It's the de-facto list of all templates on a given class.

    The name of the template is the first key. The nested array is keyed by a unique
    function identifier. This allows operations with the same-named template defined
    across multiple classes and/or functions to not run into trouble.
    */
    pub template_types: Vec<(StrId, Vec<(GenericParent, Arc<TUnion>)>)>,

    pub has_visitor_issues: bool,

    pub has_yield: bool,

    pub is_async: bool,

    pub has_asio_join: bool,

    pub has_db_asio_join: bool,

    pub calls_db_asio_join: bool,

    pub is_request_handler: bool,

    pub must_use: bool,

    pub mutation_free: bool,

    pub effects: FnEffect,

    pub has_throw: bool,

    /**
    Whether or not the function output is dependent solely on input - a function can be
    impure but still have this property (e.g. var_export). Useful for taint analysis.
    */
    pub specialize_call: bool,

    /**
    If this is given we don't allow anything to be tainted via this function/method.
    Useful for things that are only executed in tests
    */
    pub ignore_taint_path: bool,

    /**
    If this function returns true, block taints while this holds
    */
    pub ignore_taints_if_true: bool,

    pub taint_source_types: Vec<SourceType>,
    /// Exact literal argument values for which this call adds no new source.
    /// Parameter-derived taint is unaffected.
    pub not_source_when: Vec<(usize, Vec<String>)>,

    /// Encoding contract applied to the return data-flow path, not its type.
    pub return_value_encoding: Option<crate::data_flow::path::ValueEncoding>,

    /// Audited JavaScript sinks declared by or directly inside this function
    /// accept HTML-safe JSON even when it has been composed into script text.
    pub accepts_html_safe_json: bool,

    pub response_effect: Option<ResponseEffect>,

    pub added_taints: Vec<SinkType>,

    pub removed_taints: Vec<SinkType>,

    pub attributes: Vec<AttributeInfo>,

    pub method_info: Option<Box<MethodInfo>>,

    /// Identifiers matching <<Hakana\Calls(<id>, <id2>)>> attributes
    pub service_calls: Vec<String>,

    pub transitive_service_calls: Vec<String>,

    /// used for dead-code analysis
    pub user_defined: bool,

    /// used for dead-code analysis — this is true for all __EntryPoint and __DynamicallyCallable functions
    pub dynamically_callable: bool,

    /// generated functions also get a pass
    pub generated: bool,

    // Empty contexts share one allocation, including when restored from cache.
    #[serde(deserialize_with = "TypeResolutionContext::deserialize_shared_option")]
    pub type_resolution_context: Option<Arc<TypeResolutionContext>>,

    pub where_constraints: Vec<(StrId, TUnion)>,

    /// `where T super X` and `<T super X>`: what the type parameter is known
    /// to accept inside this function, e.g. an int key where `Tk super int`
    pub where_super_constraints: Vec<(StrId, GenericParent, TUnion)>,

    /*
    Stores a reference to the Asynchronous version of this function.
    If a function body is just a one-line
    return HH\Asio\join(some_other_function(...));
    then the id for the other function is stored here
    */
    pub async_version: Option<FunctionLikeIdentifier>,

    pub is_production_code: bool,

    /// Whether this was written for tests: it's in a test file, or it or its class is marked
    /// <<Hakana\TestOnly>>. Code that isn't production code but isn't test-only code is
    /// production code marked <<Hakana\OnlyUsedInTests>>.
    pub is_test_only_code: bool,

    pub ignore_noreturn_calls: bool,

    pub banned_function_message: Option<StrId>,

    pub is_closure: bool,

    pub overriding: bool,

    pub allow_implicit_asio_join: bool,
}

impl FunctionLikeInfo {
    /// An overridable method cannot establish an effect for every implementation.
    pub fn get_response_effect(&self) -> Option<ResponseEffect> {
        if self.method_info.as_ref().is_some_and(|method| {
            !method.is_final && method.visibility != MemberVisibility::Private
        }) {
            return None;
        }
        self.response_effect
    }

    pub fn suppresses_taint_source(&self, arguments: &[Option<&TUnion>]) -> bool {
        self.not_source_when.iter().any(|(offset, values)| {
            arguments.get(*offset).and_then(|ty| *ty).is_some_and(|ty| {
                !ty.types.is_empty()
                    && ty.types.iter().all(|t| {
                        matches!(t, crate::t_atomic::TAtomic::TLiteralString { value }
                        if values.contains(value))
                    })
            })
        })
    }

    pub fn new(def_location: HPos, meta_start: MetaStart) -> Self {
        Self {
            def_location,
            meta_start,
            name_location: None,
            params: Vec::new(),
            first_statement_offset: None,
            return_type: None,
            return_type_location: None,
            is_populated: false,
            user_defined: false,
            suppressed_issues: vec![],
            invalid_security_annotations: vec![],
            type_assertion: None,
            invalid_type_assertion_annotation: None,
            deprecated: false,
            template_types: vec![],
            has_visitor_issues: false,
            has_yield: false,
            mutation_free: false,
            effects: FnEffect::Unknown,
            specialize_call: false,
            taint_source_types: vec![],
            not_source_when: vec![],
            return_value_encoding: None,
            accepts_html_safe_json: false,
            response_effect: None,
            added_taints: vec![],
            removed_taints: vec![],
            attributes: Vec::new(),
            method_info: None,
            is_async: false,
            has_asio_join: false,
            has_db_asio_join: false,
            calls_db_asio_join: false,
            is_request_handler: false,
            must_use: false,
            ignore_taint_path: false,
            dynamically_callable: false,
            generated: false,
            ignore_taints_if_true: false,
            type_resolution_context: None,
            where_constraints: vec![],
            where_super_constraints: vec![],
            async_version: None,
            is_production_code: true,
            is_test_only_code: false,
            has_throw: false,
            is_closure: false,
            overriding: false,
            banned_function_message: None,
            ignore_noreturn_calls: false,
            transitive_service_calls: vec![],
            service_calls: vec![],
            allow_implicit_asio_join: false,
        }
    }

    pub fn has_multi_line_params(&self) -> bool {
        let first_line = if let Some(name_location) = &self.name_location {
            name_location.start_line
        } else {
            self.def_location.start_line
        };

        if let Some(last_param) = self.params.last() {
            return last_param.location.start_line != first_line;
        }

        true
    }

    pub fn is_simple_fn(
        &self,
        function_context: &FunctionContext,
        codebase: &CodebaseInfo,
    ) -> bool {
        if let Some(method_storage) = &self.method_info {
            match &method_storage.visibility {
                MemberVisibility::Public | MemberVisibility::Protected => {
                    method_storage.is_final_and_unextended(function_context, codebase)
                }
                MemberVisibility::Private => true,
            }
        } else {
            true
        }
    }

    /// Whether this method, `class_name::method_name`, overrides or
    /// implements another, or a subclass overrides it or could: trait methods
    /// are copied into every class that uses them, and abstract methods have
    /// no body to look at.
    pub fn overrides_or_may_be_overridden(
        &self,
        codebase: &CodebaseInfo,
        class_name: StrId,
        method_name: StrId,
    ) -> bool {
        let Some(classlike_info) = codebase.classlike_infos.get(&class_name) else {
            return true;
        };

        if matches!(classlike_info.kind, SymbolKind::Trait) {
            return true;
        }

        if classlike_info
            .overridden_method_ids
            .get(&method_name)
            .is_some_and(|overridden| !overridden.is_empty())
        {
            return true;
        }

        if let Some(method_info) = &self.method_info {
            if method_info.is_abstract {
                return true;
            }

            // (Final methods and classes are not a shortcut, unlike in
            // `is_simple_fn`: mock classes extend final classes, under an
            // `HH_FIXME`.)
            if matches!(method_info.visibility, MemberVisibility::Private) {
                return false;
            }
        }

        // A descendant overrides the method if it takes it from somewhere else
        // (its own declaration, or a trait's).
        codebase
            .all_classlike_descendants
            .get(&class_name)
            .is_some_and(|descendants| {
                descendants.iter().any(|descendant| {
                    codebase
                        .classlike_infos
                        .get(descendant)
                        .and_then(|descendant_info| {
                            descendant_info.declaring_method_ids.get(&method_name)
                        })
                        .is_some_and(|declaring_class| *declaring_class != class_name)
                })
            })
    }
}
