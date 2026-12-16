use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use aws_credential_types::credential_fn::provide_credentials_fn;
use aws_credential_types::provider::error::CredentialsError;
use aws_credential_types::provider::ProvideCredentials;
use aws_credential_types::Credentials;
use bytes::Bytes;
use http::{HeaderValue, Method, Request};
use http_body_util::Full;
use tracing_subscriber::fmt::writer::{MakeWriter, MutexGuardWriter};

use super::verifier::verify;
use super::{AwsCredentials, AwsCredentialsTask, AwsSigV4Error, AwsSigV4Signer};
use crate::background_tasks::{BackgroundTask, CancellationToken};
use crate::config::traffic_shaping::{AwsSigV4Config, AwsSigV4PayloadSigning};
use crate::executor::executors::error::SubgraphExecutorError;
use crate::executor::executors::http::sign_request;

// Credentials and signing time of the AWS SigV4 test suite.
const ACCESS_KEY_ID: &str = "AKIDEXAMPLE";
const SECRET_ACCESS_KEY: &str = "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY";
/// 2015-08-30T12:36:00Z
const SUITE_TIME: u64 = 1_440_938_160;
const SESSION_TOKEN: &str = "AQoDYXdzEPT//////////wEXAMPLEtc764bNrC9SAPBSM22wDOk4x4HIZ8j4FZTwdQWLWsKWHGBuFqwAeMicRXmxfpSPfIeoIYRqTflfKD8YUuwthAx7mSEI/qkPpKPi/kMcGdQrmGdeehM4IC1NtBmUpp2wUE8phUZampKsburEDy0KPkyQDYwT7WZ0wq5VSXDvp75YU9HFvlRd8Tx6q6fE8YQcHNVXAkiY9q6d+xo0rKwT38xVqr7ZD0u0iPPkUL64lIZbqBAz+scqKmlzm8FDrypNC9Yjc8fPOLn9FX9KSYvKTr4rvx3iSIlTJabIQwj2ICCR/oLxBA==";

fn suite_time() -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(SUITE_TIME)
}

fn suite_credentials(session_token: Option<&str>) -> Credentials {
    Credentials::new(
        ACCESS_KEY_ID,
        SECRET_ACCESS_KEY,
        session_token.map(str::to_owned),
        None,
        "test",
    )
}

fn verify_api_gateway(request: &Request<Bytes>, token: Option<&str>) -> Result<(), String> {
    verify(
        request,
        &suite_credentials(token),
        "eu-west-1",
        "execute-api",
        AwsSigV4PayloadSigning::Signed,
    )
}

fn signer(region: &str, service: &str, payload: AwsSigV4PayloadSigning) -> AwsSigV4Signer {
    let (credentials, _) = AwsCredentialsTask::with_provider(suite_credentials(None));
    signer_with(&config(region, service, payload), credentials)
}

fn signer_with(config: &AwsSigV4Config, credentials: Arc<AwsCredentials>) -> AwsSigV4Signer {
    AwsSigV4Signer::from_config("accounts", config, Some(&credentials)).unwrap()
}

fn api_gateway_signer(credentials: Arc<AwsCredentials>) -> AwsSigV4Signer {
    let config = config("eu-west-1", "execute-api", AwsSigV4PayloadSigning::Signed);
    signer_with(&config, credentials)
}

fn config(region: &str, service: &str, payload: AwsSigV4PayloadSigning) -> AwsSigV4Config {
    AwsSigV4Config {
        enabled: true,
        region: Some(region.to_owned()),
        service: Some(service.to_owned()),
        payload: Some(payload),
        allow_http: false,
    }
}

fn signer_allowing_http() -> AwsSigV4Signer {
    let (credentials, _) = AwsCredentialsTask::with_provider(suite_credentials(None));
    let config = AwsSigV4Config {
        allow_http: true,
        ..config("eu-west-1", "execute-api", AwsSigV4PayloadSigning::Signed)
    };
    signer_with(&config, credentials)
}

pub(crate) fn running(
    provider: impl ProvideCredentials + 'static,
) -> (
    Arc<AwsCredentials>,
    CancellationToken,
    tokio::task::JoinHandle<()>,
) {
    let (credentials, task) = AwsCredentialsTask::with_provider(provider);
    let token = CancellationToken::new();
    let run = {
        let token = token.clone();
        async move { task.run(token).await }
    };
    (credentials, token, tokio::spawn(run))
}

/// Counts its calls, and answers call `n` with `respond(n)` after `delay`, so credentials built
/// there expire relative to the load.
pub(crate) fn mock_provider(
    delay: Duration,
    respond: impl Fn(usize) -> Result<Credentials, CredentialsError> + Send + Sync + 'static,
) -> (impl ProvideCredentials + 'static, Arc<AtomicUsize>) {
    let calls = Arc::new(AtomicUsize::new(0));
    let respond = Arc::new(respond);
    let provider = provide_credentials_fn({
        let calls = calls.clone();
        move || {
            let call = calls.fetch_add(1, Ordering::SeqCst);
            let respond = respond.clone();
            async move {
                tokio::time::sleep(delay).await;
                respond(call)
            }
        }
    });
    (provider, calls)
}

pub(crate) fn hanging_provider() -> impl ProvideCredentials + 'static {
    provide_credentials_fn(std::future::pending)
}

fn request(method: Method, uri: &str, headers: &[(&str, &str)], body: &str) -> Request<Bytes> {
    let mut builder = Request::builder().method(method).uri(uri);
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    builder
        .body(Bytes::copy_from_slice(body.as_bytes()))
        .expect("valid test request")
}

fn header<'a>(request: &'a Request<Bytes>, name: &str) -> Option<&'a str> {
    request
        .headers()
        .get(name)
        .map(|value| value.to_str().expect("ASCII header"))
}

fn signed_headers(request: &Request<Bytes>) -> String {
    let authorization = header(request, "authorization").expect("authorization header");
    authorization
        .split(", ")
        .find_map(|part| part.strip_prefix("SignedHeaders="))
        .expect("SignedHeaders")
        .to_owned()
}

struct Vector {
    name: &'static str,
    method: Method,
    uri: &'static str,
    headers: &'static [(&'static str, &'static str)],
    body: &'static str,
    session_token: Option<&'static str>,
    authorization: &'static str,
}

/// From the `aws-c-auth` test suite that `aws-sigv4` vendors in `aws-signing-test-suite/v4`: the
/// cases without a body hash header, like [`AwsSigV4PayloadSigning::Signed`], whose paths encode
/// the same once or twice.
const SUITE: &[Vector] = &[
    Vector {
        name: "get-vanilla",
        method: Method::GET,
        uri: "https://example.amazonaws.com/",
        headers: &[("host", "example.amazonaws.com")],
        body: "",
        session_token: None,
        authorization: "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20150830/us-east-1/service/aws4_request, SignedHeaders=host;x-amz-date, Signature=5fa00fa31553b73ebf1942676e86291e8372ff2a2260956d9b8aae1d763fbf31",
    },
    Vector {
        name: "get-vanilla-query-order-key-case",
        method: Method::GET,
        uri: "https://example.amazonaws.com/?Param2=value2&Param1=value1",
        headers: &[("host", "example.amazonaws.com")],
        body: "",
        session_token: None,
        authorization: "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20150830/us-east-1/service/aws4_request, SignedHeaders=host;x-amz-date, Signature=b97d918cfa904a5beff61c982a1b6f458b799221646efd99d3219ec94cdf2500",
    },
    Vector {
        name: "get-vanilla-query-order-encoded",
        method: Method::GET,
        uri: "https://example.amazonaws.com/?Param-3=Value3&Param=Value2&%E1%88%B4=Value1",
        headers: &[("host", "example.amazonaws.com")],
        body: "",
        session_token: None,
        authorization: "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20150830/us-east-1/service/aws4_request, SignedHeaders=host;x-amz-date, Signature=371d3713e185cc334048618a97f809c9ffe339c62934c032af5a0e595648fcac",
    },
    Vector {
        // the suite has the key as raw UTF-8 (`/?ሴ=bar`), percent-encoded on the wire
        name: "get-vanilla-utf8-query",
        method: Method::GET,
        uri: "https://example.amazonaws.com/?%E1%88%B4=bar",
        headers: &[("host", "example.amazonaws.com")],
        body: "",
        session_token: None,
        authorization: "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20150830/us-east-1/service/aws4_request, SignedHeaders=host;x-amz-date, Signature=2cdec8eed098649ff3a119c94853b13c643bcf08f8b0a1d91e12c9027818dd04",
    },
    Vector {
        name: "get-unreserved",
        method: Method::GET,
        uri: "https://example.amazonaws.com/-._~0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz",
        headers: &[("host", "example.amazonaws.com")],
        body: "",
        session_token: None,
        authorization: "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20150830/us-east-1/service/aws4_request, SignedHeaders=host;x-amz-date, Signature=07ef7494c76fa4850883e2b006601f940f8a34d404d0cfa977f52a65bbf5f24f",
    },
    Vector {
        name: "get-header-key-duplicate",
        method: Method::GET,
        uri: "https://example.amazonaws.com/",
        headers: &[
            ("host", "example.amazonaws.com"),
            ("my-header1", "value2"),
            ("my-header1", "value2"),
            ("my-header1", "value1"),
        ],
        body: "",
        session_token: None,
        authorization: "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20150830/us-east-1/service/aws4_request, SignedHeaders=host;my-header1;x-amz-date, Signature=c9d5ea9f3f72853aea855b47ea873832890dbdd183b4468f858259531a5138ea",
    },
    Vector {
        name: "get-header-value-order",
        method: Method::GET,
        uri: "https://example.amazonaws.com/",
        headers: &[
            ("host", "example.amazonaws.com"),
            ("my-header1", "value4"),
            ("my-header1", "value1"),
            ("my-header1", "value3"),
            ("my-header1", "value2"),
        ],
        body: "",
        session_token: None,
        authorization: "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20150830/us-east-1/service/aws4_request, SignedHeaders=host;my-header1;x-amz-date, Signature=08c7e5a9acfcfeb3ab6b2185e75ce8b1deb5e634ec47601a50643f830c755c01",
    },
    Vector {
        name: "get-header-value-trim",
        method: Method::GET,
        uri: "https://example.amazonaws.com/",
        headers: &[
            ("host", "example.amazonaws.com"),
            ("my-header1", "value1"),
            ("my-header2", "\"a   b   c\""),
        ],
        body: "",
        session_token: None,
        authorization: "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20150830/us-east-1/service/aws4_request, SignedHeaders=host;my-header1;my-header2;x-amz-date, Signature=acc3ed3afb60bb290fc8d2dd0098b9911fcaa05412b367055dee359757a9c736",
    },
    Vector {
        name: "get-vanilla-with-session-token",
        method: Method::GET,
        uri: "https://example.amazonaws.com/",
        headers: &[("host", "example.amazonaws.com")],
        body: "",
        session_token: Some("6e86291e8372ff2a2260956d9b8aae1d763fbf315fa00fa31553b73ebf194267"),
        authorization: "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20150830/us-east-1/service/aws4_request, SignedHeaders=host;x-amz-date;x-amz-security-token, Signature=07ec1639c89043aa0e3e2de82b96708f198cceab042d4a97044c66dd9f74e7f8",
    },
    Vector {
        name: "post-sts-header-before",
        method: Method::POST,
        uri: "https://example.amazonaws.com/",
        headers: &[("host", "example.amazonaws.com")],
        body: "",
        session_token: Some(SESSION_TOKEN),
        authorization: "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20150830/us-east-1/service/aws4_request, SignedHeaders=host;x-amz-date;x-amz-security-token, Signature=85d96828115b5dc0cfc3bd16ad9e210dd772bbebba041836c64533a82be05ead",
    },
    Vector {
        name: "post-vanilla-query",
        method: Method::POST,
        uri: "https://example.amazonaws.com/?Param1=value1",
        headers: &[("host", "example.amazonaws.com")],
        body: "",
        session_token: None,
        authorization: "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20150830/us-east-1/service/aws4_request, SignedHeaders=host;x-amz-date, Signature=28038455d6de14eafc1f9222cf5aa6f1a96197d7deb8263271d420d138af7f11",
    },
    Vector {
        // the only official case with a signed body and no body hash header, from the legacy
        // suite (`aws-c-auth` v0.4.0, `tests/aws-sig-v4-test-suite`)
        name: "post-x-www-form-urlencoded",
        method: Method::POST,
        uri: "https://example.amazonaws.com/",
        headers: &[
            ("content-type", "application/x-www-form-urlencoded"),
            ("host", "example.amazonaws.com"),
            // the suite's own `X-Amz-Date` is replaced, with the same value
            ("x-amz-date", "20150830T123600Z"),
        ],
        body: "Param1=value1",
        session_token: None,
        authorization: "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20150830/us-east-1/service/aws4_request, SignedHeaders=content-type;host;x-amz-date, Signature=ff11897932ad3f4e8b18135d722051e5ac45fc38421b1da7b9d196a0fe09473a",
    },
];

#[test]
fn produces_the_signatures_of_the_aws_test_suite() {
    let signer = signer("us-east-1", "service", AwsSigV4PayloadSigning::Signed);

    for vector in SUITE {
        let request = request(
            vector.method.clone(),
            vector.uri,
            vector.headers,
            vector.body,
        );
        let signed = signer
            .sign_with(
                request,
                suite_credentials(vector.session_token),
                suite_time(),
            )
            .unwrap_or_else(|error| panic!("{}: {error}", vector.name));

        assert_eq!(
            header(&signed, "authorization"),
            Some(vector.authorization),
            "{}",
            vector.name
        );
        assert_eq!(
            header(&signed, "x-amz-date"),
            Some("20150830T123600Z"),
            "{}",
            vector.name
        );
        assert_eq!(
            header(&signed, "x-amz-security-token"),
            vector.session_token,
            "{}",
            vector.name
        );
        verify(
            &signed,
            &suite_credentials(vector.session_token),
            "us-east-1",
            "service",
            AwsSigV4PayloadSigning::Signed,
        )
        .unwrap_or_else(|error| panic!("{}: {error}", vector.name));
    }
}

/// The `double-encode-path` case that `aws-sigv4` adds to the suite, with its
/// `Credentials::for_tests()`.
#[test]
fn double_encodes_the_path_like_api_gateway_expects() {
    let credentials = Credentials::new(
        "ANOTREAL",
        "notrealrnrELgWzOk3IfjzDKtFBhDby",
        None,
        None,
        "test",
    );
    let request = request(
        Method::POST,
        "https://tj9n5r0m12.execute-api.us-east-1.amazonaws.com/test/@connections/JBDvjfGEIAMCERw%3D",
        &[("host", "tj9n5r0m12.execute-api.us-east-1.amazonaws.com")],
        "",
    );

    let signed = signer("us-east-1", "service", AwsSigV4PayloadSigning::Signed)
        .sign_with(request, credentials.clone(), suite_time())
        .unwrap();

    assert_eq!(
        header(&signed, "authorization"),
        Some("AWS4-HMAC-SHA256 Credential=ANOTREAL/20150830/us-east-1/service/aws4_request, SignedHeaders=host;x-amz-date, Signature=57d157672191bac40bae387e48bbe14b15303c001fdbb01f4abf295dccb09705")
    );
    verify(
        &signed,
        &credentials,
        "us-east-1",
        "service",
        AwsSigV4PayloadSigning::Signed,
    )
    .unwrap();
}

#[test]
fn signs_the_payload_hash() {
    let request = request(
        Method::POST,
        "https://abc123.execute-api.eu-west-1.amazonaws.com/prod/graphql",
        &[("content-type", "application/json")],
        r#"{"query":"{ me { id } }"}"#,
    );

    let signed = signer("eu-west-1", "execute-api", AwsSigV4PayloadSigning::Signed)
        .sign_with(request, suite_credentials(None), suite_time())
        .unwrap();

    assert_eq!(signed.body().as_ref(), br#"{"query":"{ me { id } }"}"#);
    assert_eq!(header(&signed, "x-amz-content-sha256"), None);
    assert_eq!(signed_headers(&signed), "content-type;host;x-amz-date");
    verify_api_gateway(&signed, None).unwrap();

    let tampered = signed.map(|_| Bytes::from_static(br#"{"query":"{ admin }"}"#));
    assert!(verify_api_gateway(&tampered, None).is_err());
}

#[test]
fn verifier_checks_the_expected_identity_scope_and_request() {
    use AwsSigV4PayloadSigning::{Signed, Unsigned};

    let credentials = suite_credentials(Some(SESSION_TOKEN));
    let signed = signer("eu-west-1", "execute-api", Signed)
        .sign_with(
            request(
                Method::POST,
                "https://example.com/graphql?a=1",
                &[("x-api-key", "private-value")],
                "{}",
            ),
            credentials.clone(),
            suite_time(),
        )
        .unwrap();
    let check = |request: &Request<Bytes>| {
        verify(request, &credentials, "eu-west-1", "execute-api", Signed)
    };
    check(&signed).unwrap();
    for (region, service, payload) in [
        ("us-east-1", "execute-api", Signed),
        ("eu-west-1", "other", Signed),
        ("eu-west-1", "execute-api", Unsigned),
    ] {
        assert!(verify(&signed, &credentials, region, service, payload).is_err());
    }
    assert!(verify_api_gateway(&signed, Some("another-token")).is_err());

    // The access key ID itself is outside the HMAC.
    let authorization = header(&signed, "authorization").unwrap();
    for id in ["", "OTHER"] {
        let mut changed = signed.clone();
        changed.headers_mut().insert(
            "authorization",
            authorization.replace(ACCESS_KEY_ID, id).parse().unwrap(),
        );
        assert!(check(&changed).is_err());
    }
    let mut changed = signed.clone();
    changed
        .headers_mut()
        .append("x-amz-security-token", SESSION_TOKEN.parse().unwrap());
    assert!(check(&changed).is_err());
    let mut changed = signed.clone();
    changed
        .headers_mut()
        .insert("x-amz-extra", HeaderValue::from_static("unsigned"));
    assert!(check(&changed).is_err());
    let mut changed = signed.clone();
    *changed.method_mut() = Method::GET;
    let error = check(&changed).unwrap_err();
    assert!(!error.contains(SESSION_TOKEN) && !error.contains("private-value"));
}

#[test]
fn leaves_the_payload_unsigned_for_vpc_lattice() {
    let request = request(
        Method::POST,
        "https://accounts-0123456789abcdef.7d67968.vpc-lattice-svcs.eu-west-1.on.aws/graphql",
        &[("content-type", "application/json")],
        r#"{"query":"{ me { id } }"}"#,
    );

    let signed = signer(
        "eu-west-1",
        "vpc-lattice-svcs",
        AwsSigV4PayloadSigning::Unsigned,
    )
    .sign_with(request, suite_credentials(None), suite_time())
    .unwrap();

    assert_eq!(signed.body().as_ref(), br#"{"query":"{ me { id } }"}"#);
    assert_eq!(
        header(&signed, "x-amz-content-sha256"),
        Some("UNSIGNED-PAYLOAD")
    );
    assert_eq!(
        signed_headers(&signed),
        "content-type;host;x-amz-content-sha256;x-amz-date"
    );
    assert!(header(&signed, "authorization")
        .unwrap()
        .contains("/eu-west-1/vpc-lattice-svcs/aws4_request"));
    verify(
        &signed,
        &suite_credentials(None),
        "eu-west-1",
        "vpc-lattice-svcs",
        AwsSigV4PayloadSigning::Unsigned,
    )
    .unwrap();

    let other_body = signed.map(|_| Bytes::from_static(b"{}"));
    verify(
        &other_body,
        &suite_credentials(None),
        "eu-west-1",
        "vpc-lattice-svcs",
        AwsSigV4PayloadSigning::Unsigned,
    )
    .unwrap();
}

#[test]
fn signs_the_session_token_of_temporary_credentials() {
    let request = request(
        Method::POST,
        "https://example.amazonaws.com/graphql",
        &[],
        "{}",
    );

    let signed = signer("eu-west-1", "execute-api", AwsSigV4PayloadSigning::Signed)
        .sign_with(
            request,
            suite_credentials(Some(SESSION_TOKEN)),
            suite_time(),
        )
        .unwrap();

    let token = signed.headers().get("x-amz-security-token").unwrap();
    assert_eq!(token, SESSION_TOKEN);
    assert!(token.is_sensitive());
    assert!(signed
        .headers()
        .get("authorization")
        .unwrap()
        .is_sensitive());
    assert_eq!(
        signed_headers(&signed),
        "host;x-amz-date;x-amz-security-token"
    );
    verify_api_gateway(&signed, Some(SESSION_TOKEN)).unwrap();
}

#[test]
fn replaces_signature_headers_already_on_the_request() {
    let request = request(
        Method::POST,
        "https://example.amazonaws.com/graphql",
        &[
            ("authorization", "Bearer token-of-the-client"),
            ("authorization", "Basic another-one"),
            ("x-amz-date", "19990101T000000Z"),
            ("x-amz-security-token", "stale-token"),
            ("x-amz-content-sha256", "UNSIGNED-PAYLOAD"),
        ],
        "{}",
    );

    // long-term credentials and a signed payload, so the signature adds neither header back
    let signed = signer("eu-west-1", "execute-api", AwsSigV4PayloadSigning::Signed)
        .sign_with(request, suite_credentials(None), suite_time())
        .unwrap();

    let authorization: Vec<_> = signed.headers().get_all("authorization").iter().collect();
    assert_eq!(authorization.len(), 1);
    assert!(authorization[0]
        .to_str()
        .unwrap()
        .starts_with("AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/"));
    assert_eq!(header(&signed, "x-amz-date"), Some("20150830T123600Z"));
    assert_eq!(header(&signed, "x-amz-security-token"), None);
    assert_eq!(header(&signed, "x-amz-content-sha256"), None);
    assert_eq!(signed_headers(&signed), "host;x-amz-date");
    verify_api_gateway(&signed, None).unwrap();
}

#[test]
fn removes_the_connection_specific_headers_that_http2_drops() {
    let request = request(
        Method::POST,
        "https://example.amazonaws.com/graphql",
        &[
            ("connection", "keep-alive"),
            (
                "connection",
                "X-Routing-Id, authorization, x-amz-date, x-amz-security-token",
            ),
            ("keep-alive", "timeout=5"),
            ("proxy-connection", "keep-alive"),
            ("te", "trailers"),
            ("upgrade", "h2c"),
            ("x-routing-id", "123"),
            ("user-agent", "hive-router"),
            (
                "x-amzn-trace-id",
                "Root=1-5759e988-bd862e3fe1be46a994272793",
            ),
            ("content-type", "application/json"),
        ],
        "{}",
    );

    let signed = signer("eu-west-1", "execute-api", AwsSigV4PayloadSigning::Signed)
        .sign_with(
            request,
            suite_credentials(Some(SESSION_TOKEN)),
            suite_time(),
        )
        .unwrap();

    for name in [
        "connection",
        "keep-alive",
        "proxy-connection",
        "te",
        "upgrade",
        "x-routing-id",
    ] {
        assert!(!signed.headers().contains_key(name), "{name}");
    }
    assert!(signed.headers().contains_key("user-agent"));
    assert!(signed.headers().contains_key("x-amzn-trace-id"));
    assert_eq!(
        signed_headers(&signed),
        "content-type;host;x-amz-date;x-amz-security-token"
    );
    verify_api_gateway(&signed, Some(SESSION_TOKEN)).unwrap();
}

#[test]
fn canonicalizes_ports_for_http1_and_http2() {
    for (uri, expected) in [
        (
            "https://example.amazonaws.com:443/graphql?a=1",
            "https://example.amazonaws.com/graphql?a=1",
        ),
        ("http://127.0.0.1:80/graphql", "http://127.0.0.1/graphql"),
        ("http://[::1]:80/graphql", "http://[::1]/graphql"),
        ("https://[::1]:0443/graphql", "https://[::1]/graphql"),
        (
            "https://[::1]:08443/graphql?a=1",
            "https://[::1]:8443/graphql?a=1",
        ),
        (
            "https://example.amazonaws.com:8443/graphql",
            "https://example.amazonaws.com:8443/graphql",
        ),
    ] {
        let signed = signer_allowing_http()
            .sign_with(
                request(Method::POST, uri, &[], "{}"),
                suite_credentials(None),
                suite_time(),
            )
            .unwrap();

        assert_eq!(signed.uri(), expected);
        verify_api_gateway(&signed, None).unwrap();
    }
}

#[test]
fn rejects_authorities_that_the_transport_would_change() {
    for uri in [
        "https://user@example.com/graphql",
        "https://example.com:99999/graphql",
    ] {
        let result = signer_allowing_http().sign_with(
            request(Method::POST, uri, &[], "{}"),
            suite_credentials(None),
            suite_time(),
        );
        assert!(matches!(result, Err(AwsSigV4Error::Signing)));
    }
}

#[test]
fn sends_header_values_that_are_not_utf8_outside_the_signature() {
    let mut request = request(
        Method::POST,
        "https://example.amazonaws.com/graphql",
        &[],
        "{}",
    );
    let zurich = HeaderValue::from_bytes("Zürich".as_bytes()).unwrap();
    let opaque = HeaderValue::from_bytes(&[0x66, 0xff, 0xfe]).unwrap();
    request.headers_mut().insert("x-city", zurich.clone());
    request.headers_mut().append("x-city", opaque.clone());
    request
        .headers_mut()
        .append("x-city", HeaderValue::from_static("Paris"));
    request.headers_mut().insert("x-binary", opaque.clone());
    request.headers_mut().insert("x-other-city", zurich.clone());

    let signed = signer("eu-west-1", "execute-api", AwsSigV4PayloadSigning::Signed)
        .sign_with(request, suite_credentials(None), suite_time())
        .unwrap();

    assert_eq!(signed_headers(&signed), "host;x-amz-date;x-other-city");
    assert_eq!(
        signed
            .headers()
            .get_all("x-city")
            .iter()
            .collect::<Vec<_>>(),
        [&zurich, &opaque, &HeaderValue::from_static("Paris")]
    );
    assert_eq!(signed.headers().get("x-binary"), Some(&opaque));
    verify_api_gateway(&signed, None).unwrap();
}

#[test]
fn rejects_non_utf8_values_in_required_headers() {
    let signer = signer("eu-west-1", "execute-api", AwsSigV4PayloadSigning::Signed);
    for (name, valid) in [
        ("content-type", "application/json"),
        ("x-amz-target", "valid-value"),
    ] {
        let mut request = request(
            Method::POST,
            "https://example.amazonaws.com/graphql",
            &[(name, valid)],
            "{}",
        );
        request
            .headers_mut()
            .append(name, HeaderValue::from_bytes(&[0xff]).unwrap());
        assert_eq!(
            signer
                .sign_with(request, suite_credentials(None), suite_time())
                .unwrap_err(),
            AwsSigV4Error::InvalidRequiredHeader
        );
    }
}

#[test]
fn signs_non_trivial_paths_and_query_strings() {
    let request = request(
        Method::GET,
        "https://abc123.execute-api.eu-west-1.amazonaws.com:8443/prod/caf%C3%A9/a%20b/v1:batch\
         ?b=2&a=z&a=y&q=hello%20world%21&empty=&flag&sym=%2F%3D%26&tilde=~x",
        &[],
        "",
    );

    let signed = signer("eu-west-1", "execute-api", AwsSigV4PayloadSigning::Signed)
        .sign_with(request, suite_credentials(None), suite_time())
        .unwrap();

    assert_eq!(
        signed.uri(),
        "https://abc123.execute-api.eu-west-1.amazonaws.com:8443/prod/caf%C3%A9/a%20b/v1:batch\
         ?b=2&a=z&a=y&q=hello%20world%21&empty=&flag&sym=%2F%3D%26&tilde=~x"
    );
    verify_api_gateway(&signed, None).unwrap();

    let (mut parts, body) = signed.into_parts();
    parts.uri =
        "https://abc123.execute-api.eu-west-1.amazonaws.com:8443/prod/caf%C3%A9/a%20b/v1:batch\
         ?b=2&a=z&a=y&q=hello%20world%21&empty=&flag&sym=%2F%3D%26&tilde=~y"
            .parse()
            .unwrap();
    let tampered = Request::from_parts(parts, body);
    assert!(verify_api_gateway(&tampered, None).is_err());
}

#[test]
fn distinguishes_encoded_plus_from_spaces_in_query_strings() {
    let signer = signer("eu-west-1", "execute-api", AwsSigV4PayloadSigning::Signed);
    let sign = |query: &str| {
        let uri = format!("https://example.amazonaws.com/graphql?q={query}");
        let signed = signer
            .sign_with(
                request(Method::GET, &uri, &[], ""),
                suite_credentials(None),
                suite_time(),
            )
            .unwrap();
        assert_eq!(signed.uri().to_string(), uri);
        verify_api_gateway(&signed, None).unwrap();
        header(&signed, "authorization").unwrap().to_owned()
    };

    let space = sign("a%20b");
    assert_eq!(sign("a+b"), space);
    assert_ne!(sign("a%2Bb"), space);
}

#[test]
fn builds_signers_from_config() {
    let (credentials, _) = AwsCredentialsTask::new();
    let config = |region: Option<&str>, service: Option<&str>, payload| AwsSigV4Config {
        enabled: true,
        region: region.map(str::to_owned),
        service: service.map(str::to_owned),
        payload,
        allow_http: false,
    };
    let lattice = config(
        Some("eu-west-1"),
        Some("vpc-lattice-svcs"),
        Some(AwsSigV4PayloadSigning::Unsigned),
    );

    let signer = |config: &AwsSigV4Config| {
        AwsSigV4Signer::from_config("accounts", config, Some(&credentials))
    };
    assert!(signer(&lattice).is_ok());
    assert!(signer(&config(Some("eu--west-1"), Some("-api2-"), lattice.payload)).is_ok());
    for value in [" ", "---", "UPPER", "trailing ", "a/b", "a_b", "café"] {
        assert!(matches!(
            signer(&config(Some(value), Some("execute-api"), lattice.payload)),
            Err(SubgraphExecutorError::AwsSigV4InvalidConfig(
                _,
                "invalid AWS SigV4 `region`"
            ))
        ));
        assert!(matches!(
            signer(&config(Some("eu-west-1"), Some(value), lattice.payload)),
            Err(SubgraphExecutorError::AwsSigV4InvalidConfig(
                _,
                "invalid AWS SigV4 `service`"
            ))
        ));
    }
    for (invalid, reason) in [
        (
            config(
                None,
                Some("execute-api"),
                Some(AwsSigV4PayloadSigning::Signed),
            ),
            "`region` is required",
        ),
        (
            config(
                Some("eu-west-1"),
                Some(""),
                Some(AwsSigV4PayloadSigning::Signed),
            ),
            "`service` is required",
        ),
        (
            config(Some("eu-west-1"), Some("execute-api"), None),
            "`payload` is required",
        ),
        (
            config(
                Some("eu-west-1"),
                Some("vpc-lattice-svcs"),
                Some(AwsSigV4PayloadSigning::Signed),
            ),
            "VPC Lattice requires `payload: unsigned`",
        ),
    ] {
        assert!(matches!(
            signer(&invalid),
            Err(SubgraphExecutorError::AwsSigV4InvalidConfig(scope, error))
                if scope == "accounts" && error == reason
        ));
    }
    assert!(matches!(
        AwsSigV4Signer::from_config("accounts", &lattice, None),
        Err(SubgraphExecutorError::AwsSigV4InvalidConfig(scope, _)) if scope == "accounts"
    ));
}

#[tokio::test]
async fn signers_share_the_credentials_across_regions() {
    let (provider, calls) = mock_provider(Duration::ZERO, |_| {
        Ok(suite_credentials(Some(SESSION_TOKEN)))
    });
    let (credentials, _token, _task) = running(provider);

    // signers built after the load reuse it too
    for _ in 0..2 {
        for region in ["eu-west-1", "us-east-1"] {
            let config = config(region, "execute-api", AwsSigV4PayloadSigning::Signed);
            let signer = signer_with(&config, credentials.clone());
            signer.wait_for_credentials().await.unwrap();
            let signed = signer
                .sign(request(
                    Method::POST,
                    "https://example.amazonaws.com/graphql",
                    &[],
                    "{}",
                ))
                .unwrap();
            verify(
                &signed,
                &suite_credentials(Some(SESSION_TOKEN)),
                region,
                "execute-api",
                AwsSigV4PayloadSigning::Signed,
            )
            .unwrap();
        }
    }
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[test]
fn rejects_a_request_without_host() {
    let request = request(Method::POST, "/graphql", &[], "{}");

    let error = signer("eu-west-1", "execute-api", AwsSigV4PayloadSigning::Signed)
        .sign_with(request, suite_credentials(None), suite_time())
        .unwrap_err();

    assert!(matches!(error, AwsSigV4Error::MissingHost));
}

#[test]
fn signs_http_requests_only_when_allowed() {
    let sign = |signer: &AwsSigV4Signer, uri| {
        signer.sign_with(
            request(Method::POST, uri, &[], "{}"),
            suite_credentials(None),
            suite_time(),
        )
    };
    let https_only = signer("eu-west-1", "execute-api", AwsSigV4PayloadSigning::Signed);

    assert_eq!(
        sign(&https_only, "http://example.amazonaws.com/graphql").unwrap_err(),
        AwsSigV4Error::HttpNotAllowed
    );
    assert_eq!(
        sign(&https_only, "ws://example.amazonaws.com/graphql").unwrap_err(),
        AwsSigV4Error::HttpNotAllowed
    );
    assert!(sign(&https_only, "https://example.amazonaws.com/graphql").is_ok());
    let signed = sign(
        &signer_allowing_http(),
        "http://example.amazonaws.com/graphql",
    )
    .unwrap();
    verify_api_gateway(&signed, None).unwrap();
}

#[test]
fn leaves_a_host_header_naming_the_uri_authority_to_the_transport() {
    let sign = |uri, hosts: &[&str]| {
        let headers: Vec<_> = hosts.iter().map(|host| ("host", *host)).collect();
        signer("eu-west-1", "execute-api", AwsSigV4PayloadSigning::Signed).sign_with(
            request(Method::POST, uri, &headers, "{}"),
            suite_credentials(None),
            suite_time(),
        )
    };

    for (uri, host) in [
        (
            "https://example.amazonaws.com/graphql",
            "Example.AmazonAWS.com",
        ),
        (
            "https://example.amazonaws.com/graphql",
            "example.amazonaws.com:443",
        ),
        (
            "https://example.amazonaws.com:443/graphql",
            "example.amazonaws.com",
        ),
        (
            "https://example.amazonaws.com:443/graphql",
            "example.amazonaws.com:443",
        ),
        (
            "https://example.amazonaws.com:8443/graphql",
            "example.amazonaws.com:8443",
        ),
    ] {
        let signed = sign(uri, &[host]).unwrap();
        assert_eq!(signed.headers().get("host"), None, "{uri} {host}");
        assert_eq!(signed_headers(&signed), "host;x-amz-date");
        verify_api_gateway(&signed, None).unwrap();
    }
    for (uri, hosts) in [
        (
            "https://example.amazonaws.com/graphql",
            &["other.amazonaws.com"][..],
        ),
        (
            "https://example.amazonaws.com/graphql",
            &["example.amazonaws.com:8443"],
        ),
        (
            "https://example.amazonaws.com:8443/graphql",
            &["example.amazonaws.com"],
        ),
        (
            "https://example.amazonaws.com/graphql",
            &["example.amazonaws.com", "example.amazonaws.com"],
        ),
        (
            "https://example.amazonaws.com/graphql",
            &["example.amazonaws.com", "other.amazonaws.com"],
        ),
    ] {
        assert_eq!(
            sign(uri, hosts).unwrap_err(),
            AwsSigV4Error::HostMismatch,
            "{uri} {hosts:?}"
        );
    }

    let mut not_utf8 = request(
        Method::POST,
        "https://example.amazonaws.com/graphql",
        &[],
        "{}",
    );
    not_utf8
        .headers_mut()
        .insert("host", HeaderValue::from_bytes(&[0xff]).unwrap());
    assert_eq!(
        signer("eu-west-1", "execute-api", AwsSigV4PayloadSigning::Signed)
            .sign_with(not_utf8, suite_credentials(None), suite_time())
            .unwrap_err(),
        AwsSigV4Error::HostMismatch
    );
}

#[test]
fn sends_tracing_and_forwarding_headers_outside_the_signature() {
    let request = request(
        Method::POST,
        "https://example.amazonaws.com/graphql",
        &[
            (
                "traceparent",
                "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
            ),
            ("tracestate", "vendor=value"),
            ("x-forwarded-for", "203.0.113.7"),
            (
                "x-amzn-trace-id",
                "Root=1-5759e988-bd862e3fe1be46a994272793",
            ),
            ("user-agent", "hive-router"),
            ("x-tenant", "acme"),
        ],
        "{}",
    );

    let signed = signer("eu-west-1", "execute-api", AwsSigV4PayloadSigning::Signed)
        .sign_with(request, suite_credentials(None), suite_time())
        .unwrap();

    assert_eq!(signed_headers(&signed), "host;x-amz-date;x-tenant");
    assert_eq!(
        header(&signed, "traceparent"),
        Some("00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01")
    );
    let mut updated_by_a_proxy = signed;
    let headers = updated_by_a_proxy.headers_mut();
    headers.insert(
        "traceparent",
        HeaderValue::from_static("00-4bf92f3577b34da6a3ce929d0e0e4736-b7ad6b7169203331-01"),
    );
    headers.insert(
        "tracestate",
        HeaderValue::from_static("proxy=1,vendor=value"),
    );
    headers.append("x-forwarded-for", HeaderValue::from_static("10.0.0.1"));
    verify_api_gateway(&updated_by_a_proxy, None).unwrap();
}

#[tokio::test]
async fn does_not_dispatch_a_signed_request_with_no_time_left() {
    let (credentials, _token, _task) = running(suite_credentials(None));
    let signer = api_gateway_signer(credentials);
    signer.wait_for_credentials().await.unwrap();
    let req = || {
        request(
            Method::POST,
            "https://example.amazonaws.com/graphql",
            &[],
            "{}",
        )
        .map(Full::new)
    };

    assert!(matches!(
        sign_request(Some(&signer), req(), Some(Duration::ZERO)),
        Err(SubgraphExecutorError::AwsSigV4(
            AwsSigV4Error::SigningTimedOut
        ))
    ));
    assert!(sign_request(Some(&signer), req(), None).is_ok());
    let (_, timeout) = sign_request(None, req(), Some(Duration::ZERO)).unwrap();
    assert_eq!(timeout, Some(Duration::ZERO));
}

#[tokio::test]
async fn signing_does_not_wait_for_credentials() {
    let (credentials, _token, _task) = running(suite_credentials(None));
    let signer = api_gateway_signer(credentials);
    let request = || {
        request(
            Method::POST,
            "https://example.amazonaws.com/graphql",
            &[],
            "{}",
        )
    };

    assert_eq!(
        signer.sign(request()).unwrap_err(),
        AwsSigV4Error::CredentialsNotLoaded
    );
    signer.wait_for_credentials().await.unwrap();
    verify_api_gateway(&signer.sign(request()).unwrap(), None).unwrap();
}

#[tokio::test]
async fn fails_without_exposing_provider_errors_or_logs() {
    const SECRET: &str = "secret-in-provider-error";
    let unavailable = provide_credentials_fn(|| {
        tracing::warn!(secret = SECRET, "SDK provider initialization");
        async {
            tracing::warn!(secret = SECRET, "SDK provider poll");
            Err(CredentialsError::provider_error(SECRET))
        }
    });
    let (credentials, task) = AwsCredentialsTask::with_provider(unavailable);
    let signer = api_gateway_signer(credentials);
    let request = request(
        Method::POST,
        "https://example.amazonaws.com/graphql",
        &[],
        "{}",
    );

    let buffer = LogBuffer::default();
    use tracing::instrument::WithSubscriber;
    tokio::spawn(
        async move { task.run(CancellationToken::new()).await }
            .with_subscriber(buffer.subscriber()),
    );
    let error = async {
        tracing::warn!("test subscriber is active");
        signer.wait_for_credentials().await.unwrap_err()
    }
    .with_subscriber(buffer.subscriber())
    .await;

    let logs = buffer.output();
    assert!(logs.contains("test subscriber is active"));
    assert!(logs.contains("failed to load AWS credentials"));
    assert_eq!(error, AwsSigV4Error::CredentialsLoadFailed);
    assert_eq!(
        signer.sign(request).unwrap_err(),
        AwsSigV4Error::CredentialsNotLoaded
    );
    for output in [logs, format!("{error:?} {error}")] {
        assert!(!output.contains(SECRET));
    }
}

#[test]
fn redacts_signing_logs_and_sensitive_headers() {
    let credentials = || {
        Credentials::new(
            "AKIDNOTTOBELOGGED",
            "secret-not-to-be-logged",
            Some("token-not-to-be-logged".into()),
            None,
            "test",
        )
    };
    let (credentials_without_task, _) = AwsCredentialsTask::with_provider(credentials());
    let signer = api_gateway_signer(credentials_without_task);
    let mut outbound = request(
        Method::POST,
        "https://example.amazonaws.com/graphql",
        &[],
        "{}",
    );
    let mut sensitive = HeaderValue::from_static("api-key-not-to-be-logged");
    sensitive.set_sensitive(true);
    outbound.headers_mut().insert("x-api-key", sensitive);
    let (signed, logs) = capture_logs(|| {
        tracing::debug!("test subscriber is active");
        #[cfg(debug_assertions)]
        tracing::trace!("test subscriber captures trace");
        signer
            .sign_with(outbound, credentials(), suite_time())
            .unwrap()
    });
    assert!(logs.contains("test subscriber is active"));
    #[cfg(debug_assertions)]
    assert!(logs.contains("test subscriber captures trace"));
    let error = signer
        .sign_with(
            request(Method::POST, "/graphql", &[], "{}"),
            credentials(),
            suite_time(),
        )
        .unwrap_err();

    for output in [
        format!("{signer:?}"),
        format!("{:?}", signed.headers()),
        format!("{error:?}"),
        error.to_string(),
        logs,
    ] {
        for secret in [
            "AKIDNOTTOBELOGGED",
            "secret-not-to-be-logged",
            "token-not-to-be-logged",
            "api-key-not-to-be-logged",
        ] {
            assert!(!output.contains(secret), "sensitive signing data leaked");
        }
    }
}

#[derive(Clone, Default)]
pub(crate) struct LogBuffer(Arc<Mutex<Vec<u8>>>);

impl LogBuffer {
    pub(crate) fn subscriber(&self) -> impl tracing::Subscriber + Send + Sync + 'static {
        tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_max_level(tracing::Level::TRACE)
            .with_writer(self.clone())
            .finish()
    }

    pub(crate) fn output(&self) -> String {
        String::from_utf8(std::mem::take(&mut *self.0.lock().unwrap())).unwrap()
    }
}

impl<'a> MakeWriter<'a> for LogBuffer {
    type Writer = MutexGuardWriter<'a, Vec<u8>>;

    fn make_writer(&'a self) -> Self::Writer {
        self.0.as_ref().make_writer()
    }
}

fn capture_logs<T>(run: impl FnOnce() -> T) -> (T, String) {
    let buffer = LogBuffer::default();
    let value = tracing::subscriber::with_default(buffer.subscriber(), run);
    (value, buffer.output())
}
