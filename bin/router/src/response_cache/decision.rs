//! Whether to store a subgraph response, and for how long, from its headers and the
//! `@cacheControl` hints of what the fetch selected. Also the `Cache-Control` a hit sends.

use std::time::Duration;

use http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use tracing::debug;

use crate::executor::headers::cache_control::{
    merge_into, parse_response_header, poison, to_header_value, CacheControl,
};
use crate::response_cache::key::VaryNames;
use crate::response_cache::lifetimes::{HintSummary, Scope};
use crate::telemetry::logging::targets;
use crate::telemetry::metrics::catalog::values::ResponseCacheWrite;

/// What to do with a subgraph response, from its headers (see the response cache docs).
#[derive(Debug, Default)]
pub struct StoreDecision {
    /// `None` means don't store.
    pub store: Option<Storable>,
    /// The fetch belongs to one user. The client header gets `private`, whether or not the
    /// response is stored, and it's only stored under a scoped key.
    pub private: bool,
    /// The header says `private`.
    pub header_private: bool,
    /// The request had credentials and the header doesn't allow sharing the response, so only
    /// `@cacheControl(scope: PUBLIC)` can.
    pub credentials_private: bool,
    /// What the client header merge gets in place of the subgraph's `Cache-Control`. `None`
    /// keeps the subgraph's.
    pub client_header: Option<HeaderValue>,
    /// Why `store` is `None`.
    pub refused: Option<ResponseCacheWrite>,
    /// The request headers the response varies on, from its `Vary`, `key_headers` included.
    /// Without `accept-encoding`: bodies are kept decoded.
    pub vary: VaryNames,
    /// `Vary` is `*` or can't be read: the response can depend on anything.
    pub vary_any: bool,
    /// The names of `vary` outside `key_headers`. The response is stored under a variant of
    /// its key for their values, see [`crate::response_cache::key::variant_digest`]. Empty
    /// when the key already covers `vary`, it's then stored as any other.
    pub variant: VaryNames,
}

impl StoreDecision {
    /// Whether an entry with this hint belongs to one user.
    pub fn private_with(&self, scope: Scope) -> bool {
        self.header_private
            || scope == Scope::Private
            || (self.credentials_private && scope != Scope::Public)
    }
}

/// A response the header lets be stored. How long comes from [`Storable::lifetime`].
#[derive(Debug)]
pub struct Storable {
    /// The header's lifetime net of `Age`, or `fallback_ttl`. `None` when only
    /// `@cacheControl` gives one.
    pub header_ttl: Option<Duration>,
    /// The lifetime came from `fallback_ttl`.
    pub from_fallback: bool,
    /// The parsed header, kept for the entry.
    pub cache_control: CacheControl,
    /// The `Age` the response arrived with, in seconds.
    pub age: u32,
}

/// How long one entry is kept, and the header its hits send.
#[derive(Debug)]
pub struct Lifetime {
    pub ttl: Duration,
    /// The header's durations are left out, hits send `max-age` set to what's left.
    pub from_fallback: bool,
    pub cache_control: CacheControl,
    pub age: u32,
}

impl Storable {
    /// The header's lifetime lowered by a `@cacheControl` `max_age`, net of `Age` like the
    /// header's. `None` when neither gives one, or it's zero.
    pub fn lifetime(&self, max_age: Option<u32>) -> Option<Lifetime> {
        let directive =
            max_age.map(|seconds| Duration::from_secs(seconds.saturating_sub(self.age).into()));
        let (ttl, from_directive) = match (self.header_ttl, directive) {
            (Some(header), Some(directive)) if directive < header => (directive, true),
            (Some(header), _) => (header, false),
            (None, Some(directive)) => (directive, true),
            (None, None) => return None,
        };
        if ttl.is_zero() {
            return None;
        }
        let mut cache_control = self.cache_control;
        // the header's durations can say longer than the hint, for browsers, CDNs or both. Each
        // is only ever lowered: a CDN's lifetime isn't one the header gives browsers
        cap_durations(&mut cache_control, max_age);
        let has_duration = cache_control.max_age.is_some() || cache_control.s_maxage.is_some();
        Some(Lifetime {
            ttl,
            from_fallback: self.from_fallback || (from_directive && !has_duration),
            cache_control,
            age: self.age,
        })
    }

    /// The fetch's lifetime as the client is told it. With hints and no header lifetime, only
    /// when every entry has a `max_age`.
    fn client_lifetime(&self, hints: Option<HintSummary>) -> Option<Lifetime> {
        match hints {
            None => self.lifetime(None),
            Some(hints) if self.header_ttl.is_some() || hints.complete => {
                self.lifetime(hints.hint.max_age)
            }
            Some(_) => None,
        }
    }
}

/// Lowers `max-age` and `s-maxage` to a `@cacheControl` `max_age`. An `s-maxage` that ends up
/// the same as `max-age` is left out when `public` already lets shared caches keep it.
fn cap_durations(cache_control: &mut CacheControl, max_age: Option<u32>) {
    let Some(cap) = max_age else { return };
    let capped = |duration: Option<u32>| duration.map(|seconds| seconds.min(cap));
    let (max_age, s_maxage) = (
        capped(cache_control.max_age),
        capped(cache_control.s_maxage),
    );
    if s_maxage != cache_control.s_maxage && s_maxage == max_age && cache_control.is_public {
        cache_control.s_maxage = None;
    } else {
        cache_control.s_maxage = s_maxage;
    }
    cache_control.max_age = max_age;
}

pub struct StoreInput<'a> {
    pub status: Option<StatusCode>,
    pub response_headers: Option<&'a HeaderMap>,
    /// The subgraph request carried credentials (`Authorization`, `Proxy-Authorization`, `Cookie`), or forwarded JWT claims.
    pub had_credentials: bool,
    pub fallback_ttl: Option<Duration>,
    /// Lowercased.
    pub key_headers: &'a [HeaderName],
    /// The fetch's `@cacheControl` hints, `None` when the directive isn't read.
    pub hints: Option<HintSummary>,
    /// A plugin can change the subgraph request's headers after the key is built from them.
    pub plugins_change_headers: bool,
}

/// A response whose `Vary` names more headers than this isn't stored.
pub const MAX_VARY_NAMES: usize = 16;

/// Applies the store rules in order, then the `Age` and zero-lifetime checks, then `Vary`.
/// Also sets the header the client merge gets for this fetch.
pub fn decide(input: &StoreInput) -> StoreDecision {
    let cc = input.response_headers.and_then(parse_response_header);
    let vary = input
        .response_headers
        .map_or(Some(VaryNames::default()), vary_names);
    let mut decision = decide_store(input, cc);
    if decision.store.is_some() {
        match variant(input, vary.as_ref()) {
            Some(variant) => decision.variant = variant,
            None => {
                decision.store = None;
                decision.refused = Some(ResponseCacheWrite::Vary);
            }
        }
    }
    decision.vary_any = vary.is_none();
    decision.vary = vary.unwrap_or_default();
    let client = decision
        .store
        .as_ref()
        .and_then(|store| store.client_lifetime(input.hints));
    let max_age = input.hints.and_then(|hints| hints.hint.max_age);
    let lowered = |lifetime: &Lifetime| {
        decision
            .store
            .as_ref()
            .is_some_and(|store| store.cache_control != lifetime.cache_control)
    };
    decision.client_header = match &client {
        // the miss says the same as the hits after it: lifetimes net of the `Age` the
        // response arrived with and lowered by the hints, and a lifetime not from the header
        // as `max-age`
        Some(lifetime) if lifetime.from_fallback || lifetime.age > 0 || lowered(lifetime) => {
            Some(header_value(&aged(
                &lifetime.cache_control,
                lifetime.age,
                u32::try_from(lifetime.ttl.as_secs()).unwrap_or(u32::MAX),
                lifetime.from_fallback,
                decision.private,
            )))
        }
        // not stored, but the client still can't keep it longer than the hints say, or than
        // what's left of it
        None => match (cc, input.response_headers.and_then(response_age)) {
            (Some(_), _) if max_age == Some(0) => Some(header_value(&poison())),
            (Some(cc), Some(age)) if cc.max_age.is_some() || cc.s_maxage.is_some() => {
                let mut capped = cc;
                cap_durations(&mut capped, max_age);
                if age > 0 || capped != cc {
                    Some(header_value(&aged(
                        &capped,
                        age,
                        0,
                        false,
                        decision.private,
                    )))
                } else if decision.private {
                    privatized_header(Some(cc))
                } else {
                    None
                }
            }
            _ if decision.private => privatized_header(cc),
            _ => None,
        },
        // a private fetch always says `private` to the client
        _ if decision.private => privatized_header(cc),
        _ => None,
    };
    decision
}

/// Every name in every `Vary`, without `accept-encoding`. `None` for `*`, or a value that
/// isn't a list of header names.
fn vary_names(headers: &HeaderMap) -> Option<VaryNames> {
    let mut names = Vec::new();
    for value in headers.get_all(http::header::VARY) {
        for name in value.to_str().ok()?.split(',').map(str::trim) {
            if name.is_empty() {
                continue;
            }
            // a valid header name, so it's checked before the parse
            if name == "*" {
                return None;
            }
            // lowercased by the parse
            let name = HeaderName::from_bytes(name.as_bytes()).ok()?;
            if name != http::header::ACCEPT_ENCODING {
                names.push(name);
            }
        }
    }
    Some(VaryNames::new(names))
}

/// The names of `vary` outside `key_headers`. `None` when the response can't be stored for
/// them: `Vary` is `*` or can't be read, names over [`MAX_VARY_NAMES`] headers, or a plugin
/// could have changed what they were.
fn variant(input: &StoreInput, vary: Option<&VaryNames>) -> Option<VaryNames> {
    let Some(vary) = vary else {
        debug!(
            target: targets::CACHE_CONTROL,
            "response not cached: Vary is `*`, or can't be read"
        );
        return None;
    };
    if vary.len() > MAX_VARY_NAMES {
        debug!(
            target: targets::CACHE_CONTROL,
            count = vary.len(),
            "response not cached: Vary names over {MAX_VARY_NAMES} headers"
        );
        return None;
    }
    let variant = VaryNames::new(
        vary.iter()
            .filter(|name| !input.key_headers.contains(name))
            .cloned(),
    );
    // the variant is keyed on the headers after propagation, but `on_subgraph_execute` and
    // `on_subgraph_http_request` can change them after that, and what they send never comes
    // back here. A variant keyed on a value the subgraph didn't see would answer requests it
    // isn't for, so with plugins, `Vary` must stay within `key_headers`
    if !variant.is_empty() && input.plugins_change_headers {
        debug!(
            target: targets::CACHE_CONTROL,
            "response not cached: Vary names a header outside key_headers, which a plugin could have changed"
        );
        return None;
    }
    Some(variant)
}

/// The `Age` header in seconds, `0` when it's missing. `None` when it can't be read.
fn response_age(headers: &HeaderMap) -> Option<u32> {
    match headers.get(http::header::AGE) {
        None => Some(0),
        Some(value) => value.to_str().ok()?.trim().parse::<u32>().ok(),
    }
}

/// `cc` is the response's parsed `Cache-Control`.
fn decide_store(input: &StoreInput, cc: Option<CacheControl>) -> StoreDecision {
    let hint = input.hints.map(|hints| hints.hint).unwrap_or_default();
    // a response that sets a cookie is about one client, like a new session. a hit wouldn't
    // set it, and its body may carry it
    let sets_cookie = input
        .response_headers
        .is_some_and(|headers| headers.contains_key(http::header::SET_COOKIE));
    let Some(cc) = cc else {
        // no header: only `@cacheControl` can say how long. Rule 4 still applies to the
        // client header, when there was a header to say it in
        let decision = |credentials_private| {
            let mut decision = StoreDecision {
                credentials_private,
                ..Default::default()
            };
            decision.private = decision.private_with(hint.scope);
            decision
        };
        let refuse = |reason| StoreDecision {
            refused: Some(reason),
            ..decision(input.had_credentials && input.response_headers.is_some())
        };
        if !input.status.is_some_and(|status| status.is_success()) {
            return refuse(ResponseCacheWrite::ErrorStatus);
        }
        if sets_cookie {
            return refuse(ResponseCacheWrite::SetCookie);
        }
        if hint.max_age.is_none() {
            return refuse(ResponseCacheWrite::NoLifetime);
        }
        return StoreDecision {
            store: Some(Storable {
                header_ttl: None,
                from_fallback: false,
                cache_control: CacheControl::default(),
                age: 0,
            }),
            // without a header, a request with credentials is private, unless every hint says
            // PUBLIC
            ..decision(input.had_credentials)
        };
    };
    let headers = input.response_headers.expect("a parsed header");
    // rule 4: a shared cache treats a request with credentials as private, unless the
    // response explicitly allows sharing it (RFC 9111 3.5)
    // or every hint says PUBLIC
    let decision = || {
        let mut decision = StoreDecision {
            header_private: cc.is_private,
            credentials_private: input.had_credentials
                && !(cc.is_public || cc.s_maxage.is_some() || cc.must_revalidate),
            ..Default::default()
        };
        decision.private = decision.private_with(hint.scope);
        decision
    };
    let refuse = |reason| StoreDecision {
        refused: Some(reason),
        ..decision()
    };
    // rules 1 and 2. a header with no known directive or a bad duration parses as no-store
    if cc.no_store || cc.no_cache {
        return refuse(ResponseCacheWrite::NoStore);
    }
    if !input.status.is_some_and(|status| status.is_success()) {
        return refuse(ResponseCacheWrite::ErrorStatus);
    }
    if sets_cookie {
        return refuse(ResponseCacheWrite::SetCookie);
    }

    // rules 5 to 7
    let (lifetime, from_fallback) = match cc.s_maxage.or(cc.max_age) {
        Some(seconds) => (Some(Duration::from_secs(seconds.into())), false),
        None => {
            let opts_in = cc.is_public
                || cc.is_private
                || cc.must_revalidate
                || cc.proxy_revalidate
                || cc.stale_if_error.is_some()
                || cc.stale_while_revalidate.is_some();
            match input.fallback_ttl.filter(|_| opts_in) {
                Some(ttl) => (Some(ttl), true),
                // `@cacheControl` can still give one
                None if hint.max_age.is_some() => (None, false),
                None => return refuse(ResponseCacheWrite::NoLifetime),
            }
        }
    };

    // an `Age` that can't be read could be any age, so nothing is stored
    let Some(age) = response_age(headers) else {
        return refuse(ResponseCacheWrite::Expired);
    };
    let header_ttl =
        lifetime.map(|lifetime| lifetime.saturating_sub(Duration::from_secs(age.into())));
    if header_ttl.is_some_and(|ttl| ttl.is_zero()) {
        return refuse(ResponseCacheWrite::Expired);
    }

    let decision = decision();
    StoreDecision {
        store: Some(Storable {
            header_ttl,
            from_fallback,
            cache_control: cc,
            age,
        }),
        ..decision
    }
}

/// The header a cache hit sends in place of the subgraph's: `max-age` and `s-maxage` lowered
/// by `elapsed` (time in the cache plus the `Age` it arrived with). A lifetime from
/// `fallback_ttl` gets `max-age` set to `remaining`. A private entry always says `private`.
pub fn aged(
    cache_control: &CacheControl,
    elapsed: u32,
    remaining: u32,
    from_fallback: bool,
    private: bool,
) -> CacheControl {
    let mut cc = *cache_control;
    cc.max_age = cc.max_age.map(|v| v.saturating_sub(elapsed));
    cc.s_maxage = cc.s_maxage.map(|v| v.saturating_sub(elapsed));
    if from_fallback {
        cc.max_age = Some(remaining);
    }
    if private {
        cc.make_private();
    }
    cc
}

/// Several headers as one, by the client merge's rules: the lowest durations, `private` from
/// any, `public` only from all. `None` for none.
pub fn merged_header(values: impl IntoIterator<Item = CacheControl>) -> Option<HeaderValue> {
    let mut acc = None;
    for value in values {
        merge_into(&mut acc, value);
    }
    acc.as_ref().map(header_value)
}

pub(crate) fn header_value(cc: &CacheControl) -> HeaderValue {
    HeaderValue::try_from(to_header_value(cc)).expect("to_header_value produced non-ASCII")
}

/// `Cache-Control` for a private miss whose subgraph didn't say `private` itself, so the
/// client header merge sees it. `None` when nothing needs to change, including when the
/// subgraph sent no header: that silence already makes the client response `no-store`.
fn privatized_header(cc: Option<CacheControl>) -> Option<HeaderValue> {
    let mut cc = cc?;
    if cc.is_private || cc.no_store || cc.no_cache {
        return None;
    }
    cc.make_private();
    Some(header_value(&cc))
}

#[cfg(test)]
mod store_decision_tests {
    use super::*;
    use crate::response_cache::lifetimes::Hint;

    /// A `200` with `cache_control` and `extra` headers, a `fallback_ttl` of 30 and
    /// `accept-language` as a key header.
    fn decision(
        cache_control: Option<&'static str>,
        extra: &[(&'static str, &'static str)],
        had_credentials: bool,
        hints: Option<HintSummary>,
    ) -> StoreDecision {
        let mut headers = HeaderMap::new();
        if let Some(value) = cache_control {
            headers.insert(http::header::CACHE_CONTROL, HeaderValue::from_static(value));
        }
        for (name, value) in extra {
            headers.append(*name, HeaderValue::from_static(value));
        }
        decide(&StoreInput {
            status: Some(StatusCode::OK),
            response_headers: Some(&headers),
            had_credentials,
            fallback_ttl: Some(Duration::from_secs(30)),
            key_headers: &[HeaderName::from_static("accept-language")],
            hints,
            plugins_change_headers: false,
        })
    }

    /// Hints where every entry has a `max_age`.
    fn hint(max_age: u32, scope: Scope) -> Option<HintSummary> {
        Some(HintSummary {
            hint: Hint {
                max_age: Some(max_age),
                scope,
            },
            complete: true,
        })
    }

    /// Hints where some entry has no `max_age`.
    fn partial(max_age: Option<u32>, scope: Scope) -> Option<HintSummary> {
        Some(HintSummary {
            hint: Hint { max_age, scope },
            complete: false,
        })
    }

    fn client(decision: &StoreDecision) -> Option<&str> {
        decision
            .client_header
            .as_ref()
            .map(|value| value.to_str().unwrap())
    }

    /// Each refusal says why, for the `writes_total` metric. `None` is stored.
    #[test]
    fn refusals_carry_their_reason() {
        use ResponseCacheWrite::*;
        for (cache_control, extra, hints, reason) in [
            (None, &[][..], None, Some(NoLifetime)),
            (Some("max-age=0, no-store"), &[], None, Some(NoStore)),
            (Some("no-cache"), &[], None, Some(NoStore)),
            (
                Some("max-age=60"),
                &[("set-cookie", "a=b")],
                None,
                Some(SetCookie),
            ),
            (Some("max-age=60"), &[("age", "60")], None, Some(Expired)),
            (Some("max-age=60"), &[("age", "soon")], None, Some(Expired)),
            // a header outside `key_headers` gets a variant
            (Some("max-age=60"), &[("vary", "x-tenant")], None, None),
            (Some("max-age=60"), &[("vary", "*")], None, Some(Vary)),
            (
                Some("max-age=60"),
                &[("vary", "x-tenant"), ("vary", "origin, *")],
                None,
                Some(Vary),
            ),
            (
                Some("max-age=60"),
                &[("vary", "bad header")],
                None,
                Some(Vary),
            ),
            // the cookie is checked first
            (
                Some("max-age=60"),
                &[("vary", "*"), ("set-cookie", "a=b")],
                None,
                Some(SetCookie),
            ),
            // without a header too
            (
                None,
                &[("vary", "*")],
                hint(30, Scope::Unscoped),
                Some(Vary),
            ),
            (Some("x-vendor-only"), &[], None, Some(NoStore)),
            (
                Some("max-age=60"),
                &[("vary", "Accept-Language, accept-encoding")],
                None,
                None,
            ),
            // a directive never stores what the header or a cookie refuses, nor gives a
            // lifetime it doesn't have
            (
                Some("no-store"),
                &[],
                hint(30, Scope::Unscoped),
                Some(NoStore),
            ),
            (
                None,
                &[("set-cookie", "a=b")],
                hint(60, Scope::Public),
                Some(SetCookie),
            ),
            (None, &[], partial(None, Scope::Unscoped), Some(NoLifetime)),
        ] {
            let row = format!("{cache_control:?} {extra:?} {hints:?}");
            let decision = decision(cache_control, extra, false, hints);
            assert_eq!(decision.store.is_none(), reason.is_some(), "{row}");
            assert_eq!(decision.refused, reason, "{row}");
        }
        let error = decide(&StoreInput {
            status: Some(StatusCode::BAD_GATEWAY),
            response_headers: Some(&HeaderMap::new()),
            had_credentials: false,
            fallback_ttl: None,
            key_headers: &[],
            hints: None,
            plugins_change_headers: false,
        });
        assert_eq!(error.refused, Some(ErrorStatus));
    }

    /// The names `Vary` lists, and those of them the key doesn't cover, which make a variant.
    /// `None` isn't stored. `key_headers` is `accept-language`.
    #[test]
    fn vary_names_and_variants() {
        let many: &'static str =
            "h1, h2, h3, h4, h5, h6, h7, h8, h9, h10, h11, h12, h13, h14, h15, h16, h17";
        for (values, plugins, vary, variant) in [
            (&[][..], false, &[][..], Some(&[][..])),
            // `accept-encoding` is left out, the key covers `accept-language`
            (
                &["Accept-Encoding, Accept-Language"],
                false,
                &["accept-language"],
                Some(&[][..]),
            ),
            // every value, trimmed, lowercased, sorted and each once
            (
                &[" X-Tenant ,, accept-language", "x-region, x-tenant"],
                false,
                &["accept-language", "x-region", "x-tenant"],
                Some(&["x-region", "x-tenant"]),
            ),
            (
                &[
                    "h1, h2, h3, h4, h5, h6, h7, h8, h9, h10, h11, h12, h13, h14, h15, h16, accept-encoding",
                ],
                false,
                &[
                    "h1", "h10", "h11", "h12", "h13", "h14", "h15", "h16", "h2", "h3", "h4",
                    "h5", "h6", "h7", "h8", "h9",
                ],
                Some(&[
                    "h1", "h10", "h11", "h12", "h13", "h14", "h15", "h16", "h2", "h3", "h4",
                    "h5", "h6", "h7", "h8", "h9",
                ]),
            ),
            (&[many], false, &[], None),
            // a plugin could change a header outside the key after it's keyed
            (&["x-tenant"], true, &["x-tenant"], None),
            (&["accept-language"], true, &["accept-language"], Some(&[])),
        ] {
            let row = format!("{values:?} plugins {plugins}");
            let mut headers = HeaderMap::new();
            headers.insert(
                http::header::CACHE_CONTROL,
                HeaderValue::from_static("max-age=60"),
            );
            for value in values {
                headers.append(http::header::VARY, HeaderValue::from_static(value));
            }
            let decision = decide(&StoreInput {
                status: Some(StatusCode::OK),
                response_headers: Some(&headers),
                had_credentials: false,
                fallback_ttl: None,
                key_headers: &[HeaderName::from_static("accept-language")],
                hints: None,
                plugins_change_headers: plugins,
            });
            let names = |names: &[&'static str]| {
                VaryNames::new(names.iter().map(|name| HeaderName::from_static(name)))
            };
            if *values == [many] {
                assert_eq!(decision.vary.len(), 17, "{row}");
            } else {
                assert_eq!(decision.vary, names(vary), "{row}");
            }
            assert!(!decision.vary_any, "{row}");
            assert_eq!(decision.store.is_some(), variant.is_some(), "{row}");
            match variant {
                Some(variant) => assert_eq!(decision.variant, names(variant), "{row}"),
                None => assert_eq!(decision.refused, Some(ResponseCacheWrite::Vary), "{row}"),
            }
        }
        // `*` is about anything, stored or not
        let any = decision(None, &[("vary", "*")], false, None);
        assert!(any.vary_any && any.vary.is_empty());
    }

    /// The header's lifetime in seconds, and whether it's `fallback_ttl`. `None` isn't stored.
    #[test]
    fn lifetimes() {
        for (cache_control, extra, ttl) in [
            ("max-age=60", &[][..], Some((60, false))),
            ("public, max-age=60, s-maxage=10", &[], Some((10, false))),
            // the selected lifetime of 0 refuses, it doesn't fall through
            ("max-age=60, s-maxage=0", &[], None),
            ("max-age=0, s-maxage=60", &[], Some((60, false))),
            ("public", &[], Some((30, true))),
            ("stale-if-error=60", &[], Some((30, true))),
            ("immutable", &[], None),
            ("no-cache=\"Set-Cookie\", max-age=60", &[], None),
            // an unknown directive is skipped, a header of only unknown ones is refused
            ("max-age=60, cdn-cache-control=60", &[], Some((60, false))),
            ("max-age=abc", &[], None),
            ("max-age=60", &[("age", "20")], Some((40, false))),
            // a repeated lifetime keeps the lowest, in one header or several
            ("max-age=10, max-age=600", &[], Some((10, false))),
            ("max-age=600, max-age=10", &[], Some((10, false))),
            (
                "max-age=600",
                &[("cache-control", "max-age=10")],
                Some((10, false)),
            ),
            // quotes are read
            (r#"max-age="60""#, &[], Some((60, false))),
            (r#"max-age="6x""#, &[], None),
        ] {
            let decision = decision(Some(cache_control), extra, false, None);
            let stored = decision
                .store
                .as_ref()
                .map(|store| (store.header_ttl.unwrap().as_secs(), store.from_fallback));
            assert_eq!(stored, ttl, "{cache_control} {extra:?}");
        }
    }

    /// With hints: the entry's lifetime in seconds (`None` isn't stored, or not for long
    /// enough to matter) and the header the client gets, stored or not.
    #[test]
    fn hints_lower_lifetimes() {
        const NO_STORE: Option<&str> = Some("no-store, no-cache");
        for (cache_control, extra, hints, ttl, client_header, private) in [
            // the header's durations go, max-age says what's left
            (
                Some("public, max-age=60, s-maxage=90"),
                &[][..],
                hint(30, Scope::Unscoped),
                Some(30),
                Some("public, max-age=30"),
                false,
            ),
            // a higher directive leaves the header alone
            (
                Some("max-age=60"),
                &[],
                hint(90, Scope::Unscoped),
                Some(60),
                None,
                false,
            ),
            // a directive alone is enough
            (
                None,
                &[],
                hint(30, Scope::Unscoped),
                Some(30),
                Some("max-age=30"),
                false,
            ),
            // a header without a lifetime takes the directive's
            (
                Some("must-understand"),
                &[],
                hint(30, Scope::Unscoped),
                Some(30),
                Some("max-age=30, must-understand"),
                false,
            ),
            // PRIVATE makes the fetch private
            (
                None,
                &[],
                hint(30, Scope::Private),
                Some(30),
                Some("private, max-age=30"),
                true,
            ),
            // an entry without a max-age leaves the client without a lifetime
            (
                None,
                &[],
                partial(Some(30), Scope::Unscoped),
                Some(30),
                None,
                false,
            ),
            // a hint of zero reaches the client
            (
                Some("max-age=600"),
                &[],
                hint(0, Scope::Unscoped),
                None,
                NO_STORE,
                false,
            ),
            (
                Some("public, max-age=60, s-maxage=600"),
                &[],
                hint(0, Scope::Unscoped),
                None,
                NO_STORE,
                false,
            ),
            (
                Some("public"),
                &[],
                hint(0, Scope::Unscoped),
                None,
                NO_STORE,
                false,
            ),
            // a hint never raises the browsers' lifetime, only lowers what the CDN gets
            (
                Some("public, max-age=60, s-maxage=600"),
                &[],
                hint(300, Scope::Unscoped),
                Some(300),
                Some("public, max-age=60, s-maxage=300"),
                false,
            ),
            // and lowers the browsers' when the CDN's is already below it
            (
                Some("public, max-age=600, s-maxage=60"),
                &[],
                hint(300, Scope::Unscoped),
                Some(60),
                Some("public, max-age=300, s-maxage=60"),
                false,
            ),
            // no lifetime for browsers is made up
            (
                Some("s-maxage=600"),
                &[],
                hint(300, Scope::Unscoped),
                Some(300),
                Some("s-maxage=300"),
                false,
            ),
            // a response that isn't stored still gets the hint's lifetime
            (
                Some("max-age=600"),
                &[("vary", "*")],
                hint(10, Scope::Unscoped),
                None,
                Some("max-age=10"),
                false,
            ),
        ] {
            let row = format!("{cache_control:?} {extra:?} {hints:?}");
            let decision = decision(cache_control, extra, false, hints);
            let max_age = hints.and_then(|hints| hints.hint.max_age);
            let lifetime = decision
                .store
                .as_ref()
                .and_then(|store| store.lifetime(max_age))
                .map(|lifetime| lifetime.ttl.as_secs());
            assert_eq!(lifetime, ttl, "{row}");
            assert_eq!(client(&decision), client_header, "{row}");
            assert_eq!(decision.private, private, "{row}");
            // no row's header says private, any private is the hint's
            assert!(!decision.header_private, "{row}");
        }
        // a hit keeps both lifetimes, net of its time in the cache
        let decision = decision(
            Some("public, max-age=60, s-maxage=600"),
            &[],
            false,
            hint(300, Scope::Unscoped),
        );
        let lifetime = decision.store.unwrap().lifetime(Some(300)).unwrap();
        assert!(!lifetime.from_fallback);
        assert_eq!(
            header_value(&aged(&lifetime.cache_control, 50, 250, false, false)),
            "public, max-age=10, s-maxage=250"
        );
    }

    /// The header a miss sends: what the hits after it will say. `None` keeps the
    /// subgraph's.
    #[test]
    fn client_header_on_a_miss() {
        for (cache_control, age, had_credentials, hints, header, private) in [
            // the fallback lifetime is written out
            (
                Some("public"),
                None,
                false,
                None,
                Some("public, max-age=30"),
                false,
            ),
            // a private fetch says so, and keeps the lifetimes
            (
                Some("max-age=60"),
                None,
                true,
                None,
                Some("private, max-age=60"),
                true,
            ),
            (
                Some("public, max-age=60"),
                None,
                false,
                partial(None, Scope::Private),
                Some("private, max-age=60"),
                true,
            ),
            // the subgraph already said so
            (Some("private, max-age=60"), None, false, None, None, true),
            // the merge turns the silence into no-store, a made-up `private` would hide it
            (None, None, true, None, None, true),
            // anything else keeps the subgraph's header
            (Some("public, max-age=60"), None, false, None, None, false),
            // net of `Age`
            (
                Some("public, max-age=60"),
                Some("50"),
                false,
                None,
                Some("public, max-age=10"),
                false,
            ),
            (
                Some("max-age=60, s-maxage=30"),
                Some("20"),
                false,
                None,
                Some("max-age=40, s-maxage=10"),
                false,
            ),
            (
                Some("public"),
                Some("10"),
                false,
                None,
                Some("public, max-age=20"),
                false,
            ),
            // too old to store, and too old for the client to keep
            (
                Some("public, max-age=60"),
                Some("60"),
                false,
                None,
                Some("public, max-age=0"),
                false,
            ),
            (
                Some("private, max-age=60"),
                Some("50"),
                false,
                None,
                Some("private, max-age=10"),
                true,
            ),
            // an `Age` of 0 changes nothing
            (Some("max-age=60"), Some("0"), false, None, None, false),
        ] {
            let row = format!("{cache_control:?} age {age:?} credentials {had_credentials}");
            let extra = age.map(|age| ("age", age));
            let decision = decision(cache_control, extra.as_slice(), had_credentials, hints);
            assert_eq!(client(&decision), header, "{row}");
            assert_eq!(decision.private, private, "{row}");
        }
    }

    /// Credentials make a response private, unless the header or every hint shares it.
    /// Every row is stored.
    #[test]
    fn credentials_make_it_private_unless_shareable() {
        for (cache_control, had_credentials, hints, private) in [
            (Some("max-age=60"), true, None, true),
            (Some("public, max-age=60"), true, None, false),
            (Some("s-maxage=60"), true, None, false),
            (Some("max-age=60, must-revalidate"), true, None, false),
            (Some("private, max-age=60"), false, None, true),
            // only PUBLIC hints share it
            (None, true, hint(30, Scope::Public), false),
            (None, true, hint(30, Scope::Unscoped), true),
            (None, true, hint(30, Scope::Silent), true),
            (None, true, hint(30, Scope::Private), true),
            (Some("max-age=60"), true, hint(30, Scope::Public), false),
            (Some("max-age=60"), true, hint(30, Scope::Unscoped), true),
            (Some("max-age=60"), true, hint(30, Scope::Silent), true),
            (Some("max-age=60"), true, hint(30, Scope::Private), true),
            // the header's `private` wins over PUBLIC
            (
                Some("private, max-age=60"),
                true,
                hint(30, Scope::Public),
                true,
            ),
        ] {
            let row = format!("{cache_control:?} credentials {had_credentials} {hints:?}");
            let decision = decision(cache_control, &[], had_credentials, hints);
            assert!(decision.store.is_some(), "{row}");
            assert_eq!(decision.private, private, "{row}");
        }
        // a batch is private when any entry is, but each entry goes by its own hint
        let batch = decision(None, &[], true, hint(30, Scope::Unscoped));
        assert!(!batch.private_with(Scope::Public));
        assert!(batch.private_with(Scope::Private));
        // no `public` is made up for a CDN
        let public = decision(None, &[], true, hint(30, Scope::Public));
        assert_eq!(client(&public), Some("max-age=30"));
    }
}
