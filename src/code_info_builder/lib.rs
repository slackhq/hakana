use std::sync::Arc;

use crate::typehint_resolver::get_type_from_hint;
use hakana_aast_helper::Uses;
use hakana_code_info::attribute_info::AttributeInfo;
use hakana_code_info::file_info::{FileInfo, ParserError};
use hakana_code_info::functionlike_info::FunctionLikeInfo;
use hakana_code_info::issue::IssueKind;
use hakana_code_info::t_atomic::{DictKey, TDict};
use hakana_code_info::t_union::TUnion;
use hakana_code_info::ttype::{get_bool, get_int, get_mixed_any, get_string, wrap_atomic};
use hakana_code_info::{FileSource, GenericParent};
use hakana_code_info::{
    ast_signature::DefSignatureNode, class_constant_info::ConstantInfo, classlike_info::Variance,
    code_location::HPos, codebase_info::CodebaseInfo, t_atomic::TAtomic,
    taint::string_to_source_types, type_definition_info::TypeDefinitionInfo,
    type_resolution::TypeResolutionContext,
};
use hakana_parser::aast;
use hakana_parser::aast::FunParam;
use hakana_parser::aast::Id;
use hakana_parser::aast::Tparam;
use hakana_parser::aast::TypeHint;
use hakana_parser::aast_visitor::AstParams;
use hakana_parser::aast_visitor::Node;
use hakana_parser::aast_visitor::Visitor;
use hakana_parser::aast_visitor::visit;
use hakana_str::{StrId, ThreadedInterner};
use rustc_hash::{FxHashMap, FxHashSet};
use std::hash::{Hash, Hasher};

mod classlike_scanner;
mod functionlike_scanner;
mod pcre_parser;
pub mod simple_type_inferer;
pub mod typehint_resolver;

#[derive(Clone, Debug)]
struct ShapeTypeConstant {
    type_name: StrId,
    map: FxHashMap<String, String>,
}

#[derive(Clone)]
struct Context {
    classlike_name: Option<StrId>,
    function_name: Option<StrId>,
    member_name: Option<StrId>,
    has_yield: bool,
    has_throw: bool,
    has_asio_join: bool,
    has_static_field_access: bool,
    uses_position: Option<(usize, usize)>,
    namespace_position: Option<(usize, usize)>,
}

struct Scanner<'a> {
    codebase: &'a mut CodebaseInfo,
    interner: &'a mut ThreadedInterner,
    file_source: FileSource<'a>,
    resolved_names: &'a FxHashMap<u32, StrId>,
    all_custom_issues: &'a FxHashSet<String>,
    user_defined: bool,
    closure_refs: Vec<u32>,
    /// The type parameters of the function being visited, for the closures in its body:
    /// the function itself is only added to the codebase once its body has been visited.
    function_template_types: Vec<(StrId, Vec<(GenericParent, Arc<TUnion>)>)>,
    function_where_constraints: Vec<(StrId, TUnion)>,
    ast_nodes: Vec<DefSignatureNode>,
    uses: Uses,
    shape_type_constants: FxHashMap<StrId, ShapeTypeConstant>,
}

impl<'ast> Visitor<'ast> for Scanner<'_> {
    type Params = AstParams<Context, ()>;

    fn object(&mut self) -> &mut dyn Visitor<'ast, Params = Self::Params> {
        self
    }

    fn visit_def(&mut self, c: &mut Context, p: &aast::Def) -> Result<(), ()> {
        match p {
            aast::Def::Namespace(ns) => {
                if !ns.0.1.is_empty() {
                    c.namespace_position = Some((ns.0.0.start_offset() - 10, ns.0.0.end_offset()));
                }
            }
            aast::Def::NamespaceUse(uses) => {
                for (_, name, alias_name) in uses.iter() {
                    let adjusted_start = name
                        .0
                        .to_raw_span(self.file_source.line_index)
                        .start
                        .beg_of_line();
                    if let Some(ref mut uses_position) = c.uses_position {
                        uses_position.0 = std::cmp::min(uses_position.0, adjusted_start);
                        uses_position.1 =
                            std::cmp::max(uses_position.1, alias_name.0.end_offset() + 1);
                    } else {
                        c.uses_position = Some((adjusted_start, alias_name.0.end_offset() + 1));
                    }
                }
            }
            _ => {}
        }

        let result = p.recurse(c, self);

        if let aast::Def::Namespace(_) = p {
            c.namespace_position = None;
            c.uses_position = None;
        }

        result
    }

    fn visit_class_(&mut self, c: &mut Context, class: &aast::Class_) -> Result<(), ()> {
        let class_name = *self
            .resolved_names
            .get(&(class.name.0.start_offset() as u32))
            .unwrap();

        classlike_scanner::scan(
            self.codebase,
            self.interner,
            self.all_custom_issues,
            self.resolved_names,
            &class_name,
            class,
            &self.file_source,
            self.user_defined,
            self.file_source.comments,
            c.namespace_position,
            c.uses_position,
            &mut self.ast_nodes,
            &self.uses,
        );

        class.recurse(
            &mut Context {
                classlike_name: Some(class_name),
                function_name: None,
                ..*c
            },
            self,
        )
    }

    fn visit_gconst(&mut self, c: &mut Context, gc: &aast::Gconst) -> Result<(), ()> {
        let name = *self
            .resolved_names
            .get(&(gc.name.0.start_offset() as u32))
            .unwrap();

        let definition_location = HPos::new(
            &gc.name.0,
            self.file_source.file_path,
            self.file_source.line_index,
        );

        let uses_hash = get_uses_hash(self.uses.symbol_uses.get(&name).unwrap_or(&vec![]));

        self.ast_nodes.push(DefSignatureNode {
            name,
            start_offset: definition_location.start_offset,
            end_offset: definition_location.end_offset,
            start_line: definition_location.start_line,
            end_line: definition_location.end_line,
            start_colum: definition_location.start_column,
            end_column: definition_location.end_column,
            children: Vec::new(),
            signature_hash: source_range_hash(
                self.file_source.file_contents,
                [
                    Some(&gc.span),
                    Some(&gc.name.0),
                    gc.type_.as_ref().map(|h| &h.0),
                ],
            )
            .wrapping_add(uses_hash),
            body_hash: None,
            is_function: false,
            is_constant: true,
        });

        self.codebase.insert_constant_info(
            name,
            ConstantInfo {
                pos: definition_location,
                type_pos: if let Some(t) = &gc.type_ {
                    Some(HPos::new(
                        &t.0,
                        self.file_source.file_path,
                        self.file_source.line_index,
                    ))
                } else {
                    None
                },
                provided_type: if let Some(t) = &gc.type_ {
                    get_type_from_hint(
                        t.1,
                        None,
                        &TypeResolutionContext::new(),
                        self.resolved_names,
                        self.file_source.file_path,
                        t.0.start_offset() as u32,
                    )
                } else {
                    None
                },
                inferred_type: simple_type_inferer::infer(&gc.value, self.resolved_names, false),
                unresolved_value: None,
                is_abstract: false,
                allow_non_exclusive_enum_values: false,
                suppressed_issues: vec![],
                defining_class: StrId::EMPTY,
            },
        );

        if let Some(shape_type_constant) = self.shape_type_constants.get(&name).cloned() {
            let full_type = simple_type_inferer::infer(&gc.value, self.resolved_names, true);

            if let Some(full_type) = full_type {
                // Transform full_type using shape_type_constant.map
                // where the realised constant values from the enum cases correspond to Hack types
                // e.g. if MySpecialTypeEnum::INTISH = 'intish' and we have a map of 'intish' => 'int'
                // then any thing in the constant 'some_key' => MySpecialTypeEnum::INTISH should map to
                // a shape type of `'some_key' => int`.
                // If we have an enum case MySpecialTypeEnum::INT = 'int' then we don't need the
                // mapping -- 'some_other_key' => MySpecialTypeEnum::INT just maps to a shape type
                // of `'some_other_key' => int`

                let transformed_type = transform_shape_type_constant(
                    full_type,
                    &shape_type_constant.map,
                    self.codebase,
                );

                if let Some(type_storage) = self
                    .codebase
                    .type_definitions
                    .get_mut(&shape_type_constant.type_name)
                {
                    type_storage.actual_type = wrap_atomic(transformed_type);
                }
            }
        }

        gc.recurse(c, self)
    }

    fn visit_func_body(&mut self, c: &mut Context, p: &aast::FuncBody) -> Result<(), ()> {
        if !self.user_defined {
            Result::Ok(())
        } else {
            p.recurse(c, self)
        }
    }

    fn visit_typedef(&mut self, c: &mut Context, typedef: &aast::Typedef) -> Result<(), ()> {
        let type_name = *self
            .resolved_names
            .get(&(typedef.name.0.start_offset() as u32))
            .unwrap();

        let mut template_type_map = vec![];

        let mut generic_variance = FxHashMap::default();

        let mut type_context = TypeResolutionContext::new();

        for type_param_node in typedef.tparams.iter() {
            let param_name = self
                .resolved_names
                .get(&(type_param_node.name.0.start_offset() as u32))
                .unwrap();
            type_context.template_type_map.push((
                *param_name,
                vec![(
                    GenericParent::TypeDefinition(type_name),
                    Arc::new(get_mixed_any()),
                )],
            ));
        }

        for (i, param) in typedef.tparams.iter().enumerate() {
            let constraint = param.constraints.first();

            let constraint_type = if let Some(k) = constraint {
                get_type_from_hint(
                    k.1.1,
                    None,
                    &type_context,
                    self.resolved_names,
                    self.file_source.file_path,
                    k.1.0.start_offset() as u32,
                )
                .unwrap()
            } else {
                get_mixed_any()
            };

            let h = vec![(
                GenericParent::TypeDefinition(type_name),
                Arc::new(constraint_type.clone()),
            )];

            match param.variance {
                aast::Variance::Covariant => {
                    generic_variance.insert(i, Variance::Covariant);
                }
                aast::Variance::Contravariant => {
                    generic_variance.insert(i, Variance::Contravariant);
                }
                aast::Variance::Invariant => {
                    generic_variance.insert(i, Variance::Invariant);
                }
            }

            let param_name = self
                .resolved_names
                .get(&(param.name.0.start_offset() as u32))
                .unwrap();

            template_type_map.push((*param_name, h));
        }

        let mut definition_location = HPos::new(
            &typedef.span,
            self.file_source.file_path,
            self.file_source.line_index,
        );

        if let Some(user_attribute) = typedef.user_attributes.first() {
            definition_location.start_line =
                user_attribute.name.0.line(self.file_source.line_index) as u32;
            definition_location.start_offset = user_attribute.name.0.start_offset() as u32;
        }

        let uses_hash = get_uses_hash(self.uses.symbol_uses.get(&type_name).unwrap_or(&vec![]));

        self.ast_nodes.push(DefSignatureNode {
            name: type_name,
            start_offset: definition_location.start_offset,
            end_offset: definition_location.end_offset,
            start_line: definition_location.start_line,
            end_line: definition_location.end_line,
            start_colum: definition_location.start_column,
            end_column: definition_location.end_column,
            children: Vec::new(),
            signature_hash: hakana_parser::source_hash(
                self.file_source.file_contents,
                definition_location.start_offset as usize,
                definition_location.end_offset as usize,
            )
            .wrapping_add(uses_hash),
            body_hash: None,
            is_function: false,
            is_constant: false,
        });

        let mut is_literal_string = false;
        let mut is_codegen = false;

        let mut shape_source_attribute = None;
        let mut shape_type_constant_attribute = None;

        let mut attributes = vec![];

        for user_attribute in &typedef.user_attributes {
            let attribute_name = self
                .resolved_names
                .get(&(user_attribute.name.0.start_offset() as u32))
                .unwrap();

            attributes.push(AttributeInfo {
                name: *attribute_name,
            });

            match *attribute_name {
                StrId::HAKANA_SECURITY_ANALYSIS_SHAPE_SOURCE => {
                    shape_source_attribute = Some(user_attribute);
                }
                StrId::HAKANA_SPECIAL_TYPES_LITERAL_STRING => {
                    is_literal_string = true;
                }
                StrId::CODEGEN => {
                    is_codegen = true;
                }
                StrId::HAKANA_SHAPE_TYPE_FROM_CONSTANT => {
                    shape_type_constant_attribute = Some(user_attribute);
                }
                _ => {}
            }
        }

        let source_file;
        let mut actual_type;

        match &typedef.assignment {
            aast::TypedefAssignment::SimpleTypeDef(typedef_innser) => {
                if typedef_innser.vis.is_opaque() {
                    source_file = Some(self.file_source.file_path);
                } else {
                    source_file = None;
                }

                actual_type = get_type_from_hint(
                    typedef.runtime_type.1,
                    None,
                    &TypeResolutionContext {
                        template_type_map: template_type_map.clone(),
                        template_supers: vec![],
                    },
                    self.resolved_names,
                    self.file_source.file_path,
                    typedef.runtime_type.0.start_offset() as u32,
                )
                .unwrap();
            }
            aast::TypedefAssignment::CaseType(first_variant, other_variants) => {
                source_file = None;

                actual_type = get_type_from_hint(
                    first_variant.hint.1,
                    None,
                    &TypeResolutionContext {
                        template_type_map: template_type_map.clone(),
                        template_supers: vec![],
                    },
                    self.resolved_names,
                    self.file_source.file_path,
                    first_variant.hint.0.start_offset() as u32,
                )
                .unwrap();

                for other_variant in other_variants.iter() {
                    actual_type.types.extend(
                        get_type_from_hint(
                            other_variant.hint.1,
                            None,
                            &TypeResolutionContext {
                                template_type_map: template_type_map.clone(),
                                template_supers: vec![],
                            },
                            self.resolved_names,
                            self.file_source.file_path,
                            other_variant.hint.0.start_offset() as u32,
                        )
                        .unwrap()
                        .types,
                    );
                }
            }
        }

        let mut type_definition = TypeDefinitionInfo {
            newtype_file: source_file,
            as_type: if let Some(as_hint) = &typedef.as_constraint {
                get_type_from_hint(
                    as_hint.1,
                    None,
                    &TypeResolutionContext {
                        template_type_map: template_type_map.clone(),
                        template_supers: vec![],
                    },
                    self.resolved_names,
                    self.file_source.file_path,
                    as_hint.0.start_offset() as u32,
                )
            } else {
                None
            },
            actual_type,
            template_types: template_type_map,
            generic_variance,
            shape_field_taints: None,
            is_literal_string,
            generated: is_codegen,
            location: definition_location,
            user_defined: self.user_defined,
            attributes,
            is_case_type: matches!(typedef.assignment, aast::TypedefAssignment::CaseType(..)),
            is_recursive: false,
            expansions: Default::default(),
        };

        if let Some(shape_source_attribute) = shape_source_attribute {
            let mut shape_sources = FxHashMap::default();

            let attribute_param_expr = &shape_source_attribute.params[0];

            let attribute_param_type =
                simple_type_inferer::infer(attribute_param_expr, self.resolved_names, false);

            if let Some(atomic_param_attribute) = attribute_param_type
                && let TAtomic::TDict(TDict {
                    known_items: Some(attribute_known_items),
                    ..
                }) = atomic_param_attribute
            {
                for (name, (_, item_type)) in attribute_known_items.iter() {
                    let mut source_types = vec![];

                    if let Some(str) = item_type.get_single_literal_string_value()
                        && let Some(source_type) = string_to_source_types(str)
                    {
                        source_types.push(source_type);
                    }

                    shape_sources.insert(
                        name.clone(),
                        (
                            HPos::new(
                                shape_source_attribute.name.pos(),
                                self.file_source.file_path,
                                self.file_source.line_index,
                            ),
                            source_types,
                        ),
                    );
                }
            }

            type_definition.shape_field_taints = Some(shape_sources);
        }

        if let Some(shape_type_constant_attribute) = shape_type_constant_attribute {
            let mut type_map = FxHashMap::default();

            let attribute_param_expr = &shape_type_constant_attribute.params[0];

            if let aast::Expr_::String(str) = &attribute_param_expr.2 {
                let mut constant_name = str.to_string();

                if let Some(namespace_positiion) = c.namespace_position {
                    constant_name = self.file_source.file_contents
                        [(namespace_positiion.0 + 10)..namespace_positiion.1]
                        .to_string()
                        + "\\"
                        + &constant_name;
                }
                let constant_name = self.interner.intern(constant_name);

                // Add symbol reference from type alias to constant so invalidation works
                self.uses
                    .symbol_uses
                    .entry(type_name)
                    .or_default()
                    .push((constant_name, type_name));

                let attribute_param_expr = &shape_type_constant_attribute.params[1];

                let attribute_param_type =
                    simple_type_inferer::infer(attribute_param_expr, self.resolved_names, false);

                if let Some(atomic_param_attribute) = attribute_param_type
                    && let TAtomic::TDict(TDict {
                        known_items: Some(attribute_known_items),
                        ..
                    }) = atomic_param_attribute
                {
                    for (name, (_, item_type)) in attribute_known_items.iter() {
                        if let (DictKey::String(key_str), Some(value)) =
                            (name, item_type.get_single_literal_string_value())
                        {
                            type_map.insert(key_str.clone(), value);
                        }
                    }
                }

                self.shape_type_constants.insert(
                    constant_name,
                    ShapeTypeConstant {
                        type_name,
                        map: type_map,
                    },
                );
            }
        }

        self.codebase
            .symbols
            .add_typedef_name(type_name, source_file.is_some());
        self.codebase
            .insert_type_definition(type_name, type_definition);

        typedef.recurse(c, self)
    }

    fn visit_class_const(&mut self, c: &mut Context, m: &aast::ClassConst) -> Result<(), ()> {
        let member_name = self.interner.intern(m.id.1.to_string());

        c.member_name = Some(member_name);

        let result = m.recurse(c, self);

        c.member_name = None;

        result
    }

    fn visit_class_typeconst_def(
        &mut self,
        c: &mut Context,
        m: &aast::ClassTypeconstDef,
    ) -> Result<(), ()> {
        let member_name = self.interner.intern(m.name.1.to_string());

        c.member_name = Some(member_name);

        let result = m.recurse(c, self);

        c.member_name = None;

        result
    }

    fn visit_class_var(&mut self, c: &mut Context, m: &aast::ClassVar) -> Result<(), ()> {
        let member_name = self.interner.intern(m.id.1.to_string());

        c.member_name = Some(member_name);

        let result = m.recurse(c, self);

        c.member_name = None;

        result
    }

    fn visit_method_(&mut self, c: &mut Context, m: &aast::Method_) -> Result<(), ()> {
        let method_name = self.interner.intern(m.name.1.to_string());
        // Shared-state access belongs to this method, not subsequent methods
        // or classes visited with the same scanner context.
        let had_static_field_access = std::mem::take(&mut c.has_static_field_access);

        c.member_name = Some(method_name);

        let result = m.recurse(c, self);
        let has_static_field_access = c.has_static_field_access;
        c.has_static_field_access = had_static_field_access;

        c.member_name = None;

        let classlike_name = *c.classlike_name.as_ref().unwrap();

        let Some(functionlike_storage) = self
            .codebase
            .functionlike_infos
            .get_mut(&(classlike_name, method_name))
        else {
            println!(
                "Could not load storage for {}::{}",
                self.interner.lookup(classlike_name),
                m.name.1
            );
            panic!()
        };

        if classlike_name == StrId::REFLECTION_CLASS || classlike_name == StrId::REFLECTION_FUNCTION
        {
            functionlike_storage.has_throw = true;
        }

        if c.has_yield {
            functionlike_storage.has_yield = true;
            c.has_yield = false;
        }

        if c.has_throw {
            functionlike_storage.has_throw = true;
            c.has_throw = false;
        }

        if c.has_asio_join {
            functionlike_storage.has_asio_join = true;
            c.has_asio_join = false;
        }

        if !has_static_field_access && m.static_ {
            functionlike_storage.specialize_call = true;
        }

        // the class's signature node (with this method as a child) was pushed before the
        // class body was visited
        let caller_visible_body_hash = get_caller_visible_body_hash(functionlike_storage);

        if let Some(class_node) = self.ast_nodes.last_mut()
            && class_node.name == classlike_name
            && let Some(method_node) = class_node
                .children
                .iter_mut()
                .find(|node| node.name == method_name && node.is_function)
        {
            method_node.signature_hash = method_node
                .signature_hash
                .wrapping_add(caller_visible_body_hash);
        }

        result
    }

    fn visit_fun_def(&mut self, c: &mut Context, f: &aast::FunDef) -> Result<(), ()> {
        let name = *self
            .resolved_names
            .get(&(f.name.0.start_offset() as u32))
            .unwrap();

        let mut functionlike_storage = self.visit_function(
            c,
            Some(name),
            &f.fun,
            f.tparams,
            f.where_constraints,
            Some(&f.name.0),
        );

        let (signature_hash, body_hash) = get_function_hashes(
            self.file_source.file_contents,
            &functionlike_storage.def_location,
            &f.name,
            f.tparams,
            f.fun.params,
            &functionlike_storage.attributes,
            functionlike_storage
                .suppressed_issues
                .iter()
                .map(|k| &k.0)
                .collect(),
            &f.fun.ret,
            f.where_constraints,
            &f.fun.ctxs,
            self.uses.symbol_uses.get(&name).unwrap_or(&vec![]),
        );

        self.ast_nodes.push(DefSignatureNode {
            name,
            start_offset: functionlike_storage.def_location.start_offset,
            end_offset: functionlike_storage.def_location.end_offset,
            start_line: functionlike_storage.def_location.start_line,
            end_line: functionlike_storage.def_location.end_line,
            start_colum: functionlike_storage.def_location.start_column,
            end_column: functionlike_storage.def_location.end_column,
            children: Vec::new(),
            signature_hash,
            body_hash: Some(body_hash),
            is_function: true,
            is_constant: false,
        });

        c.function_name = Some(name);
        self.function_template_types = functionlike_storage.template_types.clone();
        self.function_where_constraints = functionlike_storage.where_constraints.clone();

        let result = f.recurse(c, self);

        self.function_template_types = vec![];
        self.function_where_constraints = vec![];

        if c.has_yield {
            functionlike_storage.has_yield = true;
        }

        if c.has_throw {
            functionlike_storage.has_throw = true;
        }

        if c.has_asio_join {
            functionlike_storage.has_asio_join = true;
        }

        // the function's signature node was pushed before the body was visited
        let caller_visible_body_hash = get_caller_visible_body_hash(&functionlike_storage);

        if let Some(function_node) = self.ast_nodes.last_mut()
            && function_node.name == name
            && function_node.is_function
        {
            function_node.signature_hash = function_node
                .signature_hash
                .wrapping_add(caller_visible_body_hash);
        }

        self.codebase
            .insert_functionlike_info((name, StrId::EMPTY), functionlike_storage);

        c.has_yield = false;
        c.has_static_field_access = false;
        c.has_asio_join = false;

        c.function_name = None;

        result
    }

    fn visit_stmt_(&mut self, c: &mut Context, p: &aast::Stmt_) -> Result<(), ()> {
        let result = p.recurse(c, self);

        if let aast::Stmt_::Throw(..) = &p {
            c.has_throw = true;
        }

        result
    }

    fn visit_expr(&mut self, c: &mut Context, p: &aast::Expr) -> Result<(), ()> {
        let mut fun = None;
        match &p.2 {
            aast::Expr_::Yield(_) => {
                c.has_yield = true;
            }
            aast::Expr_::Lfun(f) => {
                fun = Some(&f.0);
            }
            aast::Expr_::Efun(f) => {
                fun = Some(&f.fun);
            }
            aast::Expr_::ClassGet(boxed) => {
                if let aast::PropOrMethod::IsProp = &boxed.2 {
                    c.has_static_field_access = true;
                }
            }
            aast::Expr_::ObjGet(boxed) => {
                if let aast::Expr_::Id(id) = &boxed.1.2 {
                    self.interner.intern(id.1.to_string());
                }
            }
            aast::Expr_::Call(boxed) => {
                if let aast::Expr_::Id(boxed_id) = &boxed.func.2
                    && let Some(&StrId::ASIO_JOIN) =
                        self.resolved_names.get(&(boxed_id.0.start_offset() as u32))
                {
                    c.has_asio_join = true;
                }
            }
            _ => (),
        }

        if let Some(fun) = fun {
            let had_yield = c.has_yield;
            let had_throw = c.has_throw;
            let had_asio_join = c.has_asio_join;

            c.has_yield = false;
            c.has_throw = false;
            c.has_asio_join = false;

            let mut functionlike_storage = self.visit_function(c, None, fun, &[], &[], None);
            let result = p.recurse(c, self);

            if c.has_yield {
                functionlike_storage.has_yield = true;
            }

            if c.has_throw {
                functionlike_storage.has_throw = true;
            }

            if c.has_asio_join {
                functionlike_storage.has_asio_join = true;
            }

            c.has_yield = had_yield;
            c.has_throw = had_throw;
            c.has_asio_join = had_asio_join;

            self.codebase.functionlike_infos.insert(
                (
                    self.file_source.file_path.0,
                    StrId(fun.span.start_offset() as u32),
                ),
                functionlike_storage,
            );

            self.closure_refs.push(fun.span.start_offset() as u32);
            return result;
        }

        p.recurse(c, self)
    }
}

impl<'a> Scanner<'a> {
    fn visit_function(
        &mut self,
        c: &mut Context,
        name: Option<StrId>,
        fun: &aast::Fun_,
        tparams: &[aast::Tparam],
        where_constraints: &[aast::WhereConstraintHint],
        name_pos: Option<&hakana_parser::aast::Pos>,
    ) -> FunctionLikeInfo {
        // a closure can refer to the type parameters of the function or method it is in
        let mut template_type_map = if name.is_some() {
            vec![]
        } else if c.function_name.is_some() {
            self.function_template_types.clone()
        } else if let (Some(parent_class_id), Some(parent_method_id)) =
            (&c.classlike_name, &c.member_name)
            && let Some(parent_method_storage) = self
                .codebase
                .functionlike_infos
                .get(&(*parent_class_id, *parent_method_id))
        {
            parent_method_storage.template_types.clone()
        } else {
            vec![]
        };

        if let Some(classlike_name) = &c.classlike_name {
            template_type_map.extend(
                self.codebase
                    .classlike_infos
                    .get(classlike_name)
                    .unwrap()
                    .template_types
                    .clone(),
            );
        }

        let mut type_resolution_context = TypeResolutionContext {
            template_type_map,
            template_supers: vec![],
        };

        let mut functionlike_storage = functionlike_scanner::get_functionlike(
            self.interner,
            self.all_custom_issues,
            name,
            &fun.span,
            name_pos,
            tparams,
            fun.params,
            fun.body.fb_ast.0,
            &fun.ret,
            &fun.fun_kind,
            fun.user_attributes.0,
            &fun.ctxs,
            where_constraints,
            &mut type_resolution_context,
            None,
            self.resolved_names,
            self.file_source.comments,
            &self.file_source,
            self.user_defined,
        );

        // a closure is also bound by the `where` constraints of the function or method
        // it is in, since it refers to the same type parameters
        if name.is_none() {
            if c.function_name.is_some() {
                functionlike_storage
                    .where_constraints
                    .extend(self.function_where_constraints.iter().cloned());
            } else if let (Some(parent_class_id), Some(parent_method_id)) =
                (&c.classlike_name, &c.member_name)
                && let Some(parent_method_storage) = self
                    .codebase
                    .functionlike_infos
                    .get(&(*parent_class_id, *parent_method_id))
            {
                functionlike_storage
                    .where_constraints
                    .extend(parent_method_storage.where_constraints.iter().cloned());
            }
        }

        functionlike_storage.is_production_code &= self.file_source.is_production_code;
        functionlike_storage.is_test_only_code |= !self.file_source.is_production_code;

        if matches!(
            name,
            Some(
                StrId::INVARIANT
                    | StrId::INVARIANT_VIOLATION
                    | StrId::TRIGGER_ERROR
                    | StrId::FUNCTION_EXISTS
                    | StrId::CLASS_EXISTS
                    | StrId::SET_FRAME_METADATA
                    | StrId::LIB_C_FIRSTX
                    | StrId::LIB_C_LASTX
                    | StrId::LIB_C_ONLYX
            )
        ) {
            functionlike_storage.has_throw = true;
        }

        functionlike_storage.type_resolution_context = Some(type_resolution_context.into_shared());

        if !self.user_defined
            && let Some(name) = name
        {
            fix_function_return_type(name, &mut functionlike_storage);
        }

        functionlike_storage
    }
}

fn fix_function_return_type(function_name: StrId, functionlike_storage: &mut FunctionLikeInfo) {
    match function_name {
        // bool
        StrId::HASH_EQUALS | StrId::IN_ARRAY => {
            functionlike_storage.return_type = Some(get_bool());
        }

        // int
        StrId::MB_STRLEN | StrId::RAND => functionlike_storage.return_type = Some(get_int()),

        // string
        StrId::UTF8_ENCODE
        | StrId::SHA1
        | StrId::DIRNAME
        | StrId::VSPRINTF
        | StrId::TRIM
        | StrId::LTRIM
        | StrId::RTRIM
        | StrId::STRPAD
        | StrId::STR_REPLACE
        | StrId::MD5
        | StrId::BASENAME
        | StrId::STRTOLOWER
        | StrId::STRTOUPPER
        | StrId::MB_STRTOLOWER
        | StrId::MB_STRTOUPPER
        | StrId::DATE => functionlike_storage.return_type = Some(get_string()),

        // falsable strings
        StrId::JSON_ENCODE
        | StrId::FILE_GET_CONTENTS
        | StrId::HEX2BIN
        | StrId::REALPATH
        | StrId::BASE64_DECODE
        | StrId::DATE_FORMAT
        | StrId::HASH_HMAC => {
            let mut false_or_string = TUnion::new(vec![TAtomic::TString, TAtomic::TFalse]);
            false_or_string.ignore_falsable_issues = true;
            functionlike_storage.return_type = Some(false_or_string);
        }

        // falsable ints
        StrId::STRTOTIME | StrId::MKTIME => {
            let mut false_or_int = TUnion::new(vec![TAtomic::TInt, TAtomic::TFalse]);
            false_or_int.ignore_falsable_issues = true;
            functionlike_storage.return_type = Some(false_or_int);
        }

        // falsable strings
        StrId::PASSWORD_HASH => {
            let mut false_or_null_or_string = TUnion::new(vec![
                TAtomic::TStringWithFlags(true, false),
                TAtomic::TFalse,
                TAtomic::TNull,
            ]);
            false_or_null_or_string.ignore_falsable_issues = true;
            functionlike_storage.return_type = Some(false_or_null_or_string);
        }
        _ => {}
    }
}

/// Facts about a function that are derived from its body but consulted when analysing
/// its *callers*: whether it can throw (call-site effects), whether it merely wraps an
/// async version (ImplicitAsioJoin), and whether calls to it are specialised. These are
/// folded into the signature hash so that a body change flipping one of them invalidates
/// callers, not just the function itself.
fn get_caller_visible_body_hash(functionlike_info: &FunctionLikeInfo) -> u64 {
    let mut hasher = rustc_hash::FxHasher::default();
    functionlike_info.has_throw.hash(&mut hasher);
    functionlike_info.specialize_call.hash(&mut hasher);
    functionlike_info.async_version.hash(&mut hasher);
    hasher.finish()
}

/// A hash of the source text at the given positions, insensitive to layout and comments.
///
/// Each position is hashed on its own (one nested in an earlier one is skipped): the
/// parts of a definition can be far apart, like an enum's base type and one of its cases.
pub(crate) fn source_range_hash<const N: usize>(
    file_contents: &str,
    positions: [Option<&aast::Pos>; N],
) -> u64 {
    let mut hash = 0u64;
    let mut seen: [(usize, usize); N] = [(0, 0); N];
    let mut seen_count = 0;
    for pos in positions.into_iter().flatten() {
        let (start, end) = (pos.start_offset(), pos.end_offset());
        if seen[..seen_count]
            .iter()
            .any(|(s, e)| *s <= start && end <= *e)
        {
            continue;
        }
        seen[seen_count] = (start, end);
        seen_count += 1;
        hash = hash
            .rotate_left(17)
            .wrapping_add(hakana_parser::source_hash(file_contents, start, end));
    }
    hash
}

fn get_uses_hash(uses: &Vec<(StrId, StrId)>) -> u64 {
    let mut hasher = rustc_hash::FxHasher::default();
    uses.hash(&mut hasher);
    hasher.finish()
}

fn transform_shape_type_constant(
    atomic_type: TAtomic,
    type_map: &FxHashMap<String, String>,
    codebase: &CodebaseInfo,
) -> TAtomic {
    match atomic_type {
        TAtomic::TDict(TDict {
            known_items: Some(items),
            ..
        }) => {
            let mut transformed_items = std::collections::BTreeMap::new();

            for (key, (_, value_type)) in items.iter() {
                // For each value in the dict, we need to resolve it
                let transformed_value_type = if value_type.types.len() == 1 {
                    let atomic = value_type.types.first().unwrap();

                    // If it's a TMemberReference (enum constant), resolve it
                    if let TAtomic::TMemberReference {
                        classlike_name,
                        member_name,
                    } = atomic
                    {
                        // Look up the enum constant value
                        if let Some(classlike_info) = codebase.classlike_infos.get(classlike_name) {
                            if let Some(constant_info) = classlike_info.constants.get(member_name) {
                                if let Some(TAtomic::TLiteralString { value }) =
                                    &constant_info.inferred_type
                                {
                                    // Check if we need to map this value
                                    let type_string = type_map.get(value).unwrap_or(value);

                                    // Parse the type string to get the actual type
                                    let parsed_type = match type_string.as_str() {
                                        "int" => TAtomic::TInt,
                                        "string" => TAtomic::TString,
                                        "float" => TAtomic::TFloat,
                                        "bool" => TAtomic::TBool,
                                        _ => TAtomic::TMixed,
                                    };

                                    let mut wrapped_type = wrap_atomic(parsed_type);
                                    wrapped_type.types.push(TAtomic::TNull);

                                    Arc::new(wrapped_type)
                                } else {
                                    value_type.clone()
                                }
                            } else {
                                value_type.clone()
                            }
                        } else {
                            value_type.clone()
                        }
                    } else {
                        value_type.clone()
                    }
                } else {
                    value_type.clone()
                };

                // keys should always be optional
                transformed_items.insert(key.clone(), (true, transformed_value_type));
            }

            TAtomic::TDict(TDict {
                non_empty: !transformed_items.is_empty(),
                known_items: Some(std::sync::Arc::new(transformed_items)),
                params: None,
                shape_name: None,
                is_shape: true,
            })
        }
        _ => atomic_type,
    }
}

fn get_function_hashes(
    file_contents: &str,
    def_location: &HPos,
    name: &Id,
    tparams: &[Tparam],
    params: &[FunParam],
    user_attributes: &[AttributeInfo],
    suppressed_issues: Vec<&IssueKind>,
    ret: &TypeHint,
    where_constraints: &[aast::WhereConstraintHint],
    ctxs: &Option<aast::Contexts>,
    uses: &Vec<(StrId, StrId)>,
) -> (u64, u64) {
    // The signature is everything from the start of the definition up to the furthest
    // point of any part that callers can observe. Take the maximum across parts: some
    // (e.g. a return type) may be absent, and within a parameter the type hint precedes
    // the name and default value.
    let mut signature_end = name.0.end_offset();

    if let Some(last_tparam) = tparams.last() {
        signature_end = signature_end.max(last_tparam.name.0.end_offset());

        if let Some((_, last_tparam_constraint)) = last_tparam.constraints.last() {
            signature_end = signature_end.max(last_tparam_constraint.0.end_offset());
        }
    }

    if let Some(last_param) = params.last() {
        signature_end = signature_end.max(last_param.pos.end_offset());

        if let Some(last_hint) = &last_param.type_hint.1 {
            signature_end = signature_end.max(last_hint.0.end_offset());
        }

        if let aast::FunParamInfo::ParamOptional(Some(expr)) = &last_param.info {
            signature_end = signature_end.max(expr.1.end_offset());
        }
    }

    if let Some(ctxs) = ctxs {
        signature_end = signature_end.max(ctxs.0.end_offset());
    }

    if let Some(ret_hint) = &ret.1 {
        signature_end = signature_end.max(ret_hint.0.end_offset());
    }

    if let Some(last_where_constraint) = where_constraints.last() {
        signature_end = signature_end.max(last_where_constraint.2.0.end_offset());
    }

    let mut signature_hash = xxhash_rust::xxh3::xxh3_64(
        &file_contents.as_bytes()[def_location.start_offset as usize..signature_end],
    );

    for issue in suppressed_issues {
        let mut hasher = rustc_hash::FxHasher::default();
        issue.hash(&mut hasher);
        signature_hash = signature_hash.wrapping_add(hasher.finish());
    }

    for attribute in user_attributes {
        signature_hash = signature_hash
            .wrapping_add(xxhash_rust::xxh3::xxh3_64(&attribute.name.0.to_le_bytes()));
    }

    (
        signature_hash,
        xxhash_rust::xxh3::xxh3_64(
            &file_contents.as_bytes()[signature_end..def_location.end_offset as usize],
        )
        .wrapping_add(get_uses_hash(uses)),
    )
}

pub fn collect_info_for_aast(
    program: &aast::Program,
    resolved_names: &FxHashMap<u32, StrId>,
    interner: &mut ThreadedInterner,
    codebase: &mut CodebaseInfo,
    all_custom_issues: &FxHashSet<String>,
    file_source: FileSource,
    user_defined: bool,
    uses: Uses,
    parser_errors: Vec<ParserError>,
) {
    let file_path_id = file_source.file_path;

    let mut checker = Scanner {
        codebase,
        interner,
        file_source,
        resolved_names,
        user_defined,
        all_custom_issues,
        closure_refs: vec![],
        function_template_types: vec![],
        function_where_constraints: vec![],
        ast_nodes: Vec::new(),
        uses,
        shape_type_constants: FxHashMap::default(),
    };

    let mut context = Context {
        classlike_name: None,
        function_name: None,
        member_name: None,
        has_yield: false,
        has_throw: false,
        has_asio_join: false,
        has_static_field_access: false,
        uses_position: None,
        namespace_position: None,
    };
    visit(&mut checker, &mut context, program).unwrap();

    if user_defined {
        checker.ast_nodes.shrink_to_fit();
        checker.codebase.files.insert(
            file_path_id,
            FileInfo {
                closure_refs: checker.closure_refs,
                ast_nodes: checker.ast_nodes,
                parser_errors,
            },
        );
    }
}
