use std::sync::Arc;

use http::{HeaderMap, HeaderName};
use sonic_rs::JsonValueTrait;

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
    /// The last entity's type: a fetch's entities are mostly one type, so they share it.
    last_type: Option<Arc<str>>,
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

/// Each header's name, then how many values it has, then each value, so a header that's
/// missing never hashes like one that's empty.
fn headers_part(hasher: &mut blake3::Hasher, names: &[HeaderName], headers: &HeaderMap) {
    part(hasher, &(names.len() as u64).to_le_bytes());
    for name in names {
        part(hasher, name.as_str().as_bytes());
        let values = headers.get_all(name);
        part(hasher, &(values.iter().count() as u64).to_le_bytes());
        for value in values {
            part(hasher, value.as_bytes());
        }
    }
}

/// The request headers a response varies on, from its `Vary`: lowercased, sorted, each once.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VaryNames(Vec<HeaderName>);

impl VaryNames {
    pub fn new(names: impl IntoIterator<Item = HeaderName>) -> Self {
        let mut names: Vec<HeaderName> = names.into_iter().collect();
        names.sort_unstable_by(|a, b| a.as_str().cmp(b.as_str()));
        names.dedup();
        Self(names)
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn iter(&self) -> impl Iterator<Item = &HeaderName> {
        self.0.iter()
    }

    pub fn as_slice(&self) -> &[HeaderName] {
        &self.0
    }
}

/// Where a response that varies on `names` is stored: `digest`, the entry's shared or scoped
/// digest, keys a hash of each name and its values in the subgraph request's headers after
/// propagation. The key's own digest holds the record of the names.
pub fn variant_digest(digest: &[u8; 32], names: &VaryNames, headers: &HeaderMap) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new_keyed(digest);
    headers_part(&mut hasher, names.as_slice(), headers);
    *hasher.finalize().as_bytes()
}

/// What a fetch's cache keys are made of.
pub struct KeyParts<'a> {
    pub subgraph_name: &'a str,
    /// The URL the request goes to, after `override_subgraph_urls`: two backends behind one
    /// subgraph name never share entries.
    pub endpoint: &'a str,
    pub schema_hash: &'a [u8; 32],
    /// The digest of the subgraph operation text.
    pub operation: &'a [u8; 32],
    /// Every variable the fetch uses, sorted by name: `None` for one the request left out, so
    /// it never matches one set to `null`.
    pub variables: &'a [(&'a str, Option<&'a [u8]>)],
    /// The subgraph request's headers after propagation.
    pub request_headers: &'a HeaderMap,
    pub key_headers: &'a [HeaderName],
    pub scope: Option<ScopeId>,
}

impl KeyBuilder {
    pub fn new(parts: KeyParts<'_>) -> Self {
        let KeyParts {
            subgraph_name,
            endpoint,
            schema_hash,
            operation,
            variables,
            request_headers,
            key_headers,
            scope,
        } = parts;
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
        headers_part(&mut base, key_headers, request_headers);
        Self {
            base: *base.finalize().as_bytes(),
            scope,
            last_type: None,
        }
    }

    pub fn root(&self, root_type: &str) -> CacheKeyPair {
        self.finish(FetchKind::Root, root_type.into(), None)
    }

    /// `representation` is the projected JSON the router sends. `None` when it has no
    /// `__typename`, which the subgraph needs anyway.
    pub fn entity(&mut self, representation: &[u8]) -> Option<CacheKeyPair> {
        let parsed;
        let typename = match leading_typename(representation) {
            Some(typename) => typename,
            None => {
                parsed = sonic_rs::get_from_slice(representation, &["__typename"]).ok()?;
                parsed.as_str()?
            }
        };
        let type_name = match &self.last_type {
            Some(last) if **last == *typename => Arc::clone(last),
            _ => Arc::clone(self.last_type.insert(typename.into())),
        };
        Some(self.finish(FetchKind::Entity, type_name, Some(representation)))
    }

    fn finish(
        &self,
        kind: FetchKind,
        type_name: Arc<str>,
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
            type_name,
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
        KeyBuilder::new(KeyParts {
            subgraph_name: "products",
            endpoint: "http://products",
            schema_hash: &[7; 32],
            operation: &[1; 32],
            variables,
            request_headers: headers,
            key_headers: &[HeaderName::from_static("accept-language")],
            scope,
        })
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
        let other_endpoint = KeyBuilder::new(KeyParts {
            subgraph_name: "products",
            endpoint: "http://products-tenant-b",
            schema_hash: &[7; 32],
            operation: &[1; 32],
            variables: &[("a", Some(b"1"))],
            request_headers: &headers,
            key_headers: &[HeaderName::from_static("accept-language")],
            scope: None,
        });
        assert_ne!(base.shared, other_endpoint.root("Query").shared);
    }

    #[test]
    fn variants_differ_per_value_and_not_per_name_order() {
        let names = |names: &[&'static str]| {
            VaryNames::new(names.iter().map(|name| HeaderName::from_static(name)))
        };
        let headers = |pairs: &[(&'static str, &'static str)]| {
            let mut map = HeaderMap::new();
            for (name, value) in pairs {
                map.append(*name, HeaderValue::from_static(value));
            }
            map
        };
        let tenant = names(&["x-tenant"]);
        let a = headers(&[("x-tenant", "a")]);
        let digest = [3; 32];
        let variant = variant_digest(&digest, &tenant, &a);
        assert_ne!(variant, digest);
        assert_ne!(
            variant,
            variant_digest(&digest, &tenant, &headers(&[("x-tenant", "b")]))
        );
        // another key's variant for the same value
        assert_ne!(variant, variant_digest(&[4; 32], &tenant, &a));
        // a missing header isn't an empty one
        assert_ne!(
            variant_digest(&digest, &tenant, &HeaderMap::new()),
            variant_digest(&digest, &tenant, &headers(&[("x-tenant", "")]))
        );
        // headers outside the names don't count
        assert_eq!(
            variant,
            variant_digest(
                &digest,
                &tenant,
                &headers(&[("x-tenant", "a"), ("x-other", "1")])
            )
        );
        // names are sorted and kept once
        let both = names(&["x-tenant", "x-region", "x-tenant"]);
        assert_eq!(both, names(&["x-region", "x-tenant"]));
        let pairs = headers(&[("x-tenant", "a"), ("x-region", "eu")]);
        assert_eq!(
            variant_digest(&digest, &both, &pairs),
            variant_digest(&digest, &names(&["x-region", "x-tenant"]), &pairs)
        );
        assert_ne!(variant_digest(&digest, &both, &pairs), variant);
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
        // an empty id is no scope
        assert_eq!(ScopeId::new(""), None);
        // raw bytes never collide, both turn into U+FFFD under a lossy UTF-8 conversion
        assert_ne!(ScopeId::new([0xff]), ScopeId::new([0xfe]));
    }
}
