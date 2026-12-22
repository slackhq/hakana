use core::panic;

use hakana_str::{Interner, StrId};
use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};

use crate::{
    code_location::FilePath,
    diff::CodebaseDiff,
    function_context::{FunctionContext, FunctionLikeIdentifier},
};

pub enum ReferenceSource {
    Symbol(bool, StrId),
    ClasslikeMember(bool, StrId, StrId),
}

pub struct InvalidSymbols {
    /// Symbols and members whose signature changed, or whose signature references
    /// something that changed (e.g. a class whose parent changed).
    pub invalid_symbol_and_member_signatures: FxHashSet<(StrId, StrId)>,
    /// Symbols and members whose body changed, or whose body references something that
    /// changed. Their signatures are intact, so dependents don't need re-analysis.
    pub invalid_symbol_and_member_bodies: FxHashSet<(StrId, StrId)>,
    /// Classlikes with at least one invalid member.
    pub partially_invalid_symbols: FxHashSet<StrId>,
}

impl InvalidSymbols {
    pub fn all(&self) -> FxHashSet<(StrId, StrId)> {
        let mut all = self.invalid_symbol_and_member_signatures.clone();
        all.extend(self.invalid_symbol_and_member_bodies.iter().copied());
        all
    }
}

/// Usage observed at production call sites. Kept per caller so incremental
/// analysis can replace a caller's contribution when its body changes.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[cfg_attr(feature = "memory-profile", derive(allocative::Allocative))]
pub struct CallUsage {
    pub return_value_used: bool,
    pub max_positional_args: usize,
    #[cfg_attr(feature = "memory-profile", allocative(visit = hakana_str::memory_profile::hash_set))]
    pub named_args: FxHashSet<usize>,
    pub unknown_args: bool,
}

impl CallUsage {
    pub fn extend(&mut self, other: &Self) {
        self.return_value_used |= other.return_value_used;
        self.max_positional_args = self.max_positional_args.max(other.max_positional_args);
        self.named_args.extend(&other.named_args);
        self.unknown_args |= other.unknown_args;
    }

    pub fn supplies(&self, offset: usize) -> bool {
        self.unknown_args || offset < self.max_positional_args || self.named_args.contains(&offset)
    }
}

/// A call that runs a constructor: `new C(...)`, `parent::__construct(...)`.
/// Only recorded when an unused-property fix may have to drop the argument a
/// promoted constructor parameter receives, so it costs nothing otherwise.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "memory-profile", derive(allocative::Allocative))]
pub struct ConstructorCallSite {
    /// The class named at the call (for `parent::__construct`, the parent).
    pub class: StrId,
    /// The call may run the constructor of a subclass of `class` instead
    /// (`new static`, `new $classname`, a type parameter).
    pub dynamic: bool,
    pub file: FilePath,
    /// Where the first argument starts (0 if there is none), which locates
    /// the call in the file's syntax tree.
    pub args_offset: u32,
    /// Whether each positional argument can be dropped: evaluating it has no
    /// effect and it is not `inout`.
    pub args: Vec<bool>,
    pub has_named_args: bool,
    pub has_unpacked_args: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[cfg_attr(feature = "memory-profile", derive(allocative::Allocative))]
pub struct SymbolReferences {
    #[cfg_attr(feature = "memory-profile", allocative(visit = hakana_str::memory_profile::hash_map))]
    pub constructor_call_sites: FxHashMap<(StrId, StrId), Vec<ConstructorCallSite>>,
    #[cfg_attr(feature = "memory-profile", allocative(visit = hakana_str::memory_profile::hash_map_of_maps))]
    pub production_call_usage: FxHashMap<(StrId, StrId), FxHashMap<(StrId, StrId), CallUsage>>,
    #[cfg_attr(feature = "memory-profile", allocative(visit = hakana_str::memory_profile::hash_map_of_maps))]
    pub non_production_call_usage: FxHashMap<(StrId, StrId), FxHashMap<(StrId, StrId), CallUsage>>,
    // A lookup table of all symbols (classes, functions, enums etc) that reference another symbol
    #[cfg_attr(feature = "memory-profile", allocative(visit = hakana_str::memory_profile::hash_map_of_sets))]
    pub symbol_references_to_symbols: FxHashMap<(StrId, StrId), FxHashSet<(StrId, StrId)>>,

    // A lookup table of all symbols (classes, functions, enums etc) that reference another symbol
    #[cfg_attr(feature = "memory-profile", allocative(visit = hakana_str::memory_profile::hash_map_of_sets))]
    pub symbol_references_to_symbols_in_signature:
        FxHashMap<(StrId, StrId), FxHashSet<(StrId, StrId)>>,

    // A lookup table of all symbols (classes, functions, enums etc) that reference a classlike member
    // (class method, enum case, class property etc)
    #[cfg_attr(feature = "memory-profile", allocative(visit = hakana_str::memory_profile::hash_map_of_sets))]
    pub symbol_references_to_overridden_members:
        FxHashMap<(StrId, StrId), FxHashSet<(StrId, StrId)>>,
}

impl SymbolReferences {
    pub fn new() -> Self {
        Self {
            constructor_call_sites: FxHashMap::default(),
            production_call_usage: FxHashMap::default(),
            non_production_call_usage: FxHashMap::default(),
            symbol_references_to_symbols: FxHashMap::default(),
            symbol_references_to_symbols_in_signature: FxHashMap::default(),
            symbol_references_to_overridden_members: FxHashMap::default(),
        }
    }

    pub fn print(&self, interner: &Interner) {
        for (a, bb) in &self.symbol_references_to_symbols {
            for b in bb {
                if a.0.0 > 10665 {
                    println!(
                        "{}::{} to {}::{}",
                        interner.lookup(&a.0),
                        interner.lookup(&a.1),
                        interner.lookup(&b.0),
                        interner.lookup(&b.1)
                    )
                }
            }
        }
        for (a, bb) in &self.symbol_references_to_symbols_in_signature {
            for b in bb {
                if a.0.0 > 10665 {
                    println!(
                        "{}::{} sig to {}::{}",
                        interner.lookup(&a.0),
                        interner.lookup(&a.1),
                        interner.lookup(&b.0),
                        interner.lookup(&b.1)
                    )
                }
            }
        }
    }

    pub fn add_symbol_reference_to_class_member(
        &mut self,
        referencing_symbol: StrId,
        class_member: (StrId, StrId),
        in_signature: bool,
    ) {
        self.add_symbol_reference_to_symbol(referencing_symbol, class_member.0, false);

        if in_signature {
            self.symbol_references_to_symbols_in_signature
                .entry((referencing_symbol, StrId::EMPTY))
                .or_default()
                .insert(class_member);
        } else {
            self.symbol_references_to_symbols
                .entry((referencing_symbol, StrId::EMPTY))
                .or_default()
                .insert(class_member);
        }
    }

    pub fn add_symbol_reference_to_symbol(
        &mut self,
        referencing_symbol: StrId,
        symbol: StrId,
        in_signature: bool,
    ) {
        if referencing_symbol == symbol {
            return;
        }

        if in_signature {
            self.symbol_references_to_symbols_in_signature
                .entry((referencing_symbol, StrId::EMPTY))
                .or_default()
                .insert((symbol, StrId::EMPTY));
        } else {
            if let Some(symbol_refs_in_signature) = self
                .symbol_references_to_symbols_in_signature
                .get(&(referencing_symbol, StrId::EMPTY))
                && symbol_refs_in_signature.contains(&(symbol, StrId::EMPTY))
            {
                return;
            }

            self.symbol_references_to_symbols
                .entry((referencing_symbol, StrId::EMPTY))
                .or_default()
                .insert((symbol, StrId::EMPTY));
        }
    }

    pub fn add_class_member_reference_to_class_member(
        &mut self,
        referencing_class_member: (StrId, StrId),
        class_member: (StrId, StrId),
        in_signature: bool,
    ) {
        if referencing_class_member == class_member {
            return;
        }

        self.add_symbol_reference_to_symbol(referencing_class_member.0, class_member.0, false);

        self.add_class_member_reference_to_symbol(referencing_class_member, class_member.0, false);

        if in_signature {
            self.symbol_references_to_symbols_in_signature
                .entry(referencing_class_member)
                .or_default()
                .insert(class_member);
        } else {
            self.symbol_references_to_symbols
                .entry(referencing_class_member)
                .or_default()
                .insert(class_member);
        }
    }

    pub fn add_class_member_reference_to_symbol(
        &mut self,
        referencing_class_member: (StrId, StrId),
        symbol: StrId,
        in_signature: bool,
    ) {
        if referencing_class_member.0 == symbol {
            return;
        }

        self.add_symbol_reference_to_symbol(referencing_class_member.0, symbol, false);

        if in_signature {
            self.symbol_references_to_symbols_in_signature
                .entry(referencing_class_member)
                .or_default()
                .insert((symbol, StrId::EMPTY));
        } else {
            if let Some(symbol_refs_in_signature) = self
                .symbol_references_to_symbols_in_signature
                .get(&referencing_class_member)
                && symbol_refs_in_signature.contains(&(symbol, StrId::EMPTY))
            {
                return;
            }

            self.symbol_references_to_symbols
                .entry(referencing_class_member)
                .or_default()
                .insert((symbol, StrId::EMPTY));
        }
    }

    pub fn add_reference_to_class_member(
        &mut self,
        function_context: &FunctionContext,
        class_member: (StrId, StrId),
        in_signature: bool,
    ) {
        if let Some(referencing_functionlike) = &function_context.calling_functionlike_id {
            match referencing_functionlike {
                FunctionLikeIdentifier::Function(function_name) => self
                    .add_symbol_reference_to_class_member(
                        *function_name,
                        class_member,
                        in_signature,
                    ),
                FunctionLikeIdentifier::Method(class_name, function_name) => self
                    .add_class_member_reference_to_class_member(
                        (*class_name, *function_name),
                        class_member,
                        in_signature,
                    ),
                _ => {
                    panic!()
                }
            }
        } else if let Some(calling_class) = &function_context.calling_class {
            self.add_symbol_reference_to_class_member(*calling_class, class_member, in_signature)
        } else if let Some(calling_file) = function_context.calling_file {
            self.add_symbol_reference_to_class_member(calling_file, class_member, in_signature)
        }
    }

    /// Like [`Self::add_reference_to_class_member`], for a property. Members are
    /// keyed by name whatever their kind, so a property read in a method of the
    /// same name (`function x() { return $this->x; }`) is not a recursive call
    /// and must be recorded.
    pub fn add_reference_to_class_property(
        &mut self,
        function_context: &FunctionContext,
        class_member: (StrId, StrId),
        in_signature: bool,
    ) {
        if let Some(FunctionLikeIdentifier::Method(class_name, function_name)) =
            &function_context.calling_functionlike_id
            && (*class_name, *function_name) == class_member
        {
            let referencing_class_member = (*class_name, *function_name);
            if in_signature {
                self.symbol_references_to_symbols_in_signature
                    .entry(referencing_class_member)
                    .or_default()
                    .insert(class_member);
            } else {
                self.symbol_references_to_symbols
                    .entry(referencing_class_member)
                    .or_default()
                    .insert(class_member);
            }
            return;
        }

        self.add_reference_to_class_member(function_context, class_member, in_signature);
    }

    pub fn add_reference_to_overridden_class_member(
        &mut self,
        function_context: &FunctionContext,
        class_member: (StrId, StrId),
    ) {
        if let Some(referencing_functionlike) = &function_context.calling_functionlike_id {
            match referencing_functionlike {
                FunctionLikeIdentifier::Function(function_name) => {
                    self.symbol_references_to_overridden_members
                        .entry((*function_name, StrId::EMPTY))
                        .or_default()
                        .insert(class_member);
                }
                FunctionLikeIdentifier::Method(class_name, function_name) => {
                    self.symbol_references_to_overridden_members
                        .entry((*class_name, *function_name))
                        .or_default()
                        .insert(class_member);
                }
                _ => {
                    panic!()
                }
            }
        } else if let Some(calling_class) = &function_context.calling_class {
            self.symbol_references_to_overridden_members
                .entry((*calling_class, StrId::EMPTY))
                .or_default()
                .insert(class_member);
        } else if let Some(calling_file) = function_context.calling_file {
            self.symbol_references_to_overridden_members
                .entry((calling_file, StrId::EMPTY))
                .or_default()
                .insert(class_member);
        }
    }

    pub fn add_reference_to_symbol(
        &mut self,
        function_context: &FunctionContext,
        symbol: StrId,
        in_signature: bool,
    ) {
        if let Some(referencing_functionlike) = &function_context.calling_functionlike_id {
            match referencing_functionlike {
                FunctionLikeIdentifier::Function(function_name) => {
                    self.add_symbol_reference_to_symbol(*function_name, symbol, in_signature)
                }
                FunctionLikeIdentifier::Method(class_name, function_name) => self
                    .add_class_member_reference_to_symbol(
                        (*class_name, *function_name),
                        symbol,
                        in_signature,
                    ),
                _ => {
                    panic!()
                }
            }
        } else if let Some(calling_class) = &function_context.calling_class {
            self.add_symbol_reference_to_symbol(*calling_class, symbol, in_signature)
        } else if let Some(calling_file) = function_context.calling_file {
            self.add_symbol_reference_to_symbol(calling_file, symbol, in_signature)
        }
    }

    pub fn extend(&mut self, other: Self) {
        for (caller, sites) in other.constructor_call_sites {
            self.constructor_call_sites
                .entry(caller)
                .or_default()
                .extend(sites);
        }
        for (caller, calls) in other.non_production_call_usage {
            let existing = self.non_production_call_usage.entry(caller).or_default();
            for (callee, usage) in calls {
                existing.entry(callee).or_default().extend(&usage);
            }
        }
        for (caller, calls) in other.production_call_usage {
            let existing = self.production_call_usage.entry(caller).or_default();
            for (callee, usage) in calls {
                existing.entry(callee).or_default().extend(&usage);
            }
        }
        for (k, v) in other.symbol_references_to_symbols {
            self.symbol_references_to_symbols
                .entry(k)
                .or_default()
                .extend(v);
        }

        for (k, v) in other.symbol_references_to_symbols_in_signature {
            self.symbol_references_to_symbols_in_signature
                .entry(k)
                .or_default()
                .extend(v);
        }

        for (k, v) in other.symbol_references_to_overridden_members {
            self.symbol_references_to_overridden_members
                .entry(k)
                .or_default()
                .extend(v);
        }
    }

    pub fn get_referenced_symbols_and_members(&self) -> FxHashSet<&(StrId, StrId)> {
        let mut referenced_symbols_and_members = FxHashSet::default();

        for symbol_references_to_symbols in self.symbol_references_to_symbols.values() {
            referenced_symbols_and_members.extend(symbol_references_to_symbols);
        }

        for symbol_references_to_symbols in self.symbol_references_to_symbols_in_signature.values()
        {
            referenced_symbols_and_members.extend(symbol_references_to_symbols);
        }

        referenced_symbols_and_members
    }

    pub fn back_references(&self) -> FxHashMap<(StrId, StrId), FxHashSet<(StrId, StrId)>> {
        let mut referenced_symbols_and_members = FxHashMap::default();

        for (reference, symbol_references_to_symbols) in &self.symbol_references_to_symbols {
            for r in symbol_references_to_symbols {
                let v = referenced_symbols_and_members
                    .entry(*r)
                    .or_insert_with(FxHashSet::default);
                v.insert(*reference);
            }
        }

        for (reference, symbol_references_to_symbols) in
            &self.symbol_references_to_symbols_in_signature
        {
            for r in symbol_references_to_symbols {
                let v = referenced_symbols_and_members
                    .entry(*r)
                    .or_insert_with(FxHashSet::default);
                v.insert(*reference);
            }
        }

        referenced_symbols_and_members
    }

    pub fn get_references_to_symbol(&self, symbol: (StrId, StrId)) -> FxHashSet<&(StrId, StrId)> {
        let mut referencing_symbols_and_members = FxHashSet::default();

        for (referencing_symbol, symbol_references_to_symbols) in &self.symbol_references_to_symbols
        {
            if symbol_references_to_symbols.contains(&symbol) {
                referencing_symbols_and_members.insert(referencing_symbol);
            }
        }

        for (referencing_symbol, symbol_references_to_symbols) in
            &self.symbol_references_to_symbols_in_signature
        {
            if symbol_references_to_symbols.contains(&symbol) {
                referencing_symbols_and_members.insert(referencing_symbol);
            }
        }

        referencing_symbols_and_members
    }

    pub fn get_referenced_symbols_and_members_with_counts(&self) -> FxHashMap<(StrId, StrId), u32> {
        let mut referenced_symbols_and_members = FxHashMap::default();

        for symbol_references_to_symbols in self.symbol_references_to_symbols.values() {
            for r in symbol_references_to_symbols {
                let v = referenced_symbols_and_members.entry(*r).or_insert(0);
                *v += 1;
            }
        }

        for symbol_references_to_symbols in self.symbol_references_to_symbols_in_signature.values()
        {
            for r in symbol_references_to_symbols {
                let v = referenced_symbols_and_members.entry(*r).or_insert(0);
                *v += 1;
            }
        }

        referenced_symbols_and_members
    }

    pub fn get_referenced_overridden_class_members(
        &self,
    ) -> FxHashMap<(StrId, StrId), FxHashSet<(StrId, StrId)>> {
        let mut referenced_class_members = FxHashMap::default();

        for (k, refs) in &self.symbol_references_to_overridden_members {
            for r in refs {
                let v = referenced_class_members
                    .entry(*r)
                    .or_insert_with(FxHashSet::default);
                v.insert(*k);
            }
        }

        referenced_class_members
    }

    pub fn get_invalid_symbols(
        &self,
        codebase_diff: &CodebaseDiff,
        max_changes_allowed: usize,
    ) -> Option<InvalidSymbols> {
        let mut invalid_symbols = FxHashSet::default();
        let mut invalid_symbol_members = FxHashSet::default();

        for sig_ref in self.symbol_references_to_symbols_in_signature.keys() {
            if codebase_diff
                .add_or_delete
                .contains(&(sig_ref.0, StrId::EMPTY))
            {
                invalid_symbol_members.insert(*sig_ref);
            }
        }

        let mut new_invalid_symbols = codebase_diff
            .add_or_delete
            .iter()
            .copied()
            .collect::<Vec<_>>();

        let mut seen_symbols = FxHashSet::default();

        let mut expense = 0;

        while let Some(new_invalid_symbol) = new_invalid_symbols.pop() {
            if seen_symbols.contains(&new_invalid_symbol) {
                continue;
            }

            expense += 1;

            if expense >= max_changes_allowed {
                return None;
            }

            invalid_symbols.insert(new_invalid_symbol);

            seen_symbols.insert(new_invalid_symbol);

            for (referencing_member, referenced_members) in
                &self.symbol_references_to_symbols_in_signature
            {
                if referenced_members.contains(&new_invalid_symbol) {
                    new_invalid_symbols.push(*referencing_member);
                    if !referencing_member.1.is_empty() {
                        invalid_symbol_members.insert(*referencing_member);
                    } else {
                        invalid_symbols.insert(*referencing_member);
                    }
                    expense += 1;
                }

                if expense >= max_changes_allowed {
                    return None;
                }
            }

            if !new_invalid_symbol.1.is_empty() {
                invalid_symbol_members.insert(new_invalid_symbol);
            } else {
                invalid_symbols.insert((new_invalid_symbol.0, StrId::EMPTY));
            }
        }

        let mut invalid_symbol_bodies = FxHashSet::default();
        let mut invalid_symbol_member_bodies = FxHashSet::default();

        for invalid_symbol_member in &invalid_symbols {
            for (referencing_member, referenced_members) in &self.symbol_references_to_symbols {
                if referenced_members.contains(&(invalid_symbol_member.0, invalid_symbol_member.1))
                {
                    if invalid_symbol_member.1.is_empty() {
                        invalid_symbol_bodies.insert(*referencing_member);
                    } else {
                        invalid_symbol_member_bodies.insert(*referencing_member);
                    }
                }
            }
        }

        for invalid_symbol_member in &invalid_symbol_members {
            for (referencing_member, referenced_members) in &self.symbol_references_to_symbols {
                if referenced_members.contains(&(invalid_symbol_member.0, invalid_symbol_member.1))
                {
                    if invalid_symbol_member.1.is_empty() {
                        invalid_symbol_bodies.insert(*referencing_member);
                    } else {
                        invalid_symbol_member_bodies.insert(*referencing_member);
                    }
                }
            }
        }

        for keep_signature in &codebase_diff.keep_signature {
            if !keep_signature.1.is_empty() {
                invalid_symbol_member_bodies.insert((keep_signature.0, keep_signature.1));
            } else {
                invalid_symbol_bodies.insert(*keep_signature);
            }
        }

        let mut partially_invalid_symbols = invalid_symbol_members
            .iter()
            .map(|(a, _)| *a)
            .collect::<FxHashSet<_>>();

        partially_invalid_symbols.extend(invalid_symbol_member_bodies.iter().map(|(a, _)| *a));

        let mut invalid_symbol_and_member_signatures = invalid_symbols;
        invalid_symbol_and_member_signatures.extend(invalid_symbol_members);

        let mut invalid_symbol_and_member_bodies = invalid_symbol_bodies;
        invalid_symbol_and_member_bodies.extend(invalid_symbol_member_bodies);

        Some(InvalidSymbols {
            invalid_symbol_and_member_signatures,
            invalid_symbol_and_member_bodies,
            partially_invalid_symbols,
        })
    }

    /// Drops the outgoing references of everything that is about to be re-analyzed:
    /// the given symbols and members, plus every member of the given classlikes.
    pub fn remove_references_from_invalid_symbols(
        &mut self,
        invalid_symbols_and_members: &FxHashSet<(StrId, StrId)>,
        fully_invalid_symbols: &FxHashSet<StrId>,
    ) {
        let is_invalid = |symbol: &(StrId, StrId)| {
            invalid_symbols_and_members.contains(symbol)
                || fully_invalid_symbols.contains(&symbol.0)
        };

        self.symbol_references_to_symbols
            .retain(|symbol, _| !is_invalid(symbol));
        self.symbol_references_to_symbols_in_signature
            .retain(|symbol, _| !is_invalid(symbol));
        // these feed unused-symbol detection; a stale entry from a re-analyzed caller
        // would keep a parent method looking referenced after its last call was removed
        self.symbol_references_to_overridden_members
            .retain(|symbol, _| !is_invalid(symbol));
        self.production_call_usage
            .retain(|symbol, _| !is_invalid(symbol));
        self.constructor_call_sites
            .retain(|symbol, _| !is_invalid(symbol));
        self.non_production_call_usage
            .retain(|symbol, _| !is_invalid(symbol));

        // A reference from a member is also recorded as a reference from its classlike
        // (see `add_class_member_reference_to_symbol`). When the classlike is analyzed
        // again but some of its members are not, the classlike must keep the references
        // of those members, as a full analysis records them.
        let mut kept = vec![];
        for (member, references) in self
            .symbol_references_to_symbols
            .iter()
            .chain(&self.symbol_references_to_symbols_in_signature)
        {
            if !member.1.is_empty()
                && invalid_symbols_and_members.contains(&(member.0, StrId::EMPTY))
            {
                kept.extend(
                    references
                        .iter()
                        .filter(|reference| reference.0 != member.0)
                        .map(|reference| (member.0, reference.0)),
                );
            }
        }
        for (classlike, symbol) in kept {
            self.add_symbol_reference_to_symbol(classlike, symbol, false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classlike_keeps_references_of_members_that_are_not_reanalyzed() {
        let (class, changed_method, kept_method) = (StrId(100), StrId(101), StrId(102));
        let (changed, callee, other_class) = (StrId(103), StrId(104), StrId(105));
        let mut references = SymbolReferences::new();
        references.add_class_member_reference_to_symbol((class, changed_method), changed, false);
        references.add_class_member_reference_to_symbol((class, kept_method), callee, false);
        references.add_class_member_reference_to_class_member(
            (class, kept_method),
            (other_class, StrId(106)),
            false,
        );
        references.add_class_member_reference_to_class_member(
            (class, kept_method),
            (class, changed_method),
            false,
        );

        // `changed` changed: the classlike and its changed method are analyzed again.
        references.remove_references_from_invalid_symbols(
            &FxHashSet::from_iter([(class, StrId::EMPTY), (class, changed_method)]),
            &FxHashSet::default(),
        );

        assert_eq!(
            references.symbol_references_to_symbols[&(class, StrId::EMPTY)],
            FxHashSet::from_iter([(callee, StrId::EMPTY), (other_class, StrId::EMPTY)])
        );
        assert!(
            !references
                .symbol_references_to_symbols
                .contains_key(&(class, changed_method))
        );
    }
}
