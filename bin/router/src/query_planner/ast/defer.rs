//! The deferred parts of a plan: each `@defer` gets a [`DeferId`], and fetches of different
//! `@defer`s are never merged or batched, so each fetch belongs to exactly one part.

use std::num::NonZeroU32;

use serde::{Deserialize, Serialize};

/// One deferred part of an operation: its index in [`DeferLayout::parts`]. Stored one up,
/// so `Option<DeferId>` takes no more room than the id: fetches and path segments carry one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(into = "usize", try_from = "usize")]
pub struct DeferId(NonZeroU32);

impl DeferId {
    pub fn from_index(index: usize) -> Self {
        // an operation that big doesn't get past the request body limit
        Self::try_from(index).expect("fewer than 2^32 deferred parts")
    }

    pub fn index(self) -> usize {
        self.0.get() as usize - 1
    }
}

impl TryFrom<usize> for DeferId {
    type Error = &'static str;

    fn try_from(index: usize) -> Result<Self, Self::Error> {
        u32::try_from(index)
            .ok()
            .and_then(|index| index.checked_add(1))
            .and_then(NonZeroU32::new)
            .map(Self)
            .ok_or("a deferred part index has to fit in a u32")
    }
}

impl From<DeferId> for usize {
    fn from(id: DeferId) -> Self {
        id.index()
    }
}

impl std::fmt::Display for DeferId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.index())
    }
}

/// The deferred parts of a plan, for scheduling it, running it and showing it. A part with an
/// `if` is there whatever its value, the router's `if_variables` decide at run time whether its
/// fetches run.
#[derive(Debug, Default)]
pub struct DeferLayout {
    /// The deferred parts, by [`DeferId`], in document order.
    pub parts: Vec<DeferPart>,
    /// Text for showing the plan, running it never reads it.
    pub display: DeferDisplay,
    /// The variables the router sets before running the plan, `(router's, client's)`: the
    /// router's is the client's `@defer(if:)` value, `true` when it isn't sent.
    pub if_variables: Vec<(String, String)>,
}

/// A `@defer` at one place in the response. A conditional `@defer` nested in another one is
/// two parts, one for each copy of the outer fragment.
#[derive(Clone, Debug)]
pub struct DeferPart {
    pub label: Option<String>,
    /// The deferred part this one is nested in.
    pub parent: Option<DeferId>,
    /// From the root to the object the fragment is on.
    pub path: Vec<PartPathSegment>,
    /// Where the `@defer` is in the document
    pub position: (usize, usize),
    /// Sibling parts this one reads fields from, and the ones those read from. It waits for their fetches, like for its own.
    pub reads_from: Vec<DeferId>,
}

/// What each part delivers, the `selection` of each deferred part in an exposed plan. Running
/// the plan never reads it.
#[derive(Debug, Default)]
pub struct DeferDisplay {
    /// The primary part's fields. `None` when everything is deferred.
    pub primary: Option<String>,
    /// Each deferred part's fields, by [`DeferId`], without the parts nested in it.
    pub parts: Vec<Option<String>>,
}

/// One step of a [`DeferPart`]'s path: a response key, or any item of a list.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum PartPathSegment {
    Key(String),
    AnyIndex,
}

impl std::fmt::Display for PartPathSegment {
    /// The way `Flatten` paths read, `@` for a list.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PartPathSegment::Key(key) => f.write_str(key),
            PartPathSegment::AnyIndex => f.write_str("@"),
        }
    }
}
