use crate::executor::headers::{
    plan::HeaderAggregationStrategy, response::ResponseHeaderAggregator,
};
use crate::response_cache::lifetimes::HintSummary;
use crate::telemetry::logging::targets;
use crate::telemetry::metrics::catalog::values::ResponseCacheWrite;
use http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use std::time::Duration;
use tracing::{debug, warn};

lazy_static::lazy_static! {
    static ref NO_STORE_HEADER_VALUE: HeaderValue =
        HeaderValue::from_static("no-store, no-cache, must-revalidate");
}

#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct CacheControl {
    pub no_store: bool,
    pub no_cache: bool,
    pub must_revalidate: bool,
    pub proxy_revalidate: bool,
    pub must_understand: bool,
    pub no_transform: bool,
    pub immutable: bool,
    pub is_private: bool,
    pub is_public: bool,
    pub max_age: Option<u32>,
    pub s_maxage: Option<u32>,
    pub stale_while_revalidate: Option<u32>,
    pub stale_if_error: Option<u32>,
}

impl CacheControl {
    /// Only the browser may keep it.
    pub fn make_private(&mut self) {
        self.is_private = true;
        self.is_public = false;
    }
}

fn poison() -> CacheControl {
    CacheControl {
        no_store: true,
        no_cache: true,
        ..Default::default()
    }
}

// directives like max-age require a numeric value; anything else
// (missing or non-numeric) makes the whole header untrustworthy
fn parse_u32(token: &str, value: Option<&str>) -> Result<u32, ()> {
    // RFC 9111 5.2 asks recipients to take the quoted form too: max-age="60"
    let value = value.map(|v| {
        v.strip_prefix('"')
            .and_then(|v| v.strip_suffix('"'))
            .unwrap_or(v)
    });
    match value {
        Some(v) => v.parse::<u32>().map_err(|_| {
            warn!(
                target: targets::CACHE_CONTROL,
                directive = token,
                value = v,
                "cache-control directive has non-numeric value"
            );
        }),
        None => {
            warn!(
                target: targets::CACHE_CONTROL,
                directive = token,
                "cache-control directive is missing a value"
            );
            Err(())
        }
    }
}

fn parse(header: &str) -> Option<CacheControl> {
    let trimmed = header.trim();
    if trimmed.is_empty() {
        return None;
    }

    let mut p = CacheControl::default();
    let mut known = false;

    for part in trimmed.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let (token, value) = match part.split_once('=') {
            Some((t, v)) => (t.trim(), Some(v.trim())),
            None => (part, None),
        };
        let token_lower = token.to_ascii_lowercase();
        match token_lower.as_str() {
            "no-store" => p.no_store = true,
            // note: no-cache may carry a field list (no-cache="set-cookie"); we treat the
            // qualified form as the unqualified, more restrictive one. same for private below.
            // a quoted list containing a comma splits into garbage parts, which are skipped
            // like any unknown directive.
            "no-cache" => p.no_cache = true,
            "private" => p.is_private = true,
            "public" => p.is_public = true,
            "must-revalidate" => p.must_revalidate = true,
            "proxy-revalidate" => p.proxy_revalidate = true,
            "must-understand" => p.must_understand = true,
            "no-transform" => p.no_transform = true,
            "immutable" => p.immutable = true,
            "max-age" | "s-maxage" | "stale-while-revalidate" | "stale-if-error" => {
                let Ok(n) = parse_u32(&token_lower, value) else {
                    return Some(poison());
                };
                // a repeated directive keeps its lowest value, like the merge. a proxy that adds
                // its own header line can't stretch the lifetime
                let slot = match token_lower.as_str() {
                    "max-age" => &mut p.max_age,
                    "s-maxage" => &mut p.s_maxage,
                    "stale-while-revalidate" => &mut p.stale_while_revalidate,
                    _ => &mut p.stale_if_error,
                };
                *slot = min_opt(*slot, Some(n));
            }
            v => {
                // vendor extensions are common, so an unknown directive is skipped, as RFC 9111
                // 5.2.3 says. a header with nothing else in it is refused below
                debug!(target: targets::CACHE_CONTROL, directive = v, "skipping unrecognized cache-control directive");
                continue;
            }
        }
        known = true;
    }

    if !known {
        // nothing we understand, so nothing tells us it's safe to cache
        warn!(target: targets::CACHE_CONTROL, "cache-control has no recognized directive");
        return Some(poison());
    }
    Some(p)
}

fn merge_into(acc: &mut Option<CacheControl>, incoming: CacheControl) {
    let Some(existing) = acc else {
        *acc = Some(incoming);
        return;
    };

    if existing.no_store || existing.no_cache || incoming.no_store || incoming.no_cache {
        *existing = CacheControl {
            no_store: true,
            no_cache: true,
            ..Default::default()
        };
        return;
    }

    // grants (public, immutable) hold only if every side grants them: AND.
    // restrictions (must-revalidate & friends, no-transform) hold if any side asks: OR.
    // durations (max-age & friends) take the shortest present value: min.
    existing.is_private = existing.is_private || incoming.is_private;
    existing.is_public = existing.is_public && incoming.is_public && !existing.is_private;
    existing.immutable = existing.immutable && incoming.immutable;
    existing.must_revalidate = existing.must_revalidate || incoming.must_revalidate;
    existing.proxy_revalidate = existing.proxy_revalidate || incoming.proxy_revalidate;
    existing.must_understand = existing.must_understand || incoming.must_understand;
    existing.no_transform = existing.no_transform || incoming.no_transform;

    // shared caches read s-maxage, else max-age (RFC 9111 5.2.2.10), so a part without
    // s-maxage still limits how long a CDN keeps the whole. browsers only read max-age.
    // s-maxage is sent only when it says something max-age doesn't
    let shared_max_age = min_opt(
        existing.s_maxage.or(existing.max_age),
        incoming.s_maxage.or(incoming.max_age),
    );
    existing.max_age = min_opt(existing.max_age, incoming.max_age);
    existing.s_maxage = shared_max_age.filter(|_| shared_max_age != existing.max_age);
    existing.stale_while_revalidate = min_opt(
        existing.stale_while_revalidate,
        incoming.stale_while_revalidate,
    );
    existing.stale_if_error = min_opt(existing.stale_if_error, incoming.stale_if_error);
}

// a side without the duration doesn't pull the min down, it just abstains
fn min_opt(a: Option<u32>, b: Option<u32>) -> Option<u32> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, None) => a,
        (None, b) => b,
    }
}

pub fn to_header_value(p: &CacheControl) -> String {
    if p.no_store || p.no_cache {
        return "no-store, no-cache".to_string();
    }

    let mut parts: Vec<String> = Vec::new();

    if p.is_private {
        parts.push("private".to_string());
    } else if p.is_public {
        parts.push("public".to_string());
    }

    if let Some(age) = p.max_age {
        parts.push(format!("max-age={age}"));
    }

    if let Some(age) = p.s_maxage {
        parts.push(format!("s-maxage={age}"));
    }

    if let Some(age) = p.stale_while_revalidate {
        parts.push(format!("stale-while-revalidate={age}"));
    }

    if let Some(age) = p.stale_if_error {
        parts.push(format!("stale-if-error={age}"));
    }

    if p.must_revalidate {
        parts.push("must-revalidate".to_string());
    }

    if p.proxy_revalidate {
        parts.push("proxy-revalidate".to_string());
    }

    if p.must_understand {
        parts.push("must-understand".to_string());
    }

    if p.no_transform {
        parts.push("no-transform".to_string());
    }

    if p.immutable {
        parts.push("immutable".to_string());
    }

    parts.join(", ")
}

/// Sets `no-store, no-cache, must-revalidate`, whether a subgraph sent `Cache-Control` or
/// not. For a response whose headers go out before every subgraph answered.
pub fn forbid(aggregator: &mut ResponseHeaderAggregator) {
    aggregator.entries.insert(
        http::header::CACHE_CONTROL,
        (
            HeaderAggregationStrategy::Last,
            vec![NO_STORE_HEADER_VALUE.clone()],
        ),
    );
}

/// Collapse all accumulated `Cache-Control` header values in the aggregator into
/// a single, restrictively merged value and write it back, replacing whatever was
/// there before.
///
/// After all subgraph responses have been written into the `ResponseHeaderAggregator`
/// via the normal header propagation rules, `finalize` is called once before the
/// aggregator is flushed to the client response. At that point `aggregator.entries`
/// may contain zero, one, or many `Cache-Control` values depending on how many
/// subgraphs sent the header and whether any response-header rules also propagated it.
///
/// If the aggregator contains no `Cache-Control` entry at all (no subgraph sent it an
/// no propagation rule added it), the function returns immediately without inserting
/// anything. The header is left absent from the client response.
///
/// When `force_no_store` is `true` the caller has determined that caching must be
/// unconditionally forbidden - for example because the operation is a mutation, a
/// subgraph returned a GraphQL `errors` array, or a network-level error occurred.
/// The function overwrites whatever is in the aggregator with
/// `no-store, no-cache, must-revalidate` and returns. This path also exits early if
/// no `Cache-Control` entry exists, matching the behaviour of the normal path (we only
/// emit a header when a subgraph sent one first).
///
/// When `force_no_store` is `false` the raw string values stored in the aggregator are
/// parsed and folded left-to-right with the following policy:
///
/// 1. Poison check - if any value contains `no-store` or `no-cache`, the accumulated
///    result is immediately locked to `no-store, no-cache` and all remaining directives
///    are discarded. Further incoming values cannot "un-poison" this state.
/// 2. `private` - preserved if any subgraph sets it and overrides `public`. Other
///    directives, including freshness lifetimes, are retained.
/// 3. Durations (`max-age`, `s-maxage`, `stale-while-revalidate`, `stale-if-error`) -
///    the minimum of all present values is kept. Because shared caches prefer `s-maxage`
///    over `max-age`, mixed inputs are capped by their minimum effective shared lifetime.
/// 4. Grants (`public`, `immutable`) - preserved only when every subgraph sent them.
///    A subgraph that returned bytes but omitted `Cache-Control` entirely is counted
///    through `total_responses` (the number of all subgraphs whose response counts)
///    and makes the whole result `no-store, no-cache, must-revalidate`, because
///    silence is not consent. A `default` on the propagate rule, or an `insert` rule,
///    gives a subgraph a value when it sends none.
/// 5. Restrictions (`must-revalidate`, `proxy-revalidate`, `must-understand`,
///    `no-transform`) - set if any subgraph sets them (logical OR). Cleared on poison.
/// 6. A value with an invalid duration, or with no directive the router knows, is treated
///    like poison (rule 1). Unknown directives next to known ones are skipped (RFC 9111
///    5.2.3).
///
/// The merged result is serialised back to a `HeaderValue` and re-inserted into the
/// aggregator under `Last` strategy so that any subsequent header-flush loop sees
/// exactly one value.
///
/// If every collected value was unparseable (e.g. non-UTF-8 bytes) or empty the fold
/// produces no `acc` and the `Cache-Control` header is removed from the aggregator.
/// This avoids forwarding potentially unsafe or malformed caching directives.
pub fn finalize(
    aggregator: &mut ResponseHeaderAggregator,
    force_no_store: bool,
    total_responses: usize,
) {
    let Some((_, values)) = aggregator.entries.get(&http::header::CACHE_CONTROL) else {
        // there's no cache-control headers anywhere, so nothing to merge or poison - just leave it absent
        return;
    };

    // a subgraph that returned bytes without any `Cache-Control` didn't allow caching its
    // data, and silence is not consent
    if force_no_store || total_responses > values.len() {
        let value = NO_STORE_HEADER_VALUE.clone();
        aggregator.entries.insert(
            http::header::CACHE_CONTROL,
            (HeaderAggregationStrategy::Last, vec![value]),
        );
        return;
    }

    let mut acc: Option<CacheControl> = None;
    for v in values {
        if let Ok(s) = v.to_str() {
            if let Some(parsed) = parse(s) {
                merge_into(&mut acc, parsed);
            }
        }
    }

    if let Some(merged) = acc {
        let serialized = to_header_value(&merged);
        // SAFETY: to_header_value only produces ASCII
        let value = HeaderValue::from_str(&serialized).expect("to_header_value produced non-ASCII");
        aggregator.entries.insert(
            http::header::CACHE_CONTROL,
            (HeaderAggregationStrategy::Last, vec![value]),
        );
    } else {
        // no valid values found, but there were cache-control headers
        // do the safe thing and graceful thing - completely omit the header
        for v in values {
            debug!(target: targets::CACHE_CONTROL, value = ?v, "invalid cache-control value");
        }

        warn!(target: targets::CACHE_CONTROL, "no valid cache-control values found, removing header");

        aggregator.entries.remove(&http::header::CACHE_CONTROL);
    }
}

/// What to do with a subgraph response, from its headers (see the response cache docs).
#[derive(Debug, Default)]
pub struct StoreDecision {
    /// `None` means don't store.
    pub store: Option<Storable>,
    /// The fetch belongs to one user. The client header gets `private`, whether or not the
    /// response is stored, and it's only stored under a scoped key.
    pub private: bool,
    /// `private` from the header and the request alone, without `@cacheControl`. An entity
    /// is private when this is, or its own hint says so.
    pub header_private: bool,
    /// What the client header merge gets in place of the subgraph's `Cache-Control`. `None`
    /// keeps the subgraph's.
    pub client_header: Option<HeaderValue>,
    /// Why `store` is `None`.
    pub refused: Option<ResponseCacheWrite>,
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
        let mut cache_control = self.cache_control.clone();
        if from_directive {
            // the header's durations would say longer than the entry lives
            cache_control.max_age = None;
            cache_control.s_maxage = None;
        }
        Some(Lifetime {
            ttl,
            from_fallback: self.from_fallback || from_directive,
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

#[cfg(test)]
impl StoreDecision {
    /// The header's lifetime, before `@cacheControl`.
    pub fn ttl(&self) -> Option<Duration> {
        self.store.as_ref().and_then(|store| store.header_ttl)
    }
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

/// The parsed `Cache-Control` of a response, every value joined. `None` when it's missing or
/// empty.
pub fn parse_response_header(headers: &HeaderMap) -> Option<CacheControl> {
    parse_values(headers.get_all(http::header::CACHE_CONTROL))
}

/// Several `Cache-Control` values read as one header.
pub fn parse_values<'a>(values: impl IntoIterator<Item = &'a HeaderValue>) -> Option<CacheControl> {
    let mut joined = String::new();
    for value in values {
        let Ok(value) = value.to_str() else {
            return Some(poison());
        };
        if !joined.is_empty() {
            joined.push(',');
        }
        joined.push_str(value);
    }
    parse(&joined)
}

/// Applies the store rules in order, then the `Age` and zero-lifetime checks, then `Vary`.
/// Also sets the header the client merge gets for this fetch.
pub fn decide(input: &StoreInput) -> StoreDecision {
    let mut decision = decide_store(input);
    let client = decision
        .store
        .as_ref()
        .and_then(|store| store.client_lifetime(input.hints));
    decision.client_header = match &client {
        // the miss says the same as the hits after it: lifetimes net of the `Age` the
        // response arrived with, and a lifetime not from the header as `max-age`
        Some(lifetime) if lifetime.from_fallback || lifetime.age > 0 => Some(aged_header(
            &lifetime.cache_control,
            lifetime.age,
            u32::try_from(lifetime.ttl.as_secs()).unwrap_or(u32::MAX),
            lifetime.from_fallback,
            decision.private,
        )),
        // not stored, but already aged: the client can't keep it longer than what's left
        None => match input
            .response_headers
            .map(|headers| (parse_response_header(headers), response_age(headers)))
        {
            Some((Some(cc), Some(age)))
                if age > 0 && (cc.max_age.is_some() || cc.s_maxage.is_some()) =>
            {
                Some(aged_header(&cc, age, 0, false, decision.private))
            }
            _ if decision.private => privatized_header(input.response_headers),
            _ => None,
        },
        // a private fetch always says `private` to the client
        _ if decision.private => privatized_header(input.response_headers),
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

fn decide_store(input: &StoreInput) -> StoreDecision {
    let hint = input.hints.map(|hints| hints.hint).unwrap_or_default();
    // a response that sets a cookie is about one client, like a new session. a hit wouldn't
    // set it, and its body may carry it
    let sets_cookie = input
        .response_headers
        .is_some_and(|headers| headers.contains_key(http::header::SET_COOKIE));
    let cc = input.response_headers.and_then(parse_response_header);
    let Some(cc) = cc else {
        // no header: only `@cacheControl` can say how long. Rule 4 still applies to the
        // client header, when there was a header to say it in
        let header_private = input.had_credentials && input.response_headers.is_some();
        let private = header_private || hint.private;
        let refuse = |reason| StoreDecision {
            private,
            header_private,
            refused: Some(reason),
            ..Default::default()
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
            // without a header, a request with credentials is private
            private: input.had_credentials || hint.private,
            header_private: input.had_credentials,
            client_header: None,
            refused: None,
        };
    };
    let headers = input.response_headers.expect("a parsed header");
    // rule 4: a shared cache treats a request with credentials as private, unless the
    // response explicitly allows sharing it (RFC 9111 3.5)
    let header_private = cc.is_private
        || (input.had_credentials
            && !(cc.is_public || cc.s_maxage.is_some() || cc.must_revalidate));
    let private = header_private || hint.private;
    let refuse = |reason| StoreDecision {
        private,
        header_private,
        refused: Some(reason),
        ..Default::default()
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

    for value in headers.get_all(http::header::VARY) {
        let Ok(value) = value.to_str() else {
            return refuse(ResponseCacheWrite::Vary);
        };
        for name in value.split(',').map(str::trim).filter(|n| !n.is_empty()) {
            if name == "*" {
                return refuse(ResponseCacheWrite::Vary);
            }
            if name.eq_ignore_ascii_case("accept-encoding") {
                continue;
            }
            if !input
                .key_headers
                .iter()
                .any(|key| key.as_str().eq_ignore_ascii_case(name))
            {
                debug!(
                    target: targets::CACHE_CONTROL,
                    header = name,
                    "response not cached: Vary names a header that isn't in key_headers"
                );
                return refuse(ResponseCacheWrite::Vary);
            }
        }
    }

    StoreDecision {
        store: Some(Storable {
            header_ttl,
            from_fallback,
            cache_control: cc,
            age,
        }),
        private,
        header_private,
        client_header: None,
        refused: None,
    }
}

/// The header a cache hit sends in place of the subgraph's: `max-age` and `s-maxage` lowered
/// by `elapsed` (time in the cache plus the `Age` it arrived with). A lifetime from
/// `fallback_ttl` gets `max-age` set to `remaining`. A private entry always says `private`.
pub fn aged_header(
    cache_control: &CacheControl,
    elapsed: u32,
    remaining: u32,
    from_fallback: bool,
    private: bool,
) -> HeaderValue {
    header_value(&aged(
        cache_control,
        elapsed,
        remaining,
        from_fallback,
        private,
    ))
}

/// What [`aged_header`] sends, before it's written out.
pub fn aged(
    cache_control: &CacheControl,
    elapsed: u32,
    remaining: u32,
    from_fallback: bool,
    private: bool,
) -> CacheControl {
    let mut cc = cache_control.clone();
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

fn header_value(cc: &CacheControl) -> HeaderValue {
    HeaderValue::from_str(&to_header_value(cc)).expect("to_header_value produced non-ASCII")
}

/// `Cache-Control` for a private miss whose subgraph didn't say `private` itself, so the
/// client header merge sees it. `None` when nothing needs to change, including when the
/// subgraph sent no header: that silence already makes the client response `no-store`.
fn privatized_header(headers: Option<&HeaderMap>) -> Option<HeaderValue> {
    let mut cc = headers.and_then(parse_response_header)?;
    if cc.is_private || cc.no_store || cc.no_cache {
        return None;
    }
    cc.make_private();
    Some(header_value(&cc))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn merge(a: Option<CacheControl>, b: CacheControl) -> CacheControl {
        let mut acc = a;
        merge_into(&mut acc, b);
        acc.unwrap()
    }

    // acc is None: first value is adopted as-is
    #[test]
    fn first_value_adopted() {
        let result = merge(
            None,
            CacheControl {
                is_public: true,
                max_age: Some(300),
                ..Default::default()
            },
        );
        assert!(result.is_public);
        assert_eq!(result.max_age, Some(300));
        assert!(!result.no_store);
        assert!(!result.no_cache);
    }

    // incoming no_store poisons the result
    #[test]
    fn incoming_no_store_poisons() {
        let result = merge(
            Some(CacheControl {
                is_public: true,
                max_age: Some(300),
                ..Default::default()
            }),
            CacheControl {
                no_store: true,
                ..Default::default()
            },
        );
        assert!(result.no_store);
        assert!(result.no_cache);
        assert!(!result.is_public);
        assert_eq!(result.max_age, None);
    }

    // incoming no_cache poisons the result
    #[test]
    fn incoming_no_cache_poisons() {
        let result = merge(
            Some(CacheControl {
                is_public: true,
                max_age: Some(60),
                ..Default::default()
            }),
            CacheControl {
                no_cache: true,
                ..Default::default()
            },
        );
        assert!(result.no_store);
        assert!(result.no_cache);
        assert!(!result.is_public);
    }

    // incoming private overrides public without preventing private caches from storing
    #[test]
    fn incoming_private_is_preserved() {
        let result = merge(
            Some(CacheControl {
                is_public: true,
                max_age: Some(120),
                ..Default::default()
            }),
            CacheControl {
                is_private: true,
                max_age: Some(50),
                ..Default::default()
            },
        );
        assert!(!result.no_store);
        assert!(!result.no_cache);
        assert!(!result.is_public);
        assert!(result.is_private);
        assert_eq!(result.max_age, Some(50));
    }

    // existing no_store poisons even with a clean incoming
    #[test]
    fn existing_no_store_poisons() {
        let result = merge(
            Some(CacheControl {
                no_store: true,
                ..Default::default()
            }),
            CacheControl {
                is_public: true,
                max_age: Some(300),
                ..Default::default()
            },
        );
        assert!(result.no_store);
        assert!(result.no_cache);
        assert!(!result.is_public);
    }

    // existing private remains private when merged with a public response
    #[test]
    fn existing_private_is_preserved() {
        let result = merge(
            Some(CacheControl {
                is_private: true,
                ..Default::default()
            }),
            CacheControl {
                is_public: true,
                max_age: Some(300),
                ..Default::default()
            },
        );
        assert!(!result.no_store);
        assert!(!result.no_cache);
        assert!(result.is_private);
        assert!(!result.is_public);
    }

    // both no_store: result is no_store, no_cache
    #[test]
    fn both_no_store() {
        let result = merge(
            Some(CacheControl {
                no_store: true,
                ..Default::default()
            }),
            CacheControl {
                no_store: true,
                ..Default::default()
            },
        );
        assert!(result.no_store);
        assert!(result.no_cache);
    }

    // max_age: both present, take the min
    #[test]
    fn max_age_takes_min() {
        let result = merge(
            Some(CacheControl {
                max_age: Some(500),
                ..Default::default()
            }),
            CacheControl {
                max_age: Some(300),
                ..Default::default()
            },
        );
        assert_eq!(result.max_age, Some(300));
    }

    // max_age: both present, other direction
    #[test]
    fn max_age_takes_min_other_direction() {
        let result = merge(
            Some(CacheControl {
                max_age: Some(100),
                ..Default::default()
            }),
            CacheControl {
                max_age: Some(999),
                ..Default::default()
            },
        );
        assert_eq!(result.max_age, Some(100));
    }

    // max_age: existing has it, incoming does not - keep existing
    #[test]
    fn max_age_existing_only() {
        let result = merge(
            Some(CacheControl {
                max_age: Some(200),
                ..Default::default()
            }),
            CacheControl {
                max_age: None,
                ..Default::default()
            },
        );
        assert_eq!(result.max_age, Some(200));
    }

    // max_age: incoming has it, existing does not - adopt incoming
    #[test]
    fn max_age_incoming_only() {
        let result = merge(
            Some(CacheControl {
                max_age: None,
                ..Default::default()
            }),
            CacheControl {
                max_age: Some(60),
                ..Default::default()
            },
        );
        assert_eq!(result.max_age, Some(60));
    }

    // max_age: neither has it
    #[test]
    fn max_age_neither() {
        let result = merge(Some(CacheControl::default()), CacheControl::default());
        assert_eq!(result.max_age, None);
    }

    // public: both public -> stays public
    #[test]
    fn public_both_public() {
        let result = merge(
            Some(CacheControl {
                is_public: true,
                ..Default::default()
            }),
            CacheControl {
                is_public: true,
                ..Default::default()
            },
        );
        assert!(result.is_public);
    }

    // public: existing public, incoming not -> stripped
    #[test]
    fn public_stripped_when_incoming_not_public() {
        let result = merge(
            Some(CacheControl {
                is_public: true,
                ..Default::default()
            }),
            CacheControl {
                is_public: false,
                ..Default::default()
            },
        );
        assert!(!result.is_public);
    }

    // public: neither public -> stays false
    #[test]
    fn public_neither() {
        let result = merge(Some(CacheControl::default()), CacheControl::default());
        assert!(!result.is_public);
    }

    // must_revalidate: either side sets it -> propagated
    #[test]
    fn must_revalidate_from_incoming() {
        let result = merge(
            Some(CacheControl {
                must_revalidate: false,
                ..Default::default()
            }),
            CacheControl {
                must_revalidate: true,
                ..Default::default()
            },
        );
        assert!(result.must_revalidate);
    }

    #[test]
    fn must_revalidate_from_existing() {
        let result = merge(
            Some(CacheControl {
                must_revalidate: true,
                ..Default::default()
            }),
            CacheControl {
                must_revalidate: false,
                ..Default::default()
            },
        );
        assert!(result.must_revalidate);
    }

    // must_revalidate: neither sets it
    #[test]
    fn must_revalidate_neither() {
        let result = merge(Some(CacheControl::default()), CacheControl::default());
        assert!(!result.must_revalidate);
    }

    // must_revalidate is cleared when poison is triggered
    #[test]
    fn must_revalidate_cleared_on_poison() {
        let result = merge(
            Some(CacheControl {
                must_revalidate: true,
                ..Default::default()
            }),
            CacheControl {
                no_store: true,
                ..Default::default()
            },
        );
        assert!(result.no_store);
        assert!(result.no_cache);
        assert!(!result.must_revalidate);
    }

    // three-way merge: public survives only if all three agree
    #[test]
    fn three_way_all_public() {
        let mut acc = None;
        merge_into(
            &mut acc,
            CacheControl {
                is_public: true,
                max_age: Some(300),
                ..Default::default()
            },
        );
        merge_into(
            &mut acc,
            CacheControl {
                is_public: true,
                max_age: Some(200),
                ..Default::default()
            },
        );
        merge_into(
            &mut acc,
            CacheControl {
                is_public: true,
                max_age: Some(500),
                ..Default::default()
            },
        );
        let result = acc.unwrap();
        assert!(result.is_public);
        assert_eq!(result.max_age, Some(200));
    }

    // three-way merge: one non-public kills public
    #[test]
    fn three_way_one_not_public() {
        let mut acc = None;
        merge_into(
            &mut acc,
            CacheControl {
                is_public: true,
                max_age: Some(300),
                ..Default::default()
            },
        );
        merge_into(
            &mut acc,
            CacheControl {
                is_public: false,
                max_age: Some(100),
                ..Default::default()
            },
        );
        merge_into(
            &mut acc,
            CacheControl {
                is_public: true,
                max_age: Some(200),
                ..Default::default()
            },
        );
        let result = acc.unwrap();
        assert!(!result.is_public);
        assert_eq!(result.max_age, Some(100));
    }

    // three-way merge: third is poisonous, earlier max-age/public are discarded
    #[test]
    fn three_way_third_poisons() {
        let mut acc = None;
        merge_into(
            &mut acc,
            CacheControl {
                is_public: true,
                max_age: Some(300),
                ..Default::default()
            },
        );
        merge_into(
            &mut acc,
            CacheControl {
                is_public: true,
                max_age: Some(200),
                ..Default::default()
            },
        );
        merge_into(
            &mut acc,
            CacheControl {
                no_store: true,
                ..Default::default()
            },
        );
        let result = acc.unwrap();
        assert!(result.no_store);
        assert!(result.no_cache);
        assert!(!result.is_public);
        assert_eq!(result.max_age, None);
    }

    // three-way merge: first is poisonous, subsequent clean values don't un-poison
    #[test]
    fn three_way_first_poisons_no_recovery() {
        let mut acc = None;
        merge_into(
            &mut acc,
            CacheControl {
                no_cache: true,
                ..Default::default()
            },
        );
        merge_into(
            &mut acc,
            CacheControl {
                is_public: true,
                max_age: Some(300),
                ..Default::default()
            },
        );
        merge_into(
            &mut acc,
            CacheControl {
                is_public: true,
                max_age: Some(200),
                ..Default::default()
            },
        );
        let result = acc.unwrap();
        assert!(result.no_store);
        assert!(result.no_cache);
        assert!(!result.is_public);
    }

    fn make_aggregator(values: &[&str]) -> ResponseHeaderAggregator {
        let mut agg = ResponseHeaderAggregator::default();
        for v in values {
            agg.write(
                &http::header::CACHE_CONTROL,
                &http::HeaderValue::from_str(v).unwrap(),
                HeaderAggregationStrategy::Append,
            );
        }
        agg
    }

    fn cc_value(agg: &ResponseHeaderAggregator) -> Option<String> {
        agg.entries
            .get(&http::header::CACHE_CONTROL)
            .and_then(|(_, vs)| vs.first())
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string())
    }

    #[test]
    fn finalize_force_no_store_forces_no_store() {
        let mut agg = make_aggregator(&["public, max-age=300"]);
        finalize(&mut agg, true, 1);
        assert_eq!(
            cc_value(&agg).as_deref(),
            Some("no-store, no-cache, must-revalidate")
        );
    }

    #[test]
    fn finalize_merges_two_appended_values() {
        let mut agg = make_aggregator(&["public, max-age=300", "public, max-age=60"]);
        finalize(&mut agg, false, 2);
        assert_eq!(cc_value(&agg).as_deref(), Some("public, max-age=60"));
    }

    #[test]
    fn finalize_private_is_preserved() {
        let mut agg = make_aggregator(&["private"]);
        finalize(&mut agg, false, 1);
        assert_eq!(cc_value(&agg).as_deref(), Some("private"));
    }

    #[test]
    fn finalize_user_requirement_private_overrides_public_and_keeps_min_age() {
        let mut agg = make_aggregator(&["public, max-age=100", "private, max-age=50"]);
        finalize(&mut agg, false, 2);
        assert_eq!(cc_value(&agg).as_deref(), Some("private, max-age=50"));
    }

    #[test]
    fn finalize_absent_entry_no_error_leaves_absent() {
        let mut agg = ResponseHeaderAggregator::default();
        finalize(&mut agg, false, 0);
        assert!(!agg.entries.contains_key(&http::header::CACHE_CONTROL));
    }

    // empty string: parse() returns None, acc stays None, entry left unchanged
    #[test]
    fn finalize_empty_string_removes_header() {
        let mut agg = make_aggregator(&[""]);
        finalize(&mut agg, false, 1);
        assert_eq!(cc_value(&agg).as_deref(), None);
    }

    // non-UTF-8: to_str() fails, acc stays None, entry left unchanged
    #[test]
    fn finalize_invalid_utf8_removes_header() {
        let mut agg = ResponseHeaderAggregator::default();
        let invalid = http::HeaderValue::from_bytes(&[0xFF, 0xFE]).unwrap();
        agg.write(
            &http::header::CACHE_CONTROL,
            &invalid,
            HeaderAggregationStrategy::Append,
        );
        finalize(&mut agg, false, 1);
        assert_eq!(cc_value(&agg).as_deref(), None);
    }

    #[test]
    fn finalize_unrecognized_value_poisons() {
        let mut agg = make_aggregator(&["bogus-directive"]);
        finalize(&mut agg, false, 1);
        assert_eq!(cc_value(&agg).as_deref(), Some("no-store, no-cache"));
    }

    #[test]
    fn finalize_skips_an_unrecognized_directive() {
        let mut agg = make_aggregator(&["public, max-age=300, huh"]);
        finalize(&mut agg, false, 1);
        assert_eq!(cc_value(&agg).as_deref(), Some("public, max-age=300"));
        // a quoted list splits into parts, the leftovers are skipped
        let mut agg = make_aggregator(&[r#"no-cache="set-cookie, x-a", max-age=60"#]);
        finalize(&mut agg, false, 1);
        assert_eq!(cc_value(&agg).as_deref(), Some("no-store, no-cache"));
    }

    #[test]
    fn finalize_malformed_max_age_poisons() {
        let mut agg = make_aggregator(&["public, max-age=woof"]);
        finalize(&mut agg, false, 1);
        assert_eq!(cc_value(&agg).as_deref(), Some("no-store, no-cache"));
    }

    // the exact #1172 scenario: no-store next to s-maxage, sibling says public -
    // result must not be cacheable
    #[test]
    fn finalize_no_store_with_s_maxage_not_dropped() {
        let mut agg = make_aggregator(&["no-store, s-maxage=0", "public, max-age=300"]);
        finalize(&mut agg, false, 2);
        assert_eq!(cc_value(&agg).as_deref(), Some("no-store, no-cache"));
    }

    // standard directives are modeled and no longer poison a clean merge
    #[test]
    fn finalize_standard_directives_pass_through() {
        let mut agg = make_aggregator(&[
            "public, max-age=300, s-maxage=600, stale-while-revalidate=30, stale-if-error=60, no-transform, immutable",
        ]);
        finalize(&mut agg, false, 1);
        assert_eq!(
            cc_value(&agg).as_deref(),
            Some("public, max-age=300, s-maxage=600, stale-while-revalidate=30, stale-if-error=60, no-transform, immutable")
        );
    }

    #[test]
    fn finalize_user_requirement_s_maxage_takes_min() {
        let mut agg = make_aggregator(&["public, s-maxage=100", "public, s-maxage=20"]);
        finalize(&mut agg, false, 2);
        assert_eq!(cc_value(&agg).as_deref(), Some("public, s-maxage=20"));
    }

    // durations take the min across subgraphs, independently per directive
    #[test]
    fn finalize_durations_take_min() {
        let mut agg = make_aggregator(&[
            "s-maxage=600, stale-while-revalidate=10, stale-if-error=120",
            "s-maxage=60, stale-while-revalidate=30, stale-if-error=15",
        ]);
        finalize(&mut agg, false, 2);
        assert_eq!(
            cc_value(&agg).as_deref(),
            Some("s-maxage=60, stale-while-revalidate=10, stale-if-error=15")
        );
    }

    // shared caches prefer s-maxage, so mixed inputs use the lower effective lifetime
    #[test]
    fn finalize_mixed_max_age_and_s_maxage_take_shared_min() {
        let mut agg = make_aggregator(&["s-maxage=600", "max-age=100"]);
        finalize(&mut agg, false, 2);
        assert_eq!(cc_value(&agg).as_deref(), Some("max-age=100"));
    }

    // restrictions are OR: one subgraph asking is enough
    #[test]
    fn finalize_restrictions_are_or() {
        let mut agg = make_aggregator(&[
            "max-age=100, no-transform",
            "max-age=200, proxy-revalidate, must-understand",
        ]);
        finalize(&mut agg, false, 2);
        assert_eq!(
            cc_value(&agg).as_deref(),
            Some("max-age=100, proxy-revalidate, must-understand, no-transform")
        );
    }

    // immutable is a grant: dropped unless every subgraph sends it
    #[test]
    fn finalize_immutable_requires_all() {
        let mut agg = make_aggregator(&["max-age=100, immutable", "max-age=100"]);
        finalize(&mut agg, false, 2);
        assert_eq!(cc_value(&agg).as_deref(), Some("max-age=100"));

        let mut agg = make_aggregator(&["max-age=100, immutable", "max-age=100, immutable"]);
        finalize(&mut agg, false, 2);
        assert_eq!(cc_value(&agg).as_deref(), Some("max-age=100, immutable"));
    }

    // poison clears the new fields too
    #[test]
    fn finalize_poison_clears_new_fields() {
        let mut agg = make_aggregator(&[
            "s-maxage=600, stale-while-revalidate=30, no-transform, immutable",
            "no-store",
        ]);
        finalize(&mut agg, false, 2);
        assert_eq!(cc_value(&agg).as_deref(), Some("no-store, no-cache"));
    }

    // malformed duration values on the new directives still poison
    #[test]
    fn finalize_malformed_s_maxage_poisons() {
        let mut agg = make_aggregator(&["public, s-maxage=woof"]);
        finalize(&mut agg, false, 1);
        assert_eq!(cc_value(&agg).as_deref(), Some("no-store, no-cache"));
    }

    // qualified no-cache/private forms are treated as the unqualified restrictive form
    #[test]
    fn finalize_qualified_no_cache_poisons() {
        let mut agg = make_aggregator(&["no-cache=\"set-cookie\", max-age=300"]);
        finalize(&mut agg, false, 1);
        assert_eq!(cc_value(&agg).as_deref(), Some("no-store, no-cache"));
    }

    #[test]
    fn finalize_absent_entry_with_force_no_store_absent() {
        let mut agg = ResponseHeaderAggregator::default();
        finalize(&mut agg, true, 0);
        assert!(!agg.entries.contains_key(&http::header::CACHE_CONTROL));
    }

    #[test]
    fn finalize_no_store_when_silent_subgraph() {
        // one subgraph sent a lifetime, one sent nothing - nothing may be cached
        for value in [
            "public, max-age=200",
            "public, max-age=100, immutable",
            "public",
        ] {
            let mut agg = make_aggregator(&[value]);
            finalize(&mut agg, false, 2);
            assert_eq!(
                cc_value(&agg).as_deref(),
                Some("no-store, no-cache, must-revalidate"),
                "{value}"
            );
        }
        // everyone spoke, the grant holds
        let mut agg = make_aggregator(&["public, max-age=100"]);
        finalize(&mut agg, false, 1);
        assert_eq!(cc_value(&agg).as_deref(), Some("public, max-age=100"));
    }
}

#[cfg(test)]
mod store_decision_tests {
    use super::*;

    fn decision_with(
        cache_control: Option<&'static str>,
        extra: &[(&'static str, &'static str)],
        had_credentials: bool,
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
            hints: None,
        })
    }

    /// Each refusal says why, for the `writes_total` metric.
    #[test]
    fn refusals_carry_their_reason() {
        use ResponseCacheWrite::*;
        for (cache_control, extra, reason) in [
            (None, &[][..], NoLifetime),
            (Some("max-age=0, no-store"), &[], NoStore),
            (Some("no-cache"), &[], NoStore),
            (Some("max-age=60"), &[("set-cookie", "a=b")], SetCookie),
            (Some("max-age=60"), &[("age", "60")], Expired),
            (Some("max-age=60"), &[("age", "soon")], Expired),
            (Some("max-age=60"), &[("vary", "x-tenant")], Vary),
            (Some("max-age=60"), &[("vary", "*")], Vary),
            (Some("x-vendor-only"), &[], NoStore),
        ] {
            let decision = decision_with(cache_control, extra, false);
            assert!(decision.store.is_none(), "{cache_control:?} {extra:?}");
            assert_eq!(
                decision.refused,
                Some(reason),
                "{cache_control:?} {extra:?}"
            );
        }
        let stored = decision_with(Some("max-age=60"), &[("vary", "accept-language")], false);
        assert!(stored.store.is_some());
        assert_eq!(stored.refused, None);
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

    fn with_hints(
        cache_control: Option<&'static str>,
        max_age: Option<u32>,
        complete: bool,
        private: bool,
    ) -> StoreDecision {
        let mut headers = HeaderMap::new();
        if let Some(value) = cache_control {
            headers.insert(http::header::CACHE_CONTROL, HeaderValue::from_static(value));
        }
        decide(&StoreInput {
            status: Some(StatusCode::OK),
            response_headers: Some(&headers),
            had_credentials: false,
            fallback_ttl: None,
            key_headers: &[],
            hints: Some(HintSummary {
                hint: crate::response_cache::lifetimes::Hint { max_age, private },
                complete,
            }),
        })
    }

    fn client(decision: &StoreDecision) -> Option<&str> {
        decision
            .client_header
            .as_ref()
            .map(|value| value.to_str().unwrap())
    }

    #[test]
    fn directives_lower_the_header_lifetime() {
        let decision = with_hints(
            Some("public, max-age=60, s-maxage=90"),
            Some(30),
            true,
            false,
        );
        let lifetime = decision.store.as_ref().unwrap().lifetime(Some(30)).unwrap();
        assert_eq!(lifetime.ttl, Duration::from_secs(30));
        // the header's durations go, max-age says what's left
        assert_eq!(client(&decision), Some("public, max-age=30"));
        // a higher directive leaves the header alone
        let decision = with_hints(Some("max-age=60"), Some(90), true, false);
        assert_eq!(
            decision
                .store
                .as_ref()
                .unwrap()
                .lifetime(Some(90))
                .unwrap()
                .ttl,
            Duration::from_secs(60)
        );
        assert_eq!(client(&decision), None);
    }

    #[test]
    fn a_directive_alone_is_enough_but_never_beats_no_store() {
        let decision = with_hints(None, Some(30), true, false);
        assert_eq!(client(&decision), Some("max-age=30"));
        assert!(!decision.private);
        // a header without a lifetime takes the directive's
        let decision = with_hints(Some("must-understand"), Some(30), true, false);
        assert_eq!(client(&decision), Some("max-age=30, must-understand"));
        assert!(with_hints(Some("no-store"), Some(30), true, false)
            .store
            .is_none());
        // PRIVATE makes the fetch private
        let decision = with_hints(None, Some(30), true, true);
        assert!(decision.private && !decision.header_private);
        assert_eq!(client(&decision), Some("private, max-age=30"));
        // an entry without a max-age leaves the client without a lifetime
        let decision = with_hints(None, Some(30), false, false);
        assert!(decision.store.is_some());
        assert_eq!(client(&decision), None);
        // nothing at all isn't stored
        assert!(with_hints(None, None, false, false).store.is_none());
    }

    #[test]
    fn a_silent_private_fetch_stays_silent() {
        // the merge turns the silence into no-store, a made-up `private` would hide it
        let decision = decision_with(None, &[], true);
        assert!(decision.private);
        assert!(decision.client_header.is_none());
    }

    #[test]
    fn repeated_lifetimes_keep_the_lowest_and_quotes_are_read() {
        assert_eq!(ttl("max-age=10, max-age=600"), Some(10));
        assert_eq!(ttl("max-age=600, max-age=10"), Some(10));
        let mut headers = HeaderMap::new();
        headers.append(
            http::header::CACHE_CONTROL,
            HeaderValue::from_static("max-age=600"),
        );
        headers.append(
            http::header::CACHE_CONTROL,
            HeaderValue::from_static("max-age=10"),
        );
        assert_eq!(parse_response_header(&headers).unwrap().max_age, Some(10));
        assert_eq!(ttl(r#"max-age="60""#), Some(60));
        assert_eq!(ttl(r#"max-age="6x""#), None);
    }

    #[test]
    fn client_header_on_a_miss() {
        let header = |cc, auth| decision_with(Some(cc), &[], auth).client_header;
        // the fallback lifetime is written out
        assert_eq!(header("public", false).unwrap(), "public, max-age=30");
        // a private fetch says so
        assert_eq!(header("max-age=60", true).unwrap(), "private, max-age=60");
        // anything else keeps the subgraph's header
        assert!(header("public, max-age=60", false).is_none());
    }

    #[test]
    fn client_header_on_a_miss_is_net_of_age() {
        let header = |cc, age| {
            decision_with(Some(cc), &[("age", age)], false)
                .client_header
                .unwrap()
        };
        // what the hits after it will say
        assert_eq!(header("public, max-age=60", "50"), "public, max-age=10");
        assert_eq!(
            header("max-age=60, s-maxage=30", "20"),
            "max-age=40, s-maxage=10"
        );
        assert_eq!(header("public", "10"), "public, max-age=20");
        // too old to store, and too old for the client to keep
        assert_eq!(header("public, max-age=60", "60"), "public, max-age=0");
        assert_eq!(header("private, max-age=60", "50"), "private, max-age=10");
        // an `Age` of 0 changes nothing
        assert!(decision_with(Some("max-age=60"), &[("age", "0")], false)
            .client_header
            .is_none());
    }

    fn ttl(cache_control: &'static str) -> Option<u64> {
        decision_with(Some(cache_control), &[], false)
            .ttl()
            .map(|d| d.as_secs())
    }

    #[test]
    fn lifetimes() {
        assert_eq!(ttl("max-age=60"), Some(60));
        assert_eq!(ttl("public, max-age=60, s-maxage=10"), Some(10));
        // the selected lifetime of 0 refuses, it doesn't fall through
        assert_eq!(ttl("max-age=60, s-maxage=0"), None);
        assert_eq!(ttl("max-age=0, s-maxage=60"), Some(60));
        assert_eq!(ttl("public"), Some(30));
        assert!(decision_with(Some("public"), &[], false)
            .store
            .is_some_and(|store| store.from_fallback));
        assert_eq!(ttl("stale-if-error=60"), Some(30));
        assert_eq!(ttl("immutable"), None);
        assert_eq!(ttl("no-store, max-age=60"), None);
        assert_eq!(ttl("no-cache=\"Set-Cookie\", max-age=60"), None);
        // an unknown directive is skipped, a header of only unknown ones is refused
        assert_eq!(ttl("max-age=60, cdn-cache-control=60"), Some(60));
        assert_eq!(ttl("cdn-cache-control=60"), None);
        assert_eq!(ttl("max-age=abc"), None);
        assert_eq!(decision_with(None, &[], false).ttl(), None);
    }

    #[test]
    fn age_is_subtracted() {
        assert_eq!(
            decision_with(Some("max-age=60"), &[("age", "20")], false)
                .ttl()
                .map(|d| d.as_secs()),
            Some(40)
        );
        assert_eq!(
            decision_with(Some("max-age=60"), &[("age", "60")], false).ttl(),
            None
        );
        assert_eq!(
            decision_with(Some("max-age=60"), &[("age", "abc")], false).ttl(),
            None
        );
    }

    #[test]
    fn credentials_make_it_private_unless_shareable() {
        let private = decision_with(Some("max-age=60"), &[], true);
        assert!(private.private && private.ttl().is_some());
        assert!(!decision_with(Some("public, max-age=60"), &[], true).private);
        assert!(!decision_with(Some("s-maxage=60"), &[], true).private);
        assert!(!decision_with(Some("max-age=60, must-revalidate"), &[], true).private);
        assert!(decision_with(Some("private, max-age=60"), &[], false).private);
        // still private for the client header when nothing is stored
        assert!(decision_with(None, &[], true).private);
    }

    #[test]
    fn set_cookie_is_never_stored() {
        let cookie = [("set-cookie", "session=abc")];
        assert!(decision_with(Some("public, max-age=60"), &cookie, false)
            .store
            .is_none());
        // a directive alone doesn't store it either
        let mut headers = HeaderMap::new();
        headers.insert(http::header::SET_COOKIE, HeaderValue::from_static("a=b"));
        let hinted = decide(&StoreInput {
            status: Some(StatusCode::OK),
            response_headers: Some(&headers),
            had_credentials: false,
            fallback_ttl: None,
            key_headers: &[],
            hints: Some(HintSummary {
                hint: crate::response_cache::lifetimes::Hint {
                    max_age: Some(60),
                    private: false,
                },
                complete: true,
            }),
        });
        assert!(hinted.store.is_none());
        assert!(decision_with(Some("public, max-age=60"), &[], false)
            .store
            .is_some());
    }

    #[test]
    fn vary_must_be_covered_by_key_headers() {
        let vary = |value| decision_with(Some("max-age=60"), &[("vary", value)], false).ttl();
        assert!(vary("Accept-Language, accept-encoding").is_some());
        assert!(vary("*").is_none());
        assert!(vary("x-tenant").is_none());
    }

    #[test]
    fn non_2xx_isnt_stored() {
        let mut headers = HeaderMap::new();
        headers.insert(
            http::header::CACHE_CONTROL,
            HeaderValue::from_static("max-age=60"),
        );
        let decision = decide(&StoreInput {
            status: Some(StatusCode::INTERNAL_SERVER_ERROR),
            response_headers: Some(&headers),
            had_credentials: false,
            fallback_ttl: None,
            key_headers: &[],
            hints: None,
        });
        assert!(decision.ttl().is_none());
    }

    #[test]
    fn privatized_header_keeps_lifetimes() {
        let mut headers = HeaderMap::new();
        headers.insert(
            http::header::CACHE_CONTROL,
            HeaderValue::from_static("public, max-age=60"),
        );
        assert_eq!(
            privatized_header(Some(&headers)).unwrap(),
            "private, max-age=60"
        );
        // silence stays silence, the merge makes it no-store
        assert!(privatized_header(None).is_none());
        assert!(privatized_header(Some(&HeaderMap::new())).is_none());
        headers.insert(
            http::header::CACHE_CONTROL,
            HeaderValue::from_static("private"),
        );
        assert!(privatized_header(Some(&headers)).is_none());
    }
}

// the merge's rules checked on random headers instead of picked examples: the order of
// the parts never matters, and the result is never more cacheable than any part
#[cfg(test)]
mod merge_properties {
    use super::*;
    use rand::{rngs::StdRng, RngExt, SeedableRng};

    const ROUNDS: usize = 20_000;

    // few distinct values, so ties and zeros come up often
    fn duration(rng: &mut StdRng) -> Option<u32> {
        [None, None, Some(0), Some(1), Some(30), Some(60)][rng.random_range(0..6)]
    }

    fn random(rng: &mut StdRng) -> CacheControl {
        // no-store and no-cache rarely, or nearly every merge is poisoned
        CacheControl {
            no_store: rng.random_ratio(1, 12),
            no_cache: rng.random_ratio(1, 12),
            must_revalidate: rng.random(),
            proxy_revalidate: rng.random(),
            must_understand: rng.random(),
            no_transform: rng.random(),
            immutable: rng.random(),
            is_private: rng.random_ratio(1, 4),
            is_public: rng.random(),
            max_age: duration(rng),
            s_maxage: duration(rng),
            stale_while_revalidate: duration(rng),
            stale_if_error: duration(rng),
        }
    }

    fn merged(parts: &[CacheControl]) -> CacheControl {
        let mut acc = None;
        for part in parts {
            merge_into(&mut acc, part.clone());
        }
        acc.unwrap()
    }

    fn poisoned(cc: &CacheControl) -> bool {
        cc.no_store || cc.no_cache
    }

    // how long a shared cache (a CDN) may keep it, by RFC 9111: s-maxage over max-age
    fn shared(cc: &CacheControl) -> Option<u32> {
        cc.s_maxage.or(cc.max_age)
    }

    fn check(seed: u64, ok: bool, what: &str, parts: &[CacheControl], got: &CacheControl) {
        assert!(
            ok,
            "{what} (seed {seed})\nparts: {parts:#?}\nmerged: {got:#?}"
        );
    }

    #[test]
    fn order_does_not_matter() {
        let mut rng = StdRng::seed_from_u64(1);
        for seed in 0..ROUNDS as u64 {
            let (a, b, c) = (random(&mut rng), random(&mut rng), random(&mut rng));
            let parts = [a.clone(), b.clone(), c.clone()];
            let abc = merged(&parts);
            check(
                seed,
                merged(&[a.clone(), b.clone()]) == merged(&[b.clone(), a.clone()]),
                "a+b != b+a",
                &parts,
                &abc,
            );
            check(
                seed,
                abc == merged(&[c.clone(), b.clone(), a.clone()]),
                "a+b+c != c+b+a",
                &parts,
                &abc,
            );
            check(
                seed,
                abc == merged(&[a.clone(), merged(&[b.clone(), c.clone()])]),
                "(a+b)+c != a+(b+c)",
                &parts,
                &abc,
            );
            let twice = merged(&[abc.clone(), abc.clone()]);
            check(
                seed,
                twice == merged(&[twice.clone(), abc.clone()]),
                "merging the result again changed it",
                &parts,
                &abc,
            );
        }
    }

    #[test]
    fn never_more_cacheable_than_a_part() {
        let mut rng = StdRng::seed_from_u64(2);
        for seed in 0..ROUNDS as u64 {
            let parts: Vec<_> = (0..rng.random_range(2..5))
                .map(|_| random(&mut rng))
                .collect();
            let m = merged(&parts);
            if parts.iter().any(poisoned) {
                check(
                    seed,
                    poisoned(&m),
                    "a no-store part didn't make it no-store",
                    &parts,
                    &m,
                );
                continue;
            }
            check(seed, !poisoned(&m), "no-store out of nowhere", &parts, &m);
            for p in &parts {
                check(
                    seed,
                    !p.is_private || m.is_private,
                    "a private part, but not private",
                    &parts,
                    &m,
                );
                check(
                    seed,
                    !m.is_public || p.is_public,
                    "public, but a part wasn't",
                    &parts,
                    &m,
                );
                check(
                    seed,
                    !m.immutable || p.immutable,
                    "immutable, but a part wasn't",
                    &parts,
                    &m,
                );
                check(
                    seed,
                    !p.must_revalidate || m.must_revalidate,
                    "lost must-revalidate",
                    &parts,
                    &m,
                );
                check(
                    seed,
                    !p.no_transform || m.no_transform,
                    "lost no-transform",
                    &parts,
                    &m,
                );
                let within = |merged: Option<u32>, part: Option<u32>| {
                    part.is_none_or(|part| merged.is_some_and(|m| m <= part))
                };
                check(
                    seed,
                    within(m.max_age, p.max_age),
                    "max-age longer than a part's",
                    &parts,
                    &m,
                );
                check(
                    seed,
                    within(shared(&m), shared(p)),
                    "a CDN may keep it longer than a part allows",
                    &parts,
                    &m,
                );
                check(
                    seed,
                    within(m.stale_while_revalidate, p.stale_while_revalidate),
                    "stale-while-revalidate longer than a part's",
                    &parts,
                    &m,
                );
                check(
                    seed,
                    within(m.stale_if_error, p.stale_if_error),
                    "stale-if-error longer than a part's",
                    &parts,
                    &m,
                );
            }
            // the shared lifetime is the shortest part's, not shorter either
            let shortest = parts.iter().filter_map(shared).min();
            check(
                seed,
                shared(&m) == shortest,
                "shared lifetime isn't the shortest part's",
                &parts,
                &m,
            );
        }
    }

    #[test]
    fn header_reads_back_the_same() {
        let mut rng = StdRng::seed_from_u64(3);
        for seed in 0..ROUNDS as u64 {
            let parts = [random(&mut rng), random(&mut rng)];
            let m = merged(&parts);
            let header = to_header_value(&m);
            if header.is_empty() {
                continue;
            }
            let back = parse(&header).unwrap();
            check(
                seed,
                merged(&[back.clone(), back]) == merged(&[m.clone(), m.clone()]),
                &format!("'{header}' reads back differently"),
                &parts,
                &m,
            );
        }
    }

    #[test]
    fn aging_never_stretches_or_shares() {
        let mut rng = StdRng::seed_from_u64(4);
        for seed in 0..ROUNDS as u64 {
            let parts = [random(&mut rng)];
            let cc = &parts[0];
            let elapsed = rng.random_range(0..90);
            let private = rng.random();
            let got = aged(cc, elapsed, 0, false, private);
            check(
                seed,
                got.max_age <= cc.max_age && got.s_maxage <= cc.s_maxage,
                "aging made it live longer",
                &parts,
                &got,
            );
            check(
                seed,
                !private || (got.is_private && !got.is_public),
                "aged private answer can be shared",
                &parts,
                &got,
            );
        }
    }
}
