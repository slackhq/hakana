use crate::code_location::FilePath;
use crate::data_flow::graph::{DataFlowGraph, GraphKind};
use crate::t_atomic::{DictKey, TDict, TGenericParam, TNamedObject, TVec};
use crate::ttype::{
    get_arrayish_params, get_value_param,
    template::standin_type_replacer,
    type_expander::{self, TypeExpansionOptions, UnrollingFor, UnrollingGuard},
    wrap_atomic,
};
use crate::{
    GenericParent, class_constant_info::ConstantInfo, codebase_info::CodebaseInfo,
    t_atomic::TAtomic, t_union::TUnion,
};
use hakana_str::StrId;

use super::{
    closure_type_comparator, dict_type_comparator,
    generic_type_comparator::{self, compare_generic_params},
    object_type_comparator, scalar_type_comparator,
    type_comparison_result::TypeComparisonResult,
    union_type_comparator, vec_type_comparator,
};

thread_local! {
    /// The `super` constraints (`where T super X`, `<T super X>`) of the
    /// function being analysed on this thread (see `WhereSuperConstraints`)
    static WHERE_SUPER_CONSTRAINTS: std::cell::RefCell<Vec<(StrId, GenericParent, TUnion)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Makes a function's `super` constraints on type params known to every
/// comparison made while its body is analysed: there an X is a T, wherever
/// the T being compared with came from (a property, the signature of
/// another method of the class). They hold until this is dropped.
pub struct WhereSuperConstraints(usize);

impl WhereSuperConstraints {
    pub fn new(constraints: &[(StrId, GenericParent, TUnion)]) -> Self {
        WHERE_SUPER_CONSTRAINTS.with_borrow_mut(|current| {
            let previous_len = current.len();
            current.extend(constraints.iter().cloned());
            Self(previous_len)
        })
    }
}

impl Drop for WhereSuperConstraints {
    fn drop(&mut self) {
        WHERE_SUPER_CONSTRAINTS.with_borrow_mut(|current| current.truncate(self.0));
    }
}

fn is_contained_by_where_super_constraint(
    codebase: &CodebaseInfo,
    file_path: &FilePath,
    input_type_part: &TAtomic,
    container: &TGenericParam,
    inside_assertion: bool,
) -> bool {
    let lower_bounds = WHERE_SUPER_CONSTRAINTS.with_borrow(|constraints| {
        constraints
            .iter()
            .filter(|(param_name, defining_entity, _)| {
                *param_name == container.param_name && *defining_entity == container.defining_entity
            })
            .map(|(_, _, lower_bound)| lower_bound.clone())
            .collect::<Vec<_>>()
    });

    lower_bounds.iter().any(|lower_bound| {
        lower_bound.types.iter().any(|lower_bound_part| {
            !matches!(
                lower_bound_part,
                TAtomic::TGenericParam(lower_bound_param)
                    if lower_bound_param.param_name == container.param_name
                        && lower_bound_param.defining_entity == container.defining_entity
            ) && is_contained_by(
                codebase,
                file_path,
                input_type_part,
                lower_bound_part,
                inside_assertion,
                &mut TypeComparisonResult::new(),
            )
        })
    })
}

pub fn is_contained_by(
    codebase: &CodebaseInfo,
    file_path: &FilePath,
    input_type_part: &TAtomic,
    container_type_part: &TAtomic,
    inside_assertion: bool,
    atomic_comparison_result: &mut TypeComparisonResult,
) -> bool {
    if input_type_part == container_type_part {
        return true;
    }

    if let TAtomic::TGenericParam(container) = container_type_part
        && WHERE_SUPER_CONSTRAINTS.with_borrow(|constraints| !constraints.is_empty())
        && is_contained_by_where_super_constraint(
            codebase,
            file_path,
            input_type_part,
            container,
            inside_assertion,
        )
    {
        return true;
    }

    // A type parameter is identified by its declaration, even if one use
    // carries a more expanded copy of its (possibly recursive) upper bound.
    if let (TAtomic::TGenericParam(input), TAtomic::TGenericParam(container)) =
        (input_type_part, container_type_part)
        && input.param_name == container.param_name
        && input.defining_entity == container.defining_entity
    {
        return true;
    }

    // Classname/class-pointer comparisons recurse through atomic wrappers.
    // Use the same constraint collection as comparisons of nested unions.
    if matches!(input_type_part, TAtomic::TTypeVariable { .. })
        || matches!(container_type_part, TAtomic::TTypeVariable { .. })
    {
        return union_type_comparator::is_contained_by(
            codebase,
            file_path,
            &wrap_atomic(input_type_part.clone()),
            &wrap_atomic(container_type_part.clone()),
            false,
            false,
            inside_assertion,
            atomic_comparison_result,
        );
    }

    // A reference to a recursive alias (`case type Tree = vec<Tree> | int`)
    // stands for the alias's definition. Two references to the same alias
    // are compared by their type arguments, further down.
    if (type_expander::is_alias_reference(container_type_part)
        || type_expander::is_alias_reference(input_type_part))
        && !matches!(
            (input_type_part, container_type_part),
            (
                TAtomic::TTypeAlias { name: input_name, .. },
                TAtomic::TTypeAlias { name: container_name, .. },
            ) if input_name == container_name
        )
    {
        if let Some(unrolled_container) =
            type_expander::unroll_alias_reference(codebase, file_path, container_type_part)
        {
            return union_type_comparator::is_contained_by(
                codebase,
                file_path,
                &wrap_atomic(input_type_part.clone()),
                &unrolled_container,
                false,
                false,
                inside_assertion,
                atomic_comparison_result,
            );
        }

        if let Some(unrolled_input) =
            type_expander::unroll_alias_reference(codebase, file_path, input_type_part)
        {
            return unrolled_input.types.iter().all(|unrolled_atomic| {
                is_contained_by(
                    codebase,
                    file_path,
                    unrolled_atomic,
                    container_type_part,
                    inside_assertion,
                    atomic_comparison_result,
                )
            });
        }
    }

    // Handle TObjectIntersection as input: A&B is contained by C if any type in the intersection is contained by C
    if let TAtomic::TObjectIntersection { types } = input_type_part {
        // Check if any type in the intersection is contained by the container
        for intersection_type in types {
            if is_contained_by(
                codebase,
                file_path,
                intersection_type,
                container_type_part,
                inside_assertion,
                atomic_comparison_result,
            ) {
                return true;
            }
        }
        return false;
    }

    if let TAtomic::TGenericParam(TGenericParam { .. }) | TAtomic::TObjectIntersection { .. } =
        container_type_part
        && let TAtomic::TGenericParam(TGenericParam { .. }) | TAtomic::TObjectIntersection { .. } =
            input_type_part
    {
        return object_type_comparator::is_shallowly_contained_by(
            codebase,
            file_path,
            input_type_part,
            container_type_part,
            inside_assertion,
            atomic_comparison_result,
        );
    }

    if container_type_part.is_mixed() || container_type_part.is_templated_as_mixed(&mut false) {
        if matches!(container_type_part, TAtomic::TMixedWithFlags(_, true))
            && matches!(
                input_type_part,
                TAtomic::TNull | TAtomic::TMixed | TAtomic::TMixedWithFlags(_, false)
            )
        {
            return false;
        }

        if matches!(input_type_part, &TAtomic::TAwaitable { .. }) && container_type_part.is_mixed()
        {
            atomic_comparison_result.upcasted_awaitable = true;
        }

        return true;
    }

    if matches!(container_type_part, TAtomic::TPlaceholder) {
        return true;
    }

    if matches!(input_type_part, TAtomic::TNothing) {
        return true;
    }

    let mut input_type_has_any = false;
    if input_type_part.is_mixed_with_any(&mut input_type_has_any)
        || input_type_part.is_templated_as_mixed(&mut input_type_has_any)
    {
        atomic_comparison_result.type_coerced = Some(true);
        atomic_comparison_result.type_coerced_from_nested_mixed = Some(true);
        if input_type_has_any {
            atomic_comparison_result.type_coerced_from_nested_any = Some(true);
        }
        return false;
    }

    if let TAtomic::TNamedObject(TNamedObject {
        name: StrId::XHP_CHILD,
        ..
    }) = container_type_part
    {
        if input_type_part.is_string()
            || input_type_part.is_int()
            || matches!(
                input_type_part,
                TAtomic::TFloat | TAtomic::TNum | TAtomic::TArraykey { .. } | TAtomic::TNull
            )
        {
            return true;
        }

        if let TAtomic::TVec(TVec { .. }) | TAtomic::TDict(TDict { .. }) | TAtomic::TKeyset { .. } =
            input_type_part
        {
            let arrayish_params = get_arrayish_params(input_type_part, codebase);

            if let Some(arrayish_params) = arrayish_params {
                return union_type_comparator::is_contained_by(
                    codebase,
                    file_path,
                    &arrayish_params.1,
                    &wrap_atomic(container_type_part.clone()),
                    false,
                    false,
                    inside_assertion,
                    atomic_comparison_result,
                );
            }
        }
    }

    if let TAtomic::TNull = input_type_part {
        if let TAtomic::TGenericParam(TGenericParam { as_type, .. }) = container_type_part
            && (as_type.is_nullable() || as_type.is_mixed())
        {
            return true;
        }

        return false;
    }

    if input_type_part.is_some_scalar() {
        if let TAtomic::TScalar = container_type_part {
            return true;
        }

        if container_type_part.is_some_scalar() {
            return scalar_type_comparator::is_contained_by(
                codebase,
                file_path,
                input_type_part,
                container_type_part,
                inside_assertion,
                atomic_comparison_result,
            );
        }
    }

    if let TAtomic::TNamedObject(TNamedObject {
        name: StrId::ANY_ARRAY,
        type_params: Some(type_params),
        ..
    }) = container_type_part
        && let TAtomic::TVec(TVec { .. }) | TAtomic::TDict(TDict { .. }) | TAtomic::TKeyset { .. } =
            input_type_part
    {
        let arrayish_params = get_arrayish_params(input_type_part, codebase);

        if let Some(arrayish_params) = arrayish_params {
            return union_type_comparator::is_contained_by(
                codebase,
                file_path,
                &arrayish_params.0,
                &type_params[0],
                false,
                false,
                inside_assertion,
                atomic_comparison_result,
            ) && union_type_comparator::is_contained_by(
                codebase,
                file_path,
                &arrayish_params.1,
                &type_params[1],
                false,
                false,
                inside_assertion,
                atomic_comparison_result,
            );
        }
    }

    // handles newtypes (hopefully)
    if let TAtomic::TEnumLiteralCase { as_type, .. } = input_type_part {
        return is_contained_by(
            codebase,
            file_path,
            if let Some(enum_type) = &as_type {
                enum_type
            } else {
                &TAtomic::TArraykey { from_any: false }
            },
            container_type_part,
            inside_assertion,
            atomic_comparison_result,
        );
    }

    if let TAtomic::TClosure(_) = container_type_part {
        if let TAtomic::TClosure(_) = input_type_part {
            return closure_type_comparator::is_contained_by(
                codebase,
                file_path,
                input_type_part,
                container_type_part,
                atomic_comparison_result,
            );
        }

        return false;
    }

    if let TAtomic::TNamedObject(TNamedObject {
        name: container_name,
        ..
    }) = container_type_part
    {
        match input_type_part {
            TAtomic::TDict(TDict { .. }) => {
                if let Some(arrayish_params) = get_arrayish_params(container_type_part, codebase) {
                    return self::is_contained_by(
                        codebase,
                        file_path,
                        input_type_part,
                        &TAtomic::TDict(TDict {
                            params: Some((
                                Box::new(arrayish_params.0),
                                Box::new(arrayish_params.1),
                            )),
                            known_items: None,
                            non_empty: false,
                            is_shape: false,
                            shape_name: None,
                        }),
                        inside_assertion,
                        atomic_comparison_result,
                    );
                }
            }
            TAtomic::TVec(TVec { .. }) => {
                if let Some(value_param) = get_value_param(container_type_part, codebase) {
                    return self::is_contained_by(
                        codebase,
                        file_path,
                        input_type_part,
                        &TAtomic::TVec(TVec {
                            type_param: Box::new(value_param),
                            known_items: None,
                            non_empty: false,
                            known_count: None,
                            variadic_type: None,
                        }),
                        inside_assertion,
                        atomic_comparison_result,
                    );
                }
            }
            TAtomic::TKeyset { type_param, .. } => {
                if let Some(arrayish_params) = get_arrayish_params(container_type_part, codebase) {
                    return union_type_comparator::is_contained_by(
                        codebase,
                        file_path,
                        type_param,
                        &arrayish_params.0,
                        false,
                        false,
                        inside_assertion,
                        atomic_comparison_result,
                    ) && union_type_comparator::is_contained_by(
                        codebase,
                        file_path,
                        type_param,
                        &arrayish_params.1,
                        false,
                        false,
                        inside_assertion,
                        atomic_comparison_result,
                    );
                }
            }
            TAtomic::TEnum { .. } => {
                return container_name == &StrId::BUILTIN_ENUM;
            }
            _ => (),
        }
    }

    if let TAtomic::TDict(TDict { .. }) = container_type_part
        && let TAtomic::TDict(TDict { .. }) = input_type_part
    {
        return dict_type_comparator::is_contained_by(
            codebase,
            file_path,
            input_type_part,
            container_type_part,
            inside_assertion,
            atomic_comparison_result,
        );
    }

    if let TAtomic::TVec(TVec { .. }) = container_type_part
        && let TAtomic::TVec(TVec { .. }) = input_type_part
    {
        return vec_type_comparator::is_contained_by(
            codebase,
            file_path,
            input_type_part,
            container_type_part,
            inside_assertion,
            atomic_comparison_result,
        );
    }

    if let TAtomic::TKeyset {
        type_param: container_type_param,
        ..
    } = container_type_part
        && let TAtomic::TKeyset {
            type_param: input_type_param,
            ..
        } = input_type_part
    {
        return union_type_comparator::is_contained_by(
            codebase,
            file_path,
            input_type_param,
            container_type_param,
            false,
            input_type_param.ignore_falsable_issues,
            inside_assertion,
            atomic_comparison_result,
        );
    }

    if let TAtomic::TObject = container_type_part
        && let TAtomic::TNamedObject(TNamedObject { .. }) = input_type_part
    {
        return true;
    }

    if let TAtomic::TObject = input_type_part
        && let TAtomic::TNamedObject(TNamedObject { .. }) = container_type_part
    {
        atomic_comparison_result.type_coerced = Some(true);
        return false;
    }

    if let (
        TAtomic::TAwaitable {
            value: input_value, ..
        },
        TAtomic::TAwaitable {
            value: container_value,
            ..
        },
    ) = (input_type_part, container_type_part)
    {
        // this is a hack to match behaviour in the official typechecker
        if input_value.is_null() && container_value.is_void() {
            return true;
        }

        return union_type_comparator::is_contained_by(
            codebase,
            file_path,
            input_value,
            container_value,
            false,
            input_value.ignore_falsable_issues,
            inside_assertion,
            atomic_comparison_result,
        );
    }

    // a wait handle class (`SleepWaitHandle`, `ConditionWaitHandle<T>`, ...) is an Awaitable
    if let TAtomic::TAwaitable {
        value: container_value,
    } = container_type_part
        && let Some(input_value) =
            standin_type_replacer::get_awaitable_value_type(codebase, file_path, input_type_part)
    {
        if input_value.is_null() && container_value.is_void() {
            return true;
        }

        return union_type_comparator::is_contained_by(
            codebase,
            file_path,
            &input_value,
            container_value,
            false,
            input_value.ignore_falsable_issues,
            inside_assertion,
            atomic_comparison_result,
        );
    }

    // TODO handle TEnumCase for enum classes

    if (matches!(input_type_part, TAtomic::TNamedObject { .. })
        || input_type_part.is_templated_as_object())
        && (matches!(container_type_part, TAtomic::TNamedObject { .. })
            || container_type_part.is_templated_as_object())
    {
        if object_type_comparator::is_shallowly_contained_by(
            codebase,
            file_path,
            input_type_part,
            container_type_part,
            inside_assertion,
            atomic_comparison_result,
        ) {
            if matches!(
                container_type_part,
                TAtomic::TNamedObject(TNamedObject {
                    type_params: Some(_),
                    ..
                })
            ) {
                // A type param is what its bound is: `T as Model<TA, T>` is
                // a Model<TA, T>, whose type arguments are then compared
                if let TAtomic::TGenericParam(TGenericParam {
                    as_type: input_extends,
                    ..
                }) = input_type_part
                {
                    return input_extends.types.iter().any(|input_extends_type_part| {
                        is_contained_by(
                            codebase,
                            file_path,
                            input_extends_type_part,
                            container_type_part,
                            inside_assertion,
                            atomic_comparison_result,
                        )
                    });
                }

                return generic_type_comparator::is_contained_by(
                    codebase,
                    file_path,
                    input_type_part,
                    container_type_part,
                    inside_assertion,
                    atomic_comparison_result,
                );
            }

            return true;
        }

        return false;
    }

    if let TAtomic::TObject = input_type_part
        && let TAtomic::TObject = container_type_part
    {
        return true;
    }

    if let TAtomic::TGenericParam(TGenericParam {
        as_type: container_type_extends,
        ..
    }) = container_type_part
    {
        if let TAtomic::TGenericParam(TGenericParam {
            as_type: input_type_extends,
            ..
        }) = input_type_part
        {
            return union_type_comparator::is_contained_by(
                codebase,
                file_path,
                input_type_extends,
                container_type_extends,
                false,
                input_type_extends.ignore_falsable_issues,
                inside_assertion,
                atomic_comparison_result,
            );
        }

        for container_extends_type_part in container_type_extends.types.iter() {
            if inside_assertion
                && is_contained_by(
                    codebase,
                    file_path,
                    input_type_part,
                    container_extends_type_part,
                    inside_assertion,
                    atomic_comparison_result,
                )
            {
                return true;
            }
        }

        return false;
    }

    // TODO handle conditional container_type_part

    if let TAtomic::TGenericParam(TGenericParam {
        as_type: input_extends,
        ..
    }) = input_type_part
    {
        for input_extends_type_part in input_extends.types.iter() {
            if matches!(input_extends_type_part, TAtomic::TNull)
                && matches!(container_type_part, TAtomic::TNull)
            {
                continue;
            }

            if is_contained_by(
                codebase,
                file_path,
                input_extends_type_part,
                container_type_part,
                inside_assertion,
                atomic_comparison_result,
            ) {
                return true;
            }
        }

        return false;
    }

    // TODO: handle $input_type_part instanceof TConditional

    if let TAtomic::TNamedObject(TNamedObject {
        name: StrId::STATIC,
        ..
    }) = input_type_part
        && let TAtomic::TNamedObject(TNamedObject {
            name: container_name,
            ..
        }) = container_type_part
        && container_name == &StrId::SELF
    {
        return true;
    }

    // handle KeyedContainer and Container accepting arrays
    if let TAtomic::TNamedObject(TNamedObject {
        name: container_name,
        type_params: Some(container_type_params),
        ..
    }) = container_type_part
        && let StrId::CONTAINER | StrId::KEYED_CONTAINER | StrId::ANY_ARRAY = *container_name
    {
        let type_params = get_arrayish_params(input_type_part, codebase);

        if let Some(input_type_params) = type_params {
            let mut all_types_contain = true;

            let mut array_comparison_result = TypeComparisonResult::new();
            if *container_name == StrId::CONTAINER {
                if let Some(container_value_param) = container_type_params.first()
                    && !union_type_comparator::is_contained_by(
                        codebase,
                        file_path,
                        &input_type_params.1,
                        container_value_param,
                        false,
                        input_type_params.1.ignore_falsable_issues,
                        inside_assertion,
                        &mut array_comparison_result,
                    )
                    && !array_comparison_result
                        .type_coerced_to_literal
                        .unwrap_or(false)
                {
                    if array_comparison_result
                        .type_coerced_from_nested_mixed
                        .unwrap_or(false)
                    {
                        atomic_comparison_result.type_coerced_from_nested_mixed = Some(true);
                    }

                    all_types_contain = false;
                }
            } else {
                if let Some(container_key_param) = container_type_params.first()
                    && !union_type_comparator::is_contained_by(
                        codebase,
                        file_path,
                        &input_type_params.0,
                        container_key_param,
                        false,
                        input_type_params.0.ignore_falsable_issues,
                        inside_assertion,
                        &mut array_comparison_result,
                    )
                    && !array_comparison_result
                        .type_coerced_to_literal
                        .unwrap_or(false)
                {
                    if array_comparison_result
                        .type_coerced_from_nested_mixed
                        .unwrap_or(false)
                    {
                        atomic_comparison_result.type_coerced_from_nested_mixed = Some(true);
                    }

                    all_types_contain = false;
                }

                let mut array_comparison_result = TypeComparisonResult::new();

                if let Some(container_value_param) = container_type_params.get(1)
                    && !union_type_comparator::is_contained_by(
                        codebase,
                        file_path,
                        &input_type_params.1,
                        container_value_param,
                        false,
                        input_type_params.1.ignore_falsable_issues,
                        inside_assertion,
                        &mut array_comparison_result,
                    )
                    && !array_comparison_result
                        .type_coerced_to_literal
                        .unwrap_or(false)
                {
                    if array_comparison_result
                        .type_coerced_from_nested_mixed
                        .unwrap_or(false)
                    {
                        atomic_comparison_result.type_coerced_from_nested_mixed = Some(true);
                    }

                    all_types_contain = false;
                }
            }

            return all_types_contain;
        }
    }

    // handle KeyedContainer and Container accepting arrays
    if let TAtomic::TNamedObject(TNamedObject {
        name: input_name,
        type_params: Some(input_type_params),
        ..
    }) = input_type_part
        && matches!(
            *input_name,
            StrId::CONTAINER | StrId::KEYED_CONTAINER | StrId::ANY_ARRAY
        )
        && let TAtomic::TKeyset { .. } | TAtomic::TVec(TVec { .. }) | TAtomic::TDict(TDict { .. }) =
            container_type_part
    {
        atomic_comparison_result.type_coerced = Some(true);

        let container_arrayish_params = get_arrayish_params(container_type_part, codebase).unwrap();

        if *input_name == StrId::CONTAINER {
            if let Some(input_value_param) = input_type_params.first() {
                union_type_comparator::is_contained_by(
                    codebase,
                    file_path,
                    input_value_param,
                    &container_arrayish_params.1,
                    false,
                    input_value_param.ignore_falsable_issues,
                    inside_assertion,
                    atomic_comparison_result,
                );
            }
        } else {
            if let Some(input_key_param) = input_type_params.first() {
                union_type_comparator::is_contained_by(
                    codebase,
                    file_path,
                    input_key_param,
                    &container_arrayish_params.0,
                    false,
                    input_key_param.ignore_falsable_issues,
                    inside_assertion,
                    atomic_comparison_result,
                );
            }

            let mut array_comparison_result = TypeComparisonResult::new();

            if let Some(input_value_param) = input_type_params.get(1) {
                union_type_comparator::is_contained_by(
                    codebase,
                    file_path,
                    input_value_param,
                    &container_arrayish_params.1,
                    false,
                    input_value_param.ignore_falsable_issues,
                    inside_assertion,
                    &mut array_comparison_result,
                );
            }
        }

        return false;
    }

    if let TAtomic::TNamedObject(TNamedObject {
        name: container_name,
        ..
    }) = container_type_part
        && container_name == &StrId::XHP_CHILD
        && let TAtomic::TString
        | TAtomic::TLiteralString { .. }
        | TAtomic::TInt
        | TAtomic::TLiteralInt { .. }
        | TAtomic::TFloat
        | TAtomic::TNum = input_type_part
    {
        return true;
    }

    if let TAtomic::TTypeAlias {
        name: container_name,
        type_params: container_type_params,
        ..
    } = container_type_part
    {
        if let TAtomic::TTypeAlias {
            name: input_name,
            type_params: input_type_params,
            ..
        } = input_type_part
            && input_name == container_name
        {
            match (input_type_params, container_type_params) {
                (None, None) => return true,
                (None, Some(_)) => return false,
                (Some(_), None) => return false,
                (Some(input_type_params), Some(container_type_params)) => {
                    let mut all_types_contain = true;
                    for (i, input_param) in input_type_params.iter().enumerate() {
                        if let Some(container_param) = container_type_params.get(i) {
                            compare_generic_params(
                                codebase,
                                file_path,
                                input_type_part,
                                input_name,
                                input_param,
                                container_name,
                                container_param,
                                None,
                                i,
                                inside_assertion,
                                &mut all_types_contain,
                                atomic_comparison_result,
                            );
                        } else {
                            all_types_contain = false;
                        }
                    }

                    return all_types_contain;
                }
            }
        }

        if matches!(
            *container_name,
            StrId::FORMAT_STRING | StrId::TYPED_FORMAT_STRING
        ) && let TAtomic::TString
        | TAtomic::TLiteralString { .. }
        | TAtomic::TStringWithFlags { .. } = input_type_part
        {
            // todo maybe more specific checks for the type of format string
            return true;
        }

        if *container_name == StrId::ENUM_CLASS_LABEL
            && let TAtomic::TEnumClassLabel {
                class_name: input_class_name,
                member_name: input_member_name,
            } = input_type_part
        {
            if let Some(container_type_params) = container_type_params {
                if let (Some(container_enum_param), Some(_)) =
                    (container_type_params.first(), container_type_params.get(1))
                {
                    if crate::ttype::type_variable::contains(container_enum_param) {
                        atomic_comparison_result.deferred_constraints.push((
                            wrap_atomic(input_type_part.clone()),
                            wrap_atomic(container_type_part.clone()),
                        ));
                        return true;
                    }
                    if !container_enum_param.is_single() {
                        return false;
                    }
                    let container_enum_param = container_enum_param.get_single();

                    if let TAtomic::TNamedObject(TNamedObject {
                        name: container_enum_name,
                        ..
                    }) = container_enum_param
                    {
                        let enum_name = input_class_name.as_ref().unwrap_or(container_enum_name);
                        let Some(constant_type) = codebase
                            .classlike_infos
                            .get(enum_name)
                            .and_then(|info| info.constants.get(input_member_name))
                            .and_then(|info| info.provided_type.as_ref())
                        else {
                            return false;
                        };
                        let [
                            TAtomic::TTypeAlias {
                                name: StrId::MEMBER_OF,
                                type_params: Some(params),
                                ..
                            },
                        ] = constant_type.types.as_slice()
                        else {
                            return false;
                        };
                        let Some(value_type) = params.get(1) else {
                            return false;
                        };
                        // This member type comes from its declaration, not an
                        // analyzed expression. Localize it before inferring
                        // constraints from the label's value parameter.
                        let mut value_type = value_type.clone();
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
                        let label_type = TAtomic::TTypeAlias {
                            name: StrId::ENUM_CLASS_LABEL,
                            type_params: Some(vec![
                                wrap_atomic(TAtomic::TNamedObject(TNamedObject {
                                    name: *enum_name,
                                    type_params: None,
                                    is_this: false,
                                    remapped_params: false,
                                })),
                                value_type,
                            ]),
                            as_type: None,
                            newtype: true,
                        };
                        return is_contained_by(
                            codebase,
                            file_path,
                            &label_type,
                            container_type_part,
                            inside_assertion,
                            atomic_comparison_result,
                        );
                    } else {
                        return false;
                    }
                } else {
                    return false;
                }
            } else {
                return false;
            }
        }
    }

    if let TAtomic::TTypeAlias {
        name: input_name,
        as_type,
        ..
    } = input_type_part
    {
        if matches!(
            *input_name,
            StrId::FORMAT_STRING | StrId::TYPED_FORMAT_STRING
        ) && let TAtomic::TString = container_type_part
        {
            return true;
        }

        if let Some(as_type) = as_type {
            return is_contained_by(
                codebase,
                file_path,
                as_type.get_single(),
                container_type_part,
                inside_assertion,
                atomic_comparison_result,
            );
        }

        // An alias that was never expanded, such as the one an enum is declared `as`
        if let Some(type_definition) = codebase.type_definitions.get(input_name)
            && type_definition.template_types.is_empty()
        {
            let aliased_type = if type_definition.newtype_file.is_some() {
                type_definition.as_type.as_ref()
            } else {
                Some(&type_definition.actual_type)
            };

            if let Some(aliased_type) = aliased_type {
                return aliased_type.types.iter().all(|aliased_atomic| {
                    is_contained_by(
                        codebase,
                        file_path,
                        aliased_atomic,
                        container_type_part,
                        inside_assertion,
                        atomic_comparison_result,
                    )
                });
            }
        }
    }

    false
}

pub(crate) fn can_be_identical<'a>(
    codebase: &'a CodebaseInfo,
    file_path: &FilePath,
    mut type1_part: &'a TAtomic,
    mut type2_part: &'a TAtomic,
    options: union_type_comparator::OverlapOptions,
) -> bool {
    if type1_part == type2_part {
        return !matches!(type1_part, TAtomic::TNothing);
    }

    // Overlap is weaker than assignability. Distinct templates can have the
    // same runtime type even though neither template is assignable to the other.
    if let TAtomic::TGenericParam(TGenericParam { as_type, .. }) = type1_part {
        return union_type_comparator::can_types_overlap(
            codebase,
            file_path,
            as_type,
            &wrap_atomic(type2_part.clone()),
            options,
        );
    }
    if let TAtomic::TGenericParam(TGenericParam { as_type, .. }) = type2_part {
        return union_type_comparator::can_types_overlap(
            codebase,
            file_path,
            &wrap_atomic(type1_part.clone()),
            as_type,
            options,
        );
    }

    // A reference to a recursive alias overlaps whatever a member of the
    // alias overlaps.
    for (reference, other, reference_is_first) in [
        (type1_part, type2_part, true),
        (type2_part, type1_part, false),
    ] {
        if let Some(unrolled) =
            type_expander::unroll_alias_reference(codebase, file_path, reference)
        {
            let Some(_guard) = UnrollingGuard::enter(
                UnrollingFor::Overlap,
                std::slice::from_ref(type1_part),
                std::slice::from_ref(type2_part),
            ) else {
                return true;
            };

            let other = wrap_atomic(other.clone());

            return if reference_is_first {
                union_type_comparator::can_types_overlap(
                    codebase, file_path, &unrolled, &other, options,
                )
            } else {
                union_type_comparator::can_types_overlap(
                    codebase, file_path, &other, &unrolled, options,
                )
            };
        }
    }

    // Keep all alternatives of an alias's underlying type, not just its first
    // atomic member.
    if let TAtomic::TTypeAlias { as_type, name, .. } = type1_part {
        let underlying = as_type.as_deref().or_else(|| {
            options
                .inside_assertion
                .then(|| codebase.type_definitions.get(name))
                .flatten()
                .map(|info| &info.actual_type)
        });
        if let Some(underlying) = underlying {
            return union_type_comparator::can_types_overlap(
                codebase,
                file_path,
                underlying,
                &wrap_atomic(type2_part.clone()),
                options,
            );
        }
    }
    if let TAtomic::TTypeAlias { as_type, name, .. } = type2_part {
        let underlying = as_type.as_deref().or_else(|| {
            options
                .inside_assertion
                .then(|| codebase.type_definitions.get(name))
                .flatten()
                .map(|info| &info.actual_type)
        });
        if let Some(underlying) = underlying {
            return union_type_comparator::can_types_overlap(
                codebase,
                file_path,
                &wrap_atomic(type1_part.clone()),
                underlying,
                options,
            );
        }
    }

    if let TAtomic::TClassTypeConstant { .. } = type1_part {
        return true;
    }

    if let TAtomic::TClassTypeConstant { .. } = type2_part {
        return true;
    }

    if let TAtomic::TTypeVariable { .. } = type1_part {
        return true;
    }

    if let TAtomic::TTypeVariable { .. } = type2_part {
        return true;
    }

    // HHVM's enumHasValue also accepts canonical integer strings for integer
    // enum values. This applies to deep is/as checks as well as Enum::assert.
    for (enum_type, string_type) in [(type1_part, type2_part), (type2_part, type1_part)] {
        if options.allow_enum_coercion
            && let TAtomic::TEnum { name, .. } = enum_type
            && matches!(
                string_type,
                TAtomic::TString | TAtomic::TStringWithFlags(..) | TAtomic::TLiteralString { .. }
            )
            && let Some(info) = codebase.classlike_infos.get(name)
            && info.constants.values().any(|member| {
                let TAtomic::TLiteralInt { value } = expand_constant_value(member, codebase) else {
                    return false;
                };
                match string_type {
                    TAtomic::TLiteralString { value: string } => string == &value.to_string(),
                    _ => true,
                }
            })
        {
            return true;
        }
    }

    if let TAtomic::TEnumLiteralCase {
        enum_name,
        member_name,
        as_type: None,
        underlying_type: Some(underlying_type),
    } = type1_part
        && !matches!(type2_part, TAtomic::TEnum { .. })
    {
        let class_const_type = codebase.get_classconst_literal_value(enum_name, member_name);

        if let Some(class_const_type) = class_const_type {
            type1_part = class_const_type;
        } else {
            type1_part = underlying_type;
        }
    }

    if let TAtomic::TEnumLiteralCase {
        enum_name,
        member_name,
        as_type: None,
        underlying_type: Some(underlying_type),
    } = type2_part
        && !matches!(type1_part, TAtomic::TEnum { .. })
    {
        let class_const_type = codebase.get_classconst_literal_value(enum_name, member_name);

        if let Some(class_const_type) = class_const_type {
            type2_part = class_const_type;
        } else {
            type2_part = underlying_type;
        }
    }

    if let TAtomic::TEnum {
        as_type: None,
        underlying_type: Some(underlying_type),
        ..
    } = type1_part
        && !matches!(
            type2_part,
            TAtomic::TEnum { .. }
                | TAtomic::TEnumLiteralCase { .. }
                | TAtomic::TLiteralString { .. }
                | TAtomic::TLiteralInt { .. }
                | TAtomic::TLiteralClassname { .. }
                | TAtomic::TLiteralClassPtr { .. }
        )
    {
        type1_part = underlying_type;
    }

    if let TAtomic::TEnum {
        as_type: None,
        underlying_type: Some(underlying_type),
        ..
    } = type2_part
        && !matches!(
            type1_part,
            TAtomic::TEnum { .. }
                | TAtomic::TEnumLiteralCase { .. }
                | TAtomic::TLiteralString { .. }
                | TAtomic::TLiteralInt { .. }
                | TAtomic::TLiteralClassname { .. }
                | TAtomic::TLiteralClassPtr { .. }
        )
    {
        type2_part = underlying_type;
    }

    if let (
        TAtomic::TEnum {
            name: enum_1_name, ..
        },
        TAtomic::TEnum {
            name: enum_2_name, ..
        },
    ) = (type1_part, type2_part)
    {
        if enum_1_name == enum_2_name {
            return true;
        }

        if let (Some(enum_1_info), Some(enum_2_info)) = (
            codebase.classlike_infos.get(enum_1_name),
            codebase.classlike_infos.get(enum_2_name),
        ) {
            let enum_1_members = enum_1_info
                .constants
                .iter()
                .map(|(_, v)| expand_constant_value(v, codebase))
                .collect::<Vec<_>>();

            let enum_2_members = enum_2_info
                .constants
                .iter()
                .map(|(_, v)| expand_constant_value(v, codebase))
                .collect::<Vec<_>>();

            for enum_1_member in &enum_1_members {
                for enum_2_member in &enum_2_members {
                    if enum_1_member == enum_2_member {
                        return true;
                    }
                }
            }

            return false;
        }
    }

    if let (
        TAtomic::TEnumLiteralCase {
            enum_name: enum_1_name,
            member_name: enum_1_member_name,
            ..
        },
        TAtomic::TEnumLiteralCase {
            enum_name: enum_2_name,
            member_name: enum_2_member_name,
            ..
        },
    ) = (type1_part, type2_part)
        && enum_1_name == enum_2_name
        && enum_1_member_name == enum_2_member_name
    {
        return true;
    }

    if let (
        TAtomic::TEnum {
            name: enum_1_name, ..
        },
        TAtomic::TEnumLiteralCase {
            enum_name: enum_2_name,
            member_name: enum_2_member_name,
            ..
        },
    ) = (type1_part, type2_part)
    {
        if enum_1_name == enum_2_name {
            return true;
        }

        if let (Some(enum_1_info), Some(enum_2_info)) = (
            codebase.classlike_infos.get(enum_1_name),
            codebase.classlike_infos.get(enum_2_name),
        ) {
            let enum_1_members = enum_1_info
                .constants
                .iter()
                .map(|(_, v)| expand_constant_value(v, codebase))
                .collect::<Vec<_>>();

            if let Some(enum_2_const_info) = enum_2_info.constants.get(enum_2_member_name) {
                let enum_2_member = expand_constant_value(enum_2_const_info, codebase);

                for enum_1_member in enum_1_members {
                    if enum_1_member == enum_2_member {
                        return true;
                    }
                }
            }

            return false;
        }
    } else if let (
        TAtomic::TEnumLiteralCase {
            enum_name: enum_1_name,
            member_name: enum_1_member_name,
            ..
        },
        TAtomic::TEnum {
            name: enum_2_name, ..
        },
    ) = (type1_part, type2_part)
    {
        if enum_1_name == enum_2_name {
            return true;
        }

        if let (Some(enum_1_info), Some(enum_2_info)) = (
            codebase.classlike_infos.get(enum_1_name),
            codebase.classlike_infos.get(enum_2_name),
        ) {
            let enum_2_members = enum_2_info
                .constants
                .iter()
                .map(|(_, v)| expand_constant_value(v, codebase))
                .collect::<Vec<_>>();

            if let Some(enum_1_const_info) = enum_1_info.constants.get(enum_1_member_name) {
                let enum_1_member = expand_constant_value(enum_1_const_info, codebase);

                for enum_2_member in enum_2_members {
                    if enum_1_member == enum_2_member {
                        return true;
                    }
                }
            }

            return false;
        }
    }

    if let (TAtomic::TVec(..), TAtomic::TVec(..))
    | (TAtomic::TKeyset { .. }, TAtomic::TKeyset { .. }) = (type1_part, type2_part)
    {
        if array_can_be_empty(type1_part) && array_can_be_empty(type2_part) {
            return true;
        }

        if let (TAtomic::TVec(left), TAtomic::TVec(right)) = (type1_part, type2_part) {
            if let (Some(left_count), Some(right_count)) = (left.known_count, right.known_count)
                && left.variadic_type.is_none()
                && right.variadic_type.is_none()
                && left_count != right_count
            {
                return false;
            }
            for (left, right) in [(left, right), (right, left)] {
                if let Some(items) = &left.known_items {
                    for (offset, (optional, value)) in items {
                        if *optional {
                            continue;
                        }
                        if right.known_count.is_some_and(|count| *offset >= count)
                            && right.variadic_type.is_none()
                        {
                            return false;
                        }
                        let other_value = right
                            .known_items
                            .as_ref()
                            .and_then(|items| items.get(offset))
                            .map(|(_, value)| value)
                            .unwrap_or_else(|| {
                                right.variadic_type.as_ref().unwrap_or(&right.type_param)
                            });
                        if !union_type_comparator::can_types_overlap(
                            codebase,
                            file_path,
                            value,
                            other_value,
                            options,
                        ) {
                            return false;
                        }
                    }
                }
            }
        }

        let (_, value1) = get_arrayish_params(type1_part, codebase).unwrap();
        let (_, value2) = get_arrayish_params(type2_part, codebase).unwrap();
        return union_type_comparator::can_types_overlap(
            codebase, file_path, &value1, &value2, options,
        );
    }

    if let (TAtomic::TDict(type_1_dict), TAtomic::TDict(type_2_dict)) = (type1_part, type2_part) {
        if array_can_be_empty(type1_part) && array_can_be_empty(type2_part) {
            return true;
        }
        return dicts_can_be_identical(type_1_dict, type_2_dict, codebase, file_path, options);
    }

    // Arrays can satisfy Traversable/Container interfaces. Compare their
    // possible keys and values, rather than demanding assignability in either
    // direction (e.g. vec<mixed> may contain only strings at runtime).
    let array_and_interface = match (type1_part, type2_part) {
        (
            array @ (TAtomic::TVec(..) | TAtomic::TDict(..) | TAtomic::TKeyset { .. }),
            interface @ TAtomic::TNamedObject(..),
        )
        | (
            interface @ TAtomic::TNamedObject(..),
            array @ (TAtomic::TVec(..) | TAtomic::TDict(..) | TAtomic::TKeyset { .. }),
        ) => Some((array, interface)),
        _ => None,
    };
    if let Some((array, interface)) = array_and_interface
        && let Some((interface_key, interface_value)) = get_arrayish_params(interface, codebase)
    {
        if array_can_be_empty(array) {
            return true;
        }
        match array {
            TAtomic::TVec(TVec {
                known_items: Some(items),
                ..
            }) => {
                for (optional, value) in items.values() {
                    if !optional
                        && !union_type_comparator::can_types_overlap(
                            codebase,
                            file_path,
                            value,
                            &interface_value,
                            options,
                        )
                    {
                        return false;
                    }
                }
            }
            TAtomic::TDict(TDict {
                known_items: Some(items),
                ..
            }) => {
                let interface_dict = TDict {
                    params: Some((
                        Box::new(interface_key.clone()),
                        Box::new(interface_value.clone()),
                    )),
                    known_items: None,
                    non_empty: false,
                    shape_name: None,
                    is_shape: false,
                };
                for (key, (optional, value)) in items.iter() {
                    if !optional
                        && !dict_entry_can_overlap(
                            key,
                            value,
                            &interface_dict,
                            codebase,
                            file_path,
                            options,
                        )
                    {
                        return false;
                    }
                }
            }
            _ => {}
        }
        let (array_key, array_value) = get_arrayish_params(array, codebase).unwrap();
        return union_type_comparator::can_types_overlap(
            codebase,
            file_path,
            &array_key,
            &interface_key,
            options,
        ) && union_type_comparator::can_types_overlap(
            codebase,
            file_path,
            &array_value,
            &interface_value,
            options,
        );
    }

    let mut first_comparison_result = TypeComparisonResult::new();
    let mut second_comparison_result = TypeComparisonResult::new();

    is_contained_by(
        codebase,
        file_path,
        type1_part,
        type2_part,
        options.inside_assertion,
        &mut first_comparison_result,
    ) || is_contained_by(
        codebase,
        file_path,
        type2_part,
        type1_part,
        options.inside_assertion,
        &mut second_comparison_result,
    ) || (first_comparison_result.type_coerced.unwrap_or(false)
        && second_comparison_result.type_coerced.unwrap_or(false))
}

pub fn expand_constant_value(v: &ConstantInfo, codebase: &CodebaseInfo) -> TAtomic {
    if let Some(TAtomic::TEnumLiteralCase {
        enum_name,
        member_name,
        ..
    }) = &v.inferred_type
        && let Some(classlike_info) = codebase.classlike_infos.get(enum_name)
        && let Some(constant_info) = classlike_info.constants.get(member_name)
    {
        return expand_constant_value(constant_info, codebase);
    }

    v.inferred_type.clone().unwrap_or(
        v.provided_type
            .clone()
            .map(|t| t.get_single_owned())
            .unwrap_or(TAtomic::TArraykey { from_any: true }),
    )
}

fn array_can_be_empty(atomic: &TAtomic) -> bool {
    match atomic {
        TAtomic::TVec(vec) => {
            !vec.non_empty
                && vec.known_count.is_none_or(|count| count == 0)
                && vec
                    .known_items
                    .as_ref()
                    .is_none_or(|items| items.values().all(|(optional, _)| *optional))
        }
        TAtomic::TDict(dict) => {
            !dict.non_empty
                && dict
                    .known_items
                    .as_ref()
                    .is_none_or(|items| items.values().all(|(optional, _)| *optional))
        }
        TAtomic::TKeyset { non_empty, .. } => !non_empty,
        _ => false,
    }
}

fn dicts_can_be_identical(
    type_1_dict: &TDict,
    type_2_dict: &TDict,
    codebase: &CodebaseInfo,
    file_path: &FilePath,
    options: union_type_comparator::OverlapOptions,
) -> bool {
    let mut has_required_entry = false;
    for (left, right) in [(type_1_dict, type_2_dict), (type_2_dict, type_1_dict)] {
        if let Some(items) = &left.known_items {
            for (key, (optional, value)) in items.iter() {
                // Two optional, incompatible entries may both be absent.
                if *optional {
                    continue;
                }
                has_required_entry = true;
                if !dict_entry_can_overlap(key, value, right, codebase, file_path, options) {
                    return false;
                }
            }
        }
    }
    if has_required_entry {
        return true;
    }

    // Neither side has required keys, but at least one side is known nonempty.
    // Find a possible shared entry among optional fields or open parameters.
    for (left, right) in [(type_1_dict, type_2_dict), (type_2_dict, type_1_dict)] {
        if let Some(items) = &left.known_items {
            for (key, (_, value)) in items.iter() {
                if dict_entry_can_overlap(key, value, right, codebase, file_path, options) {
                    return true;
                }
            }
        }
    }
    match (&type_1_dict.params, &type_2_dict.params) {
        (Some(left), Some(right)) => {
            union_type_comparator::can_types_overlap(
                codebase, file_path, &left.0, &right.0, options,
            ) && union_type_comparator::can_types_overlap(
                codebase, file_path, &left.1, &right.1, options,
            )
        }
        _ => false,
    }
}

fn dict_entry_can_overlap(
    key: &DictKey,
    value: &crate::t_union::TUnion,
    other: &TDict,
    codebase: &CodebaseInfo,
    file_path: &FilePath,
    options: union_type_comparator::OverlapOptions,
) -> bool {
    if let Some((_, other_value)) = other.known_items.as_ref().and_then(|items| items.get(key)) {
        return union_type_comparator::can_types_overlap(
            codebase,
            file_path,
            value,
            other_value,
            options,
        );
    }
    let Some((other_key, other_value)) = &other.params else {
        return false;
    };
    let key_type = match key {
        DictKey::Int(value) => wrap_atomic(TAtomic::TLiteralInt {
            value: *value as i64,
        }),
        DictKey::String(value) => wrap_atomic(TAtomic::TLiteralString {
            value: value.clone(),
        }),
        DictKey::Enum(class, member) => codebase
            .get_class_constant_type(class, false, member, Default::default())
            .unwrap_or_else(|| crate::ttype::get_arraykey(false)),
    };
    union_type_comparator::can_types_overlap(codebase, file_path, &key_type, other_key, options)
        && union_type_comparator::can_types_overlap(
            codebase,
            file_path,
            value,
            other_value,
            options,
        )
}
