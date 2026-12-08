use super::{atomic_type_comparator, type_comparison_result::TypeComparisonResult};
use crate::{
    class_constant_info::ConstantInfo,
    code_location::FilePath,
    codebase_info::CodebaseInfo,
    t_atomic::{TAtomic, TDict, TNamedObject},
};
use hakana_str::StrId;

/// Checks whether a literal int or string value matches a single case of an enum.
fn literal_matches_enum_case(literal: &TAtomic, member_storage: &ConstantInfo) -> bool {
    match (literal, &member_storage.inferred_type) {
        (
            TAtomic::TLiteralString { value: input_value },
            Some(TAtomic::TLiteralString {
                value: inferred_value,
            }),
        ) => inferred_value == input_value,
        (
            TAtomic::TLiteralInt { value: input_value },
            Some(TAtomic::TLiteralInt {
                value: inferred_value,
            }),
        ) => inferred_value == input_value,
        _ => false,
    }
}

/// Checks whether a literal int or string value matches any case of the given enum.
fn literal_matches_enum_value(
    codebase: &CodebaseInfo,
    enum_name: &StrId,
    literal: &TAtomic,
) -> bool {
    let Some(c) = codebase.classlike_infos.get(enum_name) else {
        return false;
    };

    c.constants
        .values()
        .any(|member_storage| literal_matches_enum_case(literal, member_storage))
}

pub fn is_contained_by(
    codebase: &CodebaseInfo,
    file_path: &FilePath,
    input_type_part: &TAtomic,
    container_type_part: &TAtomic,
    inside_assertion: bool,
    atomic_comparison_result: &mut TypeComparisonResult,
) -> bool {
    // Preserve the type represented by a generic name while collecting
    // constraints. Its `as` bound alone would forget the generic's identity.
    if let TAtomic::TClassname { as_type: container }
    | TAtomic::TClassPtr { as_type: container }
    | TAtomic::TTypename { as_type: container } = container_type_part
        && matches!(**container, TAtomic::TTypeVariable { .. })
    {
        let input = match input_type_part {
            TAtomic::TGenericClassname {
                param_name,
                defining_entity,
                as_type,
            }
            | TAtomic::TGenericClassPtr {
                param_name,
                defining_entity,
                as_type,
            }
            | TAtomic::TGenericTypename {
                param_name,
                defining_entity,
                as_type,
            } => Some(crate::ttype::wrap_atomic(TAtomic::TGenericParam(
                crate::t_atomic::TGenericParam {
                    param_name: *param_name,
                    defining_entity: *defining_entity,
                    as_type: Box::new(crate::ttype::wrap_atomic((**as_type).clone())),
                },
            ))),
            TAtomic::TLiteralClassname { name } | TAtomic::TLiteralClassPtr { name }
                if codebase.typedef_exists(name) =>
            {
                Some(crate::t_union::TUnion::new(
                    crate::ttype::template::standin_type_replacer::get_actual_type_from_literal(
                        name, codebase, file_path,
                    ),
                ))
            }
            _ => None,
        };
        if let Some(input) = input {
            if container_type_part.is_class_ptr() && !input_type_part.is_class_ptr() {
                return false;
            }
            return super::union_type_comparator::is_contained_by(
                codebase,
                file_path,
                &input,
                &crate::ttype::wrap_atomic((**container).clone()),
                false,
                false,
                inside_assertion,
                atomic_comparison_result,
            );
        }
    }

    // compare identical types

    if matches!(container_type_part, TAtomic::TInt) && matches!(input_type_part, TAtomic::TInt) {
        return true;
    }

    if matches!(container_type_part, TAtomic::TFloat) && matches!(input_type_part, TAtomic::TFloat)
    {
        return true;
    }

    if matches!(container_type_part, TAtomic::TString)
        && matches!(input_type_part, TAtomic::TString)
    {
        return true;
    }

    if matches!(container_type_part, TAtomic::TStringWithFlags(true, false))
        && matches!(input_type_part, TAtomic::TStringWithFlags(true, _))
    {
        return true;
    }

    if matches!(container_type_part, TAtomic::TStringWithFlags(true, true))
        && matches!(input_type_part, TAtomic::TStringWithFlags(true, true))
    {
        return true;
    }

    if matches!(container_type_part, TAtomic::TArraykey { .. })
        && matches!(input_type_part, TAtomic::TArraykey { .. })
    {
        return true;
    }

    if matches!(container_type_part, TAtomic::TFalse) && matches!(input_type_part, TAtomic::TFalse)
    {
        return true;
    }

    if matches!(container_type_part, TAtomic::TTrue) && matches!(input_type_part, TAtomic::TTrue) {
        return true;
    }

    if matches!(container_type_part, TAtomic::TBool)
        && matches!(
            input_type_part,
            TAtomic::TBool | TAtomic::TTrue | TAtomic::TFalse
        )
    {
        return true;
    }

    if matches!(container_type_part, TAtomic::TNum)
        && matches!(
            input_type_part,
            TAtomic::TNum | TAtomic::TFloat | TAtomic::TInt | TAtomic::TLiteralInt { .. }
        )
    {
        return true;
    }

    if let TAtomic::TLiteralClassname {
        name: container_name,
        ..
    } = container_type_part
        && let TAtomic::TLiteralClassname {
            name: input_name, ..
        } = input_type_part
    {
        return input_name == container_name;
    }

    if let TAtomic::TLiteralString {
        value: container_value,
        ..
    } = container_type_part
    {
        if let TAtomic::TLiteralString {
            value: input_value, ..
        } = input_type_part
        {
            return input_value == container_value;
        }

        // Let classname<T> literals returned by `nameof T` be equivalent to string literals.
        // During the migration from classname<T> strings to class<T> pointers,
        // also support class<T> pointers returned by T::class here.
        if let TAtomic::TLiteralClassname { .. } | TAtomic::TLiteralClassPtr { .. } =
            input_type_part
        {
            // TODO: actually resolve the classname, however this requires passing in an interner everywhere
            return true;
        }
    }

    if let TAtomic::TLiteralInt {
        value: container_value,
        ..
    } = container_type_part
        && let TAtomic::TLiteralInt {
            value: input_value, ..
        } = input_type_part
    {
        return input_value == container_value;
    }

    if let TAtomic::TEnum {
        name: container_name,
        ..
    } = container_type_part
    {
        if let TAtomic::TEnum {
            name: input_name, ..
        } = input_type_part
        {
            return container_name == input_name;
        }

        if let TAtomic::TEnumLiteralCase {
            enum_name: input_name,
            ..
        } = input_type_part
        {
            return container_name == input_name;
        }

        // Consider an enum to contain literal ints or strings matching one of its cases.
        // This requires an `as EnumType` assertion to avoid a typechecker error,
        // so only admit this if comparing types outside such an assertion so that we do not
        // falsely raise a RedundantTypeComparison error.
        if !inside_assertion
            && literal_matches_enum_value(codebase, container_name, input_type_part)
        {
            return true;
        }

        return false;
    }

    if let TAtomic::TEnum {
        name: container_name,
        as_type: input_as_type,
        ..
    } = input_type_part
    {
        // Ensure an enum is considered compatible with literal ints or strings matching one of its cases
        // for type assertion purposes.
        if inside_assertion
            && literal_matches_enum_value(codebase, container_name, container_type_part)
        {
            return true;
        }
        let input_as_type = input_as_type
            .as_deref()
            .or_else(|| {
                codebase
                    .classlike_infos
                    .get(container_name)
                    .and_then(|info| info.enum_as_type.as_deref())
            })
            .unwrap_or(&TAtomic::TArraykey { from_any: false });
        if let TAtomic::TStringWithFlags(..) = container_type_part {
            return is_contained_by(
                codebase,
                file_path,
                input_as_type,
                &TAtomic::TString,
                inside_assertion,
                atomic_comparison_result,
            );
        }

        return atomic_type_comparator::is_contained_by(
            codebase,
            file_path,
            input_as_type,
            container_type_part,
            inside_assertion,
            atomic_comparison_result,
        );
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
    ) = (input_type_part, container_type_part)
        && enum_1_name == enum_2_name
        && enum_1_member_name == enum_2_member_name
    {
        return true;
    }

    // handles newtypes (hopefully)
    if let TAtomic::TEnumLiteralCase {
        enum_name, as_type, ..
    } = input_type_part
    {
        if let TAtomic::TEnumLiteralCase { .. } = container_type_part {
            return false;
        }

        return atomic_type_comparator::is_contained_by(
            codebase,
            file_path,
            as_type
                .as_deref()
                .or_else(|| {
                    codebase
                        .classlike_infos
                        .get(enum_name)
                        .and_then(|info| info.enum_as_type.as_deref())
                })
                .unwrap_or(&TAtomic::TArraykey { from_any: false }),
            container_type_part,
            false,
            atomic_comparison_result,
        );
    }

    if let TAtomic::TEnumLiteralCase {
        enum_name: container_name,
        member_name,
        ..
    } = container_type_part
    {
        return codebase
            .classlike_infos
            .get(container_name)
            .and_then(|c| c.constants.get(member_name))
            // check if a literal int or string matches an enum case
            .is_some_and(|member_storage| {
                literal_matches_enum_case(input_type_part, member_storage)
            });
    }

    // compare non-identical types

    if matches!(container_type_part, TAtomic::TString) && input_type_part.is_string_subtype() {
        return true;
    }

    if matches!(input_type_part, TAtomic::TString) && container_type_part.is_string_subtype() {
        atomic_comparison_result.type_coerced = Some(true);
        if matches!(container_type_part, TAtomic::TLiteralString { .. }) {
            atomic_comparison_result.type_coerced_to_literal = Some(true);
        }
        return false;
    }

    if matches!(container_type_part, TAtomic::TInt)
        && matches!(input_type_part, TAtomic::TLiteralInt { .. })
    {
        return true;
    }

    if matches!(input_type_part, TAtomic::TInt)
        && matches!(container_type_part, TAtomic::TLiteralInt { .. })
    {
        atomic_comparison_result.type_coerced = Some(true);
        atomic_comparison_result.type_coerced_to_literal = Some(true);
        return false;
    }

    if (matches!(input_type_part, TAtomic::TFalse | TAtomic::TTrue))
        && matches!(container_type_part, TAtomic::TBool)
    {
        return true;
    }

    if (matches!(container_type_part, TAtomic::TFalse | TAtomic::TTrue))
        && matches!(input_type_part, TAtomic::TBool)
    {
        atomic_comparison_result.type_coerced = Some(true);
        return false;
    }

    if matches!(container_type_part, TAtomic::TArraykey { .. })
        && (input_type_part.is_int() || input_type_part.is_string())
    {
        return true;
    }

    if let TAtomic::TArraykey { from_any } = input_type_part
        && (container_type_part.is_int() || container_type_part.is_string())
    {
        atomic_comparison_result.type_coerced = Some(true);
        if *from_any {
            atomic_comparison_result.type_coerced_from_nested_mixed = Some(true);
            atomic_comparison_result.type_coerced_from_nested_any = Some(true);
        }
        return false;
    }

    if matches!(container_type_part, TAtomic::TScalar) && input_type_part.is_some_scalar() {
        return true;
    }

    if matches!(input_type_part, TAtomic::TScalar) && container_type_part.is_some_scalar() {
        atomic_comparison_result.type_coerced = Some(true);
        return false;
    }

    if let TAtomic::TStringWithFlags(container_is_nonempty, container_is_nonspecific_literal) =
        container_type_part
    {
        match input_type_part {
            // During the migration from classname<T> strings to class<T> pointers,
            // support coercing class<T> pointers into string containers.
            // This is governed by the typechecker flag `class_pointer_ban_classname_static_meth`.
            TAtomic::TLiteralClassname { .. }
            | TAtomic::TClassname { .. }
            | TAtomic::TLiteralClassPtr { .. }
            | TAtomic::TClassPtr { .. }
            | TAtomic::TTypename { .. } => {
                return true;
            }
            TAtomic::TStringWithFlags(input_is_nonempty, input_is_nonspecific_literal) => {
                if (*input_is_nonempty || !container_is_nonempty)
                    && (*input_is_nonspecific_literal || *container_is_nonspecific_literal)
                {
                    return true;
                }

                return false;
            }
            TAtomic::TLiteralString { value } => {
                return !value.is_empty() || !container_is_nonempty;
            }
            _ => {}
        }
    }

    if matches!(input_type_part, TAtomic::TStringWithFlags(true, _))
        && matches!(
            container_type_part,
            TAtomic::TLiteralClassname { .. }
                | TAtomic::TClassname { .. }
                | TAtomic::TTypename { .. }
                | TAtomic::TClassPtr { .. }
                | TAtomic::TLiteralClassPtr { .. }
        )
    {
        atomic_comparison_result.type_coerced = Some(true);
        return false;
    }

    // classname<Foo> into classname<Bar>
    if let TAtomic::TClassname {
        as_type: container_name,
        ..
    } = container_type_part
    {
        // During the migration from classname<T> strings to class<T> pointers,
        // support coercing class<T> pointers into classname<T> containers.
        // This is governed by the typechecker flag `class_pointer_ban_classname_static_meth`.
        match input_type_part {
            TAtomic::TClassname {
                as_type: input_name,
            }
            | TAtomic::TClassPtr {
                as_type: input_name,
            } => {
                return atomic_type_comparator::is_contained_by(
                    codebase,
                    file_path,
                    input_name,
                    container_name,
                    inside_assertion,
                    atomic_comparison_result,
                );
            }
            TAtomic::TGenericClassname {
                as_type: input_as_type,
                ..
            }
            | TAtomic::TGenericTypename {
                as_type: input_as_type,
                ..
            }
            | TAtomic::TGenericClassPtr {
                as_type: input_as_type,
                ..
            } => {
                return atomic_type_comparator::is_contained_by(
                    codebase,
                    file_path,
                    input_as_type,
                    container_name,
                    inside_assertion,
                    atomic_comparison_result,
                );
            }
            _ => {}
        }
    }

    // class<T> into class<Bar>, where T as Bar
    if let TAtomic::TClassPtr {
        as_type: container_name,
    } = container_type_part
        && let TAtomic::TGenericClassPtr {
            as_type: input_as_type,
            ..
        } = input_type_part
    {
        return atomic_type_comparator::is_contained_by(
            codebase,
            file_path,
            input_as_type,
            container_name,
            inside_assertion,
            atomic_comparison_result,
        );
    }

    if let TAtomic::TTypename {
        as_type: container_name,
        ..
    } = container_type_part
    {
        if let TAtomic::TTypename {
            as_type: input_name,
            ..
        } = input_type_part
        {
            return atomic_type_comparator::is_contained_by(
                codebase,
                file_path,
                input_name,
                container_name,
                inside_assertion,
                atomic_comparison_result,
            );
        }

        if let TAtomic::TGenericClassname {
            as_type: input_as_type,
            ..
        }
        | TAtomic::TGenericClassPtr {
            as_type: input_as_type,
            ..
        }
        | TAtomic::TGenericTypename {
            as_type: input_as_type,
            ..
        } = input_type_part
        {
            return atomic_type_comparator::is_contained_by(
                codebase,
                file_path,
                input_as_type,
                container_name,
                inside_assertion,
                atomic_comparison_result,
            );
        }
    }

    // Foo::class or nameof Foo into classname<Bar> or typename<Bar>
    if let TAtomic::TClassname {
        as_type: container_name,
    }
    | TAtomic::TTypename {
        as_type: container_name,
    }
    | TAtomic::TGenericClassname {
        as_type: container_name,
        ..
    }
    | TAtomic::TClassPtr {
        as_type: container_name,
    }
    | TAtomic::TGenericClassPtr {
        as_type: container_name,
        ..
    }
    | TAtomic::TGenericTypename {
        as_type: container_name,
        ..
    } = container_type_part
    {
        // Accept both classname<T> and class<T> here during class pointer migration.
        // The latter will be a typechecker error if class_class_type=true and class_sub_classname=false.
        match input_type_part {
            TAtomic::TLiteralClassname {
                name: input_name, ..
            }
            | TAtomic::TLiteralClassPtr { name: input_name } => {
                // Can't pass off a classname<T> as a class<T>.
                if container_type_part.is_class_ptr() && !input_type_part.is_class_ptr() {
                    return false;
                }

                let input_type = if codebase.enum_exists(input_name) {
                    TAtomic::TEnum {
                        name: *input_name,
                        as_type: None,
                        underlying_type: None,
                    }
                } else if let Some(typedef_info) = codebase.type_definitions.get(input_name) {
                    if let TAtomic::TTypeAlias {
                        name: alias_name, ..
                    } = &**container_name
                        && alias_name == input_name
                    {
                        return true;
                    }

                    // the container type may have been expanded from a type alias
                    // of a shape, in which case shape_name records its origin
                    if let TAtomic::TDict(TDict {
                        shape_name: Some((shape_name, None)),
                        ..
                    }) = &**container_name
                        && shape_name == input_name
                    {
                        return true;
                    }

                    typedef_info.actual_type.clone().get_single_owned()
                } else {
                    TAtomic::TNamedObject(TNamedObject {
                        name: *input_name,
                        type_params: None,
                        is_this: false,
                        remapped_params: false,
                    })
                };

                return atomic_type_comparator::is_contained_by(
                    codebase,
                    file_path,
                    &input_type,
                    container_name,
                    inside_assertion,
                    atomic_comparison_result,
                );
            }
            TAtomic::TClassname {
                as_type: input_as_type,
                ..
            }
            | TAtomic::TClassPtr {
                as_type: input_as_type,
            } => {
                // Can't pass off a classname<T> as a class<T>.
                if container_type_part.is_class_ptr() && !input_type_part.is_class_ptr() {
                    return false;
                }

                return atomic_type_comparator::is_contained_by(
                    codebase,
                    file_path,
                    input_as_type,
                    container_name,
                    inside_assertion,
                    atomic_comparison_result,
                );
            }
            _ => {}
        }
    }

    if let TAtomic::TGenericTypename {
        as_type: container_name,
        ..
    } = container_type_part
    {
        match input_type_part {
            TAtomic::TLiteralClassname {
                name: input_name, ..
            }
            | TAtomic::TLiteralClassPtr { name: input_name } => {
                return codebase.class_or_interface_exists(input_name)
                    || codebase.typedef_exists(input_name);
            }
            TAtomic::TGenericClassname {
                as_type: input_as_type,
                ..
            }
            | TAtomic::TGenericTypename {
                as_type: input_as_type,
                ..
            }
            | TAtomic::TGenericClassPtr {
                as_type: input_as_type,
                ..
            } => {
                return atomic_type_comparator::is_contained_by(
                    codebase,
                    file_path,
                    input_as_type,
                    container_name,
                    inside_assertion,
                    atomic_comparison_result,
                );
            }
            _ => {}
        }
    }

    if let TAtomic::TGenericTypename { .. } = input_type_part
        && let TAtomic::TString = container_type_part
    {
        return true;
    }

    // classname<Foo> into Bar::class
    if let TAtomic::TClassname {
        as_type: input_name,
        ..
    }
    | TAtomic::TClassPtr {
        as_type: input_name,
    }
    | TAtomic::TGenericClassPtr {
        as_type: input_name,
        ..
    }
    | TAtomic::TGenericClassname {
        as_type: input_name,
        ..
    } = input_type_part
        && let TAtomic::TLiteralClassname {
            name: container_name,
            ..
        }
        | TAtomic::TLiteralClassPtr {
            name: container_name,
        } = container_type_part
    {
        if atomic_type_comparator::is_contained_by(
            codebase,
            file_path,
            &TAtomic::TNamedObject(TNamedObject {
                name: *container_name,
                type_params: None,
                is_this: false,
                remapped_params: false,
            }),
            input_name,
            inside_assertion,
            atomic_comparison_result,
        ) {
            atomic_comparison_result.type_coerced = Some(true);
        }

        return false;
    }

    false
}
