use crate::t_atomic::{TGenericParam, TNamedObject};
use crate::{GenericParent, function_context::FunctionLikeIdentifier};
use crate::{
    classlike_info::{ClassLikeInfo, Variance},
    code_location::{FilePath, HPos},
    codebase_info::CodebaseInfo,
    data_flow::graph::{DataFlowGraph, GraphKind},
    t_atomic::{TAtomic, TVec},
    t_union::{TUnion, TypeNode},
};
use crate::{
    t_atomic::TDict,
    ttype::{
        add_optional_union_type, add_union_type,
        comparison::{type_comparison_result::TypeComparisonResult, union_type_comparator},
        get_arrayish_params, get_arraykey, get_mixed, get_mixed_any, get_mixed_maybe_from_loop,
        get_value_param, type_combiner,
        type_expander::{self, StaticClassType, TypeExpansionOptions},
        type_variable, wrap_atomic,
    },
};
use hakana_str::{Interner, StrId};
use indexmap::IndexMap;
use rustc_hash::{FxHashMap, FxHashSet};
use std::sync::Arc;

use super::{TemplateBound, TemplateResult, inferred_type_replacer};

/// What a type found at an invariant position says about the type parameter
/// that is declared there.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum InvariantEvidence {
    /// The parameter is that type: an `Out<num>` given for an `Out<T>`.
    Exact,
    /// The parameter is that type or its nullable form: an `Out<?int>` given
    /// for an `Out<?T>`.
    ExactOrNullable,
    /// The parameter has to include that type, but it can be wider: the type
    /// given is still open. A `Box<_>` that has only had an int put in it can
    /// become a `Box<num>`.
    LowerBound,
    /// The type is only a guess, used when there is nothing better.
    Guess,
}

#[derive(Copy, Clone, Debug)]
pub struct StandinOpts<'a> {
    pub calling_class: Option<StrId>,
    pub calling_function: Option<FunctionLikeIdentifier>,
    pub add_lower_bound: bool,  // false
    pub iteration_depth: usize, // 1
    pub appearance_depth: usize,
    /// The class or newtype whose invariant type argument is being matched,
    /// at any level above. Two types are equal only if all their parts are,
    /// so everything inside an invariant type argument is invariant too.
    pub invariant_in: Option<StrId>,
    /// What the input type can say about a type parameter in such a position.
    pub invariant_evidence: InvariantEvidence,
    pub closure_return_types: Option<&'a FxHashMap<(FilePath, u32), Vec<(TUnion, HPos)>>>,
}

/// The depth of a bound from a position that only asks for a subtype: the
/// parameter itself, or a covariant position such as `vec<T>`. Types that are
/// given outright (explicit and inherited type arguments) have depth 0.
const PLAIN_APPEARANCE_DEPTH: usize = 1;

impl Default for StandinOpts<'_> {
    fn default() -> Self {
        Self {
            calling_class: None,
            calling_function: None,
            add_lower_bound: true,
            iteration_depth: 1,
            appearance_depth: PLAIN_APPEARANCE_DEPTH,
            invariant_in: None,
            invariant_evidence: InvariantEvidence::Exact,
            closure_return_types: None,
        }
    }
}

pub fn replace(
    union_type: &TUnion,
    template_result: &mut TemplateResult,
    codebase: &CodebaseInfo,
    interner: &Interner,
    file_path: &FilePath,
    input_type: &Option<&TUnion>,
    input_arg_offset: Option<usize>,
    input_arg_pos: Option<HPos>,
    opts: StandinOpts,
) -> TUnion {
    let mut atomic_types = Vec::new();

    let mut original_atomic_types = union_type.types.clone();

    let mut input_type = input_type.cloned();
    let mut removed_null = false;
    let has_nullable_template = original_atomic_types.len() > 1
        && original_atomic_types
            .iter()
            .any(|t| matches!(t, TAtomic::TNull));

    if let Some(ref mut input_type) = input_type
        && has_nullable_template
        && input_type.is_mixed()
    {
        removed_null = true;
        original_atomic_types.retain(|t| !matches!(t, TAtomic::TNull));

        input_type.types = vec![match input_type.types[0] {
            TAtomic::TMixedWithFlags(any_mixed, _) => TAtomic::TMixedWithFlags(any_mixed, true),
            TAtomic::TMixed | TAtomic::TMixedFromLoopIsset => TAtomic::TMixedWithFlags(false, true),
            _ => TAtomic::TMixedWithFlags(true, true),
        }];
    }

    if let Some(ref mut input_type_inner) = input_type
        && !input_type_inner.is_single()
    {
        // here we want to subtract atomic types from the input type
        // when they're also in the union type, so those shared atomic
        // types will never be inferred as part of the generic type
        for original_atomic_type in &original_atomic_types {
            input_type_inner.remove_type(original_atomic_type);
        }

        if input_type_inner.types.is_empty() {
            return union_type.clone();
        }
    } else if let Some(ref input_type_inner) = input_type
        && matches!(input_type_inner.get_single(), TAtomic::TNull)
        && has_nullable_template
    {
        // a null input is wholly absorbed by the null part of `?T`,
        // so it should not bind the template
        return union_type.clone();
    }

    if has_nullable_template && let Some(ref mut input_type) = input_type {
        for atomic_type in &mut input_type.types {
            if let TAtomic::TGenericParam(TGenericParam { as_type, .. }) = atomic_type
                && as_type.types.len() > 1
                && as_type.types.iter().any(|t| matches!(t, TAtomic::TNull))
            {
                as_type.remove_type(&TAtomic::TNull);
            }
        }
    }

    let mut had_template = false;

    for atomic_type in original_atomic_types.iter() {
        atomic_types.extend(handle_atomic_standin(
            atomic_type,
            template_result,
            codebase,
            interner,
            file_path,
            &input_type.as_ref(),
            input_arg_offset,
            input_arg_pos,
            opts,
            &original_atomic_types,
            &mut had_template,
        ))
    }

    if atomic_types.is_empty() {
        return union_type.clone();
    }

    // null was only set aside so that it wouldn't be inferred as part of
    // the template: `?T` is still nullable whatever T stands for
    if removed_null {
        atomic_types.push(TAtomic::TNull);
    }

    let mut new_union_type = TUnion::new(if atomic_types.len() > 1 {
        type_combiner::combine(atomic_types, codebase, false)
    } else {
        atomic_types
    });

    new_union_type.ignore_falsable_issues = union_type.ignore_falsable_issues;

    if had_template {
        new_union_type.had_template = true;
    }

    new_union_type
}

impl StandinOpts<'_> {
    /// For the declared bound of a type parameter: `T as Out<Tk>`. The type
    /// given for T is a subtype of its bound, whatever position T is in.
    fn for_param_bound(self) -> Self {
        Self {
            iteration_depth: self.iteration_depth + 1,
            invariant_in: None,
            ..self
        }
    }

    /// For a type argument of a class or newtype.
    fn for_type_argument(self, name: &StrId, variance: Option<&Variance>) -> Self {
        Self {
            iteration_depth: self.iteration_depth + 1,
            invariant_in: self
                .invariant_in
                .or_else(|| matches!(variance, Some(Variance::Invariant)).then_some(*name)),
            ..self
        }
    }

    fn bound(
        &self,
        bound_type: TUnion,
        arg_offset: Option<usize>,
        pos: Option<HPos>,
    ) -> TemplateBound {
        let mut bound = TemplateBound {
            bound_type,
            appearance_depth: self.appearance_depth,
            arg_offset,
            equality_bound_classlike: None,
            equal_or_nullable: false,
            pos,
        };
        if self.invariant_in.is_some() && is_evidence(&bound.bound_type) {
            match self.invariant_evidence {
                InvariantEvidence::Exact => bound.equality_bound_classlike = self.invariant_in,
                InvariantEvidence::ExactOrNullable => {
                    bound.equality_bound_classlike = self.invariant_in;
                    bound.equal_or_nullable = true;
                }
                InvariantEvidence::LowerBound => bound.appearance_depth = PLAIN_APPEARANCE_DEPTH,
                InvariantEvidence::Guess => {}
            }
        }
        bound
    }
}

/// Whether a type argument was written or inferred, rather than filled in
/// because nothing is known about it.
pub fn is_evidence(ty: &TUnion) -> bool {
    !ty.is_nothing()
        && !type_variable::contains(ty)
        && !ty.any_child_node(|node| {
            matches!(
                node,
                TypeNode::Atomic(
                    TAtomic::TMixedWithFlags(true, _)
                        | TAtomic::TMixedFromLoopIsset
                        | TAtomic::TArraykey { from_any: true }
                        | TAtomic::TPlaceholder
                )
            )
        })
}

fn handle_atomic_standin(
    atomic_type: &TAtomic,
    template_result: &mut TemplateResult,
    codebase: &CodebaseInfo,
    interner: &Interner,
    file_path: &FilePath,
    input_type: &Option<&TUnion>,
    input_arg_offset: Option<usize>,
    input_arg_pos: Option<HPos>,
    opts: StandinOpts,
    union_atomic_types: &[TAtomic],
    had_template: &mut bool,
) -> Vec<TAtomic> {
    let normalized_key = if let TAtomic::TNamedObject(TNamedObject { name, .. }) = atomic_type {
        name.0.to_string()
    } else if let TAtomic::TTypeAlias { name, .. } = atomic_type {
        name.0.to_string()
    } else {
        atomic_type.get_key()
    };

    if let TAtomic::TGenericParam(TGenericParam {
        param_name,
        defining_entity,
        ..
    }) = atomic_type
        && let Some(template_type) = template_types_contains(
            &template_result.template_types.clone(),
            param_name,
            defining_entity,
        )
    {
        let opts = StandinOpts {
            invariant_evidence: match opts.invariant_evidence {
                InvariantEvidence::Exact if union_atomic_types.len() > 1 => {
                    InvariantEvidence::ExactOrNullable
                }
                evidence => evidence,
            },
            ..opts
        };
        return handle_template_param_standin(
            atomic_type,
            &normalized_key,
            template_type,
            template_result,
            codebase,
            interner,
            file_path,
            input_type,
            input_arg_offset,
            input_arg_pos,
            opts,
            had_template,
        );
    }

    if let TAtomic::TGenericClassname {
        param_name,
        defining_entity,
        ..
    }
    | TAtomic::TGenericClassPtr {
        param_name,
        defining_entity,
        ..
    } = atomic_type
        && template_types_contains(
            &template_result.template_types.clone(),
            param_name,
            defining_entity,
        )
        .is_some()
    {
        return handle_template_param_class_standin(
            atomic_type,
            template_result,
            codebase,
            interner,
            file_path,
            input_type,
            input_arg_offset,
            input_arg_pos,
            opts,
            union_atomic_types,
        );
    }

    if let TAtomic::TGenericTypename {
        param_name,
        defining_entity,
        ..
    } = atomic_type
        && template_types_contains(
            &template_result.template_types.clone(),
            param_name,
            defining_entity,
        )
        .is_some()
    {
        return handle_template_param_type_standin(
            atomic_type,
            template_result,
            codebase,
            interner,
            file_path,
            input_type,
            input_arg_offset,
            input_arg_pos,
            opts,
            union_atomic_types.len() == 1,
        );
    }

    let mut matching_input_types = Vec::new();

    let mut new_depth = opts.appearance_depth;

    if let Some(input_type) = input_type {
        if !input_type.is_mixed() {
            matching_input_types = find_matching_atomic_types_for_template(
                atomic_type,
                &normalized_key,
                codebase,
                file_path,
                input_type,
                &mut new_depth,
            );
        } else {
            matching_input_types.push(input_type.get_single().clone());
        }
    }

    if matching_input_types.is_empty() {
        let atomic_type = replace_atomic(
            atomic_type,
            template_result,
            codebase,
            interner,
            file_path,
            None,
            input_arg_offset,
            input_arg_pos,
            StandinOpts {
                iteration_depth: opts.iteration_depth + 1,
                ..opts
            },
        );

        return vec![atomic_type];
    }

    let mut atomic_types = Vec::new();

    for matching_input_type in matching_input_types {
        atomic_types.push(replace_atomic(
            atomic_type,
            template_result,
            codebase,
            interner,
            file_path,
            Some(matching_input_type),
            input_arg_offset,
            input_arg_pos,
            StandinOpts {
                appearance_depth: new_depth,
                ..opts
            },
        ))
    }

    atomic_types
}

fn replace_atomic(
    atomic_type: &TAtomic,
    template_result: &mut TemplateResult,
    codebase: &CodebaseInfo,
    interner: &Interner,
    file_path: &FilePath,
    input_type: Option<TAtomic>,
    input_arg_offset: Option<usize>,
    input_arg_pos: Option<HPos>,
    opts: StandinOpts,
) -> TAtomic {
    let mut atomic_type = atomic_type.clone();

    match atomic_type {
        TAtomic::TDict(TDict {
            ref mut known_items,
            ref mut params,
            ..
        }) => {
            if let Some(known_items) = known_items {
                for (offset, (_, property)) in Arc::make_mut(known_items).iter_mut() {
                    let input_type_param = if let Some(TAtomic::TDict(TDict {
                        known_items: Some(ref input_known_items),
                        ..
                    })) = input_type
                    {
                        if let Some((_, t)) = input_known_items.get(offset) {
                            Some((**t).clone())
                        } else {
                            None
                        }
                    } else {
                        None
                    };

                    *property = Arc::new(self::replace(
                        property,
                        template_result,
                        codebase,
                        interner,
                        file_path,
                        &input_type_param.as_ref(),
                        input_arg_offset,
                        input_arg_pos,
                        StandinOpts {
                            iteration_depth: opts.iteration_depth + 1,
                            ..opts
                        },
                    ));
                }
            } else if let Some(params) = params {
                let input_params = if let Some(TAtomic::TDict(TDict { .. })) = &input_type {
                    if !params.0.is_arraykey() || !params.1.is_mixed() {
                        get_arrayish_params(&input_type.unwrap(), codebase)
                    } else {
                        Some((get_arraykey(false), get_mixed()))
                    }
                } else {
                    None
                };

                *params.0 = self::replace(
                    &params.0,
                    template_result,
                    codebase,
                    interner,
                    file_path,
                    &if let Some(input_params) = &input_params {
                        Some(&input_params.0)
                    } else {
                        None
                    },
                    input_arg_offset,
                    input_arg_pos,
                    StandinOpts {
                        iteration_depth: opts.iteration_depth + 1,
                        ..opts
                    },
                );

                *params.1 = self::replace(
                    &params.1,
                    template_result,
                    codebase,
                    interner,
                    file_path,
                    &if let Some(input_params) = &input_params {
                        Some(&input_params.1)
                    } else {
                        None
                    },
                    input_arg_offset,
                    input_arg_pos,
                    StandinOpts {
                        iteration_depth: opts.iteration_depth + 1,
                        ..opts
                    },
                );
            }

            return atomic_type;
        }
        TAtomic::TVec(TVec {
            ref mut known_items,
            ref mut type_param,
            ..
        }) => {
            if let Some(known_items) = known_items {
                for (offset, (_, property)) in known_items {
                    let input_type_param = if let Some(TAtomic::TVec(TVec {
                        known_items: Some(ref input_known_items),
                        ..
                    })) = input_type
                    {
                        if let Some((_, t)) = input_known_items.get(offset) {
                            Some(t)
                        } else {
                            None
                        }
                    } else {
                        None
                    };

                    *property = self::replace(
                        property,
                        template_result,
                        codebase,
                        interner,
                        file_path,
                        &input_type_param,
                        input_arg_offset,
                        input_arg_pos,
                        StandinOpts {
                            iteration_depth: opts.iteration_depth + 1,
                            ..opts
                        },
                    );
                }
            } else {
                let input_param = if let Some(TAtomic::TVec(TVec { .. })) = &input_type {
                    get_value_param(&input_type.unwrap(), codebase)
                } else {
                    None
                };

                **type_param = self::replace(
                    type_param,
                    template_result,
                    codebase,
                    interner,
                    file_path,
                    &if let Some(input_param) = &input_param {
                        Some(input_param)
                    } else {
                        None
                    },
                    input_arg_offset,
                    input_arg_pos,
                    StandinOpts {
                        iteration_depth: opts.iteration_depth + 1,
                        ..opts
                    },
                );
            }

            return atomic_type;
        }
        TAtomic::TKeyset {
            ref mut type_param, ..
        } => {
            **type_param = self::replace(
                type_param,
                template_result,
                codebase,
                interner,
                file_path,
                &if let Some(TAtomic::TKeyset {
                    type_param: input_param,
                    ..
                }) = &input_type
                {
                    Some(input_param)
                } else {
                    None
                },
                input_arg_offset,
                input_arg_pos,
                StandinOpts {
                    iteration_depth: opts.iteration_depth + 1,
                    ..opts
                },
            );

            return atomic_type;
        }
        TAtomic::TAwaitable { ref mut value, .. } => {
            **value = self::replace(
                value,
                template_result,
                codebase,
                interner,
                file_path,
                &if let Some(TAtomic::TAwaitable {
                    value: input_param, ..
                }) = &input_type
                {
                    Some(input_param)
                } else {
                    None
                },
                input_arg_offset,
                input_arg_pos,
                StandinOpts {
                    iteration_depth: opts.iteration_depth + 1,
                    ..opts
                },
            );

            return atomic_type;
        }
        TAtomic::TNamedObject(TNamedObject {
            ref mut type_params,
            ref name,
            remapped_params,
            ..
        }) => {
            if let Some(type_params) = type_params {
                let mapped_type_params = if let Some(TAtomic::TNamedObject(TNamedObject {
                    type_params: Some(_),
                    ..
                })) = &input_type
                {
                    Some(get_mapped_generic_type_params(
                        codebase,
                        &Some(interner),
                        file_path,
                        &input_type.clone().unwrap(),
                        name,
                        remapped_params,
                    ))
                } else {
                    None
                };

                for (offset, type_param) in type_params.iter_mut().enumerate() {
                    let input_type_param = match &input_type {
                        Some(input_inner) => match input_inner {
                            TAtomic::TNamedObject(TNamedObject {
                                type_params: Some(input_type_parts),
                                ..
                            }) => input_type_parts.get(offset).cloned(),
                            TAtomic::TDict(TDict { .. })
                            | TAtomic::TVec(TVec { .. })
                            | TAtomic::TKeyset { .. } => {
                                let (key_param, value_param) =
                                    get_arrayish_params(input_inner, codebase).unwrap();

                                match name {
                                    &StrId::KEYED_CONTAINER | &StrId::KEYED_TRAVERSABLE => {
                                        if offset == 0 {
                                            Some(key_param)
                                        } else {
                                            Some(value_param)
                                        }
                                    }
                                    &crate::StrId::CONTAINER | &StrId::TRAVERSABLE => {
                                        Some(value_param)
                                    }
                                    _ => None,
                                }
                            }
                            TAtomic::TMixedFromLoopIsset => Some(get_mixed_maybe_from_loop(true)),
                            TAtomic::TMixed | TAtomic::TMixedWithFlags(..) => Some(get_mixed_any()),
                            _ => None,
                        },
                        _ => None,
                    };

                    let variance = codebase
                        .classlike_infos
                        .get(name)
                        .and_then(|classlike_info| classlike_info.generic_variance.get(&offset));

                    *type_param = self::replace(
                        type_param,
                        template_result,
                        codebase,
                        interner,
                        file_path,
                        &if let Some(mapped_type_params) = &mapped_type_params {
                            if let Some(matched) = mapped_type_params.get(offset) {
                                Some(&matched.1)
                            } else {
                                None
                            }
                        } else {
                            input_type_param.as_ref()
                        },
                        input_arg_offset,
                        input_arg_pos,
                        StandinOpts {
                            appearance_depth: opts.appearance_depth
                                + usize::from(!matches!(variance, Some(Variance::Covariant))),
                            ..opts.for_type_argument(name, variance)
                        },
                    );
                }
            }

            return atomic_type;
        }
        TAtomic::TTypeAlias {
            ref mut type_params,
            ref name,
            newtype,
            ..
        } => {
            if let Some(type_params) = type_params {
                let mapped_type_params = if let Some(TAtomic::TTypeAlias {
                    type_params: Some(input_type_params),
                    name: input_name,
                    ..
                }) = &input_type
                {
                    if input_name == name {
                        Some(input_type_params)
                    } else {
                        None
                    }
                } else {
                    None
                };

                for (offset, type_param) in type_params.iter_mut().enumerate() {
                    let variance = codebase
                        .type_definitions
                        .get(name)
                        .filter(|_| newtype)
                        .and_then(|definition| definition.generic_variance.get(&offset));

                    *type_param = self::replace(
                        type_param,
                        template_result,
                        codebase,
                        interner,
                        file_path,
                        &if let Some(mapped_type_params) = &mapped_type_params {
                            mapped_type_params.get(offset)
                        } else {
                            None
                        },
                        input_arg_offset,
                        input_arg_pos,
                        opts.for_type_argument(name, variance),
                    );
                }
            }

            return atomic_type;
        }
        TAtomic::TClosure(ref mut closure) => {
            for (offset, param) in closure.params.iter_mut().enumerate() {
                let input_type_param = if let Some(TAtomic::TClosure(input_closure)) = &input_type {
                    if let Some(param) = input_closure.params.get(offset) {
                        &param.signature_type
                    } else {
                        &None
                    }
                } else {
                    &None
                };

                if let Some(ref mut param_type) = param.signature_type {
                    **param_type = self::replace(
                        param_type,
                        template_result,
                        codebase,
                        interner,
                        file_path,
                        &if let Some(input_type_param) = input_type_param {
                            Some(input_type_param)
                        } else {
                            None
                        },
                        input_arg_offset,
                        input_arg_pos,
                        StandinOpts {
                            // equal types have equal params
                            add_lower_bound: !opts.add_lower_bound || opts.invariant_in.is_some(),
                            ..opts
                        },
                    );
                }
            }

            if let Some(ref mut return_type) = closure.return_type {
                if let Some(TAtomic::TClosure(input_closure)) = &input_type
                    && let Some(returns) = opts
                        .closure_return_types
                        .and_then(|returns| returns.get(&input_closure.closure_id))
                    && !returns.is_empty()
                {
                    // Each return contributes its own bound and source location.
                    // Combining them first would move diagnostics (and FIXME
                    // matching) to the enclosing lambda expression.
                    let mut replaced_return = None;
                    for (input_return, return_pos) in returns {
                        let replacement = self::replace(
                            return_type,
                            template_result,
                            codebase,
                            interner,
                            file_path,
                            &Some(input_return),
                            input_arg_offset,
                            Some(*return_pos),
                            StandinOpts {
                                iteration_depth: opts.iteration_depth + 1,
                                ..opts
                            },
                        );
                        replaced_return = Some(add_optional_union_type(
                            replacement,
                            replaced_return.as_ref(),
                            codebase,
                        ));
                    }
                    *return_type = replaced_return.unwrap();
                    return atomic_type;
                }
                *return_type = self::replace(
                    return_type,
                    template_result,
                    codebase,
                    interner,
                    file_path,
                    &if let Some(TAtomic::TClosure(input_closure)) = &input_type {
                        input_closure.return_type.as_ref()
                    } else {
                        None
                    },
                    input_arg_offset,
                    input_arg_pos,
                    StandinOpts {
                        iteration_depth: opts.iteration_depth + 1,
                        ..opts
                    },
                );
            }

            return atomic_type;
        }
        TAtomic::TClassname { ref mut as_type } => {
            **as_type = replace_atomic(
                as_type,
                template_result,
                codebase,
                interner,
                file_path,
                if let Some(TAtomic::TClassname {
                    as_type: input_as_type,
                }) = input_type
                {
                    Some(*input_as_type)
                } else {
                    None
                },
                input_arg_offset,
                input_arg_pos,
                opts,
            );

            return atomic_type;
        }
        TAtomic::TClassPtr { ref mut as_type } => {
            **as_type = replace_atomic(
                as_type,
                template_result,
                codebase,
                interner,
                file_path,
                if let Some(TAtomic::TClassPtr {
                    as_type: input_as_type,
                }) = input_type
                {
                    Some(*input_as_type)
                } else {
                    None
                },
                input_arg_offset,
                input_arg_pos,
                opts,
            );

            return atomic_type;
        }
        TAtomic::TTypename { ref mut as_type } => {
            **as_type = replace_atomic(
                as_type,
                template_result,
                codebase,
                interner,
                file_path,
                if let Some(TAtomic::TTypename {
                    as_type: input_as_type,
                }) = input_type
                {
                    Some(*input_as_type)
                } else {
                    None
                },
                input_arg_offset,
                input_arg_pos,
                opts,
            );

            return atomic_type;
        }
        _ => (),
    }

    atomic_type.clone()
}

/// Whether a type parameter of the class the call is made in stands for
/// itself. That is the case when the method is called on `$this`, but not on
/// another object whose type gives the parameter a value: inside
/// `Builder<TFields>`, a `JoinClause<TFields, TJoined>` that extends
/// `Builder<TJoined>` has TJoined for Builder's TFields.
fn is_calling_class_param(
    opts: &StandinOpts,
    template_result: &TemplateResult,
    param_name: &StrId,
    defining_entity: &GenericParent,
) -> bool {
    let Some(calling_class) = opts.calling_class else {
        return false;
    };

    if defining_entity != &GenericParent::ClassLike(calling_class) {
        return false;
    }

    let is_param_itself = |given_type: &TUnion| {
        given_type.types.iter().all(|given_atomic| {
            matches!(
                given_atomic,
                TAtomic::TGenericParam(TGenericParam {
                    param_name: given_param_name,
                    defining_entity: given_defining_entity,
                    ..
                }) if given_param_name == param_name && given_defining_entity == defining_entity
            )
        })
    };

    // Only the pass that maps the object's class type params onto the
    // method's signature may replace the parameter: elsewhere it can be the
    // caller's own, in the type of an argument.
    !(template_result.readonly
        && template_result
            .template_types
            .get(param_name)
            .and_then(|mapped_types| {
                mapped_types
                    .iter()
                    .find(|(entity, _)| entity == defining_entity)
            })
            .is_some_and(|(_, mapped_type)| !is_param_itself(mapped_type)))
}

/// A bound can mention the param it bounds (`T as Model<T>`). The type given
/// for T is then checked against the bound with that type in T's place:
/// a `TRelated as Model<TRelated>` is a `Model<TRelated>`. Standing the bound
/// in for the T inside it would never end.
fn replace_param_in_own_bound(
    bound: &mut TUnion,
    param_name: &StrId,
    defining_entity: &GenericParent,
    input_type: &TUnion,
    codebase: &CodebaseInfo,
) {
    let is_param = |node: &TypeNode<'_>| {
        matches!(
            node,
            TypeNode::Atomic(TAtomic::TGenericParam(TGenericParam {
                param_name: bound_param_name,
                defining_entity: bound_defining_entity,
                ..
            })) if bound_param_name == param_name && bound_defining_entity == defining_entity
        )
    };

    if input_type.is_mixed() || input_type.is_nothing() || !bound.any_child_node(is_param) {
        return;
    }

    let mut input_bounds = FxHashMap::default();
    input_bounds.insert(*defining_entity, input_type.clone());
    let mut lower_bounds = IndexMap::new();
    lower_bounds.insert(*param_name, input_bounds);

    *bound = inferred_type_replacer::replace(
        bound,
        &TemplateResult::new(IndexMap::new(), lower_bounds),
        codebase,
    );
}

fn handle_template_param_standin(
    atomic_type: &TAtomic,
    normalized_key: &String,
    template_type: &TUnion,
    template_result: &mut TemplateResult,
    codebase: &CodebaseInfo,
    interner: &Interner,
    file_path: &FilePath,
    input_type: &Option<&TUnion>,
    input_arg_offset: Option<usize>,
    input_arg_pos: Option<HPos>,
    opts: StandinOpts,
    had_template: &mut bool,
) -> Vec<TAtomic> {
    let (param_name, defining_entity, as_type) = if let TAtomic::TGenericParam(TGenericParam {
        param_name,
        defining_entity,
        as_type,
        ..
    }) = atomic_type
    {
        (param_name, defining_entity, as_type)
    } else {
        panic!()
    };

    if is_calling_class_param(&opts, template_result, param_name, defining_entity) {
        return vec![atomic_type.clone()];
    }

    if &template_type.get_id(None) == normalized_key {
        return template_type.clone().types;
    }

    let mut replacement_type = template_type.clone();

    let param_name_key = *param_name;

    let mut atomic_types = Vec::new();

    if replacement_type.is_mixed() && !as_type.is_mixed() {
        for as_atomic_type in &as_type.types {
            if let TAtomic::TArraykey { from_any: false } = as_atomic_type {
                atomic_types.push(TAtomic::TArraykey { from_any: true });
            } else {
                atomic_types.push(as_atomic_type.clone());
            }
        }
    } else {
        type_expander::expand_union(
            codebase,
            &Some(interner),
            file_path,
            &mut replacement_type,
            &TypeExpansionOptions {
                self_class: opts.calling_class,
                static_class_type: if let Some(c) = opts.calling_class {
                    StaticClassType::Name(c)
                } else {
                    StaticClassType::None
                },

                expand_templates: false,

                ..Default::default()
            },
            &mut DataFlowGraph::new(GraphKind::FunctionBody),
            &mut 0,
        );

        if let Some(input_type) = input_type {
            replace_param_in_own_bound(
                &mut replacement_type,
                param_name,
                defining_entity,
                input_type,
                codebase,
            );
        }

        if opts.iteration_depth < 15 && replacement_type.has_template_types() {
            replacement_type = self::replace(
                &replacement_type,
                template_result,
                codebase,
                interner,
                file_path,
                input_type,
                input_arg_offset,
                input_arg_pos,
                opts.for_param_bound(),
            );
        }

        for replacement_atomic_type in &replacement_type.types {
            let mut replacements_found = false;

            if let TAtomic::TGenericParam(TGenericParam {
                defining_entity: replacement_defining_entity,
                as_type: replacement_as_type,
                ..
            }) = replacement_atomic_type
                && (opts.calling_class.is_none()
                    || replacement_defining_entity
                        != &GenericParent::ClassLike(opts.calling_class.unwrap()))
                && match opts.calling_function {
                    Some(FunctionLikeIdentifier::Function(calling_function)) => {
                        replacement_defining_entity
                            != &GenericParent::FunctionLike(calling_function)
                    }
                    // When the object's class type params are mapped onto
                    // the method's signature, a type param of the calling
                    // method stands for itself: JoinClause<TFields, TJoined>
                    // takes a Column<TJoined, _>, not a Column<mixed, _>
                    Some(FunctionLikeIdentifier::Method(_, calling_method)) => {
                        !template_result.readonly
                            || replacement_defining_entity
                                != &GenericParent::FunctionLike(calling_method)
                    }
                    Some(_) => {
                        panic!()
                    }
                    None => true,
                }
            {
                for nested_type_atomic in &replacement_as_type.types {
                    replacements_found = true;
                    atomic_types.push(nested_type_atomic.clone());
                }
            }

            if !replacements_found {
                atomic_types.push(replacement_atomic_type.clone());
            }

            *had_template = true;
        }
    }

    let mut matching_input_keys = Vec::new();

    let mut as_type = as_type.clone();

    type_expander::expand_union(
        codebase,
        &Some(interner),
        file_path,
        &mut as_type,
        &TypeExpansionOptions {
            self_class: opts.calling_class,
            static_class_type: if let Some(c) = opts.calling_class {
                StaticClassType::Name(c)
            } else {
                StaticClassType::None
            },

            expand_templates: false,

            ..Default::default()
        },
        &mut DataFlowGraph::new(GraphKind::FunctionBody),
        &mut 0,
    );

    if let Some(input_type) = input_type {
        replace_param_in_own_bound(
            &mut as_type,
            param_name,
            defining_entity,
            input_type,
            codebase,
        );
    }

    let as_type = self::replace(
        &as_type,
        template_result,
        codebase,
        interner,
        file_path,
        input_type,
        input_arg_offset,
        input_arg_pos,
        opts.for_param_bound(),
    );

    if let Some(input_type) = input_type
        && !template_result.readonly
        && (as_type.is_mixed()
            || union_type_comparator::can_be_contained_by(
                codebase,
                file_path,
                input_type,
                &as_type,
                false,
                false,
                &mut matching_input_keys,
            ))
    {
        let mut input_type = (*input_type).clone();

        if !matching_input_keys.is_empty() {
            for atomic in &input_type.clone().types {
                if !matching_input_keys.contains(&atomic.get_key()) {
                    input_type.remove_type(atomic);
                }
            }
        }

        if !opts.add_lower_bound {
            return input_type.types.clone();
        }

        let bound = opts.bound(
            input_type.generalize_literals(),
            input_arg_offset,
            input_arg_pos,
        );
        let bounds = template_result
            .lower_bounds
            .entry(param_name_key)
            .or_default()
            .entry(*defining_entity)
            .or_default();
        if !bounds.contains(&bound) {
            bounds.push(bound);
        }
    }

    atomic_types
}

/// Record what a class or type name says about a type parameter. The names
/// given for one parameter are combined, whatever their depths. A name never
/// changes the type of a parameter that an invariant position fixes.
fn insert_class_bound(
    template_result: &mut TemplateResult,
    param_name: &StrId,
    defining_entity: &GenericParent,
    mut bound: TemplateBound,
    codebase: &CodebaseInfo,
) {
    let bounds = template_result
        .lower_bounds
        .entry(*param_name)
        .or_default()
        .entry(*defining_entity)
        .or_default();

    // The type was given outright: a name does not change it.
    if bounds.iter().any(|bound| bound.appearance_depth == 0) {
        return;
    }

    if bound.equality_bound_classlike.is_none() {
        let (equalities, others): (Vec<_>, Vec<_>) = std::mem::take(bounds)
            .into_iter()
            .partition(|bound| bound.equality_bound_classlike.is_some());
        *bounds = equalities;
        if !others.is_empty() {
            bound.bound_type = add_union_type(
                bound.bound_type,
                &get_most_specific_type_from_bounds(&others, codebase),
                codebase,
                false,
            );
        }
    }

    if !bounds.contains(&bound) {
        bounds.push(bound);
    }
}

fn handle_template_param_class_standin(
    atomic_type: &TAtomic,
    template_result: &mut TemplateResult,
    codebase: &CodebaseInfo,
    interner: &Interner,
    file_path: &FilePath,
    input_type: &Option<&TUnion>,
    input_arg_offset: Option<usize>,
    input_arg_pos: Option<HPos>,
    opts: StandinOpts,
    union_atomic_types: &[TAtomic],
) -> Vec<TAtomic> {
    if let TAtomic::TGenericClassname {
        defining_entity,
        as_type,
        param_name,
        ..
    }
    | TAtomic::TGenericClassPtr {
        defining_entity,
        as_type,
        param_name,
        ..
    } = atomic_type
    {
        let is_class_ptr = matches!(atomic_type, TAtomic::TGenericClassPtr { .. });
        let mut atomic_type_as = *as_type.clone();
        if is_calling_class_param(&opts, template_result, param_name, defining_entity) {
            return vec![atomic_type.clone()];
        }

        let mut atomic_types = vec![];

        if let Some(input_type) = if let Some(input_type) = input_type {
            if !template_result.readonly {
                Some(input_type)
            } else {
                None
            }
        } else {
            None
        } {
            let mut valid_input_atomic_types = vec![];

            for input_atomic_type in &input_type.types {
                if let TAtomic::TLiteralClassname { name } | TAtomic::TLiteralClassPtr { name } =
                    input_atomic_type
                {
                    valid_input_atomic_types.push(if codebase.enum_exists(name) {
                        TAtomic::TEnum {
                            name: *name,
                            as_type: None,
                            underlying_type: None,
                        }
                    } else {
                        TAtomic::TNamedObject(TNamedObject {
                            name: *name,
                            type_params: None,
                            is_this: false,
                            remapped_params: false,
                        })
                    });
                } else if let TAtomic::TGenericClassname {
                    param_name,
                    as_type,
                    defining_entity,
                    ..
                }
                | TAtomic::TGenericClassPtr {
                    param_name,
                    defining_entity,
                    as_type,
                } = input_atomic_type
                {
                    valid_input_atomic_types.push(TAtomic::TGenericParam(TGenericParam {
                        param_name: *param_name,
                        as_type: Box::new(wrap_atomic(*as_type.clone())),
                        defining_entity: *defining_entity,
                    }));
                } else if let TAtomic::TClassname {
                    as_type: atomic_type_as,
                }
                | TAtomic::TClassPtr {
                    as_type: atomic_type_as,
                } = input_atomic_type
                {
                    valid_input_atomic_types.push((**atomic_type_as).clone());
                }
            }

            let generic_param = if !valid_input_atomic_types.is_empty() {
                Some(TUnion::new(valid_input_atomic_types))
            } else {
                // Inputs accepted by other union members should not bind this
                // template, e.g. an int passed to classname<T> | int. Otherwise
                // use any, including for class<T> | classname<T> and nullable
                // classlike parameters whose input gives us no class type.
                let other_union_types = TUnion::new(
                    union_atomic_types
                        .iter()
                        .filter(|t| {
                            !matches!(
                                t,
                                TAtomic::TGenericClassname { .. }
                                    | TAtomic::TGenericClassPtr { .. }
                            )
                        })
                        .cloned()
                        .collect(),
                );

                if !other_union_types.types.is_empty()
                    && union_type_comparator::is_contained_by(
                        codebase,
                        file_path,
                        input_type,
                        &other_union_types,
                        false,
                        false,
                        true, // Check other templates against their bounds.
                        &mut TypeComparisonResult::new(),
                    )
                {
                    None
                } else {
                    Some(get_mixed_any())
                }
            };

            // sometimes templated class-strings can contain nested templates
            // in the as type that need to be resolved as well.

            let as_type_union = self::replace(
                &TUnion::new(vec![atomic_type_as.clone()]),
                template_result,
                codebase,
                interner,
                file_path,
                &generic_param.as_ref(),
                input_arg_offset,
                input_arg_pos,
                opts.for_param_bound(),
            );

            atomic_type_as = if as_type_union.is_single() {
                as_type_union.get_single().clone()
            } else {
                TAtomic::TObject
            };

            if let Some(generic_param) = generic_param {
                // The type of one name says little about an invariant position
                let names_type = input_type.types.iter().all(|atomic| {
                    matches!(
                        atomic,
                        TAtomic::TClassname { .. }
                            | TAtomic::TClassPtr { .. }
                            | TAtomic::TGenericClassname { .. }
                            | TAtomic::TGenericClassPtr { .. }
                    )
                });
                let bound = StandinOpts {
                    invariant_evidence: if names_type {
                        opts.invariant_evidence
                    } else {
                        InvariantEvidence::Guess
                    },
                    ..opts
                }
                .bound(generic_param, input_arg_offset, input_arg_pos);
                insert_class_bound(
                    template_result,
                    param_name,
                    defining_entity,
                    bound,
                    codebase,
                );
            }
        } else {
            let template_type = template_result
                .template_types
                .get(param_name)
                .unwrap()
                .iter()
                .filter(|(e, _)| e == defining_entity)
                .map(|(_, v)| v)
                .next()
                .unwrap();

            for template_atomic_type in &template_type.types {
                if let TAtomic::TNamedObject(TNamedObject { .. }) | TAtomic::TObject =
                    &template_atomic_type
                {
                    if is_class_ptr {
                        atomic_types.push(TAtomic::TClassPtr {
                            as_type: Box::new(template_atomic_type.clone()),
                        });
                    } else {
                        atomic_types.push(TAtomic::TClassname {
                            as_type: Box::new(template_atomic_type.clone()),
                        });
                    }
                }
            }
        }

        if atomic_types.is_empty() {
            if let TAtomic::TGenericParam(TGenericParam {
                param_name,
                defining_entity,
                ..
            }) = &atomic_type_as
            {
                if is_class_ptr {
                    atomic_types.push(TAtomic::TGenericClassPtr {
                        param_name: *param_name,
                        as_type: Box::new(atomic_type_as.clone()),
                        defining_entity: *defining_entity,
                    });
                } else {
                    atomic_types.push(TAtomic::TGenericClassname {
                        param_name: *param_name,
                        as_type: Box::new(atomic_type_as.clone()),
                        defining_entity: *defining_entity,
                    });
                }
            } else if is_class_ptr {
                atomic_types.push(TAtomic::TClassPtr {
                    as_type: Box::new(atomic_type_as),
                });
            } else {
                atomic_types.push(TAtomic::TClassname {
                    as_type: Box::new(atomic_type_as),
                });
            }
        }

        atomic_types
    } else {
        panic!();
    }
}

fn handle_template_param_type_standin(
    atomic_type: &TAtomic,
    template_result: &mut TemplateResult,
    codebase: &CodebaseInfo,
    interner: &Interner,
    file_path: &FilePath,
    input_type: &Option<&TUnion>,
    input_arg_offset: Option<usize>,
    input_arg_pos: Option<HPos>,
    opts: StandinOpts,
    use_mixed_fallback: bool,
) -> Vec<TAtomic> {
    if let TAtomic::TGenericTypename {
        defining_entity,
        as_type,
        param_name,
        ..
    } = atomic_type
    {
        let mut atomic_type_as = *as_type.clone();
        if is_calling_class_param(&opts, template_result, param_name, defining_entity) {
            return vec![atomic_type.clone()];
        }

        let mut atomic_types = vec![];

        if let Some(input_type) = if let Some(input_type) = input_type {
            if !template_result.readonly {
                Some(input_type)
            } else {
                None
            }
        } else {
            None
        } {
            let mut valid_input_atomic_types = vec![];

            for input_atomic_type in &input_type.types {
                if let TAtomic::TLiteralClassname { name } | TAtomic::TLiteralClassPtr { name } =
                    input_atomic_type
                {
                    valid_input_atomic_types
                        .extend(get_actual_type_from_literal(name, codebase, file_path));
                } else if let TAtomic::TGenericTypename {
                    param_name,
                    as_type,
                    defining_entity,
                    ..
                } = input_atomic_type
                {
                    valid_input_atomic_types.push(TAtomic::TGenericParam(TGenericParam {
                        param_name: *param_name,
                        as_type: Box::new(wrap_atomic(*as_type.clone())),
                        defining_entity: *defining_entity,
                    }));
                } else if let TAtomic::TTypename { .. } = input_atomic_type {
                    valid_input_atomic_types.push(atomic_type_as.clone());
                }
            }

            let generic_param = if !valid_input_atomic_types.is_empty() {
                Some(TUnion::new(valid_input_atomic_types))
            } else if use_mixed_fallback {
                Some(get_mixed_any())
            } else {
                None
            };

            // sometimes templated class-strings can contain nested templates
            // in the as type that need to be resolved as well.

            let as_type_union = self::replace(
                &TUnion::new(vec![atomic_type_as.clone()]),
                template_result,
                codebase,
                interner,
                file_path,
                &generic_param.as_ref(),
                input_arg_offset,
                input_arg_pos,
                opts.for_param_bound(),
            );

            atomic_type_as = if as_type_union.is_single() {
                as_type_union.get_single().clone()
            } else {
                TAtomic::TObject
            };

            if let Some(generic_param) = generic_param {
                // The type of one name says little about an invariant position
                let names_type = input_type
                    .types
                    .iter()
                    .all(|atomic| matches!(atomic, TAtomic::TGenericTypename { .. }));
                let bound = StandinOpts {
                    invariant_evidence: if names_type {
                        opts.invariant_evidence
                    } else {
                        InvariantEvidence::Guess
                    },
                    ..opts
                }
                .bound(generic_param, input_arg_offset, input_arg_pos);
                insert_class_bound(
                    template_result,
                    param_name,
                    defining_entity,
                    bound,
                    codebase,
                );
            }
        } else {
            let template_type = template_result
                .template_types
                .get(param_name)
                .unwrap()
                .iter()
                .filter(|(e, _)| e == defining_entity)
                .map(|(_, v)| v)
                .next()
                .unwrap();

            for template_atomic_type in &template_type.types {
                atomic_types.push(TAtomic::TTypename {
                    as_type: Box::new(template_atomic_type.clone()),
                });
            }
        }

        if atomic_types.is_empty() {
            if let TAtomic::TGenericParam(TGenericParam {
                param_name,
                defining_entity,
                ..
            }) = &atomic_type_as
            {
                atomic_types.push(TAtomic::TGenericTypename {
                    param_name: *param_name,
                    as_type: Box::new(atomic_type_as.clone()),
                    defining_entity: *defining_entity,
                });
            } else {
                atomic_types.push(TAtomic::TTypename {
                    as_type: Box::new(atomic_type_as),
                });
            }
        }

        atomic_types
    } else {
        panic!();
    }
}

pub fn get_actual_type_from_literal(
    name: &StrId,
    codebase: &CodebaseInfo,
    file_path: &FilePath,
) -> Vec<TAtomic> {
    if let Some(typedefinition_info) = codebase.type_definitions.get(name) {
        // A runtime name such as Result::class supplies no generic arguments.
        // Its declaration's parameters are untyped here, not rigid parameters
        // belonging to the caller.
        let templates = TemplateResult::new(
            IndexMap::new(),
            typedefinition_info
                .template_types
                .iter()
                .map(|(name, parents)| {
                    (
                        *name,
                        parents
                            .iter()
                            .map(|(parent, _)| (*parent, get_mixed_any()))
                            .collect(),
                    )
                })
                .collect(),
        );
        if typedefinition_info.newtype_file.is_some() {
            vec![TAtomic::TTypeAlias {
                name: *name,
                type_params: (!typedefinition_info.template_types.is_empty())
                    .then(|| vec![get_mixed_any(); typedefinition_info.template_types.len()]),
                as_type: typedefinition_info
                    .as_type
                    .as_ref()
                    .map(|t| Box::new(inferred_type_replacer::replace(t, &templates, codebase))),
                newtype: true,
            }]
        } else {
            let mut actual_type = inferred_type_replacer::replace(
                &typedefinition_info.actual_type,
                &templates,
                codebase,
            );
            // Typedef declarations may refer to further aliases or case
            // types. Expand those before they become inferred lower bounds.
            type_expander::expand_union(
                codebase,
                &None,
                file_path,
                &mut actual_type,
                &TypeExpansionOptions {
                    expand_templates: false,
                    ..Default::default()
                },
                &mut DataFlowGraph::new(GraphKind::FunctionBody),
                &mut 0,
            );
            actual_type
                .types
                .into_iter()
                .map(|mut t| match t {
                    TAtomic::TDict(TDict {
                        known_items: Some(_),
                        ref mut shape_name,
                        ..
                    }) => {
                        *shape_name = Some((*name, None));
                        t
                    }
                    _ => t,
                })
                .collect()
        }
    } else if codebase.classlike_infos.contains_key(name) {
        vec![TAtomic::TNamedObject(TNamedObject {
            name: *name,
            type_params: None,
            is_this: false,
            remapped_params: false,
        })]
    } else {
        vec![]
    }
}

/// The type arguments that a class passes to an ancestor, for a class that is
/// named without type arguments of its own. Its own type parameters are then
/// untyped: they are not the caller's.
fn get_untyped_extended_params(
    classlike_info: &ClassLikeInfo,
    extended_params: &IndexMap<StrId, Arc<TUnion>>,
    codebase: &CodebaseInfo,
) -> Vec<TUnion> {
    if classlike_info.template_types.is_empty() {
        return extended_params.values().map(|v| (**v).clone()).collect();
    }

    let templates = TemplateResult::new(
        IndexMap::new(),
        classlike_info
            .template_types
            .iter()
            .map(|(name, parents)| {
                (
                    *name,
                    parents
                        .iter()
                        .map(|(parent, _)| (*parent, get_mixed_any()))
                        .collect(),
                )
            })
            .collect(),
    );

    extended_params
        .values()
        .map(|v| inferred_type_replacer::replace(v, &templates, codebase))
        .collect()
}

fn template_types_contains<'a>(
    template_types: &'a IndexMap<StrId, Vec<(GenericParent, Arc<TUnion>)>>,
    param_name: &StrId,
    defining_entity: &GenericParent,
) -> Option<&'a Arc<TUnion>> {
    if let Some(mapped_classes) = template_types.get(param_name) {
        return mapped_classes
            .iter()
            .filter(|(e, _)| e == defining_entity)
            .map(|(_, v)| v)
            .next();
    }

    None
}

/**
   This method attempts to find bits of the input type (normally the argument type of a method call)
   that match the base type (normally the param type of the method). These matches are used to infer
   more template types

   Example: when passing `vec<string>` to a function that expects `array<T>`, a rule in this method
   identifies the matching atomic types for `T` as `string`
*/
fn find_matching_atomic_types_for_template(
    base_type: &TAtomic,
    normalized_key: &String,
    codebase: &CodebaseInfo,
    file_path: &FilePath,
    input_type: &TUnion,
    depth: &mut usize,
) -> Vec<TAtomic> {
    let mut matching_atomic_types = Vec::new();

    for atomic_input_type in &input_type.types {
        match (atomic_input_type, base_type) {
            (TAtomic::TClosure(_), TAtomic::TClosure(_)) => {
                matching_atomic_types.push(atomic_input_type.clone());
                continue;
            }
            (
                TAtomic::TDict(TDict { .. }) | TAtomic::TVec(TVec { .. }) | TAtomic::TKeyset { .. },
                TAtomic::TNamedObject(TNamedObject { name, .. }),
            ) => {
                if is_array_container(name) {
                    matching_atomic_types.push(atomic_input_type.clone());
                    continue;
                }
            }
            (
                TAtomic::TLiteralClassname {
                    name: atomic_class_name,
                }
                | TAtomic::TLiteralClassPtr {
                    name: atomic_class_name,
                },
                TAtomic::TClassname {
                    as_type: base_as_type,
                    ..
                }
                | TAtomic::TClassPtr {
                    as_type: base_as_type,
                },
            ) => {
                if let TAtomic::TNamedObject(TNamedObject {
                    name: base_as_value,
                    ..
                }) = &**base_as_type
                {
                    let classlike_info = codebase.classlike_infos.get(atomic_class_name);

                    if let Some(classlike_info) = classlike_info
                        && let Some(extended_params) =
                            classlike_info.template_extended_params.get(base_as_value)
                    {
                        *depth += 1;

                        matching_atomic_types.push(TAtomic::TClassname {
                            as_type: Box::new(TAtomic::TNamedObject(TNamedObject {
                                name: *base_as_value,
                                type_params: Some(get_untyped_extended_params(
                                    classlike_info,
                                    extended_params,
                                    codebase,
                                )),
                                is_this: false,
                                remapped_params: false,
                            })),
                        });
                        continue;
                    }
                }
            }
            (
                TAtomic::TNamedObject(TNamedObject {
                    name: input_name,
                    type_params: input_type_params,
                    ..
                }),
                TAtomic::TNamedObject(TNamedObject {
                    name: base_name, ..
                }),
            ) => {
                if input_name == base_name {
                    matching_atomic_types.push(atomic_input_type.clone());
                    continue;
                }

                let classlike_info = if let Some(c) = codebase.classlike_infos.get(input_name) {
                    c
                } else {
                    matching_atomic_types.push(TAtomic::TObject);
                    continue;
                };

                if input_type_params.is_some()
                    && classlike_info
                        .template_extended_params
                        .contains_key(base_name)
                {
                    matching_atomic_types.push(atomic_input_type.clone());
                    continue;
                }

                if let Some(extended_params) =
                    classlike_info.template_extended_params.get(base_name)
                {
                    matching_atomic_types.push(TAtomic::TNamedObject(TNamedObject {
                        name: *input_name,
                        type_params: Some(get_untyped_extended_params(
                            classlike_info,
                            extended_params,
                            codebase,
                        )),
                        is_this: false,
                        remapped_params: false,
                    }));
                    continue;
                }
            }
            (
                TAtomic::TGenericParam(TGenericParam {
                    param_name: input_name,
                    defining_entity: input_defining_entity,
                    as_type: input_as_type,
                    ..
                }),
                TAtomic::TGenericParam(TGenericParam {
                    param_name: base_name,
                    defining_entity: base_defining_entity,
                    ..
                }),
            ) => {
                if input_name == base_name && input_defining_entity == base_defining_entity {
                    matching_atomic_types.push(atomic_input_type.clone());
                    continue;
                }

                matching_atomic_types.extend(find_matching_atomic_types_for_template(
                    base_type,
                    normalized_key,
                    codebase,
                    file_path,
                    input_as_type,
                    depth,
                ));
            }
            (TAtomic::TGenericParam(TGenericParam { as_type, .. }), _) => {
                matching_atomic_types.extend(find_matching_atomic_types_for_template(
                    base_type,
                    normalized_key,
                    codebase,
                    file_path,
                    as_type,
                    depth,
                ));
            }
            (
                TAtomic::TTypeAlias {
                    name: input_name,
                    as_type: Some(as_type),
                    ..
                },
                _,
            ) => {
                if let TAtomic::TTypeAlias {
                    name: base_name, ..
                } = base_type
                    && input_name == base_name
                {
                    matching_atomic_types.push(atomic_input_type.clone());
                    continue;
                }

                matching_atomic_types.extend(find_matching_atomic_types_for_template(
                    base_type,
                    normalized_key,
                    codebase,
                    file_path,
                    as_type,
                    depth,
                ));
            }
            (
                TAtomic::TEnumClassLabel {
                    class_name,
                    member_name,
                },
                TAtomic::TTypeAlias {
                    name: StrId::ENUM_CLASS_LABEL,
                    type_params: Some(base_type_params),
                    ..
                },
            ) => {
                let enum_type = if let Some(class_name) = class_name {
                    TAtomic::TNamedObject(TNamedObject {
                        name: *class_name,
                        type_params: None,
                        is_this: false,
                        remapped_params: false,
                    })
                } else {
                    base_type_params[0].get_single().clone()
                };

                if let TAtomic::TNamedObject(TNamedObject {
                    name: enum_name, ..
                }) = &enum_type
                    && let Some(classlike_info) = codebase.classlike_infos.get(enum_name)
                    && let Some(constant_info) = classlike_info.constants.get(member_name)
                {
                    let provided_type = constant_info.provided_type.as_ref().unwrap().get_single();

                    if let TAtomic::TTypeAlias {
                        type_params: Some(type_params),
                        ..
                    } = provided_type
                    {
                        let mut value_type = type_params[1].clone();
                        type_expander::expand_union(
                            codebase,
                            &None,
                            file_path,
                            &mut value_type,
                            &TypeExpansionOptions {
                                expand_templates: false,
                                ..Default::default()
                            },
                            &mut DataFlowGraph::new(GraphKind::FunctionBody),
                            &mut 0,
                        );
                        *depth += 1;
                        matching_atomic_types.push(TAtomic::TTypeAlias {
                            name: StrId::ENUM_CLASS_LABEL,
                            type_params: Some(vec![wrap_atomic(enum_type), value_type]),
                            as_type: None,
                            newtype: true,
                        });
                    }
                }
            }
            (
                TAtomic::TTypeVariable { name: input_name },
                TAtomic::TTypeVariable { name: base_name },
            ) => {
                if input_name == base_name {
                    matching_atomic_types.push(atomic_input_type.clone());
                    continue;
                }

                // todo we can probably do better here
                matching_atomic_types.push(TAtomic::TMixedWithFlags(true, false));
            }
            (TAtomic::TTypeVariable { .. }, _) => {
                // todo we can probably do better here
                matching_atomic_types.push(TAtomic::TMixedWithFlags(true, false));
            }
            _ => {
                let input_key =
                    &if let TAtomic::TNamedObject(TNamedObject { name, .. }) = atomic_input_type {
                        name.0.to_string()
                    } else if let TAtomic::TTypeAlias { name, .. } = atomic_input_type {
                        name.0.to_string()
                    } else {
                        atomic_input_type.get_key()
                    };

                if input_key == normalized_key {
                    matching_atomic_types.push(atomic_input_type.clone());
                    continue;
                }
            }
        }
    }
    matching_atomic_types
}

fn is_array_container(name: &StrId) -> bool {
    name == &StrId::TRAVERSABLE
        || name == &StrId::KEYED_TRAVERSABLE
        || name == &StrId::CONTAINER
        || name == &StrId::KEYED_CONTAINER
        || name == &StrId::ANY_ARRAY
}

pub fn get_mapped_generic_type_params(
    codebase: &CodebaseInfo,
    interner: &Option<&Interner>,
    file_path: &FilePath,
    input_type_part: &TAtomic,
    container_name: &StrId,
    container_remapped_params: bool,
) -> Vec<(Option<usize>, TUnion)> {
    let mut input_type_params = match input_type_part {
        TAtomic::TNamedObject(TNamedObject {
            type_params: Some(type_params),
            ..
        }) => type_params
            .iter()
            .enumerate()
            .map(|(k, v)| (Some(k), v.clone()))
            .collect::<Vec<_>>(),
        _ => panic!(),
    };

    let input_name = match input_type_part {
        TAtomic::TNamedObject(TNamedObject { name, .. }) => name,
        _ => panic!(),
    };

    let input_class_storage = if let Some(storage) = codebase.classlike_infos.get(input_name) {
        storage
    } else {
        return vec![];
    };

    if input_name == container_name {
        return input_type_params;
    }

    let input_template_types = &input_class_storage.template_types;

    let mut i = 0;

    let mut replacement_templates = IndexMap::new();

    if matches!(
        input_type_part,
        TAtomic::TNamedObject(TNamedObject {
            remapped_params: false,
            ..
        })
    ) && !container_remapped_params
    {
        for (template_name, _) in input_template_types {
            if let Some(input_type) = input_type_params.get(i) {
                replacement_templates
                    .entry(*template_name)
                    .or_insert_with(FxHashMap::default)
                    .insert(GenericParent::ClassLike(*input_name), input_type.clone().1);

                i += 1;
            } else {
                break;
            }
        }
    }

    let template_extends = &input_class_storage.template_extended_params;

    if let Some(params) = template_extends.get(container_name) {
        let mut new_input_params = Vec::new();

        for (_, extended_input_param) in params {
            let mut mapped_input_offset = None;

            let mut new_input_param = None;

            for et in &extended_input_param.types {
                let ets = get_extended_templated_types(et, template_extends);

                let mut candidate_param_type: Option<_> = None;

                if let Some(TAtomic::TGenericParam(TGenericParam {
                    param_name,
                    defining_entity,
                    ..
                })) = ets.first()
                    && let Some((old_params_offset, (_, defining_classes))) = input_class_storage
                        .template_types
                        .iter()
                        .enumerate()
                        .find(|(_, (n, _))| n == param_name)
                    && defining_classes.iter().any(|(e, _)| defining_entity == e)
                {
                    let candidate_param_type_inner = input_type_params
                        .get(old_params_offset)
                        .unwrap_or(&(None, get_mixed_any()))
                        .clone()
                        .1;

                    mapped_input_offset = Some(old_params_offset);

                    candidate_param_type = Some(candidate_param_type_inner);
                }

                let mut candidate_param_type =
                    candidate_param_type.unwrap_or(wrap_atomic(et.clone()));

                candidate_param_type.from_template_default = true;

                new_input_param = if let Some(new_input_param) = new_input_param {
                    Some(add_union_type(
                        new_input_param,
                        &candidate_param_type,
                        codebase,
                        true,
                    ))
                } else {
                    Some(candidate_param_type.clone())
                };
            }

            new_input_params.push((
                mapped_input_offset,
                inferred_type_replacer::replace(
                    &new_input_param.unwrap(),
                    &TemplateResult::new(IndexMap::new(), replacement_templates.clone()),
                    codebase,
                ),
            ));
        }

        input_type_params = new_input_params
            .into_iter()
            .map(|mut v| {
                type_expander::expand_union(
                    codebase,
                    interner,
                    file_path,
                    &mut v.1,
                    &TypeExpansionOptions {
                        ..Default::default()
                    },
                    &mut DataFlowGraph::new(GraphKind::FunctionBody),
                    &mut 0,
                );
                v
            })
            .collect::<Vec<_>>();
    }

    input_type_params
}

pub fn get_extended_templated_types<'a>(
    atomic_type: &'a TAtomic,
    extends: &'a FxHashMap<StrId, IndexMap<StrId, Arc<TUnion>>>,
) -> Vec<&'a TAtomic> {
    let mut extra_added_types = Vec::new();

    if let TAtomic::TGenericParam(TGenericParam {
        defining_entity: GenericParent::ClassLike(defining_entity),
        param_name,
        ..
    }) = atomic_type
    {
        if let Some(defining_params) = extends.get(defining_entity) {
            if let Some(extended_param) = defining_params.get(param_name) {
                for extended_atomic_type in &extended_param.types {
                    if let TAtomic::TGenericParam(TGenericParam { .. }) = extended_atomic_type {
                        extra_added_types
                            .extend(get_extended_templated_types(extended_atomic_type, extends));
                    } else {
                        extra_added_types.push(extended_atomic_type);
                    }
                }
            } else {
                extra_added_types.push(atomic_type);
            }
        } else {
            extra_added_types.push(atomic_type);
        }
    }

    extra_added_types
}

pub(crate) fn get_root_template_type(
    lower_bounds: &IndexMap<StrId, FxHashMap<GenericParent, Vec<TemplateBound>>>,
    param_name: &StrId,
    defining_entity: &GenericParent,
    mut visited_entities: FxHashSet<GenericParent>,
    codebase: &CodebaseInfo,
) -> Option<TUnion> {
    if visited_entities.contains(defining_entity) {
        return None;
    }

    if let Some(mapped) = lower_bounds.get(param_name)
        && let Some(bounds) = mapped.get(defining_entity)
    {
        let mapped_type = get_most_specific_type_from_bounds(bounds, codebase);

        if !mapped_type.is_single() {
            return Some(mapped_type);
        }

        let first_template = &mapped_type.get_single();

        if let TAtomic::TGenericParam(TGenericParam {
            param_name,
            defining_entity,
            ..
        }) = first_template
        {
            visited_entities.insert(*defining_entity);
            return Some(
                get_root_template_type(
                    lower_bounds,
                    param_name,
                    defining_entity,
                    visited_entities,
                    codebase,
                )
                .unwrap_or(mapped_type),
            );
        }

        return Some(mapped_type.clone());
    }

    None
}

/// The bound that decides what a type parameter is, whatever its other bounds
/// are: the first one from an invariant type argument, unless the type was
/// given outright. The other bounds only have to fit that type. If they don't,
/// the values they come from are at fault. That includes a second invariant
/// type argument that is not the same: no type fits both.
fn get_fixing_bound(lower_bounds: &[TemplateBound]) -> Option<&TemplateBound> {
    if lower_bounds.iter().any(|bound| bound.appearance_depth == 0) {
        return None;
    }

    let mut equalities = lower_bounds
        .iter()
        .filter(|bound| bound.equality_bound_classlike.is_some());
    let first = equalities.next()?;
    if first.equal_or_nullable {
        return equalities
            .find(|bound| !bound.equal_or_nullable)
            .or(Some(first));
    }
    Some(first)
}

/// Whether every solution has to meet a bound of a parameter that is fixed.
/// The bounds found while matching arguments include guesses, from a
/// contravariant position or from an untyped argument. They can stand in for
/// a parameter that has no other bound, but they are not constraints.
fn is_constraint(bound: &TemplateBound) -> bool {
    bound.equality_bound_classlike.is_some() || bound.appearance_depth <= PLAIN_APPEARANCE_DEPTH
}

fn has_null(ty: &TUnion) -> bool {
    ty.types
        .iter()
        .any(|atomic| matches!(atomic, TAtomic::TNull))
}

/// The lower and upper bounds that a type variable for the parameter has to
/// meet, from the bounds found while matching arguments.
pub fn get_variable_bounds(
    template_bounds: &[TemplateBound],
) -> (Vec<TemplateBound>, Vec<TemplateBound>) {
    let is_fixed = get_fixing_bound(template_bounds).is_some();
    let mut lower_bounds = vec![];
    let mut upper_bounds = vec![];

    for bound in template_bounds {
        if is_fixed && !is_constraint(bound) {
            continue;
        }
        let mut bound = bound.clone();
        if bound.equal_or_nullable {
            // int <: T <: ?int
            bound.equality_bound_classlike = None;
            bound.equal_or_nullable = false;
            bound.appearance_depth = PLAIN_APPEARANCE_DEPTH;
            let mut upper_bound = bound.clone();
            if !has_null(&upper_bound.bound_type) {
                upper_bound.bound_type.types.push(TAtomic::TNull);
            }
            upper_bounds.push(upper_bound);
        }
        lower_bounds.push(bound);
    }

    (lower_bounds, upper_bounds)
}

pub fn get_most_specific_type_from_bounds(
    lower_bounds: &[TemplateBound],
    codebase: &CodebaseInfo,
) -> TUnion {
    if let Some(fixing_bound) = get_fixing_bound(lower_bounds) {
        let mut fixed_type = fixing_bound.bound_type.clone();
        if fixing_bound.equal_or_nullable
            && !has_null(&fixed_type)
            && lower_bounds
                .iter()
                .any(|bound| is_constraint(bound) && has_null(&bound.bound_type))
        {
            fixed_type.types.push(TAtomic::TNull);
        }
        return fixed_type;
    }

    let relevant_bounds = get_relevant_bounds(lower_bounds);

    if relevant_bounds.is_empty() {
        return get_mixed_any();
    }

    if relevant_bounds.len() == 1 {
        return relevant_bounds[0].bound_type.clone();
    }

    let mut specific_type = relevant_bounds[0].bound_type.clone();

    for bound in relevant_bounds {
        specific_type = add_union_type(specific_type, &bound.bound_type, codebase, false);
    }

    specific_type
}

pub fn get_relevant_bounds(lower_bounds: &[TemplateBound]) -> Vec<&TemplateBound> {
    if lower_bounds.len() == 1 {
        return vec![&lower_bounds[0]];
    }

    let mut lower_bounds = lower_bounds.iter().collect::<Vec<_>>();
    lower_bounds.sort_by(|a, b| a.appearance_depth.partial_cmp(&b.appearance_depth).unwrap());

    let mut current_depth = None;
    let mut had_invariant = false;
    let mut last_arg_offset = None;

    let mut applicable_bounds = vec![];

    for template_bound in lower_bounds {
        if let Some(inner) = current_depth {
            if inner != template_bound.appearance_depth && !applicable_bounds.is_empty() {
                if !had_invariant || last_arg_offset == template_bound.arg_offset {
                    // escape switches when matching on invariant generic params
                    // and when matching
                    break;
                }

                current_depth = Some(template_bound.appearance_depth);
            }
        } else {
            current_depth = Some(template_bound.appearance_depth);
        }

        had_invariant = if had_invariant {
            true
        } else {
            template_bound.equality_bound_classlike.is_some()
        };

        applicable_bounds.push(template_bound);

        last_arg_offset = template_bound.arg_offset;
    }

    applicable_bounds
}

/// The type a value of a subclass of `HH\Awaitable` (`HH\SleepWaitHandle`,
/// `HH\ConditionWaitHandle<T>`, ...) resolves to when awaited — the type
/// argument it passes to `Awaitable<T>`.
pub fn get_awaitable_value_type(
    codebase: &CodebaseInfo,
    file_path: &FilePath,
    input_type_part: &TAtomic,
) -> Option<TUnion> {
    let TAtomic::TNamedObject(TNamedObject {
        name, type_params, ..
    }) = input_type_part
    else {
        return None;
    };

    if *name == StrId::AWAITABLE {
        return type_params
            .as_ref()
            .and_then(|params| params.first().cloned());
    }

    let class_storage = codebase.classlike_infos.get(name)?;

    if !class_storage.all_parent_classes.contains(&StrId::AWAITABLE) {
        return None;
    }

    if type_params.is_some() {
        return get_mapped_generic_type_params(
            codebase,
            &None,
            file_path,
            input_type_part,
            &StrId::AWAITABLE,
            false,
        )
        .into_iter()
        .next()
        .map(|(_, param)| param);
    }

    class_storage
        .template_extended_params
        .get(&StrId::AWAITABLE)
        .and_then(|params| params.values().next())
        .map(|param| (**param).clone())
}
