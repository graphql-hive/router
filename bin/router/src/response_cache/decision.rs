//! Whether to store a subgraph response, and for how long, from its headers and the
//! `@cacheControl` hints of what the fetch selected. Also the `Cache-Control` a hit sends.

use std::time::Duration;

use http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use tracing::debug;

use crate::executor::headers::cache_control::{
    merge_into, parse_response_header, poison, to_header_value, CacheControl,
};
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
}

/// Applies the store rules in order, then the `Age` and zero-lifetime checks, then `Vary`.
/// Also sets the header the client merge gets for this fetch.
pub fn decide(input: &StoreInput) -> StoreDecision {
    let cc = input.response_headers.and_then(parse_response_header);
    let mut decision = decide_store(input, cc);
    let client = decision
        .store
        .as_ref()
        .and_then(|store| store.client_lifetime(input.hints));
    let max_age = input.hints.and_then(|hints| hints.hint.max_age);
    let hinted = input.hints.is_some();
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
        // with a `Cache-Control` or without: a propagation `default` mustn't win over a hint
        None if max_age == Some(0) => Some(header_value(&poison())),
        None => match (cc, input.response_headers.and_then(response_age)) {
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
                    privatized_header(Some(cc), hinted)
                } else {
                    None
                }
            }
            _ if decision.private => privatized_header(cc, hinted),
            _ => None,
        },
        // a private fetch always says `private` to the client
        _ if decision.private => privatized_header(cc, hinted),
        _ => None,
    };
    decision
}

/// The `Age` header in seconds, `0` when it's missing. `None` when it can't be read.
fn response_age(headers: &HeaderMap) -> Option<u32> {
    match headers.get(http::header::AGE) {
        None => Some(0),
        Some(value) => value.to_str().ok()?.trim().parse::<u32>().ok(),
    }
}

/// Whether `Vary` names `*`, a header outside `key_headers` (`accept-encoding` aside), or
/// can't be read. The key wouldn't tell such responses apart.
fn varies_beyond_key(headers: &HeaderMap, key_headers: &[HeaderName]) -> bool {
    for value in headers.get_all(http::header::VARY) {
        let Ok(value) = value.to_str() else {
            return true;
        };
        for name in value.split(',').map(str::trim).filter(|n| !n.is_empty()) {
            if name == "*" {
                return true;
            }
            if name.eq_ignore_ascii_case("accept-encoding") {
                continue;
            }
            if !key_headers
                .iter()
                .any(|key| key.as_str().eq_ignore_ascii_case(name))
            {
                debug!(
                    target: targets::CACHE_CONTROL,
                    header = name,
                    "response not cached: Vary names a header that isn't in key_headers"
                );
                return true;
            }
        }
    }
    false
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
        let Some(max_age) = hint.max_age else {
            return refuse(ResponseCacheWrite::NoLifetime);
        };
        // `Age` and `Vary` count without a `Cache-Control` too: the hint's lifetime is net of
        // the age, and a key that leaves out a varied header would share the response
        let headers = input.response_headers;
        let Some(age) = headers.map_or(Some(0), response_age) else {
            return refuse(ResponseCacheWrite::Expired);
        };
        if max_age <= age {
            return refuse(ResponseCacheWrite::Expired);
        }
        if headers.is_some_and(|headers| varies_beyond_key(headers, input.key_headers)) {
            return refuse(ResponseCacheWrite::Vary);
        }
        return StoreDecision {
            store: Some(Storable {
                header_ttl: None,
                from_fallback: false,
                cache_control: CacheControl::default(),
                age,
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

    if varies_beyond_key(headers, input.key_headers) {
        return refuse(ResponseCacheWrite::Vary);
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
/// client header merge sees it. `None` when nothing needs to change.
///
/// Without a header the silence already makes the client response `no-store`, but a
/// propagation `default` would fill it. So a `hinted` fetch still says `private`, without a
/// lifetime.
fn privatized_header(cc: Option<CacheControl>, hinted: bool) -> Option<HeaderValue> {
    let Some(mut cc) = cc else {
        return hinted.then(|| {
            header_value(&CacheControl {
                is_private: true,
                max_age: Some(0),
                ..Default::default()
            })
        });
    };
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
            (
                Some("max-age=60"),
                &[("vary", "x-tenant")],
                None,
                Some(Vary),
            ),
            (Some("max-age=60"), &[("vary", "*")], None, Some(Vary)),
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
            // without a header, `Age` and `Vary` count all the same
            (
                None,
                &[("age", "60")],
                hint(60, Scope::Public),
                Some(Expired),
            ),
            (
                None,
                &[("age", "soon")],
                hint(60, Scope::Public),
                Some(Expired),
            ),
            (
                None,
                &[("vary", "x-tenant")],
                hint(60, Scope::Public),
                Some(Vary),
            ),
            (None, &[("vary", "*")], hint(60, Scope::Public), Some(Vary)),
            (
                None,
                &[("vary", "Accept-Language, accept-encoding")],
                hint(60, Scope::Public),
                None,
            ),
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
        });
        assert_eq!(error.refused, Some(ErrorStatus));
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
            // and is net of the response's `Age`
            (
                None,
                &[("age", "20")],
                hint(60, Scope::Unscoped),
                Some(40),
                Some("max-age=40"),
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
                &[("vary", "x-tenant")],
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
            // with hints, it's said all the same, so a `default` can't fill the silence
            (
                None,
                None,
                false,
                partial(Some(30), Scope::Private),
                Some("private, max-age=0"),
                true,
            ),
            (
                None,
                None,
                false,
                hint(0, Scope::Unscoped),
                Some("no-store, no-cache"),
                false,
            ),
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
