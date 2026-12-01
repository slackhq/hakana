//! Source edits planned on the lossless syntax tree ([`hakana_parser::cst`]).
//!
//! The analysis tree knows where a declaration's name is, but not where the
//! whole declaration (modifiers, attributes, doc comment, `;`) starts and ends,
//! nor the commas between the items of a list. The lossless tree has every
//! token with the comments and whitespace around it, so fixes that delete or
//! rewrite declarations work out their exact edits from it.
//!
//! Trivia convention (see [`hakana_parser::cst::Token`]): what follows a token
//! up to and including the end of its line trails it; everything else before
//! a token (indentation, comments on lines of their own, doc comments) leads
//! the next one. So a node whose first token starts a line owns its lines.

use hakana_code_info::analysis_result::Replacement;
use hakana_parser::cst::{Node, SyntaxKind, Token, TriviaKind, trivia};

pub(crate) type Edit = ((u32, u32), Replacement);

/// A file's lossless tree, along with its text.
pub(crate) struct CstFile {
    pub source: String,
    pub root: Node,
}

impl CstFile {
    /// `None` when the file has syntax errors: edits are only planned on
    /// files that parse.
    pub fn parse(source: String, path: &str) -> Option<Self> {
        let tree = hakana_parser::parse_cst_named(&source, path, Default::default()).ok()?;
        if !tree.errors.is_empty() {
            return None;
        }
        Some(CstFile {
            source,
            root: tree.root,
        })
    }

    pub fn read(path: &str) -> Option<Self> {
        Self::parse(std::fs::read_to_string(path).ok()?, path)
    }

    /// The nodes from the root down to the innermost one whose tokens cover
    /// `offset` (a token's own text, not its trivia).
    pub fn path_to(&self, offset: u32) -> Vec<&Node> {
        let offset = offset as usize;
        let mut path = vec![&self.root];
        let mut node = &self.root;
        'descend: loop {
            for child in node.children() {
                if let (Some(first), Some(last)) = (child.first_token(), child.last_token())
                    && first.start() <= offset
                    && offset < last.end().max(first.start() + 1)
                {
                    path.push(child);
                    node = child;
                    continue 'descend;
                }
            }
            return path;
        }
    }

    /// The innermost node of `kind` covering `offset`, and its ancestors
    /// (innermost last).
    pub fn enclosing(&self, offset: u32, kind: SyntaxKind) -> Option<(&Node, Vec<&Node>)> {
        let mut path = self.path_to(offset);
        while let Some(node) = path.pop() {
            if node.kind() == kind {
                return Some((node, path));
            }
        }
        None
    }

    /// The text of a token.
    pub fn text(&self, token: &Token) -> &str {
        token.text(&self.source)
    }

    /// Where a node's lines start, if nothing but whitespace precedes it on
    /// its first line — otherwise where its first token starts. Leading
    /// comments are kept.
    fn line_start_before(&self, token: &Token) -> usize {
        let leading = &self.source[token.offset as usize..token.start()];
        let line_start = match leading.rfind('\n') {
            Some(newline) => token.offset as usize + newline + 1,
            None => token.offset as usize,
        };
        if self.source[line_start..token.start()].trim().is_empty()
            && (line_start == 0 || self.source[..line_start].ends_with('\n'))
        {
            line_start
        } else {
            token.start()
        }
    }

    /// Removes a node but keeps its leading comments: from the start of its
    /// line (when it starts one) to the end of its trailing trivia.
    pub fn remove_node_keeping_comments(&self, node: &Node) -> Option<Edit> {
        let first = node.first_token()?;
        let last = node.last_token()?;
        let start = self.line_start_before(first);
        let end = if start == first.start() {
            // shares its line with what precedes it: keep the line break
            last.end()
        } else {
            last.full_end()
        };
        Some(((start as u32, end as u32), Replacement::Remove))
    }

    /// Removes a declaration (a class member, a function) with the comments
    /// attached to it: those on the lines directly above it, up to a blank
    /// line. A comment separated from it by a blank line (a section heading)
    /// stays. When the declaration was surrounded by blank lines, one of them
    /// goes with it.
    pub fn remove_declaration(&self, node: &Node) -> Option<Edit> {
        let first = node.first_token()?;
        let last = node.last_token()?;
        let bytes = self.source.as_bytes();
        let pieces = trivia::pieces(
            bytes,
            first.offset as usize,
            first.leading_width as usize,
            false,
        );

        // the start of the line after the last blank line in the leading trivia
        let mut start = first.offset as usize;
        let mut line_is_blank = start == 0 || bytes[start - 1] == b'\n';
        for piece in &pieces {
            match piece.kind {
                TriviaKind::EndOfLine => {
                    if line_is_blank {
                        start = piece.offset + piece.width;
                    }
                    line_is_blank = true;
                }
                TriviaKind::WhiteSpace => {}
                _ => {
                    line_is_blank = false;
                }
            }
        }

        let mut end = last.full_end();
        let blank_line_before = self.source[..start].ends_with("\n\n");
        let next_is_blank_line = self.source[end..].starts_with('\n');
        let next_is_closing_brace = self.source[end..].trim_start().starts_with('}');
        if blank_line_before && next_is_blank_line {
            end += 1;
        } else if blank_line_before && next_is_closing_brace {
            start -= 1;
        }

        Some(((start as u32, end as u32), Replacement::Remove))
    }

    /// Removes a token and the whitespace after it (`private ` in
    /// `private int $x`).
    pub fn remove_token(&self, token: &Token) -> Edit {
        let trailing = &self.source[token.end()..token.full_end()];
        let end = if trailing.contains('\n') || trailing.contains("//") {
            token.end()
        } else {
            token.full_end()
        };
        ((token.start() as u32, end as u32), Replacement::Remove)
    }

    /// Removes the items at `indices` from a list (of `ListItem`s), keeping the
    /// list well-formed: the comma after an item goes with it, and when the
    /// last remaining item goes, the comma before it does.
    ///
    /// Removing every item leaves the list empty (`()`); callers that need to
    /// remove the whole construct in that case check for it.
    pub fn remove_list_items(&self, list: &Node, indices: &[usize]) -> Option<Vec<Edit>> {
        let items = list_items(list);
        let kept_last = (0..items.len())
            .rev()
            .find(|index| !indices.contains(index));
        let mut edits = vec![];

        for &index in indices {
            let item = *items.get(index)?;
            let first = item.first_token()?;
            let separator = item_separator(item);

            match kept_last {
                // an item after the last one kept: remove from the comma that
                // ends the last kept item
                Some(kept) if index > kept => {
                    let previous = items[index - 1];
                    let end = item_value(item)?.last_token()?.end();
                    let start = if index - 1 == kept {
                        item_separator(previous)?.start()
                    } else {
                        // the previous item is removed too, and its edit covers
                        // its own comma
                        item_value(previous)?.last_token()?.end()
                    };
                    let end = match separator {
                        // a trailing comma after the last item stays where it is
                        Some(separator) if index + 1 == items.len() => {
                            if index - 1 == kept {
                                separator.start()
                            } else {
                                end
                            }
                        }
                        _ => end,
                    };
                    edits.push(((start as u32, end as u32), Replacement::Remove));
                }
                _ => {
                    // an item followed by a kept one: remove it with its comma
                    let start = self.line_start_before(first);
                    let end = match separator {
                        Some(separator) => {
                            if start == first.start() {
                                // inline list: keep the space before the next item
                                let trailing = &self.source[separator.end()..separator.full_end()];
                                if trailing.contains('\n') {
                                    separator.end()
                                } else {
                                    separator.full_end()
                                }
                            } else {
                                separator.full_end()
                            }
                        }
                        None => item.last_token()?.end(),
                    };
                    let start = if start == first.start() {
                        first.start()
                    } else {
                        first.offset as usize
                    };
                    edits.push(((start as u32, end as u32), Replacement::Remove));
                }
            }
        }

        Some(edits)
    }

    /// Like [`Self::remove_list_items`], but comments stay with the item
    /// they are about: an item removed from within a line takes the comments
    /// before it (`/* first */ 1`), as it does when it is on lines of its
    /// own, and when the items after the last one kept are each on lines of
    /// their own, those lines go and the comma ending the kept item stays,
    /// with any comment after it.
    ///
    /// `allows_trailing_comma` says whether the list may end with a comma
    /// (parameters, arguments); where it may not (XHP attributes, property
    /// declarators) and has none, the comma before the removed items goes.
    pub fn remove_list_items_and_comments(
        &self,
        list: &Node,
        indices: &[usize],
        allows_trailing_comma: bool,
    ) -> Option<Vec<Edit>> {
        let items = list_items(list);
        let mut edits = self.remove_list_items(list, indices)?;
        let kept_last = (0..items.len())
            .rev()
            .find(|index| !indices.contains(index));
        let ends_line = |item: &Node| {
            item_separator(item).is_some_and(|separator| {
                self.source[separator.end()..separator.full_end()].contains('\n')
            })
        };
        let own_lines = (allows_trailing_comma || item_separator(items[items.len() - 1]).is_some())
            && kept_last
                .is_some_and(|kept| (kept..items.len() - 1).all(|index| ends_line(items[index])));
        for (edit, index) in edits.iter_mut().zip(indices) {
            let item = *items.get(*index)?;
            let first = item.first_token()?;
            match kept_last {
                Some(kept) if *index > kept && own_lines => {
                    let end = match item_separator(item) {
                        Some(separator) => separator.full_end(),
                        None => item.last_token()?.full_end(),
                    };
                    *edit = ((first.offset, end as u32), Replacement::Remove);
                }
                _ => {
                    if edit.0.0 as usize == first.start()
                        && !self.leading_comments(first).is_empty()
                    {
                        edit.0.0 = first.offset;
                        // the item had its line to itself (`/* name */ value,`):
                        // the whole line goes
                        let starts_line = first.offset == 0
                            || self.source.as_bytes()[first.offset as usize - 1] == b'\n';
                        if starts_line
                            && let Some(separator) = item_separator(item)
                            && edit.0.1 as usize == separator.end()
                            && self.source[separator.end()..separator.full_end()].ends_with('\n')
                        {
                            edit.0.1 = separator.full_end() as u32;
                        }
                    }
                }
            }
        }
        Some(edits)
    }

    /// Removes everything between two tokens (the items of `(...)`, with
    /// their comments and any trailing comma).
    pub fn remove_between(&self, open: &Token, close: &Token) -> Edit {
        (
            (open.end() as u32, close.start() as u32),
            Replacement::Remove,
        )
    }

    /// The comments in a token's leading trivia, in order.
    pub fn leading_comments(&self, token: &Token) -> Vec<&str> {
        hakana_parser::cst::trivia::pieces(
            self.source.as_bytes(),
            token.offset as usize,
            token.leading_width as usize,
            false,
        )
        .into_iter()
        .filter(|piece| {
            !matches!(
                piece.kind,
                hakana_parser::cst::TriviaKind::WhiteSpace
                    | hakana_parser::cst::TriviaKind::EndOfLine
            )
        })
        .map(|piece| &self.source[piece.offset..piece.offset + piece.width])
        .collect()
    }

    /// Where the first comment before a token starts, or the token itself if
    /// none does: the place to insert something that goes before both.
    pub fn start_with_comments(&self, token: &Token) -> usize {
        hakana_parser::cst::trivia::pieces(
            self.source.as_bytes(),
            token.offset as usize,
            token.leading_width as usize,
            false,
        )
        .into_iter()
        .find(|piece| {
            !matches!(
                piece.kind,
                hakana_parser::cst::TriviaKind::WhiteSpace
                    | hakana_parser::cst::TriviaKind::EndOfLine
            )
        })
        .map_or(token.start(), |piece| piece.offset)
    }

    /// The indentation of a token that starts a line, `None` when something
    /// precedes it on its line.
    pub fn indentation(&self, token: &Token) -> Option<&str> {
        let leading = &self.source[token.offset as usize..token.start()];
        let indentation = match leading.rfind('\n') {
            Some(newline) => &leading[newline + 1..],
            None if token.offset == 0 || self.source[..token.offset as usize].ends_with('\n') => {
                leading
            }
            None => return None,
        };
        indentation
            .chars()
            .all(|c| c == ' ' || c == '\t')
            .then_some(indentation)
    }

    /// The text of a node, from its first token to its last (without the
    /// trivia around them).
    pub fn node_text(&self, node: &Node) -> Option<&str> {
        let first = node.first_token()?;
        let last = node.last_token()?;
        self.source.get(first.start()..last.end())
    }
}

/// The `ListItem`s of a list node (a `Missing` list has none).
pub(crate) fn list_items(list: &Node) -> Vec<&Node> {
    match list {
        Node::List(items) => items.iter().collect(),
        Node::Missing => vec![],
        // a single item that is not wrapped in a list
        other => vec![other],
    }
}

/// The item of a `ListItem`.
pub(crate) fn item_value(item: &Node) -> Option<&Node> {
    if item.kind() == SyntaxKind::ListItem {
        child(item, "item")
    } else {
        Some(item)
    }
}

/// The comma after a `ListItem`, if there is one.
pub(crate) fn item_separator(item: &Node) -> Option<&Token> {
    if item.kind() != SyntaxKind::ListItem {
        return None;
    }
    match child(item, "separator")? {
        Node::Token(token) => Some(token),
        _ => None,
    }
}

/// A node's child by its field name (`"declarators"`, `"semicolon"`, ...).
pub(crate) fn child<'n>(node: &'n Node, name: &str) -> Option<&'n Node> {
    let index = node
        .kind()
        .children()
        .iter()
        .position(|field| *field == name)?;
    node.children().get(index)
}

/// A node's child that is a token.
pub(crate) fn child_token<'n>(node: &'n Node, name: &str) -> Option<&'n Token> {
    match child(node, name)? {
        Node::Token(token) => Some(token),
        _ => None,
    }
}

/// Every token of a node, in order.
pub(crate) fn tokens(node: &Node) -> Vec<&Token> {
    let mut tokens = vec![];
    collect_tokens(node, &mut tokens);
    tokens
}

fn collect_tokens<'n>(node: &'n Node, tokens: &mut Vec<&'n Token>) {
    match node {
        Node::Token(token) => tokens.push(token),
        _ => {
            for child in node.children() {
                collect_tokens(child, tokens);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hakana_code_info::analysis_result::EditSet;

    fn apply(source: &str, edits: Vec<Edit>) -> String {
        let mut set = EditSet::new();
        for ((start, end), replacement) in edits {
            set.add(replacement.to_edit(start, end));
        }
        set.apply(source).unwrap()
    }

    fn remove_items(
        source: &str,
        list_kind: SyntaxKind,
        list_field: &str,
        at: &str,
        indices: &[usize],
    ) -> String {
        let file = CstFile::parse(source.to_string(), "a.hack").unwrap();
        let offset = source.find(at).unwrap() as u32;
        let (node, _) = file.enclosing(offset, list_kind).unwrap();
        let list = child(node, list_field).unwrap();
        let edits = file.remove_list_items(list, indices).unwrap();
        apply(source, edits)
    }

    const PARAMS: &str = "function f(int $a, int $b, int $c): void {}\n";

    #[test]
    fn inline_list() {
        let kind = SyntaxKind::FunctionDeclarationHeader;
        assert_eq!(
            remove_items(PARAMS, kind, "parameter_list", "f(", &[0]),
            "function f(int $b, int $c): void {}\n"
        );
        assert_eq!(
            remove_items(PARAMS, kind, "parameter_list", "f(", &[1]),
            "function f(int $a, int $c): void {}\n"
        );
        assert_eq!(
            remove_items(PARAMS, kind, "parameter_list", "f(", &[2]),
            "function f(int $a, int $b): void {}\n"
        );
        assert_eq!(
            remove_items(PARAMS, kind, "parameter_list", "f(", &[1, 2]),
            "function f(int $a): void {}\n"
        );
        assert_eq!(
            remove_items(PARAMS, kind, "parameter_list", "f(", &[0, 1, 2]),
            "function f(): void {}\n"
        );
        let after_kept = "function f(\n\tint $a, // a\n\t// b\n\tint $b,\n\tint $c\n): void {}\n";
        let file = CstFile::parse(after_kept.to_string(), "a.hack").unwrap();
        let (header, _) = file
            .enclosing(
                after_kept.find("f(").unwrap() as u32,
                SyntaxKind::FunctionDeclarationHeader,
            )
            .unwrap();
        let list = child(header, "parameter_list").unwrap();
        assert_eq!(
            apply(
                after_kept,
                file.remove_list_items_and_comments(list, &[1, 2], true)
                    .unwrap()
            ),
            "function f(\n\tint $a, // a\n): void {}\n"
        );
        assert_eq!(
            apply(
                after_kept,
                file.remove_list_items_and_comments(list, &[2], true)
                    .unwrap()
            ),
            "function f(\n\tint $a, // a\n\t// b\n\tint $b,\n): void {}\n"
        );
    }

    #[test]
    fn multiline_list() {
        let source =
            "function f(\n\tint $a,\n\t// about b\n\tint $b, // b\n\tint $c,\n): void {}\n";
        let kind = SyntaxKind::FunctionDeclarationHeader;
        assert_eq!(
            remove_items(source, kind, "parameter_list", "f(", &[1]),
            "function f(\n\tint $a,\n\tint $c,\n): void {}\n"
        );
        assert_eq!(
            remove_items(source, kind, "parameter_list", "f(", &[2]),
            "function f(\n\tint $a,\n\t// about b\n\tint $b,\n): void {}\n"
        );
        assert_eq!(
            remove_items(source, kind, "parameter_list", "f(", &[1, 2]),
            "function f(\n\tint $a,\n): void {}\n"
        );
    }

    #[test]
    fn remove_last_without_trailing_comma() {
        let source = "final class A {\n\tattribute\n\t\tstring x = '', // about x\n\t\t// about y\n\t\tstring y;\n}\n";
        let kind = SyntaxKind::XHPClassAttributeDeclaration;
        assert_eq!(
            remove_items(source, kind, "attributes", "attribute", &[1]),
            "final class A {\n\tattribute\n\t\tstring x = '';\n}\n"
        );
        assert_eq!(
            remove_items(source, kind, "attributes", "attribute", &[0]),
            "final class A {\n\tattribute\n\t\t// about y\n\t\tstring y;\n}\n"
        );
    }

    #[test]
    fn remove_whole_member() {
        let source = "final class A {\n\t/** doc */\n\tprivate int $a = 1;\n\tprivate int $b;\n}\n";
        let file = CstFile::parse(source.to_string(), "a.hack").unwrap();
        let offset = source.find("$a").unwrap() as u32;
        let (node, _) = file
            .enclosing(offset, SyntaxKind::PropertyDeclaration)
            .unwrap();
        let edit = file.remove_declaration(node).unwrap();
        assert_eq!(
            apply(source, vec![edit]),
            "final class A {\n\tprivate int $b;\n}\n"
        );
    }

    #[test]
    fn remove_argument_with_leading_comment_on_its_own_line() {
        let source = "f(\n\t/* a */ 1,\n\t/* b */ 'x',\n\t/* c */ 3,\n);\n";
        let file = CstFile::parse(source.to_string(), "a.hack").unwrap();
        let offset = source.find("'x'").unwrap() as u32;
        let (call, _) = file
            .enclosing(offset, SyntaxKind::FunctionCallExpression)
            .unwrap();
        let list = child(call, "argument_list").unwrap();
        assert_eq!(
            apply(
                source,
                file.remove_list_items_and_comments(list, &[1], true)
                    .unwrap()
            ),
            "f(\n\t/* a */ 1,\n\t/* c */ 3,\n);\n"
        );
    }

    #[test]
    fn remove_declaration_keeps_section_comment() {
        let source = "final class A {\n\tprivate int $a = 1;\n\n\t// Section\n\n\t/** doc */\n\t// HAKANA_FIXME[X]\n\tpublic function f(): void {}\n\n\tprivate int $b;\n}\n";
        let file = CstFile::parse(source.to_string(), "a.hack").unwrap();
        let offset = source.find("function f").unwrap() as u32;
        let (node, _) = file
            .enclosing(offset, SyntaxKind::MethodishDeclaration)
            .unwrap();
        let edit = file.remove_declaration(node).unwrap();
        assert_eq!(
            apply(source, vec![edit]),
            "final class A {\n\tprivate int $a = 1;\n\n\t// Section\n\n\tprivate int $b;\n}\n"
        );

        let offset = source.find("$b").unwrap() as u32;
        let (node, _) = file
            .enclosing(offset, SyntaxKind::PropertyDeclaration)
            .unwrap();
        let edit = file.remove_declaration(node).unwrap();
        assert_eq!(
            apply(source, vec![edit]),
            "final class A {\n\tprivate int $a = 1;\n\n\t// Section\n\n\t/** doc */\n\t// HAKANA_FIXME[X]\n\tpublic function f(): void {}\n}\n"
        );
    }

    #[test]
    fn remove_attribute_specification() {
        let source =
            "final class A {\n\t/** doc */\n\t<<__Override>>\n\tpublic function f(): void {}\n}\n";
        let file = CstFile::parse(source.to_string(), "a.hack").unwrap();
        let offset = source.find("__Override").unwrap() as u32;
        let (node, _) = file
            .enclosing(offset, SyntaxKind::OldAttributeSpecification)
            .unwrap();
        let edit = file.remove_node_keeping_comments(node).unwrap();
        assert_eq!(
            apply(source, vec![edit]),
            "final class A {\n\t/** doc */\n\tpublic function f(): void {}\n}\n"
        );
    }

    #[test]
    fn remove_items_and_comments() {
        let source = "function f(/* a */ int $a, /* b */ int $b, int $c): void {}\n";
        let file = CstFile::parse(source.to_string(), "a.hack").unwrap();
        let (header, _) = file
            .enclosing(
                source.find("f(").unwrap() as u32,
                SyntaxKind::FunctionDeclarationHeader,
            )
            .unwrap();
        let list = child(header, "parameter_list").unwrap();
        let remove = |indices: &[usize]| {
            apply(
                source,
                file.remove_list_items_and_comments(list, indices, true)
                    .unwrap(),
            )
        };
        assert_eq!(
            remove(&[0]),
            "function f(/* b */ int $b, int $c): void {}\n"
        );
        assert_eq!(
            remove(&[1]),
            "function f(/* a */ int $a, int $c): void {}\n"
        );
        assert_eq!(remove(&[0, 2]), "function f(/* b */ int $b): void {}\n");
        let multiline = "function f(\n\t// a\n\tint $a,\n\tint $b,\n): void {}\n";
        let file = CstFile::parse(multiline.to_string(), "a.hack").unwrap();
        let (header, _) = file
            .enclosing(
                multiline.find("f(").unwrap() as u32,
                SyntaxKind::FunctionDeclarationHeader,
            )
            .unwrap();
        let list = child(header, "parameter_list").unwrap();
        assert_eq!(
            apply(
                multiline,
                file.remove_list_items_and_comments(list, &[0], true)
                    .unwrap()
            ),
            "function f(\n\tint $b,\n): void {}\n"
        );
        let open = child_token(header, "left_paren").unwrap();
        let close = child_token(header, "right_paren").unwrap();
        assert_eq!(
            apply(multiline, vec![file.remove_between(open, close)]),
            "function f(): void {}\n"
        );
    }

    #[test]
    fn trivia() {
        let source =
            "final class A {\n\t// one\n\t/** two */\n\tpublic function f(): void { return; }\n}\n";
        let file = CstFile::parse(source.to_string(), "a.hack").unwrap();
        let public = source.find("public").unwrap();
        let (method, _) = file
            .enclosing(public as u32, SyntaxKind::MethodishDeclaration)
            .unwrap();
        let first = method.first_token().unwrap();
        assert_eq!(file.leading_comments(first), vec!["// one", "/** two */"]);
        assert_eq!(
            file.start_with_comments(first),
            source.find("// one").unwrap()
        );
        assert_eq!(file.indentation(first), Some("\t"));
        let (body, _) = file
            .enclosing(
                source.find("return").unwrap() as u32,
                SyntaxKind::CompoundStatement,
            )
            .unwrap();
        let statements = child(body, "statements").unwrap();
        assert_eq!(file.indentation(statements.first_token().unwrap()), None);
        assert_eq!(file.node_text(statements), Some("return;"));
        let class = file.root.first_token().unwrap();
        assert_eq!(file.indentation(class), Some(""));
        assert!(file.leading_comments(class).is_empty());
        assert_eq!(file.start_with_comments(class), 0);
    }
}
