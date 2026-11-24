use std::sync::Arc;

use http::{HeaderMap, HeaderName};
use sonic_rs::JsonValueTrait;

use super::tags::write_canonical;
use crate::executor::executors::common::SubgraphRequestExtensions;

/// Bumped when the key or entry format changes, so old entries are never read.
pub const KEY_FORMAT_VERSION: u8 = 1;

/// blake3 of the scope expression's result. The raw id is never kept.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScopeId(pub [u8; 32]);

impl ScopeId {
    /// The raw bytes, so ids that aren't valid UTF-8 never collide. `None` for an empty id:
    /// every request without one would share it.
    pub fn new(id: impl AsRef<[u8]>) -> Option<Self> {
        let id = id.as_ref();
        (!id.is_empty()).then(|| Self(*blake3::hash(id).as_bytes()))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum FetchKind {
    Root = 0,
    Entity = 1,
}

impl FetchKind {
    pub fn as_str(self) -> &'static str {
        match self {
            FetchKind::Root => "root",
            FetchKind::Entity => "entity",
        }
    }
}

/// The shared key and, when the request has a scope id, its scoped twin. The digests cover
/// every part of the key. `kind` and `type_name` are kept as text for the Redis key.
#[derive(Clone, Debug)]
pub struct CacheKeyPair {
    pub kind: FetchKind,
    pub type_name: Arc<str>,
    pub shared: [u8; 32],
    pub scoped: Option<[u8; 32]>,
    /// The scope the scoped key was made with, for the entry's scope tag.
    pub scope: Option<ScopeId>,
}

/// Builds the keys of one fetch. The parts every key shares are hashed once into `base`, each
/// key then hashes `base` with its kind, type and representation. A fresh hasher is cheaper
/// than cloning one that holds the shared parts.
pub struct KeyBuilder {
    base: [u8; 32],
    scope: Option<ScopeId>,
}

/// The projection writes `__typename` first, so it's read without a JSON parse. GraphQL names
/// never need escaping, so a backslash means it isn't a plain name and the parser decides.
fn leading_typename(representation: &[u8]) -> Option<&str> {
    let rest = representation.strip_prefix(b"{\"__typename\":\"")?;
    let name = &rest[..rest.iter().position(|&b| b == b'"')?];
    if name.contains(&b'\\') {
        return None;
    }
    std::str::from_utf8(name).ok()
}

/// Writes a part as its length, then its bytes, so `"1"` and `1` never hash the same.
pub(super) fn part(hasher: &mut blake3::Hasher, bytes: &[u8]) {
    hasher.update(&(bytes.len() as u64).to_le_bytes());
    hasher.update(bytes);
}

impl KeyBuilder {
    /// `endpoint` is the URL the request goes to, after `override_subgraph_urls`: two
    /// backends behind one subgraph name never share entries. `operation` is the digest of
    /// the subgraph operation text. `variables` are every
    /// variable the fetch uses, sorted by name: `None` for one the
    /// request left out, so it never matches one set to `null`. `request_headers` are the
    /// subgraph request's headers after propagation. `extensions` are the client's
    /// `extensions` forwarded to the subgraph, since the subgraph may answer by them.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        subgraph_name: &str,
        endpoint: &str,
        schema_hash: &[u8; 32],
        operation: &[u8; 32],
        variables: &[(&str, Option<&[u8]>)],
        request_headers: &HeaderMap,
        key_headers: &[HeaderName],
        extensions: Option<&SubgraphRequestExtensions>,
        scope: Option<ScopeId>,
    ) -> Self {
        let mut base = blake3::Hasher::new();
        part(&mut base, &[KEY_FORMAT_VERSION]);
        part(&mut base, schema_hash);
        part(&mut base, subgraph_name.as_bytes());
        part(&mut base, endpoint.as_bytes());
        part(&mut base, operation);
        part(&mut base, &(variables.len() as u64).to_le_bytes());
        for (name, value) in variables {
            part(&mut base, name.as_bytes());
            match value {
                Some(value) => {
                    part(&mut base, &[1]);
                    part(&mut base, value);
                }
                None => part(&mut base, &[0]),
            }
        }
        part(&mut base, &(key_headers.len() as u64).to_le_bytes());
        for name in key_headers {
            part(&mut base, name.as_str().as_bytes());
            let values = request_headers.get_all(name);
            part(&mut base, &(values.iter().count() as u64).to_le_bytes());
            for value in values {
                part(&mut base, value.as_bytes());
            }
        }
        // fields sorted at every depth, so the map's order never splits entries. None and an
        // empty map are the same request.
        match extensions.filter(|extensions| !extensions.is_empty()) {
            None => part(&mut base, &[0]),
            Some(extensions) => {
                part(&mut base, &[1]);
                let mut fields: Vec<_> = extensions.iter().collect();
                fields.sort_unstable_by_key(|(name, _)| name.as_str());
                part(&mut base, &(fields.len() as u64).to_le_bytes());
                let mut value = Vec::new();
                for (name, field) in fields {
                    part(&mut base, name.as_bytes());
                    value.clear();
                    write_canonical(field, &mut value);
                    part(&mut base, &value);
                }
            }
        }
        Self {
            base: *base.finalize().as_bytes(),
            scope,
        }
    }

    pub fn root(&self, root_type: &str) -> CacheKeyPair {
        self.finish(FetchKind::Root, root_type, None)
    }

    /// `representation` is the projected JSON the router sends. `None` when it has no
    /// `__typename`, which the subgraph needs anyway.
    pub fn entity(&self, representation: &[u8]) -> Option<CacheKeyPair> {
        if let Some(typename) = leading_typename(representation) {
            return Some(self.finish(FetchKind::Entity, typename, Some(representation)));
        }
        let typename = sonic_rs::get_from_slice(representation, &["__typename"]).ok()?;
        let typename = typename.as_str()?;
        Some(self.finish(FetchKind::Entity, typename, Some(representation)))
    }

    fn finish(
        &self,
        kind: FetchKind,
        type_name: &str,
        representation: Option<&[u8]>,
    ) -> CacheKeyPair {
        // `base` keys the hash, so a key costs one compression for anything under ~60
        // bytes. The kind byte is fixed-size and one part follows it, so no length prefix is
        // needed. An entity's type is inside its representation.
        let mut hasher = blake3::Hasher::new_keyed(&self.base);
        hasher.update(&[kind as u8]);
        hasher.update(representation.unwrap_or(type_name.as_bytes()));
        let shared = *hasher.finalize().as_bytes();
        // the scope keys a hash of the shared digest: one compression, not a re-hash
        let scoped = self
            .scope
            .map(|scope| *blake3::keyed_hash(&scope.0, &shared).as_bytes());
        CacheKeyPair {
            kind,
            type_name: Arc::from(type_name),
            shared,
            scoped,
            scope: self.scope,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use http::HeaderValue;

    fn builder(
        variables: &[(&str, Option<&[u8]>)],
        headers: &HeaderMap,
        scope: Option<ScopeId>,
    ) -> KeyBuilder {
        KeyBuilder::new(
            "products",
            "http://products",
            &[7; 32],
            &[1; 32],
            variables,
            headers,
            &[HeaderName::from_static("accept-language")],
            None,
            scope,
        )
    }

    #[test]
    fn every_part_changes_the_key() {
        let headers = HeaderMap::new();
        let base = builder(&[("a", Some(b"1"))], &headers, None).root("Query");
        assert_eq!(
            base.shared,
            builder(&[("a", Some(b"1"))], &headers, None)
                .root("Query")
                .shared
        );
        // a string and a number with the same text
        assert_ne!(
            base.shared,
            builder(&[("a", Some(b"\"1\""))], &headers, None)
                .root("Query")
                .shared
        );
        // left out vs null
        assert_ne!(
            builder(&[("a", None)], &headers, None).root("Query").shared,
            builder(&[("a", Some(b"null"))], &headers, None)
                .root("Query")
                .shared
        );
        let mut language = HeaderMap::new();
        language.insert("accept-language", HeaderValue::from_static("pl"));
        assert_ne!(
            base.shared,
            builder(&[("a", Some(b"1"))], &language, None)
                .root("Query")
                .shared
        );
        assert!(base.scoped.is_none());

        // another backend behind the same subgraph name, like a per-tenant URL override
        let other_endpoint = KeyBuilder::new(
            "products",
            "http://products-tenant-b",
            &[7; 32],
            &[1; 32],
            &[("a", Some(b"1"))],
            &headers,
            &[HeaderName::from_static("accept-language")],
            None,
            None,
        );
        assert_ne!(base.shared, other_endpoint.root("Query").shared);
    }

    #[test]
    fn forwarded_extensions_change_the_key_whatever_their_order() {
        let key = |extensions: Option<&SubgraphRequestExtensions>| {
            KeyBuilder::new(
                "products",
                "http://products",
                &[7; 32],
                &[1; 32],
                &[],
                &HeaderMap::new(),
                &[],
                extensions,
                None,
            )
            .root("Query")
            .shared
        };
        let json = |text: &str| -> SubgraphRequestExtensions { sonic_rs::from_str(text).unwrap() };
        let none = key(None);
        assert_eq!(none, key(Some(&json("{}"))));
        let a = key(Some(&json(r#"{"locale":"pl","flags":{"x":1,"y":2}}"#)));
        assert_ne!(none, a);
        assert_eq!(
            a,
            key(Some(&json(r#"{"flags":{"y":2,"x":1},"locale":"pl"}"#)))
        );
        assert_ne!(
            a,
            key(Some(&json(r#"{"locale":"en","flags":{"x":1,"y":2}}"#)))
        );
    }

    #[test]
    fn typename_is_read_without_a_parse_when_first() {
        assert_eq!(
            leading_typename(br#"{"__typename":"Product","upc":"1"}"#),
            Some("Product")
        );
        assert_eq!(
            leading_typename(br#"{"upc":"1","__typename":"Product"}"#),
            None
        );
        assert_eq!(leading_typename(br#"{"__typename":"Pro\"duct"}"#), None);
        let headers = HeaderMap::new();
        let later = builder(&[], &headers, None)
            .entity(br#"{"upc":"1","__typename":"Product"}"#)
            .unwrap();
        assert_eq!(&*later.type_name, "Product");
    }

    #[test]
    fn scoped_twin_differs_per_id_and_from_shared() {
        let headers = HeaderMap::new();
        let a = builder(&[], &headers, ScopeId::new("a"))
            .entity(br#"{"__typename":"Product","upc":"1"}"#)
            .unwrap();
        let b = builder(&[], &headers, ScopeId::new("b"))
            .entity(br#"{"__typename":"Product","upc":"1"}"#)
            .unwrap();
        assert_eq!(&*a.type_name, "Product");
        assert_eq!(a.shared, b.shared);
        assert_ne!(a.scoped, b.scoped);
        assert_ne!(Some(a.shared), a.scoped);
        assert!(builder(&[], &headers, None)
            .entity(br#"{"upc":"1"}"#)
            .is_none());
    }

    #[test]
    fn empty_scope_is_no_scope_and_raw_bytes_never_collide() {
        assert_eq!(ScopeId::new(""), None);
        // both turn into U+FFFD under a lossy UTF-8 conversion
        assert_ne!(ScopeId::new([0xff]), ScopeId::new([0xfe]));
    }
}
