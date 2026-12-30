use crate::executor::headers::{
    plan::HeaderAggregationStrategy, response::ResponseHeaderAggregator,
};
use crate::telemetry::logging::targets;
use http::{HeaderMap, HeaderValue};
use smallvec::SmallVec;
use std::fmt::Write as _;
use tracing::{debug, warn};

lazy_static::lazy_static! {
    static ref NO_STORE_HEADER_VALUE: HeaderValue =
        HeaderValue::from_static("no-store, no-cache, must-revalidate");
}

/// A parsed `Cache-Control` header. Public only for the response cache's benchmarks and
/// memory test, not part of the API.
#[doc(hidden)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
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
    pub(crate) fn make_private(&mut self) {
        self.is_private = true;
        self.is_public = false;
    }
}

pub(crate) fn poison() -> CacheControl {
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

/// Splits on the commas outside quoted strings (RFC 9110 5.6.4), so what's inside one is never
/// read as a directive. `None` when the quoting is broken: a quoted string that isn't the whole
/// value after `=`, or that never closes.
fn split_directives(header: &str) -> Option<SmallVec<[&str; 8]>> {
    let mut parts = SmallVec::new();
    let mut start = 0;
    let (mut quoted, mut escaped, mut closed) = (false, false, false);
    // the last byte that isn't whitespace
    let mut last = b',';
    for (index, byte) in header.bytes().enumerate() {
        if quoted {
            match byte {
                _ if escaped => escaped = false,
                b'\\' => escaped = true,
                b'"' => (quoted, closed) = (false, true),
                _ => {}
            }
            continue;
        }
        match byte {
            b' ' | b'\t' => continue,
            b',' => {
                parts.push(&header[start..index]);
                start = index + 1;
                closed = false;
            }
            _ if closed => return None,
            b'"' if last == b'=' => quoted = true,
            b'"' => return None,
            _ => {}
        }
        last = byte;
    }
    if quoted {
        return None;
    }
    parts.push(&header[start..]);
    Some(parts)
}

pub(crate) fn parse(header: &str) -> Option<CacheControl> {
    let trimmed = header.trim();
    if trimmed.is_empty() {
        return None;
    }

    let mut p = CacheControl::default();
    let mut known = false;

    let Some(parts) = split_directives(trimmed) else {
        warn!(target: targets::CACHE_CONTROL, "cache-control has a broken quoted string");
        return Some(poison());
    };
    for part in parts {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let (token, value) = match part.split_once('=') {
            Some((t, v)) => (t.trim(), Some(v.trim())),
            None => (part, None),
        };
        // headers are nearly always lowercase already
        let token_lower: std::borrow::Cow<str> = if token.bytes().any(|b| b.is_ascii_uppercase()) {
            token.to_ascii_lowercase().into()
        } else {
            token.into()
        };
        match &*token_lower {
            "no-store" => p.no_store = true,
            // note: no-cache may carry a field list (no-cache="set-cookie"); we treat the
            // qualified form as the unqualified, more restrictive one. same for private below.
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
                let slot = match &*token_lower {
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

pub(crate) fn merge_into(acc: &mut Option<CacheControl>, incoming: CacheControl) {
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

pub(crate) fn to_header_value(p: &CacheControl) -> String {
    if p.no_store || p.no_cache {
        return "no-store, no-cache".to_string();
    }
    let mut out = String::with_capacity(64);
    let mut add = |directive: &str, value: Option<u32>| {
        if !out.is_empty() {
            out.push_str(", ");
        }
        out.push_str(directive);
        if let Some(value) = value {
            let _ = write!(out, "={value}");
        }
    };
    if p.is_private {
        add("private", None);
    } else if p.is_public {
        add("public", None);
    }
    for (directive, value) in [
        ("max-age", p.max_age),
        ("s-maxage", p.s_maxage),
        ("stale-while-revalidate", p.stale_while_revalidate),
        ("stale-if-error", p.stale_if_error),
    ] {
        if value.is_some() {
            add(directive, value);
        }
    }
    for (directive, set) in [
        ("must-revalidate", p.must_revalidate),
        ("proxy-revalidate", p.proxy_revalidate),
        ("must-understand", p.must_understand),
        ("no-transform", p.no_transform),
        ("immutable", p.immutable),
    ] {
        if set {
            add(directive, None);
        }
    }
    out
}

/// The parsed `Cache-Control` of a response, every value joined. `None` when it's missing or
/// empty.
pub(crate) fn parse_response_header(headers: &HeaderMap) -> Option<CacheControl> {
    parse_values(headers.get_all(http::header::CACHE_CONTROL))
}

/// Several `Cache-Control` values read as one header.
pub(crate) fn parse_values<'a>(
    values: impl IntoIterator<Item = &'a HeaderValue>,
) -> Option<CacheControl> {
    let mut values = values.into_iter();
    let first = values.next()?;
    // nearly always one value, read without a copy
    let Some(second) = values.next() else {
        return first.to_str().map_or(Some(poison()), parse);
    };
    let mut joined = String::new();
    for value in [first, second].into_iter().chain(values) {
        let Ok(value) = value.to_str() else {
            return Some(poison());
        };
        // a quote left open on one line would take in the next one's directives
        if split_directives(value).is_none() {
            return Some(poison());
        }
        if !joined.is_empty() {
            joined.push(',');
        }
        joined.push_str(value);
    }
    parse(&joined)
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
///    A subgraph that returned bytes but omitted `Cache-Control` entirely is noted as
///    the propagation rules run over its response (`silent_response`), with
///    `total_responses` (the number of all subgraphs whose response counts) as a
///    backstop, and makes the whole result `no-store, no-cache, must-revalidate`, because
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
    let silent_response = aggregator.silent_response;
    let Some((_, values)) = aggregator.entries.get(&http::header::CACHE_CONTROL) else {
        // there's no cache-control headers anywhere, so nothing to merge or poison - just leave it absent
        return;
    };

    // a subgraph that returned bytes without any `Cache-Control` didn't allow caching its
    // data, and silence is not consent
    // the count covers responses that never reached the propagation rules
    if force_no_store || silent_response || total_responses > values.len() {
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

    // merges of parsed headers, by the header they serialize to. "" stands for a part
    // without any directive
    #[test]
    fn merge_examples() {
        let cases: &[(&str, &[&str], &str)] = &[
            // max-age takes the shortest present value
            (
                "max_age_takes_min",
                &["max-age=500", "max-age=300"],
                "max-age=300",
            ),
            (
                "max_age_takes_min_other_direction",
                &["max-age=100", "max-age=999"],
                "max-age=100",
            ),
            ("max_age_existing_only", &["max-age=200", ""], "max-age=200"),
            ("max_age_incoming_only", &["", "max-age=60"], "max-age=60"),
            ("max_age_neither", &["", ""], ""),
            // public is a grant: every part must send it
            ("public_both_public", &["public", "public"], "public"),
            (
                "public_stripped_when_incoming_not_public",
                &["public", ""],
                "",
            ),
            ("public_neither", &["", ""], ""),
            // must-revalidate is a restriction: one part is enough
            (
                "must_revalidate_from_incoming",
                &["", "must-revalidate"],
                "must-revalidate",
            ),
            (
                "must_revalidate_from_existing",
                &["must-revalidate", ""],
                "must-revalidate",
            ),
            ("must_revalidate_neither", &["", ""], ""),
            (
                "must_revalidate_cleared_on_poison",
                &["must-revalidate", "no-store"],
                "no-store, no-cache",
            ),
            (
                "three_way_all_public",
                &[
                    "public, max-age=300",
                    "public, max-age=200",
                    "public, max-age=500",
                ],
                "public, max-age=200",
            ),
            (
                "three_way_one_not_public",
                &["public, max-age=300", "max-age=100", "public, max-age=200"],
                "max-age=100",
            ),
            (
                "three_way_third_poisons",
                &["public, max-age=300", "public, max-age=200", "no-store"],
                "no-store, no-cache",
            ),
            (
                "three_way_first_poisons_no_recovery",
                &["no-cache", "public, max-age=300", "public, max-age=200"],
                "no-store, no-cache",
            ),
        ];
        for (name, parts, expected) in cases {
            let mut acc = None;
            for part in *parts {
                let cc = if part.is_empty() {
                    CacheControl::default()
                } else {
                    parse(part).unwrap()
                };
                merge_into(&mut acc, cc);
            }
            assert_eq!(to_header_value(&acc.unwrap()), *expected, "{name}");
        }
    }

    // commas and directive names inside a quoted string belong to that value
    #[test]
    fn quoted_values_are_one_token() {
        for (header, expected) in [
            (r#"max-age=60, vendor="foo, public, bar""#, "max-age=60"),
            (
                r#"max-age=60, vendor="s-maxage=9, must-revalidate""#,
                "max-age=60",
            ),
            (r#"vendor="a \" , public", max-age=60"#, "max-age=60"),
            (
                r#"max-age=60, private="set-cookie, x-a""#,
                "private, max-age=60",
            ),
            (
                r#"no-cache="set-cookie, x-a", max-age=60"#,
                "no-store, no-cache",
            ),
            // broken quoting can't be trusted
            (r#"max-age=60, vendor="foo, private"#, "no-store, no-cache"),
            (r#"max-age=60, vendor=a"b, public"#, "no-store, no-cache"),
            (r#"max-age=60, vendor="a"b, public"#, "no-store, no-cache"),
        ] {
            assert_eq!(
                to_header_value(&parse(header).unwrap()),
                expected,
                "{header}"
            );
        }
        // a quote left open on one line can't take in the next line's directives
        let lines = [
            HeaderValue::from_static(r#"max-age=60, vendor="x"#),
            HeaderValue::from_static(r#"private, y""#),
        ];
        assert_eq!(parse_values(&lines), Some(poison()));
    }

    const FORBIDDEN: Option<&str> = Some("no-store, no-cache, must-revalidate");
    const POISONED: Option<&str> = Some("no-store, no-cache");

    struct Finalize {
        name: &'static str,
        values: &'static [&'static [u8]],
        force_no_store: bool,
        total: usize,
        expected: Option<&'static str>,
    }

    // `finalize` over the values the subgraphs sent, `None` when the header ends up absent
    #[test]
    fn finalize_examples() {
        let case = |name: &'static str,
                    values: &'static [&'static [u8]],
                    total: usize,
                    expected: Option<&'static str>| Finalize {
            name,
            values,
            force_no_store: false,
            total,
            expected,
        };
        let cases = [
            Finalize {
                force_no_store: true,
                ..case(
                    "force_no_store_forces_no_store",
                    &[b"public, max-age=300"],
                    1,
                    FORBIDDEN,
                )
            },
            case(
                "merges_two_appended_values",
                &[b"public, max-age=300", b"public, max-age=60"],
                2,
                Some("public, max-age=60"),
            ),
            case("private_is_preserved", &[b"private"], 1, Some("private")),
            case(
                "user_requirement_private_overrides_public_and_keeps_min_age",
                &[b"public, max-age=100", b"private, max-age=50"],
                2,
                Some("private, max-age=50"),
            ),
            case("absent_entry_no_error_leaves_absent", &[], 0, None),
            Finalize {
                force_no_store: true,
                ..case("absent_entry_with_force_no_store_absent", &[], 0, None)
            },
            // parse() returns None, nothing merges, the header is removed
            case("empty_string_removes_header", &[b""], 1, None),
            // to_str() fails, nothing merges, the header is removed
            case("invalid_utf8_removes_header", &[&[0xFF, 0xFE]], 1, None),
            case("unrecognized_value_poisons", &[b"bogus-directive"], 1, POISONED),
            case(
                "skips_an_unrecognized_directive",
                &[b"public, max-age=300, huh"],
                1,
                Some("public, max-age=300"),
            ),
            case(
                "qualified_no_cache_with_a_list_poisons",
                &[br#"no-cache="set-cookie, x-a", max-age=60"#],
                1,
                POISONED,
            ),
            case("malformed_max_age_poisons", &[b"public, max-age=woof"], 1, POISONED),
            case("malformed_s_maxage_poisons", &[b"public, s-maxage=woof"], 1, POISONED),
            // qualified no-cache is treated as the unqualified restrictive form
            case(
                "qualified_no_cache_poisons",
                &[b"no-cache=\"set-cookie\", max-age=300"],
                1,
                POISONED,
            ),
            // the exact #1172 scenario: no-store next to s-maxage, sibling says public
            case(
                "no_store_with_s_maxage_not_dropped",
                &[b"no-store, s-maxage=0", b"public, max-age=300"],
                2,
                POISONED,
            ),
            case(
                "poison_clears_new_fields",
                &[
                    b"s-maxage=600, stale-while-revalidate=30, no-transform, immutable",
                    b"no-store",
                ],
                2,
                POISONED,
            ),
            // one subgraph sent a lifetime, one sent nothing - nothing may be cached
            case(
                "no_store_when_silent_subgraph",
                &[b"public, max-age=200"],
                2,
                FORBIDDEN,
            ),
            case(
                "standard_directives_pass_through",
                &[b"public, max-age=300, s-maxage=600, stale-while-revalidate=30, stale-if-error=60, no-transform, immutable"],
                1,
                Some("public, max-age=300, s-maxage=600, stale-while-revalidate=30, stale-if-error=60, no-transform, immutable"),
            ),
            case(
                "user_requirement_s_maxage_takes_min",
                &[b"public, s-maxage=100", b"public, s-maxage=20"],
                2,
                Some("public, s-maxage=20"),
            ),
            // durations take the min across subgraphs, independently per directive
            case(
                "durations_take_min",
                &[
                    b"s-maxage=600, stale-while-revalidate=10, stale-if-error=120",
                    b"s-maxage=60, stale-while-revalidate=30, stale-if-error=15",
                ],
                2,
                Some("s-maxage=60, stale-while-revalidate=10, stale-if-error=15"),
            ),
            // shared caches prefer s-maxage, so mixed inputs use the lower effective lifetime
            case(
                "mixed_max_age_and_s_maxage_take_shared_min",
                &[b"s-maxage=600", b"max-age=100"],
                2,
                Some("max-age=100"),
            ),
            // a shorter shared lifetime than max-age has to be said with s-maxage
            case(
                "s_maxage_kept_when_below_max_age",
                &[b"max-age=300", b"s-maxage=60"],
                2,
                Some("max-age=300, s-maxage=60"),
            ),
            // restrictions are OR: one subgraph asking is enough
            case(
                "restrictions_are_or",
                &[
                    b"max-age=100, no-transform",
                    b"max-age=200, proxy-revalidate, must-understand",
                ],
                2,
                Some("max-age=100, proxy-revalidate, must-understand, no-transform"),
            ),
            // immutable is a grant: dropped unless every subgraph sends it
            case(
                "immutable_requires_all",
                &[b"max-age=100, immutable", b"max-age=100"],
                2,
                Some("max-age=100"),
            ),
            case(
                "immutable_kept_when_all_send_it",
                &[b"max-age=100, immutable", b"max-age=100, immutable"],
                2,
                Some("max-age=100, immutable"),
            ),
        ];
        for c in cases {
            let mut agg = ResponseHeaderAggregator::default();
            for v in c.values {
                agg.write(
                    &http::header::CACHE_CONTROL,
                    &http::HeaderValue::from_bytes(v).unwrap(),
                    HeaderAggregationStrategy::Append,
                );
            }
            finalize(&mut agg, c.force_no_store, c.total);
            let got = agg
                .entries
                .get(&http::header::CACHE_CONTROL)
                .map(|(_, vs)| {
                    assert_eq!(vs.len(), 1, "{}: more than one value", c.name);
                    vs[0].to_str().unwrap()
                });
            assert_eq!(got, c.expected, "{}", c.name);
        }
    }
}

// the merge's rules checked on random headers instead of picked examples: the order of
// the parts never matters, and the result is never more cacheable than any part
#[cfg(test)]
mod merge_properties {
    use super::*;
    use rand::{rngs::StdRng, RngExt, SeedableRng};

    const ROUNDS: usize = 3_000;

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
            merge_into(&mut acc, *part);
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
            let parts = [a, b, c];
            let abc = merged(&parts);
            let twice = merged(&[abc, abc]);
            for (ok, what) in [
                (merged(&[a, b]) == merged(&[b, a]), "a+b != b+a"),
                (abc == merged(&[c, b, a]), "a+b+c != c+b+a"),
                (abc == merged(&[a, merged(&[b, c])]), "(a+b)+c != a+(b+c)"),
                (
                    twice == merged(&[twice, abc]),
                    "merging the result again changed it",
                ),
            ] {
                check(seed, ok, what, &parts, &abc);
            }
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
            let within = |merged: Option<u32>, part: Option<u32>| {
                part.is_none_or(|part| merged.is_some_and(|m| m <= part))
            };
            for p in &parts {
                for (ok, what) in [
                    (
                        !p.is_private || m.is_private,
                        "a private part, but not private",
                    ),
                    (!m.is_public || p.is_public, "public, but a part wasn't"),
                    (!m.immutable || p.immutable, "immutable, but a part wasn't"),
                    (
                        !p.must_revalidate || m.must_revalidate,
                        "lost must-revalidate",
                    ),
                    (!p.no_transform || m.no_transform, "lost no-transform"),
                    (within(m.max_age, p.max_age), "max-age longer than a part's"),
                    (
                        within(shared(&m), shared(p)),
                        "a CDN may keep it longer than a part allows",
                    ),
                    (
                        within(m.stale_while_revalidate, p.stale_while_revalidate),
                        "stale-while-revalidate longer than a part's",
                    ),
                    (
                        within(m.stale_if_error, p.stale_if_error),
                        "stale-if-error longer than a part's",
                    ),
                ] {
                    check(seed, ok, what, &parts, &m);
                }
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
                merged(&[back, back]) == merged(&[m, m]),
                &format!("'{header}' reads back differently"),
                &parts,
                &m,
            );
        }
    }
}
