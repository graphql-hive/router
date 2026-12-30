//! `extensions.responseCache`: for each root fetch and entity a request looked up, whether it was
//! cached, for how long, for whom, and which hint, header or setting decided.
//!
//! Every lookup adds a row, and so does a fetch that never goes through the cache. What happens next
//! only updates it, so a fetch that fails, or isn't sent, still has one.

use std::sync::{Mutex, PoisonError};

use graphql_tools::parser::query;
use http::HeaderName;
use ntex::http::HeaderMap as NtexHeaderMap;
use serde::Serialize;

use crate::{
    response_cache::decision::StoreDecision,
    telemetry::metrics::catalog::values::ResponseCacheWrite,
};

use super::{
    key::{CacheKeyPair, FetchKind, VaryNames},
    lifetimes::{FetchHints, Hint, Reasons, Scope},
    no_lifetime,
    operation::{Fragments, Operation, Selected, Set},
    store::{now_millis, CachedEntry},
};

/// Asks for the report, when `allow_explain` is on.
pub static EXPLAIN_HEADER: HeaderName = HeaderName::from_static("hive-explain-response-cache");
pub const EXTENSION: &str = "responseCache";

pub fn requested(headers: &NtexHeaderMap) -> bool {
    headers
        .get(EXPLAIN_HEADER.as_str())
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.trim() == "true")
}

/// What the response says about one root fetch, or the entities of one type in an entity fetch that
/// went the same way.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
struct Entry {
    subgraph: String,
    /// `root` or `entity`.
    kind: &'static str,
    /// Not known for entities of a subgraph the cache is off for.
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    type_name: Option<String>,
    /// The root fields, or the fields of the entity, the fetch selects.
    fields: Vec<String>,
    /// How many entities this is about. Not on a root fetch.
    #[serde(skip_serializing_if = "Option::is_none")]
    entities: Option<usize>,
    /// `hit`, `miss` or `skipped`.
    cache_read: &'static str,
    /// `stored` when it was sent to the store, or why it wasn't. Not on a hit.
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_write: Option<&'static str>,
    /// Seconds it's kept for, what's left on a hit. Only when it's in the cache.
    #[serde(skip_serializing_if = "Option::is_none")]
    ttl: Option<u64>,
    /// Whether it belongs to one user. Not without a response.
    #[serde(skip_serializing_if = "Option::is_none")]
    private: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    key: Option<Key>,
    /// The request headers the response varied on, from the subgraph's `Vary`. Its entry is
    /// under a variant of the key for those outside `key_headers`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    vary: Vec<String>,
    /// What decided the properties of the same names.
    #[serde(skip_serializing_if = "Why::is_empty")]
    reasons: Why,
}

/// What an entry's key depends on, besides the subgraph, its schema, the operation and an entity's
/// own keys. Names only, a value can be a secret.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
struct Key {
    variables: Vec<String>,
    headers: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
struct Why {
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_read: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_write: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ttl: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    private: Option<String>,
}

impl Why {
    fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

const HIT: &str = "hit";
const MISS: &str = "miss";
const SKIPPED: &str = "skipped";

struct Row {
    shared: [u8; 32],
    scoped: Option<[u8; 32]>,
    /// Sent to the subgraph, no response yet.
    pending: bool,
    /// A response that can be stored, and hasn't been yet.
    unwritten: bool,
    entry: Entry,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Report {
    /// The `Cache-Control` the client gets without explaining. The explained response is
    /// `no-store`.
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_control: Option<String>,
    /// Why `cache_control` was made `private` for shared caches.
    #[serde(skip_serializing_if = "Option::is_none")]
    private: Option<String>,
    fetches: Vec<Entry>,
}

/// How the lookup of one entry went.
pub enum Read<'c> {
    Hit(&'c CachedEntry),
    Miss,
    /// The client sent `no-cache`.
    Skipped,
    /// It was cached, but an alias of the same batch that sends the same entities missed it.
    MissedByAnotherAlias,
    /// It was cached, but no response could be made from it.
    Unreadable,
}

/// The fetch the entries of a lookup are for.
pub struct LookedUp<'f> {
    pub subgraph_name: &'f str,
    pub operation: &'f str,
    /// The `_entities` field, see [`FetchHints::entity`].
    pub alias: &'f str,
    pub hints: Option<&'f FetchHints>,
    pub key_headers: &'f [HeaderName],
}

/// Why a fetch never goes through the cache.
#[derive(Clone, Copy)]
pub enum Uncached {
    /// `enabled: false` for the subgraph.
    Disabled,
    /// A root fetch that runs for an object inside the response.
    NestedRootFetch,
}

/// One request's rows, in lookup order.
#[derive(Default)]
pub struct Explanation {
    rows: Mutex<Vec<Row>>,
    /// Why the response was made private for shared caches.
    private: Mutex<Option<String>>,
}

impl Explanation {
    fn rows(&self) -> std::sync::MutexGuard<'_, Vec<Row>> {
        self.rows.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The response varied on `headers`, which `cdn.vary` doesn't list, so it was made
    /// private.
    pub fn made_private(&self, headers: &[&str]) {
        let headers: Vec<String> = headers
            .iter()
            .map(|header| match *header {
                "*" => "anything (`Vary: *`)".to_string(),
                header => format!("`{header}`"),
            })
            .collect();
        *self.private.lock().unwrap_or_else(PoisonError::into_inner) = Some(format!(
            "it varies on {}, which `cdn.vary` doesn't list, so a shared cache would answer every value with this response",
            headers.join(", ")
        ));
    }

    pub fn uncached(
        &self,
        subgraph_name: &str,
        kind: FetchKind,
        operation: &str,
        alias: &str,
        entities: usize,
        why: Uncached,
    ) {
        let (cache_write, reason) = match why {
            Uncached::Disabled => ("disabled", "the cache is off for this subgraph"),
            Uncached::NestedRootFetch => (
                "nested_root_fetch",
                "root fields fetched for an object inside the response aren't cached",
            ),
        };
        self.rows().push(Row {
            shared: [0; 32],
            scoped: None,
            pending: false,
            unwritten: false,
            entry: Entry {
                subgraph: subgraph_name.to_string(),
                kind: kind.as_str(),
                fields: selected_fields(operation, kind, alias, None),
                entities: (kind == FetchKind::Entity).then_some(entities),
                cache_read: SKIPPED,
                cache_write: Some(cache_write),
                reasons: Why {
                    cache_write: Some(reason.into()),
                    ..Default::default()
                },
                ..Default::default()
            },
        });
    }

    /// `variables` are the names in each entry's key.
    pub fn looked_up<'k>(
        &self,
        fetch: &LookedUp<'_>,
        entries: impl Iterator<Item = (&'k CacheKeyPair, Read<'k>)>,
        variables: &[&str],
    ) {
        let now = now_millis();
        let key = Key {
            variables: variables.iter().map(|name| name.to_string()).collect(),
            headers: fetch
                .key_headers
                .iter()
                .map(|name| name.to_string())
                .collect(),
        };
        // parsed once per type, not per entity
        let mut fields: Vec<(&str, Vec<String>)> = Vec::new();
        let mut rows = Vec::new();
        for (pair, read) in entries {
            let type_name = &*pair.type_name;
            let known = fields.iter().position(|(name, _)| *name == type_name);
            let index = known.unwrap_or_else(|| {
                let selected =
                    selected_fields(fetch.operation, pair.kind, fetch.alias, Some(type_name));
                fields.push((type_name, selected));
                fields.len() - 1
            });
            let mut entry = Entry {
                subgraph: fetch.subgraph_name.to_string(),
                kind: pair.kind.as_str(),
                type_name: Some(type_name.to_string()),
                fields: fields[index].1.clone(),
                entities: (pair.kind == FetchKind::Entity).then_some(1),
                key: Some(key.clone()),
                ..Default::default()
            };
            let pending = !matches!(read, Read::Hit(_));
            match read {
                Read::Hit(cached) => explain_hit(&mut entry, cached, fetch, pair, now),
                Read::Miss => entry.cache_read = MISS,
                Read::Skipped => {
                    entry.cache_read = SKIPPED;
                    entry.reasons.cache_read = Some("the client sent `no-cache`".into());
                }
                Read::MissedByAnotherAlias => {
                    entry.cache_read = MISS;
                    entry.reasons.cache_read = Some(
                        "it was cached, but another part of the same batch needed this entity from the subgraph".into(),
                    );
                }
                Read::Unreadable => {
                    entry.cache_read = MISS;
                    entry.reasons.cache_read =
                        Some("it was cached, but the entry couldn't be used".into());
                }
            }
            if pending {
                entry.cache_write = Some("no_response");
                entry.reasons.cache_write =
                    Some("the subgraph wasn't asked, or gave no response".into());
            }
            rows.push(Row {
                shared: pair.shared,
                scoped: pair.scoped,
                pending,
                unwritten: false,
                entry,
            });
        }
        self.rows().append(&mut rows);
    }

    /// A response for `keys` arrived, with this decision. Says why they won't be stored, or how
    /// they would be: [`Self::written`] tells which were.
    pub fn responded<'k>(
        &self,
        keys: impl Iterator<Item = (&'k str, &'k CacheKeyPair)>,
        decision: &StoreDecision,
        fetch: Option<&FetchHints>,
        writes: bool,
    ) {
        let mut rows = self.rows();
        for (alias, pair) in keys {
            // the same entity can be in two fetches at once, each response settles one row
            let Some(row) = rows
                .iter_mut()
                .find(|row| row.pending && row.shared == pair.shared)
            else {
                continue;
            };
            row.pending = false;
            row.entry.vary = names(&decision.vary);
            if decision.vary_any {
                row.entry.vary.push("*".into());
            }
            let (hint, reasons) = match fetch {
                Some(fetch) => fetch.explained(alias, pair),
                None => (Hint::default(), None),
            };
            let private = decision.private_with(hint.scope);
            let lifetime = decision
                .store
                .as_ref()
                .and_then(|store| Some((store, store.lifetime(hint.max_age)?)));
            let why = &mut row.entry.reasons;
            if let Some((store, lifetime)) = &lifetime {
                let from_hint = hint.max_age.is_some_and(|max_age| {
                    store.header_ttl.is_none_or(|ttl| {
                        u64::from(max_age.saturating_sub(store.age)) < ttl.as_secs()
                    })
                });
                row.entry.ttl = Some(lifetime.ttl.as_secs());
                why.ttl = Some(why_ttl(reasons.filter(|_| from_hint), store.from_fallback));
            }
            let not_stored = match (&decision.store, decision.refused) {
                _ if !writes => ResponseCacheWrite::Bypass,
                (Some(store), _) if lifetime.is_none() => no_lifetime(store, hint.max_age),
                (Some(_), _) if private && pair.scoped.is_none() => {
                    ResponseCacheWrite::PrivateWithoutScope
                }
                (Some(_), _) => {
                    row.unwritten = true;
                    // unless it's written
                    ResponseCacheWrite::Errors
                }
                (None, refused) => refused.unwrap_or(ResponseCacheWrite::NoLifetime),
            };
            why.cache_write = Some(match reasons {
                Some(reasons)
                    if not_stored == ResponseCacheWrite::NoLifetime && hint.max_age == Some(0) =>
                {
                    reasons.max_age.to_string()
                }
                _ => why_not(not_stored).into(),
            });
            why.private = private.then(|| why_private(decision, hint.scope, reasons));
            row.entry.cache_write = Some(name_of(not_stored));
            row.entry.private = Some(private);
        }
    }

    /// The entry under `digest`, a shared or scoped key, was sent to the store, or `Err` why not.
    pub fn written(&self, digest: &[u8; 32], result: Result<(), ResponseCacheWrite>) {
        for row in self.rows().iter_mut().filter(|row| {
            row.unwritten && (row.shared == *digest || row.scoped.as_ref() == Some(digest))
        }) {
            row.unwritten = false;
            row.entry.cache_write =
                Some(name_of(result.err().unwrap_or(ResponseCacheWrite::Stored)));
            row.entry.reasons.cache_write = result.err().map(|reason| why_not(reason).into());
        }
    }

    /// The report. Entities that only differ in what's left of their lifetime are one item, with
    /// the shortest.
    pub fn report(&self, cache_control: Option<String>) -> Option<sonic_rs::Value> {
        let mut fetches: Vec<Entry> = Vec::new();
        for Row { mut entry, .. } in self.rows().drain(..) {
            let stored = name_of(ResponseCacheWrite::Stored);
            if entry.cache_write.is_some_and(|write| write != stored) {
                entry.ttl = None;
                entry.reasons.ttl = None;
            }
            let same = entry.entities.and_then(|_| {
                fetches.iter_mut().find(|known| {
                    let (entities, ttl) = (known.entities, known.ttl);
                    entities.is_some()
                        && **known
                            == Entry {
                                entities,
                                ttl,
                                ..entry.clone()
                            }
                })
            });
            match same {
                Some(known) => {
                    known.entities = known.entities.zip(entry.entities).map(|(a, b)| a + b);
                    known.ttl = known.ttl.min(entry.ttl);
                }
                None => fetches.push(entry),
            }
        }
        let private = self
            .private
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        sonic_rs::to_value(&Report {
            cache_control,
            private,
            fetches,
        })
        .ok()
    }
}

/// A hit doesn't keep what decided. The hints are the same, the schema is part of its key, so what
/// they say is compared with what it was stored with.
fn explain_hit(
    entry: &mut Entry,
    cached: &CachedEntry,
    fetch: &LookedUp<'_>,
    pair: &CacheKeyPair,
    now: u64,
) {
    let meta = &cached.meta;
    let (hint, reasons) = match fetch.hints {
        Some(hints) => hints.explained(fetch.alias, pair),
        None => (Hint::default(), None),
    };
    let lived = meta.expires_at.saturating_sub(meta.stored_at) / 1000;
    let from_hint = hint
        .max_age
        .is_some_and(|max_age| u64::from(max_age.saturating_sub(meta.age)) == lived);
    entry.cache_read = HIT;
    entry.vary = names(&meta.vary);
    entry.ttl = Some(meta.expires_at.saturating_sub(now) / 1000);
    entry.reasons.ttl = Some(why_ttl(reasons.filter(|_| from_hint), meta.from_fallback));
    entry.private = Some(meta.private);
    entry.reasons.private = meta.private.then(|| match reasons {
        Some(reasons) if hint.scope == Scope::Private => reasons.scope.to_string(),
        _ => "it was private when it was stored, because of its `Cache-Control` or the request's credentials".into(),
    });
}

fn names(vary: &VaryNames) -> Vec<String> {
    vary.iter().map(ToString::to_string).collect()
}

/// `hint` is set when a hint decides.
fn why_ttl(hint: Option<&Reasons>, from_fallback: bool) -> String {
    match hint {
        Some(hint) => hint.max_age.to_string(),
        None if from_fallback => "`fallback_ttl`".into(),
        None => "the lifetime in the subgraph's `Cache-Control`".into(),
    }
}

/// The metrics' name, but for the client's `no-store`: a `bypass` there.
fn name_of(write: ResponseCacheWrite) -> &'static str {
    match write {
        ResponseCacheWrite::Bypass => SKIPPED,
        write => write.as_str(),
    }
}

/// The root fields of an operation, or the fields its `_entities` field `alias` selects for
/// `type_name`, or for any type without one. No `__typename`.
fn selected_fields(
    operation: &str,
    kind: FetchKind,
    alias: &str,
    type_name: Option<&str>,
) -> Vec<String> {
    let mut names = Vec::new();
    let Ok(document) = query::parse_query::<&str>(operation) else {
        return names;
    };
    let Operation {
        root: Some(root),
        fragments,
    } = Operation::of(&document)
    else {
        return names;
    };
    if kind == FetchKind::Root {
        add_fields(root, &fragments, None, 0, &mut names);
        return names;
    }
    for selected in fragments.selections(root) {
        match selected {
            Selected::Field(field) if field.alias.unwrap_or(field.name) == alias => {
                add_fields(&field.selection_set, &fragments, type_name, 0, &mut names);
                if names.is_empty() {
                    // selected through an interface
                    add_fields(&field.selection_set, &fragments, None, 0, &mut names);
                }
            }
            _ => {}
        }
    }
    names
}

/// Adds the names of the fields in `set`, through its fragments, only those on `type_name` when
/// it's set.
fn add_fields<'d>(
    set: &'d Set<'d>,
    fragments: &Fragments<'d>,
    type_name: Option<&str>,
    depth: usize,
    names: &mut Vec<String>,
) {
    // fragments of a valid operation don't nest this deep, or in a cycle
    if depth > 32 {
        return;
    }
    for selected in fragments.selections(set) {
        match selected {
            Selected::Field(field) => {
                if field.name != "__typename" && !names.iter().any(|name| name == field.name) {
                    names.push(field.name.to_string());
                }
            }
            Selected::Inline { condition, set } => {
                if type_name.is_none() || condition.is_none() || condition == type_name {
                    add_fields(set, fragments, type_name, depth + 1, names);
                }
            }
            Selected::Spread { condition, set, .. } => {
                if type_name.is_none_or(|type_name| type_name == condition) {
                    add_fields(set, fragments, type_name, depth + 1, names);
                }
            }
            Selected::Unknown(_) => {}
        }
    }
}

fn why_private(decision: &StoreDecision, scope: Scope, reasons: Option<&Reasons>) -> String {
    match reasons {
        _ if decision.header_private => "the subgraph's `Cache-Control` says `private`".into(),
        Some(reasons) if scope == Scope::Private => reasons.scope.to_string(),
        Some(reasons) => format!(
            "the request has credentials, and {}, so it can't be shared",
            reasons.scope
        ),
        None => "the request has credentials, and nothing says the response can be shared".into(),
    }
}

fn why_not(reason: ResponseCacheWrite) -> &'static str {
    match reason {
        ResponseCacheWrite::Stored => "stored",
        ResponseCacheWrite::Failed => "the store failed",
        ResponseCacheWrite::TooLarge => "it's over `max_entry_size`",
        ResponseCacheWrite::TooOld => "the request ran too long",
        ResponseCacheWrite::UnmatchedTags => "a `@cacheTag` couldn't be built",
        ResponseCacheWrite::Bypass => "the client sent `no-store`",
        ResponseCacheWrite::NoLifetime => {
            "nothing gives it a lifetime: no `max-age` or `s-maxage` in the subgraph's `Cache-Control`, no `maxAge` hint, and no `fallback_ttl` that applies"
        }
        ResponseCacheWrite::NoStore => {
            "the subgraph's `Cache-Control` says `no-store` or `no-cache`, or can't be read"
        }
        ResponseCacheWrite::SetCookie => "the response sets a cookie",
        ResponseCacheWrite::ErrorStatus => "the subgraph's response isn't a 2xx",
        ResponseCacheWrite::Errors => {
            "the response has errors that could be about it, or no data for it"
        }
        ResponseCacheWrite::Expired => "the response's `Age` used up its lifetime",
        ResponseCacheWrite::Vary => {
            "the response's `Vary` is `*`, names over 16 headers, or names one outside `key_headers` while a plugin can change the request's headers"
        }
        ResponseCacheWrite::PrivateWithoutScope => {
            "it's private, and the request has no `scope` id to keep it under"
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BATCH: &str = "query($r:[_Any!]!){_e0:_entities(representations:$r){...P} _e1:_entities(representations:$r){...on Product{price}}} fragment P on Product{__typename title}";

    fn look_up(explanation: &Explanation, alias: &str, reads: Vec<Read<'_>>) {
        let pair = CacheKeyPair {
            kind: FetchKind::Entity,
            type_name: "Product".into(),
            shared: [0; 32],
            scoped: None,
            scope: None,
        };
        explanation.looked_up(
            &LookedUp {
                subgraph_name: "products",
                operation: BATCH,
                alias,
                hints: None,
                key_headers: &[],
            },
            reads.into_iter().map(|read| (&pair, read)),
            &["currency"],
        );
    }

    #[test]
    fn entities_are_grouped_by_alias_and_why_they_missed() {
        let explanation = Explanation::default();
        look_up(
            &explanation,
            "_e0",
            vec![Read::Miss, Read::MissedByAnotherAlias, Read::Miss],
        );
        look_up(&explanation, "_e1", vec![Read::Skipped]);
        let report = sonic_rs::to_string(&explanation.report(None).unwrap()).unwrap();
        let report: serde_json::Value = serde_json::from_str(&report).unwrap();
        let summary: Vec<_> = report["fetches"]
            .as_array()
            .unwrap()
            .iter()
            .map(|fetch| {
                assert_eq!(fetch["cacheWrite"], "no_response");
                assert_eq!(fetch["key"]["variables"][0], "currency");
                (
                    fetch["fields"][0].as_str().unwrap(),
                    fetch["entities"].as_u64().unwrap(),
                    fetch["cacheRead"].as_str().unwrap(),
                    fetch["reasons"]["cacheRead"].as_str(),
                )
            })
            .collect();
        let missed_by_another = "it was cached, but another part of the same batch needed this entity from the subgraph";
        assert_eq!(
            summary,
            [
                ("title", 2, "miss", None),
                ("title", 1, "miss", Some(missed_by_another)),
                ("price", 1, "skipped", Some("the client sent `no-cache`")),
            ]
        );
    }
}
