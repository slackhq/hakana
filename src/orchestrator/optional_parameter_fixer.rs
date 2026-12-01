use hakana_code_info::{analysis_result::Replacement, functionlike_info::FunctionLikeInfo};
use hakana_parser::cst::{Node, SyntaxKind, Token, TokenKind};
use hakana_str::Interner;

use crate::cst_edits::{CstFile, Edit, child, child_token, item_value, list_items, tokens};

/// A function or method declaration in a file's lossless tree.
pub(crate) struct Function<'f> {
    /// The `FunctionDeclaration` or `MethodishDeclaration`.
    pub declaration: &'f Node,
    pub header: &'f Node,
    /// The `CompoundStatement` body, if there is one.
    pub body: Option<&'f Node>,
    /// The parameter list's `ListItem`s, one per parameter of `info`.
    pub params: Vec<&'f Node>,
}

impl<'f> Function<'f> {
    /// The declaration of `info`, found from where its name is.
    pub fn find(file: &'f CstFile, info: &FunctionLikeInfo) -> Option<Self> {
        let name = info.name_location?;
        let (header, ancestors) =
            file.enclosing(name.start_offset, SyntaxKind::FunctionDeclarationHeader)?;
        if child_token(header, "name")?.start() != name.start_offset as usize {
            return None;
        }
        let declaration = *ancestors.last()?;
        let body = match declaration.kind() {
            SyntaxKind::FunctionDeclaration => child(declaration, "body")?,
            SyntaxKind::MethodishDeclaration => child(declaration, "function_body")?,
            _ => return None,
        };
        let params = list_items(child(header, "parameter_list")?);
        if params.len() != info.params.len() {
            return None;
        }
        Some(Function {
            declaration,
            header,
            body: (body.kind() == SyntaxKind::CompoundStatement).then_some(body),
            params,
        })
    }

    /// The `ParameterDeclaration` at `index`, if its name is `variable`.
    pub fn param(&self, file: &CstFile, index: usize, variable: &str) -> Option<&'f Node> {
        let param = item_value(self.params.get(index)?)?;
        (param.kind() == SyntaxKind::ParameterDeclaration
            && file.text(child_token(param, "name")?) == variable)
            .then_some(param)
    }

    pub fn left_paren(&self) -> Option<&'f Token> {
        child_token(self.header, "left_paren")
    }

    pub fn right_paren(&self) -> Option<&'f Token> {
        child_token(self.header, "right_paren")
    }

    /// Whether what follows the parameters (contexts, return type, `where`
    /// clause) uses `variable`, as in `[ctx $x]`.
    pub fn header_mentions(&self, file: &CstFile, variable: &str) -> Option<bool> {
        let right_paren = self.right_paren()?.start();
        Some(
            tokens(self.header)
                .into_iter()
                .filter(|token| token.start() > right_paren)
                .any(|token| is_variable(file, token, variable)),
        )
    }

    /// Whether the body uses `variable`. String interpolation counts.
    pub fn body_mentions(&self, file: &CstFile, variable: &str) -> bool {
        self.body.is_some_and(|body| {
            tokens(body)
                .into_iter()
                .any(|token| is_variable(file, token, variable))
        })
    }

    /// Edits that remove the parameters at `indices`, with the comments
    /// before them.
    pub fn remove_params(&self, file: &CstFile, indices: &[usize]) -> Option<Vec<Edit>> {
        if indices.len() == self.params.len() {
            // Every parameter goes: empty the parentheses, trailing comma and all.
            return Some(vec![
                file.remove_between(self.left_paren()?, self.right_paren()?),
            ]);
        }
        file.remove_list_items_and_comments(child(self.header, "parameter_list")?, indices, true)
    }

    /// The indentation of the declaration's line.
    pub fn indentation<'s>(&self, file: &'s CstFile) -> &'s str {
        self.declaration
            .first_token()
            .and_then(|token| file.indentation(token))
            .unwrap_or("")
    }
}

fn is_variable(file: &CstFile, token: &Token, variable: &str) -> bool {
    token.kind == TokenKind::Variable && file.text(token) == variable
}

/// Removes the selected optional parameters, which no call passes, and turns
/// each into a local initialised with its default at the top of the body. A
/// promoted one becomes a property assigned from that local.
pub(crate) fn plan(
    info: &FunctionLikeInfo,
    interner: &Interner,
    source: &str,
    selected: &[usize],
) -> Option<Vec<Edit>> {
    let path = interner.lookup(&info.name_location?.file_path.0);
    let file = CstFile::parse(source.to_string(), path)?;
    let function = Function::find(&file, info)?;
    let mut properties = vec![];
    let mut locals = vec![];
    for &index in selected {
        let info_param = info.params.get(index)?;
        let variable = interner.lookup(&info_param.name.0);
        let param = function.param(&file, index, variable)?;
        if function.header_mentions(&file, variable)? {
            // Removing a capability-dependent parameter also changes coeffects.
            return None;
        }
        let default = child(param, "default_value")?;
        if default.kind() != SyntaxKind::SimpleInitializer {
            return None;
        }
        let value_node = child(default, "value")?;
        // `__LINE__` would change, and a heredoc or a string with line
        // breaks can't be reindented.
        if tokens(value_node).into_iter().any(|token| {
            matches!(
                token.kind,
                TokenKind::HeredocStringLiteral
                    | TokenKind::HeredocStringLiteralHead
                    | TokenKind::HeredocStringLiteralTail
                    | TokenKind::NowdocStringLiteral
            ) || file.text(token) == "__LINE__"
                || file.text(token).contains('\n')
        }) {
            return None;
        }
        let value = file.node_text(value_node)?;
        let comments = function.params[index]
            .first_token()
            .map(|token| file.leading_comments(token))
            .unwrap_or_default()
            .into_iter()
            .filter(|comment| {
                // A suppression belonged to the removed parameter, not its local.
                !comment.contains("HAKANA_FIXME[UnusedParameter]")
                    && !comment.contains("HAKANA_IGNORE[UnusedParameter]")
            })
            .map(|comment| {
                let mut comment = comment
                    .lines()
                    .map(str::trim)
                    .collect::<Vec<_>>()
                    .join("\n");
                comment.push('\n');
                comment
            })
            .collect::<String>();
        locals.push(format!("{comments}{variable} = {value};"));
        if info_param.promoted_property {
            if function.body.is_none()
                || !info_param.attributes.is_empty()
                || !child(param, "attribute")?.is_missing()
            {
                return None;
            }
            // Only visibility and `readonly` can move to the property.
            if ["optional", "call_convention", "named", "pre_ellipsis"]
                .iter()
                .any(|field| child(param, field).is_none_or(|node| !node.is_missing()))
            {
                return None;
            }
            let visibility = child_token(param, "visibility")?;
            let mut modifiers = file.text(visibility).to_string();
            if let Some(readonly) = child_token(param, "readonly") {
                modifiers.push(' ');
                modifiers.push_str(file.text(readonly));
            }
            let ty = child(param, "type_")?;
            if ty.is_missing() {
                return None;
            }
            properties.push(format!("{modifiers} {} {variable};", file.node_text(ty)?));
            locals.push(format!(
                "$this->{} = {variable};",
                variable.trim_start_matches('$')
            ));
        }
    }

    let mut replacements = function.remove_params(&file, selected)?;
    let Some(body) = function.body else {
        return Some(replacements);
    };
    let declaration_indent = function.indentation(&file);
    replacements.push(insert_locals(&file, body, declaration_indent, &locals)?);
    if !properties.is_empty() {
        // Before the constructor and its doc comment.
        let offset = file.start_with_comments(function.declaration.first_token()?) as u32;
        replacements.push((
            (offset, offset),
            Replacement::Substitute(format!(
                "{}\n\n{declaration_indent}",
                properties.join(&format!("\n{declaration_indent}"))
            )),
        ));
    }
    Some(replacements)
}

/// The edit that puts `locals` at the top of a body.
fn insert_locals(
    file: &CstFile,
    body: &Node,
    declaration_indent: &str,
    locals: &[String],
) -> Option<Edit> {
    let left_brace = child_token(body, "left_brace")?;
    let right_brace = child_token(body, "right_brace")?;
    let statements = child(body, "statements")?;
    let default_indent = format!("{declaration_indent}\t");
    let reindent = |indent: &str| {
        locals
            .iter()
            .map(|local| local.replace('\n', &format!("\n{indent}")))
            .collect::<Vec<_>>()
    };

    if statements.is_missing() && file.leading_comments(right_brace).is_empty() {
        // `{}`: put the locals on lines of their own.
        let locals = reindent(&default_indent);
        return Some((
            (left_brace.end() as u32, right_brace.start() as u32),
            Replacement::Substitute(format!(
                "\n{default_indent}{}\n{declaration_indent}",
                locals.join(&format!("\n{default_indent}"))
            )),
        ));
    }

    let brace_trailing = &file.source[left_brace.end()..left_brace.full_end()];
    if brace_trailing.contains('\n') {
        // The body starts on the next line: the locals go before it, indented
        // like its first statement.
        let indent = statements
            .first_token()
            .and_then(|token| file.indentation(token))
            .filter(|indent| !indent.is_empty())
            .unwrap_or(&default_indent)
            .to_string();
        let locals = reindent(&indent);
        let offset = left_brace.full_end() as u32;
        return Some((
            (offset, offset),
            Replacement::Substitute(format!("{indent}{}\n", locals.join(&format!("\n{indent}")))),
        ));
    }

    // `{ return $x; }`
    let offset = left_brace.end() as u32;
    let insertion = if locals.iter().any(|local| local.contains('\n')) {
        let locals = reindent(&default_indent);
        format!(
            "\n{default_indent}{}\n{default_indent}",
            locals.join(&format!("\n{default_indent}"))
        )
    } else {
        let spaced = file.source[left_brace.end()..].starts_with(char::is_whitespace);
        format!(" {}{}", locals.join(" "), if spaced { "" } else { " " })
    };
    Some(((offset, offset), Replacement::Substitute(insertion)))
}
