//! Fixes for unused properties that a constructor parameter promotes.
//!
//! When the constructor still reads the parameter, the property is demoted to a
//! plain parameter. Otherwise the parameter is dead too, and is removed along
//! with the argument every call passes for it. A property is only changed when
//! every edit it needs can be made safely; otherwise its issue is reported.

use hakana_code_info::{
    analysis_result::{AnalysisResult, Replacement},
    code_location::FilePath,
    codebase_info::{CodebaseInfo, symbols::SymbolKind},
    functionlike_info::FunctionLikeInfo,
    issue::Issue,
    method_identifier::MethodIdentifier,
    symbol_references::ConstructorCallSite,
};
use hakana_parser::cst::{Node, SyntaxKind, TokenKind};
use hakana_str::{Interner, StrId};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::{
    cst_edits::{CstFile, Edit, child, child_token, item_value, list_items, tokens},
    optional_parameter_fixer::Function,
};

pub(crate) struct Candidate {
    pub class: StrId,
    pub property: StrId,
    pub issue: Issue,
}

/// Plans the fixes, returning the issues of the properties it can't fix.
/// `unanalyzed_files` are source files whose calls were never recorded.
pub(crate) fn fix(
    result: &mut AnalysisResult,
    codebase: &CodebaseInfo,
    interner: &Interner,
    candidates: Vec<Candidate>,
    unanalyzed_files: Vec<FilePath>,
    is_editable: &dyn Fn(FilePath) -> bool,
) -> Vec<Issue> {
    let mut by_class: FxHashMap<StrId, Vec<Candidate>> = FxHashMap::default();
    for candidate in candidates {
        by_class.entry(candidate.class).or_default().push(candidate);
    }
    let mut sites = result
        .symbol_references
        .constructor_call_sites
        .values()
        .flatten()
        .collect::<Vec<_>>();
    // Loop bodies are analysed more than once.
    sites.sort_by_key(|site| (site.file, site.args_offset, site.class));
    sites.dedup_by(|a, b| {
        a.file == b.file
            && a.class == b.class
            && a.args_offset == b.args_offset
            && a.args == b.args
            && a.dynamic == b.dynamic
            && a.has_named_args == b.has_named_args
            && a.has_unpacked_args == b.has_unpacked_args
    });

    let mut sources = Sources::default();
    let mut unanalyzed = UnanalyzedFiles {
        files: unanalyzed_files,
        names: None,
    };
    let mut unfixed = vec![];
    let mut classes = by_class.into_iter().collect::<Vec<_>>();
    classes.sort_by_key(|(class, _)| interner.lookup(class));
    for (class, candidates) in classes {
        match plan_class(
            class,
            &candidates,
            codebase,
            interner,
            &sites,
            &mut sources,
            &mut unanalyzed,
            is_editable,
        ) {
            Some((replacements, fixed)) => {
                for (file, range, replacement) in replacements {
                    result
                        .replacements
                        .entry(file)
                        .or_default()
                        .insert(range, replacement);
                }
                unfixed.extend(
                    candidates
                        .into_iter()
                        .filter(|candidate| !fixed.contains(&candidate.property))
                        .map(|candidate| candidate.issue),
                );
            }
            None => unfixed.extend(candidates.into_iter().map(|candidate| candidate.issue)),
        }
    }
    unfixed
}

/// The lossless trees of the files edits are planned in.
#[derive(Default)]
struct Sources(FxHashMap<FilePath, Option<CstFile>>);

impl Sources {
    fn get(&mut self, file: FilePath, interner: &Interner) -> Option<&CstFile> {
        self.0
            .entry(file)
            .or_insert_with(|| CstFile::read(interner.lookup(&file.0)))
            .as_ref()
    }
}

/// Files that were scanned but not analysed (ignored, or outside `--filter`).
/// Their calls were never recorded, so a class they seem to construct or extend
/// keeps its constructor's signature.
struct UnanalyzedFiles {
    files: Vec<FilePath>,
    /// The names those files use where a class can be constructed or extended
    /// (`None` if one of them doesn't parse, so anything might be).
    names: Option<Option<FxHashSet<String>>>,
}

impl UnanalyzedFiles {
    fn may_construct(&mut self, names: &[&str], interner: &Interner) -> bool {
        let files = &self.files;
        let used = self.names.get_or_insert_with(|| {
            let mut used = FxHashSet::default();
            for file in files {
                let path = interner.lookup(&file.0);
                let Ok(source) = std::fs::read_to_string(path) else {
                    continue;
                };
                collect_class_references(&CstFile::parse(source, path)?, &mut used);
            }
            Some(used)
        });
        match used {
            Some(used) => names.iter().any(|name| used.contains(*name)),
            None => true,
        }
    }
}

/// The names in `new Name`, `extends Name`, `Name::` and `nameof Name`
/// (namespace parts and type arguments too, which only makes this more
/// cautious).
fn collect_class_references(file: &CstFile, used: &mut FxHashSet<String>) {
    let mut stack = vec![&file.root];
    while let Some(node) = stack.pop() {
        let referenced = match node.kind() {
            SyntaxKind::ConstructorCall => child(node, "type_"),
            SyntaxKind::ClassishDeclaration => child(node, "extends_list"),
            SyntaxKind::ScopeResolutionExpression => child(node, "qualifier"),
            SyntaxKind::NameofExpression => child(node, "target"),
            _ => None,
        };
        if let Some(referenced) = referenced {
            for token in tokens(referenced) {
                if token.kind == TokenKind::Name && !used.contains(file.text(token)) {
                    used.insert(file.text(token).to_string());
                }
            }
        }
        stack.extend(node.children());
    }
}

type Planned = (Vec<(FilePath, (u32, u32), Replacement)>, FxHashSet<StrId>);

fn plan_class(
    class: StrId,
    candidates: &[Candidate],
    codebase: &CodebaseInfo,
    interner: &Interner,
    sites: &[&ConstructorCallSite],
    sources: &mut Sources,
    unanalyzed: &mut UnanalyzedFiles,
    is_editable: &dyn Fn(FilePath) -> bool,
) -> Option<Planned> {
    let classlike = codebase.classlike_infos.get(&class)?;
    if !matches!(classlike.kind, SymbolKind::Class)
        || classlike.generated
        || !classlike.user_defined
    {
        return None;
    }
    let constructor = codebase
        .functionlike_infos
        .get(&(class, StrId::CONSTRUCT))?;
    if !constructor.user_defined || constructor.generated {
        return None;
    }
    let file = constructor.name_location?.file_path;
    let cst = sources.get(file, interner)?;
    let function = Function::find(cst, constructor)?;
    function.body?;

    // Another constructor signature has to agree with this one, so no
    // parameter can be removed: an unused property is demoted instead.
    let signature_is_fixed = classlike.preserve_constructor_signature
        || classlike
            .overridden_method_ids
            .get(&StrId::CONSTRUCT)
            .is_some_and(|parents| !parents.is_empty());

    let mut demoted = vec![];
    let mut removed = vec![];
    for candidate in candidates {
        let variable = format!("${}", interner.lookup(&candidate.property));
        let Some(index) = constructor.params.iter().position(|param| {
            param.promoted_property && interner.lookup(&param.name.0) == variable
        }) else {
            continue;
        };
        let param = &constructor.params[index];
        if param.is_variadic || param.is_splat || param.is_inout {
            continue;
        }
        function.param(cst, index, &variable)?;
        if signature_is_fixed || function.body_mentions(cst, &variable) {
            demoted.push((index, candidate.property));
        } else if !function.header_mentions(cst, &variable)? {
            removed.push((index, candidate.property));
        }
    }
    let removed_indices = removed.iter().map(|(index, _)| *index).collect::<Vec<_>>();
    let with_removals = if removed.is_empty() {
        None
    } else {
        plan_signature(cst, &function, &removed_indices, &demoted)
    };
    let demotions_only = if demoted.is_empty() {
        None
    } else {
        plan_signature(cst, &function, &[], &demoted)
    };
    let in_file = |edits: Vec<Edit>| {
        edits
            .into_iter()
            .map(|(range, replacement)| (file, range, replacement))
            .collect::<Vec<_>>()
    };

    if !removed.is_empty() {
        let callers = plan_callers(
            class,
            constructor,
            &removed_indices,
            codebase,
            interner,
            sites,
            sources,
            unanalyzed,
            is_editable,
        );
        if let Some(callers) = callers
            && let Some(signature) = with_removals
        {
            let mut replacements = in_file(signature);
            replacements.extend(callers);
            let fixed = removed
                .iter()
                .chain(&demoted)
                .map(|(_, property)| *property)
                .collect();
            return Some((replacements, fixed));
        }
        log::debug!(
            "Promoted properties of {} kept: a caller can't be updated",
            interner.lookup(&class)
        );
    }
    Some((
        in_file(demotions_only?),
        demoted.iter().map(|(_, property)| *property).collect(),
    ))
}

/// Removes the `removed` parameters and drops the modifiers that make the
/// `demoted` ones promote a property (their comments and attributes stay).
fn plan_signature(
    file: &CstFile,
    function: &Function,
    removed: &[usize],
    demoted: &[(usize, StrId)],
) -> Option<Vec<Edit>> {
    let mut edits = if removed.is_empty() {
        vec![]
    } else {
        function.remove_params(file, removed)?
    };
    for (index, _) in demoted {
        let param = item_value(function.params.get(*index)?)?;
        if param.kind() != SyntaxKind::ParameterDeclaration {
            return None;
        }
        edits.push(file.remove_token(child_token(param, "visibility")?));
        if let Some(readonly) = child_token(param, "readonly") {
            edits.push(file.remove_token(readonly));
        }
    }
    Some(edits)
}

/// The edits that drop the `removed` arguments at every call of `class`'s
/// constructor, or `None` if a call might be missed or can't be changed safely.
fn plan_callers(
    class: StrId,
    constructor: &FunctionLikeInfo,
    removed: &[usize],
    codebase: &CodebaseInfo,
    interner: &Interner,
    sites: &[&ConstructorCallSite],
    sources: &mut Sources,
    unanalyzed: &mut UnanalyzedFiles,
    is_editable: &dyn Fn(FilePath) -> bool,
) -> Option<Vec<(FilePath, (u32, u32), Replacement)>> {
    let classlike = codebase.classlike_infos.get(&class)?;
    // Another signature that has to agree with this one, or one that is
    // called by something other than visible `new` expressions.
    if classlike.preserve_constructor_signature
        || classlike
            .overridden_method_ids
            .get(&StrId::CONSTRUCT)
            .is_some_and(|parents| !parents.is_empty())
        || constructor.dynamically_callable
        || interner.lookup(&class).contains(':')
    {
        return None;
    }
    let descendants = codebase.get_all_descendants(&class);
    let family = std::iter::once(class)
        .chain(descendants.iter().copied())
        .collect::<Vec<_>>();
    for member in &family {
        let info = codebase.classlike_infos.get(member)?;
        // Attributes are instantiated by reflection, with the arguments their
        // uses give; nothing records those.
        if info
            .all_parent_interfaces
            .iter()
            .any(StrId::is_hh_attribute_interface)
        {
            return None;
        }
    }
    let names = family
        .iter()
        .map(|member| {
            let name = interner.lookup(member);
            name.rsplit('\\').next().unwrap_or(name)
        })
        .collect::<Vec<_>>();
    if unanalyzed.may_construct(&names, interner) {
        return None;
    }

    let runs_constructor = |name: &StrId| {
        codebase.get_declaring_method_id(&MethodIdentifier(*name, StrId::CONSTRUCT))
            == MethodIdentifier(class, StrId::CONSTRUCT)
    };
    let mut replacements = vec![];
    for site in sites {
        let related = site.class == class
            || runs_constructor(&site.class)
            || classlike.all_parent_classes.contains(&site.class)
            || classlike.all_parent_interfaces.contains(&site.class);
        if !related {
            continue;
        }
        if site.dynamic {
            // Fine if every class the call could instantiate runs this
            // constructor, and irrelevant if none of them does.
            let mut possible = codebase.get_all_descendants(&site.class);
            possible.insert(site.class);
            let concrete = possible
                .iter()
                .filter(|name| {
                    codebase.classlike_infos.get(*name).is_some_and(|info| {
                        matches!(info.kind, SymbolKind::Class) && !info.is_abstract
                    })
                })
                .collect::<Vec<_>>();
            if !concrete.iter().any(|name| runs_constructor(name)) {
                continue;
            }
            if !concrete.iter().all(|name| runs_constructor(name)) {
                return None;
            }
        } else if !runs_constructor(&site.class) {
            continue;
        }
        if site.has_named_args {
            return None;
        }
        let supplied = removed
            .iter()
            .copied()
            .filter(|index| *index < site.args.len())
            .collect::<Vec<_>>();
        if site.has_unpacked_args && removed.iter().any(|index| *index >= site.args.len()) {
            // The unpacked arguments may supply a removed parameter.
            return None;
        }
        if supplied.is_empty() {
            continue;
        }
        if supplied.iter().any(|index| !site.args[*index]) || !is_editable(site.file) {
            return None;
        }
        let file = sources.get(site.file, interner)?;
        for (range, replacement) in remove_arguments(file, site, &supplied)? {
            replacements.push((site.file, range, replacement));
        }
    }
    Some(replacements)
}

/// Deletions that never touch a kept argument, so edits to a call nested in one
/// cannot overlap them.
fn remove_arguments(
    file: &CstFile,
    site: &ConstructorCallSite,
    removed: &[usize],
) -> Option<Vec<Edit>> {
    let (call, list) = call_arguments(file, site.args_offset)?;
    let items = list_items(list);
    if items.len() != site.args.len() + usize::from(site.has_unpacked_args) {
        return None;
    }
    if removed.len() == items.len() {
        // Every argument goes: empty the parentheses, trailing comma and all.
        return Some(vec![file.remove_between(
            child_token(call, "left_paren")?,
            child_token(call, "right_paren")?,
        )]);
    }
    if site.has_unpacked_args && removed.len() == site.args.len() {
        return None;
    }
    file.remove_list_items_and_comments(list, removed, true)
}

/// The call (`new C(...)` or `parent::__construct(...)`) whose first argument
/// covers `offset`, and its argument list.
fn call_arguments(file: &CstFile, offset: u32) -> Option<(&Node, &Node)> {
    let offset = offset as usize;
    file.path_to(offset as u32)
        .into_iter()
        .rev()
        .find_map(|node| {
            if !matches!(
                node.kind(),
                SyntaxKind::ConstructorCall | SyntaxKind::FunctionCallExpression
            ) {
                return None;
            }
            let list = child(node, "argument_list")?;
            let first = *list_items(list).first()?;
            (first.first_token()?.start() <= offset && offset < first.last_token()?.end())
                .then_some((node, list))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn references(source: &str) -> Vec<String> {
        let file = CstFile::parse(source.to_string(), "a.hack").unwrap();
        let mut used = FxHashSet::default();
        collect_class_references(&file, &mut used);
        let mut used = used.into_iter().collect::<Vec<_>>();
        used.sort();
        used
    }

    #[test]
    fn class_references() {
        assert_eq!(
            references(
                "final class B extends \\Ns\\A {}\n\
                 function f(Hinted $h, string $s): void {\n\
                 \t$_ = new Made(1);\n\
                 \t$_ = new Generic<Arg>();\n\
                 \t$_ = Called::f();\n\
                 \t$_ = nameof Named;\n\
                 \t$_ = 'new InString()';\n\
                 \t// new InComment()\n\
                 \tcall($s);\n\
                 }\n"
            ),
            vec!["A", "Arg", "Called", "Generic", "Made", "Named", "Ns"]
        );
    }
}
