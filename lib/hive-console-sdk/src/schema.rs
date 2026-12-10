//! The schema usage reports are checked against: its SDL text, read once, plus a name index.

use std::collections::HashMap;
use std::sync::Arc;

use hive_graphql_doc::sdl::{self, Document, Kind, TypeDef};

/// A schema that owns its SDL text. Pass the same `Arc<str>` the rest of your app keeps and the
/// text isn't copied, only the parsed document is new.
pub struct Schema {
    // both point into `text`: declared before it, so they're dropped first
    document: Document<'static>,
    // name -> index into `document.defs`, the first type definition of that name
    types: HashMap<&'static str, usize>,
    text: Arc<str>,
}

impl Schema {
    pub fn new(sdl: impl Into<Arc<str>>) -> Result<Self, String> {
        let text: Arc<str> = sdl.into();
        // SAFETY: the document and the index point only into `text`'s heap bytes, which never
        // move and outlive them (field order). Nothing hands them out as `'static`: `document`
        // and `type_by_name` tie them to `&self`
        let src: &'static str = unsafe { &*(text.as_ref() as *const str) };
        let document = sdl::parse(src)?;
        let mut types = HashMap::new();
        for (i, def) in document.defs.iter().enumerate() {
            if let sdl::Def::Type(t) = def {
                if !t.extend {
                    types.entry(t.name).or_insert(i);
                }
            }
        }
        Ok(Self {
            document,
            types,
            text,
        })
    }

    pub fn document(&self) -> &Document<'_> {
        &self.document
    }

    /// The SDL the schema was read from
    pub fn text(&self) -> &str {
        &self.text
    }

    /// The type definition called `name`, extensions left out
    pub fn type_by_name(&self, name: &str) -> Option<&TypeDef<'_>> {
        match &self.document.defs[*self.types.get(name)?] {
            sdl::Def::Type(t) => Some(t),
            _ => None,
        }
    }

    /// The object type operations of `kind` (`query`, `mutation`, `subscription`) start from
    pub(crate) fn root_type(&self, kind: &str, fallback: &str) -> Option<&TypeDef<'_>> {
        let name = self.document.root_type(kind, fallback)?;
        self.type_by_name(name).filter(|t| t.kind == Kind::Object)
    }
}

impl Default for Schema {
    fn default() -> Self {
        Self::new("").expect("an empty schema parses")
    }
}

impl std::fmt::Debug for Schema {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Schema")
            .field("types", &self.types.len())
            .finish()
    }
}
