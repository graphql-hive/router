use crate::executor::operation_filter::PathSegment;
use ahash::HashMap;

/// Type-safe position in the path trie structure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct PathIndex(usize);

impl PathIndex {
    #[inline]
    fn new(index: usize) -> Self {
        Self(index)
    }

    #[inline]
    fn get(self) -> usize {
        self.0
    }

    /// Returns the root position (always 0)
    #[inline]
    pub(crate) fn root() -> Self {
        Self(0)
    }
}

/// Node in the path trie for tracking "marked" field paths.
#[derive(Debug, Default)]
struct PathNode<'p> {
    /// Mapping from path segment (field response key, or fragment type
    /// condition) to child position, hashed by content.
    children: HashMap<PathSegment<'p>, PathIndex>,
    /// If true, the field corresponding to this path is marked. What a mark
    /// means is entirely up to the caller (the response writer nulls it).
    marked: bool,
}

/// An index-based (flattened) trie for marking field paths efficiently and
/// querying them during a selection-set walk. This structure carries no
/// opinion about what a "mark" means - see its consumers for that.
///
/// Path segments are looked up by content (not by string identity), since
/// callers query this trie with strings from independently-allocated trees
/// (e.g. the operation's AST vs. the projection plan's `response_key`
/// strings) that don't share the same memory addresses even when equal.
///
/// A segment is either a field's response key or an inline fragment's type
/// condition.
///
/// For marked paths like `["user", "posts", "title"]` and `["user", "email"]`:
///
/// ```text
/// nodes[0] (root)
///   └─ "user" -> nodes[1]
///       ├─ "posts" -> nodes[2]
///       │   └─ "title" -> nodes[3] [MARKED]
///       └─ "email" -> nodes[4] [MARKED]
/// ```
///
/// The flattened representation:
/// - 0 - root with child "user" -> 1
/// - 1 - "user" with children {"posts" -> 2, "email" -> 4}
/// - 2 - "posts" with child "title" -> 3
/// - 3 - "title" marked
/// - 4 - "email" marked
#[derive(Debug)]
pub(crate) struct Trie<'p> {
    /// The root is always at position 0.
    nodes: Vec<PathNode<'p>>,
}

impl<'p> Trie<'p> {
    /// Creates a new lookup with an empty root entry, pre-sized to
    /// accommodate `node_count` nodes.
    fn with_capacity(node_count: usize) -> Self {
        let mut nodes = Vec::with_capacity(node_count + 1);
        nodes.push(PathNode::default()); // Root entry at position 0
        Self { nodes }
    }

    /// Builds a trie from a list of paths, marking each one.
    pub(crate) fn from_paths(paths: &[Vec<PathSegment<'p>>]) -> Self {
        let segment_count: usize = paths.iter().map(|path| path.len()).sum();
        let mut trie = Self::with_capacity(segment_count);
        for path in paths {
            trie.add_path(path.iter().copied());
        }
        trie.copy_fields_into_fragments();
        trie
    }

    // Readers check a field under both the plain node and its `Fragment(T)` child, and the
    // typed hit wins. So the typed subtree has to hold everything the plain one does, or a
    // rejection under the plain path gets lost when both have the same field. Parents always
    // sit before their children in `nodes`, so walking by index top-down sees every copy
    // before it has to pass it further down.
    fn copy_fields_into_fragments(&mut self) {
        let mut i = 0;
        while i < self.nodes.len() {
            let fragments: Vec<PathIndex> = self.nodes[i]
                .children
                .iter()
                .filter(|(segment, _)| matches!(segment, PathSegment::Fragment(_)))
                .map(|(_, child)| *child)
                .collect();
            for fragment in fragments {
                self.copy_children(PathIndex::new(i), fragment, Children::FieldsOnly);
            }
            i += 1;
        }
    }

    /// Copies `from`'s children under `to`, with everything under them. `to` is never inside
    /// what's copied (the top level copies fields only), so this can't loop.
    fn copy_children(&mut self, from: PathIndex, to: PathIndex, which: Children) {
        let children: Vec<(PathSegment<'p>, PathIndex)> = self.nodes[from.get()]
            .children
            .iter()
            .filter(|(segment, _)| {
                which == Children::All || matches!(segment, PathSegment::Field(_))
            })
            .map(|(segment, child)| (*segment, *child))
            .collect();
        for (segment, child) in children {
            let target = match self.nodes[to.get()].children.get(&segment) {
                Some(target) => *target,
                None => {
                    let target = PathIndex::new(self.nodes.len());
                    self.nodes.push(PathNode::default());
                    self.nodes[to.get()].children.insert(segment, target);
                    target
                }
            };
            if self.nodes[child.get()].marked {
                self.nodes[target.get()].marked = true;
            }
            self.copy_children(child, target, Children::All);
        }
    }

    pub(crate) fn add_path(&mut self, segments: impl Iterator<Item = PathSegment<'p>>) {
        let mut current = PathIndex::root();
        let mut peekable = segments.peekable();

        while let Some(segment) = peekable.next() {
            let is_last = peekable.peek().is_none();
            let child = self.nodes[current.get()].children.get(&segment).copied();

            let next = match child {
                Some(child_idx) => child_idx,
                None => {
                    let new_idx = PathIndex::new(self.nodes.len());
                    self.nodes.push(PathNode::default());
                    self.nodes[current.get()].children.insert(segment, new_idx);
                    new_idx
                }
            };

            current = next;

            if is_last {
                self.nodes[current.get()].marked = true;
            }
        }
    }

    /// Finds the child entry for a segment at the specified position.
    /// Returns `(child_position, is_marked)` if the segment is known,
    /// or `None` if it's not in the trie.
    #[inline]
    pub(crate) fn find_segment_at_position(
        &self,
        parent_path_position: PathIndex,
        segment: PathSegment<'_>,
    ) -> Option<(PathIndex, bool)> {
        let parent_node = &self.nodes[parent_path_position.get()];
        let child_path_position = parent_node.children.get(&segment).copied()?;
        let child_node = &self.nodes[child_path_position.get()];
        Some((child_path_position, child_node.marked))
    }
}

/// Which children `Trie::copy_children` copies
#[derive(Clone, Copy, PartialEq, Eq)]
enum Children {
    /// Only fields, not fragments
    FieldsOnly,
    All,
}

#[cfg(test)]
mod tests {
    use super::*;
    use PathSegment::{Field, Fragment};

    // `{ node { profile { email } ... on User { profile { ssn } } } }`: both rejections
    // have to show up under the typed `profile`, readers pick that one over the plain one
    #[test]
    fn typed_subtree_keeps_plain_rejections() {
        let trie = Trie::from_paths(&[
            vec![Field("node"), Field("profile"), Field("email")],
            vec![
                Field("node"),
                Fragment("User"),
                Field("profile"),
                Field("ssn"),
            ],
        ]);
        let (node, _) = trie
            .find_segment_at_position(PathIndex::root(), Field("node"))
            .unwrap();
        let (user, _) = trie
            .find_segment_at_position(node, Fragment("User"))
            .unwrap();
        let (profile, marked) = trie
            .find_segment_at_position(user, Field("profile"))
            .unwrap();
        assert!(!marked);
        assert_eq!(
            trie.find_segment_at_position(profile, Field("email"))
                .map(|(_, m)| m),
            Some(true)
        );
        assert_eq!(
            trie.find_segment_at_position(profile, Field("ssn"))
                .map(|(_, m)| m),
            Some(true)
        );
    }
}
