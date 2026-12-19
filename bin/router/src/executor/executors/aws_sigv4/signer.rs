use std::borrow::Cow;
use std::sync::Arc;
use std::time::SystemTime;

use aws_sigv4::http_request::{
    sign, PayloadChecksumKind, SignableBody, SignableRequest, SigningParams, SigningSettings,
};
use aws_sigv4::sign::v4;
use aws_smithy_runtime_api::client::identity::Identity;
use http::header::{
    AUTHORIZATION, CONNECTION, CONTENT_TYPE, HOST, PROXY_AUTHENTICATE, PROXY_AUTHORIZATION, TE,
    TRAILER, TRANSFER_ENCODING, UPGRADE,
};
use http::uri::Authority;
use http::{HeaderMap, HeaderName, HeaderValue, Request, Uri};
use tracing::{dispatcher, Dispatch};

use super::{AwsCredentials, AwsSigV4Error};
use crate::config::traffic_shaping::{AwsSigV4Config, AwsSigV4PayloadSigning};
use crate::executor::executors::error::SubgraphExecutorError;

// the headers to remove are `HeaderName`s, since `HeaderMap::remove` parses a `&str` every time
static SIGNATURE_HEADERS: [HeaderName; 4] = [
    AUTHORIZATION,
    HeaderName::from_static("x-amz-content-sha256"),
    HeaderName::from_static("x-amz-date"),
    HeaderName::from_static("x-amz-security-token"),
];

/// Sent but not signed, on top of the headers the SDK leaves out: proxies can update them before
/// AWS checks the signature.
const UNSIGNED_HEADERS: [&str; 3] = ["traceparent", "tracestate", "x-forwarded-for"];

/// HTTP/2 and proxies may drop these, so they can't be signed.
static HOP_BY_HOP_HEADERS: [HeaderName; 9] = [
    CONNECTION,
    HeaderName::from_static("keep-alive"),
    PROXY_AUTHENTICATE,
    PROXY_AUTHORIZATION,
    HeaderName::from_static("proxy-connection"),
    TE,
    TRAILER,
    TRANSFER_ENCODING,
    UPGRADE,
];

#[derive(Debug)]
pub(crate) struct AwsSigV4Signer {
    region: String,
    service: String,
    payload: AwsSigV4PayloadSigning,
    allow_http: bool,
    credentials: Arc<AwsCredentials>,
}

impl AwsSigV4Signer {
    /// Builds the signer of an enabled block, as `subgraph_aws_sigv4` resolves it.
    pub(crate) fn from_config(
        scope: &str,
        config: &AwsSigV4Config,
        credentials: Option<&Arc<AwsCredentials>>,
    ) -> Result<Self, SubgraphExecutorError> {
        let invalid =
            |reason| SubgraphExecutorError::AwsSigV4InvalidConfig(scope.to_owned(), reason);
        let region = (config.region.as_deref())
            .filter(|region| !region.is_empty())
            .ok_or_else(|| invalid("`region` is required"))?;
        let service = (config.service.as_deref())
            .filter(|service| !service.is_empty())
            .ok_or_else(|| invalid("`service` is required"))?;
        let valid_scope_part = |value: &str| {
            value.bytes().any(|b| b.is_ascii_alphanumeric())
                && value
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        };
        if !valid_scope_part(region) {
            return Err(invalid("invalid AWS SigV4 `region`"));
        }
        if !valid_scope_part(service) {
            return Err(invalid("invalid AWS SigV4 `service`"));
        }
        let payload = config
            .payload
            .ok_or_else(|| invalid("`payload` is required"))?;
        if service == "vpc-lattice-svcs" && payload == AwsSigV4PayloadSigning::Signed {
            return Err(invalid("VPC Lattice requires `payload: unsigned`"));
        }
        let credentials = credentials.ok_or_else(|| {
            invalid("the executor map was built without the router's AWS credentials")
        })?;
        Ok(Self {
            region: region.to_owned(),
            service: service.to_owned(),
            payload,
            allow_http: config.allow_http,
            credentials: credentials.clone(),
        })
    }

    pub(crate) fn has_credentials(&self) -> bool {
        self.credentials.is_loaded()
    }

    pub(crate) async fn wait_for_credentials(&self) -> Result<(), AwsSigV4Error> {
        self.credentials.wait_until_ready().await
    }

    /// Signs with the credentials loaded now, without waiting for them. Takes the request by
    /// value, so one that fails to sign can't be sent unsigned. The URI must be absolute and
    /// percent-encoded as sent.
    pub(crate) fn sign<B: AsRef<[u8]>>(
        &self,
        request: Request<B>,
    ) -> Result<Request<B>, AwsSigV4Error> {
        let time = SystemTime::now();
        self.credentials
            .with_identity_at(time, |identity| self.sign_as(request, identity, time))
            .unwrap_or(Err(AwsSigV4Error::CredentialsNotLoaded))
    }

    #[cfg(test)]
    pub(super) fn sign_with<B: AsRef<[u8]>>(
        &self,
        request: Request<B>,
        credentials: aws_credential_types::Credentials,
        time: SystemTime,
    ) -> Result<Request<B>, AwsSigV4Error> {
        self.sign_as(request, &credentials.into(), time)
    }

    fn sign_as<B: AsRef<[u8]>>(
        &self,
        mut request: Request<B>,
        identity: &Identity,
        time: SystemTime,
    ) -> Result<Request<B>, AwsSigV4Error> {
        if request.uri().scheme().is_none() || request.uri().host().is_none_or(str::is_empty) {
            return Err(AwsSigV4Error::MissingHost);
        }
        match request.uri().scheme_str() {
            Some("https") => {}
            Some("http") if self.allow_http => {}
            _ => return Err(AwsSigV4Error::HttpNotAllowed),
        }
        canonicalize_authority(request.uri_mut())?;
        // the transport sends the URI authority, so a `host` naming another one would be signed
        // but not sent, and one naming the same is left to the transport
        let mut hosts = request.headers().get_all(HOST).iter();
        let host_matches = match hosts.next() {
            Some(host) => hosts.next().is_none() && names_uri_authority(host, request.uri()),
            None => true,
        };
        if !host_matches {
            return Err(AwsSigV4Error::HostMismatch);
        }
        let headers = request.headers_mut();
        headers.remove(HOST);
        remove_connection_headers(headers);
        for name in &SIGNATURE_HEADERS {
            headers.remove(name);
        }

        let mut settings = SigningSettings::default();
        settings.payload_checksum_kind = match self.payload {
            AwsSigV4PayloadSigning::Signed => PayloadChecksumKind::NoHeader,
            AwsSigV4PayloadSigning::Unsigned => PayloadChecksumKind::XAmzSha256,
        };
        if let Some(excluded) = settings.excluded_headers.as_mut() {
            excluded.extend(UNSIGNED_HEADERS.map(Cow::Borrowed));
        }
        let params: SigningParams<'_> = v4::SigningParams::builder()
            .identity(identity)
            .region(&self.region)
            .name(&self.service)
            .time(time)
            .settings(settings)
            .build()
            .map_err(|_| AwsSigV4Error::Signing)?
            .into();

        let body = match self.payload {
            AwsSigV4PayloadSigning::Signed => SignableBody::Bytes(request.body().as_ref()),
            AwsSigV4PayloadSigning::Unsigned => SignableBody::UnsignedPayload,
        };
        let signable = SignableRequest::new(
            request.method().as_str(),
            request.uri().to_string(),
            signable_headers(request.headers())?.into_iter(),
            body,
        )
        .map_err(|_| AwsSigV4Error::Signing)?;
        // the SDK's trace events include the access key ID and raw header values
        let (instructions, _) =
            dispatcher::with_default(&Dispatch::none(), || sign(signable, &params))
                .map_err(|_| AwsSigV4Error::Signing)?
                .into_parts();
        // header signing adds no params, and the SDK's apply method panics on a malformed value
        let (headers, _) = instructions.into_parts();
        for header in headers {
            let mut value = HeaderValue::from_bytes(header.value().as_bytes())
                .map_err(|_| AwsSigV4Error::Signing)?;
            value.set_sensitive(header.sensitive() || header.name() == "authorization");
            request.headers_mut().insert(header.name(), value);
        }

        Ok(request)
    }
}

/// HTTP/1 formats the port as a number, HTTP/2 sends the authority as written,
/// and SigV4 omits default ports. Give all three the same authority.
fn canonicalize_authority(uri: &mut Uri) -> Result<(), AwsSigV4Error> {
    let authority = uri.authority().ok_or(AwsSigV4Error::MissingHost)?;
    let host = authority.host();
    if authority.as_str() == host {
        return Ok(());
    }
    if authority.as_str().contains('@') {
        return Err(AwsSigV4Error::Signing);
    }
    let port = authority.port().ok_or(AwsSigV4Error::Signing)?;
    let canonical = if port.as_u16() == default_port(uri) {
        Authority::try_from(host)
    } else if port.as_str().starts_with(['0', '+']) {
        Authority::try_from(format!("{host}:{port}"))
    } else {
        return Ok(());
    };
    let mut parts = uri.clone().into_parts();
    parts.authority = Some(canonical.map_err(|_| AwsSigV4Error::Signing)?);
    *uri = Uri::from_parts(parts).map_err(|_| AwsSigV4Error::Signing)?;
    Ok(())
}

fn default_port(uri: &Uri) -> u16 {
    if uri.scheme_str() == Some("https") {
        443
    } else {
        80
    }
}

fn names_uri_authority(host: &HeaderValue, uri: &Uri) -> bool {
    let Ok(authority) = Authority::try_from(host.as_bytes()) else {
        return false;
    };
    let default_port = default_port(uri);
    uri.host()
        .is_some_and(|uri_host| authority.host().eq_ignore_ascii_case(uri_host))
        && authority.port_u16().unwrap_or(default_port) == uri.port_u16().unwrap_or(default_port)
}

fn remove_connection_headers(headers: &mut HeaderMap) {
    // before signing, as a connection option can name a signature header
    let nominated: Vec<_> = headers
        .get_all(CONNECTION)
        .iter()
        .flat_map(|value| value.as_bytes().split(|byte| *byte == b','))
        .filter_map(|name| HeaderName::from_bytes(name.trim_ascii()).ok())
        .collect();
    for name in nominated {
        headers.remove(name);
    }
    for name in &HOP_BY_HOP_HEADERS {
        headers.remove(name);
    }
}

fn signable_headers(headers: &HeaderMap) -> Result<Vec<(&str, &str)>, AwsSigV4Error> {
    let mut signable = Vec::with_capacity(headers.len());
    for name in headers.keys() {
        let start = signable.len();
        for value in headers.get_all(name) {
            match std::str::from_utf8(value.as_bytes()) {
                Ok(value) => signable.push((name.as_str(), value)),
                Err(_) if name == CONTENT_TYPE || name.as_str().starts_with("x-amz-") => {
                    return Err(AwsSigV4Error::InvalidRequiredHeader);
                }
                // SignedHeaders lists names, so a field is signed with all its values or none
                Err(_) => {
                    signable.truncate(start);
                    break;
                }
            }
        }
    }
    Ok(signable)
}
