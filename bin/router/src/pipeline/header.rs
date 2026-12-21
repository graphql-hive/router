use crate::executor::projection::defer::IncrementalFormat;
use crate::pipeline::multipart_subscribe::{
    APOLLO_MULTIPART_HTTP_CONTENT_TYPE, INCREMENTAL_DELIVERY_CONTENT_TYPE,
    INCREMENTAL_DELIVERY_DEFER_CONTENT_TYPE, INCREMENTAL_DELIVERY_LEGACY_DEFER_CONTENT_TYPE,
};
use crate::pipeline::sse::SSE_HEADER;
use crate::telemetry::logging::targets;
use headers_accept::Accept;
use http::{header::ACCEPT, Method};
use mediatype::{
    names::{HTML, TEXT},
    MediaType, Name, ReadParams,
};
use ntex::web::HttpRequest;
use std::str::FromStr;
use std::sync::LazyLock;
use strum::{AsRefStr, EnumIter, EnumString, IntoEnumIterator, IntoStaticStr};
use tracing::warn;

use crate::pipeline::error::{ClientPipelineError, PipelineError};

/// Non-GraphQL content type, used to detect if the client can accept Laboratory responses.
pub const TEXT_HTML_MIME: &str = "text/html";

// IMPORTANT: make sure that the serialized string representations are valid because
//            there is an unwrap in the SingleContentType::media_types() method.
/// Non-streamable (single) content types for GraphQL responses.
#[derive(PartialEq, Default, Debug, Clone, IntoStaticStr, EnumString, AsRefStr, EnumIter)]
pub enum SingleContentType {
    // The order of the variants here matters for negotiation with `Accept: */*`.
    /// Legacy GraphQL over HTTP (`application/json`)
    ///
    /// Default for regular queries and mutations.
    ///
    /// Read more: https://graphql.github.io/graphql-over-http
    #[default]
    #[strum(serialize = "application/json")]
    JSON,
    /// GraphQL over HTTP spec (`application/graphql-response+json`)
    ///
    /// Read more: https://graphql.github.io/graphql-over-http
    #[strum(serialize = "application/graphql-response+json")]
    GraphQLResponseJSON,
}

impl TryFrom<&MediaType<'_>> for SingleContentType {
    type Error = &'static str;

    /// The only thing where the conversion can fail is if the media type is not supported.
    fn try_from(media_type: &MediaType) -> Result<Self, Self::Error> {
        let ty = media_type.ty.as_str();
        let subty = media_type.subty.as_str();
        let suffix = media_type.suffix.as_ref().map(|s| s.as_str());

        if ty == "application" {
            if subty == "graphql-response" && suffix == Some("json") {
                return Ok(SingleContentType::GraphQLResponseJSON);
            } else if subty == "json" && suffix.is_none() {
                return Ok(SingleContentType::JSON);
            }
        }

        Err("Unsupported single content type")
    }
}

static SINGLE_CONTENT_TYPE_MEDIA_TYPES: LazyLock<Vec<MediaType<'static>>> = LazyLock::new(|| {
    // first collect the string representations to keep them alive
    // in order to parse them into MediaType instances that _borrow_
    // the items from the vec
    let strs: Vec<&'static str> = SingleContentType::iter().map(|ct| ct.into()).collect();
    strs.iter()
        .map(|s| {
            MediaType::parse(s)
                // SAFETY: we control the strings being parsed here. see the enum variants
                .unwrap()
        })
        .collect()
});

impl SingleContentType {
    // no consts until https://github.com/picoHz/mediatype/pull/25 lands
    pub fn media_types() -> &'static Vec<MediaType<'static>> {
        &SINGLE_CONTENT_TYPE_MEDIA_TYPES
    }
}

// IMPORTANT: make sure that the serialized string representations are valid because
//            there is an unwrap in the StreamContentType::media_types() method.
/// Streamable content types for GraphQL responses.
#[derive(PartialEq, Debug, IntoStaticStr, EnumString, AsRefStr, EnumIter)]
pub enum StreamContentType {
    // The order of the variants here matters for negotiation with `Accept: */*`.
    /// Incremental Delivery over HTTP (`multipart/mixed`)
    ///
    /// Default for subscriptions.
    ///
    /// Read more: https://github.com/graphql/graphql-over-http/blob/c144dbd89cbea6bde0045205e34e01002f9f9ba0/rfcs/IncrementalDelivery.md
    ///
    /// Holds the `@defer` format the client named with `deferSpec` or `incrementalSpec`, `None`
    /// when it named none.
    #[strum(serialize = "multipart/mixed")]
    IncrementalDelivery(Option<IncrementalFormat>),
    /// GraphQL over SSE (`text/event-stream`)
    ///
    /// Only "distinct connection mode" at the moment.
    ///
    /// Read more: https://github.com/graphql/graphql-over-http/blob/d285c9f31897ea51e231ebfe8dcb481a354431c9/rfcs/GraphQLOverSSE.md
    #[strum(serialize = "text/event-stream")]
    SSE,
    /// Apollo Multipart HTTP protocol (`multipart/mixed;subscriptionSpec="1.0"`)
    ///
    /// Read more: https://www.apollographql.com/docs/graphos/routing/operations/subscriptions/multipart-protocol
    #[strum(serialize = r#"multipart/mixed;subscriptionSpec="1.0""#)]
    ApolloMultipartHTTP,
}

impl TryFrom<&MediaType<'_>> for StreamContentType {
    type Error = &'static str;

    /// The only thing where the conversion can fail is if the media type is not supported.
    fn try_from(media_type: &MediaType) -> Result<Self, Self::Error> {
        let ty = media_type.ty.as_str();
        let subty = media_type.subty.as_str();

        if ty == "multipart" && subty == "mixed" {
            if media_type
                .get_param(Name::new_unchecked("subscriptionSpec"))
                .is_some_and(|s| s.unquoted_str() == "1.0")
            {
                return Ok(StreamContentType::ApolloMultipartHTTP);
            } else {
                return Ok(StreamContentType::IncrementalDelivery(None));
            }
        } else if ty == "text" && subty == "event-stream" {
            return Ok(StreamContentType::SSE);
        }

        Err("Unsupported stream content type")
    }
}

static STREAM_CONTENT_TYPE_MEDIA_TYPES: LazyLock<Vec<MediaType<'static>>> = LazyLock::new(|| {
    // first collect the string representations to keep them alive
    // in order to parse them into MediaType instances that _borrow_
    // the items from the vec
    let strs: Vec<&'static str> = StreamContentType::iter().map(|ct| ct.into()).collect();
    strs.iter()
        .map(|s| {
            MediaType::parse(s)
                // SAFETY: we control the strings being parsed here. see the enum variants
                .unwrap()
        })
        .collect()
});

impl Default for StreamContentType {
    fn default() -> Self {
        StreamContentType::IncrementalDelivery(None)
    }
}

impl StreamContentType {
    /// The `@defer` format to answer in, `None` for a transport that can't carry `@defer`.
    /// The current spec when the client named no version.
    pub fn defer_format(&self) -> Option<IncrementalFormat> {
        match self {
            StreamContentType::IncrementalDelivery(format) => Some(format.unwrap_or_default()),
            StreamContentType::SSE => Some(IncrementalFormat::Spec),
            StreamContentType::ApolloMultipartHTTP => None,
        }
    }

    /// The content type of a response with `@defer` parts. `deferred` is whether anything is
    /// deferred: with nothing deferred the whole response is the only part, and a client that
    /// named no `@defer` version gets plain `multipart/mixed`, like before `@defer`.
    pub fn defer_content_type(&self, deferred: bool) -> &'static str {
        match self {
            StreamContentType::SSE => SSE_HEADER,
            StreamContentType::IncrementalDelivery(Some(IncrementalFormat::Legacy)) => {
                INCREMENTAL_DELIVERY_LEGACY_DEFER_CONTENT_TYPE
            }
            StreamContentType::IncrementalDelivery(Some(IncrementalFormat::Spec)) => {
                INCREMENTAL_DELIVERY_DEFER_CONTENT_TYPE
            }
            StreamContentType::IncrementalDelivery(None) if deferred => {
                INCREMENTAL_DELIVERY_DEFER_CONTENT_TYPE
            }
            StreamContentType::IncrementalDelivery(None) => INCREMENTAL_DELIVERY_CONTENT_TYPE,
            StreamContentType::ApolloMultipartHTTP => APOLLO_MULTIPART_HTTP_CONTENT_TYPE,
        }
    }

    // no consts until https://github.com/picoHz/mediatype/pull/25 lands
    pub fn media_types() -> &'static Vec<MediaType<'static>> {
        &STREAM_CONTENT_TYPE_MEDIA_TYPES
    }
}

const HTML_MEDIA_TYPE: MediaType<'static> = MediaType::new(TEXT, HTML);

static ALL_RESPONSE_MODES_CONTENT_TYPE_MEDIA_TYPES: LazyLock<Vec<MediaType<'static>>> =
    LazyLock::new(|| {
        let mut all_media_types = Vec::with_capacity(
            1 + SINGLE_CONTENT_TYPE_MEDIA_TYPES.len() + STREAM_CONTENT_TYPE_MEDIA_TYPES.len(),
        );
        all_media_types.extend(SINGLE_CONTENT_TYPE_MEDIA_TYPES.iter().cloned());
        all_media_types.extend(STREAM_CONTENT_TYPE_MEDIA_TYPES.iter().cloned());
        all_media_types.push(HTML_MEDIA_TYPE); // must be last for negotiation priority
        all_media_types
    });

/// The agreed content types after negotiation. Client may accept only single, only stream, or both,
/// it's important we convey this message because it affects how we process the response.
#[derive(PartialEq, Debug)]
pub enum ResponseMode {
    /// Can only single response, error on subscriptions.
    SingleOnly(SingleContentType),
    /// Will always respond, queries are streamed so are subscriptions, errors are also streamed.
    StreamOnly(StreamContentType),
    /// Will always respond, queries are single responses, subscriptions are streams. errors are single responses.
    Dual(SingleContentType, StreamContentType),
    /// Render the Laboratory IDE for the client. Used when the client prefers accepting HTML responses.
    /// It is different from the other modes because it does not represent a GraphQL response mode.
    Laboratory,
}

// `#[default]` attribute may only be used on unit enum variants, so we have to implement it
impl Default for ResponseMode {
    fn default() -> Self {
        ResponseMode::SingleOnly(SingleContentType::default())
    }
}

impl ResponseMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            ResponseMode::SingleOnly(_) => "single",
            ResponseMode::StreamOnly(_) => "stream",
            ResponseMode::Dual(_, _) => "dual",
            ResponseMode::Laboratory => "laboratory",
        }
    }

    pub fn can_single(&self) -> bool {
        matches!(self, ResponseMode::SingleOnly(_) | ResponseMode::Dual(_, _))
    }
    pub fn single_content_type(&self) -> Option<&SingleContentType> {
        match self {
            ResponseMode::SingleOnly(single) => Some(single),
            ResponseMode::Dual(single, _) => Some(single),
            _ => None,
        }
    }
    pub fn can_stream(&self) -> bool {
        matches!(self, ResponseMode::StreamOnly(_) | ResponseMode::Dual(_, _))
    }
    pub fn stream_content_type(&self) -> Option<&StreamContentType> {
        match self {
            ResponseMode::StreamOnly(stream) => Some(stream),
            ResponseMode::Dual(_, stream) => Some(stream),
            _ => None,
        }
    }
    /**
     * Whether to prefer HTTP 200 OK status code for errors.
     */
    pub fn prefer_status_ok_for_errors(&self) -> bool {
        matches!(
            self,
            ResponseMode::SingleOnly(SingleContentType::JSON)
                | ResponseMode::Dual(SingleContentType::JSON, _)
        )
    }
}

pub trait RequestAccepts {
    /// Reads the request's `Accept` header and returns the agreed response mode.
    ///
    /// When `laboratory_enabled` is `true`, a GET request that prefers `text/html`
    /// (e.g. a browser) negotiates to [`ResponseMode::Laboratory`]. When it is
    /// `false`, the `text/html` preference is ignored and negotiation falls through
    /// to the regular GraphQL content types so browsers still get a valid response.
    ///
    /// Returns an error if no valid content types are found in the Accept header.
    fn negotiate(&self, laboratory_enabled: bool) -> Result<ResponseMode, PipelineError>;
}

impl RequestAccepts for HttpRequest {
    #[inline]
    /// Reads the `Accept` header contents and returns a tuple of accepted/parsed content types.
    /// It perform negotiation and respects q-weights.
    fn negotiate(&self, laboratory_enabled: bool) -> Result<ResponseMode, PipelineError> {
        let accept_header = self
            .headers()
            .get(ACCEPT)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default();

        let accept_header = if accept_header.is_empty() {
            "*/*" // no header is same as this, but we want headers_accept to do the negotiation to be consistent
        } else {
            accept_header
        };

        let accept = Accept::from_str(accept_header).map_err(|err| {
            warn!(target: targets::HTTP_SERVER, error = ?err, "failed to parse Accept header");

            ClientPipelineError::InvalidHeaderValue(ACCEPT)
        })?;
        if laboratory_enabled && self.method() == Method::GET {
            // if the client GETs we negotiate with the all supported media type, including HTML
            // to see if the client wants Laboratory. we negotiate with everything because browsers
            // tend to send very broad accept headers that include text/html with highest q-weight,
            // but would also accept */* which we would interpret as "I want normal GraphQL responses"
            let has_agreed_laboratory = accept
                .negotiate(ALL_RESPONSE_MODES_CONTENT_TYPE_MEDIA_TYPES.iter())
                .is_some_and(|t| *t == HTML_MEDIA_TYPE);
            if has_agreed_laboratory {
                return Ok(ResponseMode::Laboratory);
            }
        }

        // each type we can send gets the `q` of the most specific entry that matches it, see
        // `quality`. The highest wins, the earlier entry on a tie, then our own order
        let agreed_single = best([
            (SingleContentType::JSON, quality(&accept, JSON)),
            (
                SingleContentType::GraphQLResponseJSON,
                quality(&accept, GRAPHQL_RESPONSE_JSON),
            ),
        ]);
        // `multipart/mixed` goes out in a `@defer` format the client takes, see
        // `incremental_delivery`
        let incremental = incremental_delivery(&accept);
        let agreed_stream = best([
            (
                StreamContentType::IncrementalDelivery(incremental.and_then(|(format, _)| format)),
                incremental.map(|(_, quality)| quality),
            ),
            (StreamContentType::SSE, quality(&accept, SSE)),
            (
                StreamContentType::ApolloMultipartHTTP,
                quality(&accept, APOLLO_MULTIPART),
            ),
        ]);

        match (agreed_single, agreed_stream) {
            (Some(single), Some(stream)) => Ok(ResponseMode::Dual(single, stream)),
            (Some(single), None) => Ok(ResponseMode::SingleOnly(single)),
            (None, Some(stream)) => Ok(ResponseMode::StreamOnly(stream)),
            // nothing the client takes, an empty header or `*/*` takes everything
            (None, None) => Err(ClientPipelineError::NotAcceptable.into()),
        }
    }
}

/// A response type we can send: its type, subtype and the parameters that set it apart.
#[derive(Clone, Copy)]
struct Representation {
    ty: &'static str,
    subtype: &'static str,
    params: &'static [(&'static str, &'static str)],
}

impl Representation {
    const fn new(
        ty: &'static str,
        subtype: &'static str,
        params: &'static [(&'static str, &'static str)],
    ) -> Self {
        Self {
            ty,
            subtype,
            params,
        }
    }
}

const JSON: Representation = Representation::new("application", "json", &[]);
const GRAPHQL_RESPONSE_JSON: Representation =
    Representation::new("application", "graphql-response+json", &[]);
const SSE: Representation = Representation::new("text", "event-stream", &[]);
const APOLLO_MULTIPART: Representation =
    Representation::new("multipart", "mixed", &[("subscriptionSpec", "1.0")]);
const INCREMENTAL_SPEC: Representation =
    Representation::new("multipart", "mixed", &[("incrementalSpec", "v0.2")]);
const INCREMENTAL_LEGACY: Representation =
    Representation::new("multipart", "mixed", &[("deferSpec", "20220824")]);

/// How much the client wants a type, see [`quality`].
#[derive(Debug, Clone, Copy)]
struct Quality {
    q: f32,
    /// Where the entry that decided it is in the parsed `Accept`, ties go to the earlier one.
    entry: usize,
    /// That entry names one of the type's parameters, like a `@defer` version.
    named: bool,
}

/// The `q` the client gives `representation`, RFC 9110 §12.5.1: the most specific entry that
/// matches it decides, a more specific `q=0` turns it off whatever `*/*` says. An entry matches
/// when its type and subtype do, `*` matching any, and each of its parameters is one the type has.
/// Names are case-insensitive, `q`, `boundary` and `charset` aren't compared. `None` when no
/// entry matches or the one that decides says `q=0`.
fn quality(accept: &Accept, representation: Representation) -> Option<Quality> {
    let mut best: Option<(Specificity, Quality)> = None;
    for (entry, media_type) in accept.media_types().enumerate() {
        let Some((specificity, quality)) =
            entry_quality(&media_type.to_ref(), entry, representation)
        else {
            continue;
        };
        // the parsed entries are sorted, so the first of equal specificity is the client's first
        if best.is_some_and(|(most, _)| specificity <= most) {
            continue;
        }
        best = Some((specificity, quality));
    }
    best.map(|(_, quality)| quality)
        .filter(|quality| quality.q > 0.0)
}

/// How specific an entry is: a concrete type, a concrete subtype, how many parameters it compares.
type Specificity = (bool, bool, usize);

/// What the `entry`th entry of `Accept` says about `representation`, `None` when it doesn't match.
fn entry_quality(
    media_type: &MediaType,
    entry: usize,
    representation: Representation,
) -> Option<(Specificity, Quality)> {
    let Representation {
        ty,
        subtype,
        params,
    } = representation;
    let entry_ty = media_type.ty.as_str();
    let entry_subty = media_type.subty.as_str();
    if entry_ty != "*" && !entry_ty.eq_ignore_ascii_case(ty) {
        return None;
    }
    if entry_subty != "*" && !same_subtype(entry_subty, media_type.suffix.as_ref(), subtype) {
        return None;
    }
    let mut q = 1.0;
    let mut compared = 0;
    for (name, value) in media_type.params.iter() {
        let name = name.as_str();
        let value = value.unquoted_str();
        if name.eq_ignore_ascii_case("q") {
            q = value.parse::<f32>().unwrap_or(1.0);
            continue;
        }
        if name.eq_ignore_ascii_case("boundary") || name.eq_ignore_ascii_case("charset") {
            continue;
        }
        let has_it = params.iter().any(|(own_name, own_value)| {
            own_name.eq_ignore_ascii_case(name) && own_value.eq_ignore_ascii_case(&value)
        });
        if !has_it {
            return None;
        }
        compared += 1;
    }
    let specificity = (entry_ty != "*", entry_subty != "*", compared);
    let quality = Quality {
        q,
        entry,
        named: compared > 0,
    };
    Some((specificity, quality))
}

/// Whether `subty` and `suffix`, how `graphql-response+json` is parsed, spell `full`, without
/// building the string: it runs for every entry of every request.
fn same_subtype(subty: &str, suffix: Option<&Name<'_>>, full: &str) -> bool {
    match suffix {
        None => subty.eq_ignore_ascii_case(full),
        Some(suffix) => full.split_once('+').is_some_and(|(own_subty, own_suffix)| {
            own_subty.eq_ignore_ascii_case(subty)
                && own_suffix.eq_ignore_ascii_case(suffix.as_str())
        }),
    }
}

/// The candidate the client wants most, the earlier entry on a tie, then the earlier candidate.
fn best<T>(candidates: impl IntoIterator<Item = (T, Option<Quality>)>) -> Option<T> {
    let mut best: Option<(T, Quality)> = None;
    for (candidate, quality) in candidates {
        let Some(quality) = quality else { continue };
        if best.as_ref().is_some_and(|(_, most)| !quality.beats(most)) {
            continue;
        }
        best = Some((candidate, quality));
    }
    best.map(|(candidate, _)| candidate)
}

impl Quality {
    /// Wanted more: a higher `q`, or the same from an earlier entry.
    fn beats(&self, other: &Quality) -> bool {
        self.q > other.q || (self.q == other.q && self.entry < other.entry)
    }
}

/// The `@defer` format `multipart/mixed` goes out in, with how much the client wants it: the
/// current one (`incrementalSpec=v0.2`) or the legacy one (`deferSpec=20220824`), whichever the
/// client wants more, the current one on a tie of the same entry. A plain `multipart/mixed` takes
/// both, a version with `q=0` turns off that one only. The format is named only when the client
/// named it, or for the legacy one, which goes out labeled. `None` when the client takes neither.
fn incremental_delivery(accept: &Accept) -> Option<(Option<IncrementalFormat>, Quality)> {
    let current =
        quality(accept, INCREMENTAL_SPEC).map(|q| (q.named.then_some(IncrementalFormat::Spec), q));
    let legacy = quality(accept, INCREMENTAL_LEGACY).map(|q| (Some(IncrementalFormat::Legacy), q));
    match (current, legacy) {
        (Some(current), Some(legacy)) if legacy.1.beats(&current.1) => Some(legacy),
        (Some(current), _) => Some(current),
        (None, legacy) => legacy,
    }
}

#[cfg(test)]
mod tests {
    use ntex::web::test::TestRequest;

    use super::*;

    #[test]
    fn negotiate_content_types() {
        // (method, accept header, laboratory enabled, expected mode)
        let cases = vec![
            (
                Method::GET,
                "",
                true,
                ResponseMode::Dual(
                    SingleContentType::JSON,
                    StreamContentType::IncrementalDelivery(None),
                ),
            ),
            (
                Method::GET,
                "*/*",
                true,
                ResponseMode::Dual(
                    SingleContentType::JSON,
                    StreamContentType::IncrementalDelivery(None),
                ),
            ),
            (
                Method::GET,
                r#"application/json, text/event-stream, multipart/mixed;subscriptionSpec="1.0""#,
                true,
                ResponseMode::Dual(
                    SingleContentType::JSON,
                    StreamContentType::ApolloMultipartHTTP,
                ),
            ),
            (
                Method::GET,
                // unquoted boundary param
                "multipart/mixed;boundary=graphql;subscriptionSpec=1.0,application/json",
                true,
                ResponseMode::Dual(
                    SingleContentType::JSON,
                    StreamContentType::ApolloMultipartHTTP,
                ),
            ),
            (
                Method::GET,
                // quoted boundary param
                "multipart/mixed;boundary=\"graphql\";subscriptionSpec=1.0,application/json",
                true,
                ResponseMode::Dual(
                    SingleContentType::JSON,
                    StreamContentType::ApolloMultipartHTTP,
                ),
            ),
            (
                Method::GET,
                r#"application/graphql-response+json, multipart/mixed;q=0.5, text/event-stream;q=1"#,
                true,
                ResponseMode::Dual(
                    SingleContentType::GraphQLResponseJSON,
                    StreamContentType::SSE,
                ),
            ),
            (
                Method::GET,
                r#"application/json;q=0.5, application/graphql-response+json;q=1"#,
                true,
                ResponseMode::SingleOnly(SingleContentType::GraphQLResponseJSON),
            ),
            (
                Method::GET,
                r#"text/event-stream;q=0.5, multipart/mixed;q=1;subscriptionSpec="1.0""#,
                true,
                ResponseMode::StreamOnly(StreamContentType::ApolloMultipartHTTP),
            ),
            (
                Method::GET,
                r#"text/event-stream, application/json"#,
                true,
                ResponseMode::Dual(SingleContentType::JSON, StreamContentType::SSE),
            ),
            (
                // actual browser request loading a page
                Method::GET,
                r#"text/html,application/xhtml+xml,application/xml;q=0.9,image/avif,image/webp,image/apng,*/*;q=0.8,application/signed-exchange;v=b3;q=0.7"#,
                true,
                ResponseMode::Laboratory,
            ),
            (
                // browser accept header snippet but for a POST request
                Method::POST,
                r#"text/html,application/xhtml+xml,application/xml;q=0.9,image/avif,image/webp,image/apng,*/*;q=0.8,application/signed-exchange;v=b3;q=0.7"#,
                true,
                ResponseMode::Dual(
                    SingleContentType::JSON,
                    StreamContentType::IncrementalDelivery(None),
                ),
            ),
            (
                // browser GET while Laboratory is disabled: the `text/html` preference is
                // ignored and the broad `*/*` browsers send is honored, so the client gets a
                // normal GraphQL response instead of a 404.
                Method::GET,
                r#"text/html,application/xhtml+xml,application/xml;q=0.9,image/avif,image/webp,image/apng,*/*;q=0.8,application/signed-exchange;v=b3;q=0.7"#,
                false,
                ResponseMode::Dual(
                    SingleContentType::JSON,
                    StreamContentType::IncrementalDelivery(None),
                ),
            ),
            (
                // empty Accept on a GET with Laboratory disabled still negotiates normally.
                Method::GET,
                "",
                false,
                ResponseMode::Dual(
                    SingleContentType::JSON,
                    StreamContentType::IncrementalDelivery(None),
                ),
            ),
            (
                // explicit GraphQL content type on a GET is unaffected by Laboratory being disabled.
                Method::GET,
                r#"application/graphql-response+json"#,
                false,
                ResponseMode::SingleOnly(SingleContentType::GraphQLResponseJSON),
            ),
        ];

        for (method, accept_header, laboratory_enabled, excepted_agreed) in cases {
            let request = TestRequest::default()
                .method(method.clone())
                .header(ACCEPT, accept_header)
                .to_http_request();
            let agreed = request
                .negotiate(laboratory_enabled)
                .expect("unable to parse accept header");
            assert_eq!(
                agreed, excepted_agreed,
                "wrong agreed response mode when negotiating method {} with accept: {} (laboratory_enabled={})",
                method, accept_header, laboratory_enabled
            );
        }
    }

    #[test]
    fn browser_get_with_only_html_and_laboratory_disabled_is_unsupported() {
        // A client that GETs accepting *only* `text/html` (no `*/*` fallback) while
        // Laboratory is disabled has no acceptable GraphQL content type, so negotiation
        // fails with an explicit unsupported-content-type error rather than a misleading 404.
        let request = TestRequest::default()
            .method(Method::GET)
            .header(ACCEPT, "text/html")
            .to_http_request();
        let result = request.negotiate(false);
        assert!(
            matches!(
                result,
                Err(PipelineError::Client(ClientPipelineError::NotAcceptable))
            ),
            "expected NotAcceptable, got {:?}",
            result
        );
    }

    /// RFC 9110 §12.5.1: the most specific entry decides, `q=0` turns a type off, names are
    /// case-insensitive, and when nothing is left it's 406.
    #[test]
    fn negotiation_follows_rfc_9110() {
        use IncrementalFormat::{Legacy, Spec};
        use SingleContentType::JSON;
        use StreamContentType::{IncrementalDelivery as Multipart, SSE};
        let negotiate = |accept: &str| {
            TestRequest::default()
                .header(ACCEPT, accept)
                .to_http_request()
                .negotiate(false)
        };
        let cases: [(&str, Option<ResponseMode>); 20] = [
            // a version turned off leaves the other one
            (
                "multipart/mixed;deferSpec=20220824;q=0, multipart/mixed",
                Some(ResponseMode::StreamOnly(Multipart(None))),
            ),
            // plain `multipart/mixed` takes the legacy format too
            (
                "multipart/mixed;incrementalSpec=v0.2;q=0, multipart/mixed",
                Some(ResponseMode::StreamOnly(Multipart(Some(Legacy)))),
            ),
            (
                "multipart/mixed;incrementalSpec=v0.2;q=0, multipart/mixed;deferSpec=20220824",
                Some(ResponseMode::StreamOnly(Multipart(Some(Legacy)))),
            ),
            ("multipart/mixed;incrementalSpec=v0.2;q=0", None),
            ("multipart/mixed;q=0", None),
            // a more specific `q=0` wins over a wildcard
            (
                "multipart/mixed;q=0, */*",
                Some(ResponseMode::Dual(JSON, SSE)),
            ),
            (
                "multipart/mixed;q=0, application/json, */*;q=0.5",
                Some(ResponseMode::Dual(JSON, SSE)),
            ),
            ("multipart/mixed;q=0, multipart/*", None),
            (
                "multipart/mixed;incrementalSpec=v0.2;q=0, */*",
                Some(ResponseMode::Dual(JSON, Multipart(Some(Legacy)))),
            ),
            (
                "multipart/mixed;deferSpec=20220824;q=0, multipart/mixed;incrementalSpec=v0.2;q=0, */*",
                Some(ResponseMode::Dual(JSON, SSE)),
            ),
            // case-insensitive names
            (
                "Multipart/Mixed;DeferSpec=20220824",
                Some(ResponseMode::StreamOnly(Multipart(Some(Legacy)))),
            ),
            // versions we don't speak, or both on one entry, are nothing we can send
            ("multipart/mixed;deferSpec=20230101", None),
            ("multipart/mixed;incrementalSpec=v0.3", None),
            ("multipart/mixed;deferSpec=20220824;incrementalSpec=v0.2", None),
            // the higher `q` wins, the earlier entry on a tie
            (
                "multipart/mixed;deferSpec=20220824;q=0.5, multipart/mixed;incrementalSpec=v0.2;q=0.9",
                Some(ResponseMode::StreamOnly(Multipart(Some(Spec)))),
            ),
            (
                "multipart/mixed;deferSpec=20220824, multipart/mixed;incrementalSpec=v0.2",
                Some(ResponseMode::StreamOnly(Multipart(Some(Legacy)))),
            ),
            (
                "multipart/mixed, text/event-stream",
                Some(ResponseMode::StreamOnly(Multipart(None))),
            ),
            (
                "text/event-stream, multipart/mixed",
                Some(ResponseMode::StreamOnly(SSE)),
            ),
            // `charset` and `boundary` aren't compared
            (
                "application/json;charset=utf-8",
                Some(ResponseMode::SingleOnly(JSON)),
            ),
            (
                r#"multipart/mixed;boundary="abc";deferSpec=20220824"#,
                Some(ResponseMode::StreamOnly(Multipart(Some(Legacy)))),
            ),
        ];
        for (accept, expected) in cases {
            match (negotiate(accept), expected) {
                (Ok(mode), Some(expected)) => assert_eq!(mode, expected, "{accept}"),
                (Err(PipelineError::Client(ClientPipelineError::NotAcceptable)), None) => {}
                (result, expected) => panic!("{accept}: {result:?}, expected {expected:?}"),
            }
        }
    }

    #[test]
    fn multipart_with_a_defer_version_we_dont_speak_is_left_out() {
        let negotiate = |accept: &str| {
            TestRequest::default()
                .method(Method::POST)
                .header(ACCEPT, accept)
                .to_http_request()
                .negotiate(false)
        };
        // the other types still negotiate
        assert_eq!(
            negotiate("multipart/mixed;incrementalSpec=v0.3, application/json").unwrap(),
            ResponseMode::SingleOnly(SingleContentType::JSON)
        );
        assert_eq!(
            negotiate("multipart/mixed;deferSpec=20230101, text/event-stream").unwrap(),
            ResponseMode::StreamOnly(StreamContentType::SSE)
        );
        // a supported one next to it still counts, and its format comes along
        assert_eq!(
            negotiate("multipart/mixed;incrementalSpec=v0.3, multipart/mixed;deferSpec=20220824")
                .unwrap(),
            ResponseMode::StreamOnly(StreamContentType::IncrementalDelivery(Some(
                IncrementalFormat::Legacy
            )))
        );
        // `q=0` on a version turns off that format only, sorted first or not
        assert_eq!(
            negotiate("multipart/mixed;deferSpec=20220824;q=0, multipart/mixed").unwrap(),
            ResponseMode::StreamOnly(StreamContentType::IncrementalDelivery(None))
        );
        assert_eq!(
            negotiate(
                "multipart/mixed;incrementalSpec=v0.2;q=0, multipart/mixed;deferSpec=20220824"
            )
            .unwrap(),
            ResponseMode::StreamOnly(StreamContentType::IncrementalDelivery(Some(
                IncrementalFormat::Legacy
            )))
        );
        // nothing left is nothing acceptable
        let result = negotiate("multipart/mixed;incrementalSpec=v0.3");
        assert!(
            matches!(
                result,
                Err(PipelineError::Client(ClientPipelineError::NotAcceptable))
            ),
            "expected NotAcceptable, got {result:?}"
        );
    }

    #[test]
    fn html_only_get_renders_laboratory_when_enabled() {
        // The same `text/html`-only GET renders Laboratory when it is enabled.
        let request = TestRequest::default()
            .method(Method::GET)
            .header(ACCEPT, "text/html")
            .to_http_request();
        let agreed = request
            .negotiate(true)
            .expect("unable to parse accept header");
        assert_eq!(agreed, ResponseMode::Laboratory);
    }
}

#[cfg(test)]
mod defer_accept_tests {
    use super::{incremental_delivery as chosen_format, Accept, StreamContentType};
    use crate::executor::projection::defer::IncrementalFormat::{Legacy, Spec};
    use std::str::FromStr;

    /// What `negotiate` agrees on for a client that takes `multipart/mixed`.
    fn incremental_delivery(accept: &str) -> StreamContentType {
        let accept = Accept::from_str(accept).expect("valid accept header");
        StreamContentType::IncrementalDelivery(
            chosen_format(&accept).and_then(|(format, _)| format),
        )
    }

    #[test]
    fn single_part_keeps_the_version() {
        let cases = [
            (
                "multipart/mixed;deferSpec=20220824",
                r#"multipart/mixed;boundary="-";deferSpec=20220824"#,
            ),
            (
                "multipart/mixed;incrementalSpec=v0.2",
                r#"multipart/mixed;boundary="-";incrementalSpec=v0.2"#,
            ),
            ("multipart/mixed", r#"multipart/mixed;boundary="-""#),
            ("*/*", r#"multipart/mixed;boundary="-""#),
            (
                r#"multipart/mixed;subscriptionSpec="1.0""#,
                r#"multipart/mixed;boundary="-""#,
            ),
        ];
        for (accept, expected) in cases {
            assert_eq!(
                incremental_delivery(accept).defer_content_type(false),
                expected,
                "{accept}"
            );
        }
    }

    #[test]
    fn picks_the_defer_format() {
        let cases = [
            ("multipart/mixed;deferSpec=20220824, application/json", Legacy),
            (r#"application/json, multipart/mixed; deferSpec="20220824""#, Legacy),
            ("multipart/mixed;incrementalSpec=v0.2", Spec),
            // no version is the current spec
            ("multipart/mixed", Spec),
            ("*/*", Spec),
            ("application/json;deferSpec=20220824", Spec),
            // the highest `q` wins
            (
                "multipart/mixed;incrementalSpec=v0.2;q=1, multipart/mixed;deferSpec=20220824;q=0.5",
                Spec,
            ),
            (
                "multipart/mixed;incrementalSpec=v0.2;q=0.5, multipart/mixed;deferSpec=20220824",
                Legacy,
            ),
            // `q=0` is "not this one"
            ("multipart/mixed;deferSpec=20220824;q=0, multipart/mixed", Spec),
            // the first one on a tie
            (
                "multipart/mixed;deferSpec=20220824, multipart/mixed;incrementalSpec=v0.2",
                Legacy,
            ),
            // a version we don't speak doesn't count
            ("multipart/mixed;incrementalSpec=v0.3, multipart/mixed;deferSpec=20220824;q=0.1", Legacy),
            ("multipart/mixed;deferSpec=20230101;q=1, multipart/mixed;deferSpec=20220824;q=0.1", Legacy),
        ];
        for (accept, expected) in cases {
            assert_eq!(
                incremental_delivery(accept).defer_format(),
                Some(expected),
                "{accept}"
            );
        }
    }
}
