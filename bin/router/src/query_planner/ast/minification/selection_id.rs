use std::collections::hash_map::DefaultHasher;
use std::hash::{BuildHasher, Hash, Hasher};

use ahash::{HashMap, HashMapExt};
use rustc_hash::FxBuildHasher;

use crate::query_planner::ast::hash::ASTHash;
use crate::query_planner::ast::selection_item::SelectionItem;
use crate::query_planner::ast::selection_set::SelectionSet;

#[derive(Hash, PartialEq, Eq, Copy, Clone)]
pub struct SelectionId(u64);

/// What `ast_hash` (order-independent) writes for a selection set: its length and its items'
/// hashes XORed. A set's id is its type and that, so each set is hashed once, from its items
/// and the digests of their selections, not again at every level above it.
type Digest = (usize, u64);

/// The digest of every non-empty selection set of an operation, by its address. The
/// operation doesn't change while it's minified, so the addresses hold.
pub struct Digests(HashMap<*const SelectionSet, Digest>);

impl Digests {
    pub fn of(selection_set: &SelectionSet) -> Self {
        let mut digests = Self(HashMap::new());
        digests.insert(selection_set);
        digests
    }

    fn insert(&mut self, selection_set: &SelectionSet) -> Digest {
        if selection_set.items.is_empty() {
            return (0, 0);
        }
        let mut combined = 0u64;
        for item in &selection_set.items {
            combined ^= item_hash(item, |child| self.insert(child));
        }
        let digest = (selection_set.items.len(), combined);
        self.0.insert(selection_set as *const SelectionSet, digest);
        digest
    }

    /// A set made after the digests (the operation's own, moved) has its items' digests here.
    fn get(&self, selection_set: &SelectionSet) -> Digest {
        if selection_set.items.is_empty() {
            return (0, 0);
        }
        if let Some(&digest) = self.0.get(&(selection_set as *const SelectionSet)) {
            return digest;
        }
        let mut combined = 0u64;
        for item in &selection_set.items {
            combined ^= item_hash(item, |child| self.get(child));
        }
        (selection_set.items.len(), combined)
    }

    pub fn selection_id(&self, type_name: &str, selection_set: &SelectionSet) -> SelectionId {
        let mut hasher = DefaultHasher::new();
        type_name.hash(&mut hasher);
        let (len, combined) = self.get(selection_set);
        hasher.write_usize(len);
        hasher.write_u64(combined);
        SelectionId(hasher.finish())
    }
}

/// `SelectionItem::ast_hash` (order-independent) into a fresh hasher, with `digest` giving the
/// item's own selections.
fn item_hash(item: &SelectionItem, mut digest: impl FnMut(&SelectionSet) -> Digest) -> u64 {
    let mut hasher = FxBuildHasher.build_hasher();
    let mut write_digest = |hasher: &mut rustc_hash::FxHasher, selections: &SelectionSet| {
        let (len, combined) = digest(selections);
        hasher.write_usize(len);
        hasher.write_u64(combined);
    };
    match item {
        SelectionItem::Field(field) => {
            hasher.write_u8(0);
            field.name.hash(&mut hasher);
            field.alias.hash(&mut hasher);
            write_digest(&mut hasher, &field.selections);
            if let Some(args) = &field.arguments {
                args.ast_hash::<_, true>(&mut hasher);
            }
            if let Some(var_name) = field.include_if.as_ref() {
                "@include".hash(&mut hasher);
                var_name.hash(&mut hasher);
            }
            if let Some(var_name) = field.skip_if.as_ref() {
                "@skip".hash(&mut hasher);
                var_name.hash(&mut hasher);
            }
            field.omit_from_response.hash(&mut hasher);
        }
        SelectionItem::InlineFragment(fragment) => {
            hasher.write_u8(1);
            fragment.type_condition.hash(&mut hasher);
            write_digest(&mut hasher, &fragment.selections);
            if let Some(var_name) = fragment.include_if.as_ref() {
                "@include".hash(&mut hasher);
                var_name.hash(&mut hasher);
            }
            if let Some(var_name) = fragment.skip_if.as_ref() {
                "@skip".hash(&mut hasher);
                var_name.hash(&mut hasher);
            }
            if let Some(defer) = fragment.defer.as_ref() {
                "@defer".hash(&mut hasher);
                defer.hash(&mut hasher);
            }
        }
        SelectionItem::FragmentSpread(name) => {
            hasher.write_u8(2);
            name.hash(&mut hasher);
        }
    }
    hasher.finish()
}

#[cfg(test)]
mod tests {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};

    use crate::query_planner::ast::hash::ASTHash;
    use crate::query_planner::ast::normalization::normalize_operation;
    use crate::query_planner::ast::selection_item::SelectionItem;
    use crate::query_planner::state::supergraph_state::SupergraphState;
    use crate::query_planner::utils::parsing::{parse_operation, parse_schema};

    use super::{Digests, SelectionId};

    /// The ids are the ones hashing each set whole gives, at every level.
    #[test]
    fn digests_match_whole_set_hashes() {
        let schema = parse_schema(
            r#"
              interface Node { id: ID! }
              type Book implements Node { id: ID! title: String author: Author }
              type Author { name(full: Boolean): String books: [Book] }
              type Query { node: Node books: [Book] }
            "#,
        );
        let supergraph = SupergraphState::new(&schema);
        let document = normalize_operation(
            &supergraph,
            &parse_operation(
                r#"query ($full: Boolean, $skip: Boolean!) {
                  node { ... on Book { id title author { name(full: $full) books { title @skip(if: $skip) } } } }
                  books { author { name books { id title } } }
                }"#,
            ),
            None,
        )
        .unwrap();
        let root = &document.executable_operation().selection_set;
        let digests = Digests::of(root);
        let mut sets = vec![root];
        while let Some(set) = sets.pop() {
            let mut hasher = DefaultHasher::new();
            "T".hash(&mut hasher);
            set.ast_hash::<_, true>(&mut hasher);
            assert!(SelectionId(hasher.finish()) == digests.selection_id("T", set));
            for item in &set.items {
                match item {
                    SelectionItem::Field(field) => sets.push(&field.selections),
                    SelectionItem::InlineFragment(fragment) => sets.push(&fragment.selections),
                    SelectionItem::FragmentSpread(_) => {}
                }
            }
        }
    }
}
