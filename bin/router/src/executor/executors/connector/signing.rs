use std::{
    sync::Arc,
    time::{Duration, SystemTime},
};

use arc_swap::ArcSwapOption;
use aws_config::{default_provider::credentials::DefaultCredentialsChain, Region};
use aws_credential_types::{provider::ProvideCredentials, Credentials};
use aws_sigv4::{
    http_request::{
        sign, PayloadChecksumKind, PercentEncodingMode, SignableBody, SignableRequest,
        SigningSettings, UriPathNormalizationMode,
    },
    sign::v4::SigningParams,
};
use bytes::Bytes;
use http::{header, HeaderValue, Request};
use tokio::sync::Mutex;

use crate::config::{
    connectors::{AwsSigV4Config, AwsSigV4Credentials},
    headers::HOP_BY_HOP_HEADERS,
};

pub(super) struct AwsSigV4Signer {
    region: String,
    service_name: String,
    credentials: SigningCredentials,
}

enum SigningCredentials {
    Static(Credentials),
    DefaultChain(DefaultChain),
}

#[derive(Default)]
struct DefaultChain {
    provider: Mutex<Option<DefaultCredentialsChain>>,
    cached: ArcSwapOption<CachedCredentials>,
}

struct CachedCredentials {
    credentials: Credentials,
    refresh_at: Option<SystemTime>,
}

impl CachedCredentials {
    fn new(credentials: Credentials, now: SystemTime) -> Result<Self, &'static str> {
        let refresh_at = if let Some(expiry) = credentials.expiry() {
            let ttl = expiry
                .duration_since(now)
                .ok()
                .filter(|ttl| !ttl.is_zero())
                .ok_or("AWS credentials from the default chain have expired")?;
            // do not refresh short-lived credentials again as soon as we get them.
            Some(expiry - Duration::from_secs(5 * 60).min(ttl / 2))
        } else {
            None
        };
        Ok(Self {
            credentials,
            refresh_at,
        })
    }
}

impl DefaultChain {
    fn fresh_cached_credentials(&self) -> Option<Credentials> {
        self.cached
            .load()
            .as_ref()
            .filter(|cached| cached.refresh_at.is_none_or(|at| SystemTime::now() < at))
            .map(|cached| cached.credentials.clone())
    }

    async fn credentials(&self, region: &str) -> Result<Credentials, &'static str> {
        if let Some(credentials) = self.fresh_cached_credentials() {
            return Ok(credentials);
        }
        // share one in-flight refresh across requests to this source.
        let mut provider = self.provider.lock().await;
        if let Some(credentials) = self.fresh_cached_credentials() {
            return Ok(credentials);
        }
        let provider = if let Some(provider) = provider.as_mut() {
            provider
        } else {
            let builder = DefaultCredentialsChain::builder().region(Region::new(region.to_owned()));
            // the sdk's default https client always pulls in aws-lc
            #[cfg(not(feature = "aws-lc-rs"))]
            let builder = {
                use aws_config::provider_config::ProviderConfig;
                use aws_smithy_http_client::{tls, Builder};

                let client = Builder::new()
                    .tls_provider(tls::Provider::Rustls(
                        tls::rustls_provider::CryptoMode::Ring,
                    ))
                    .build_https();
                builder.configure(ProviderConfig::default().with_http_client(client))
            };
            provider.insert(builder.build().await)
        };
        let credentials = provider
            .provide_credentials()
            .await
            .map_err(|_| "could not load AWS credentials from the default chain")?;
        let cached = CachedCredentials::new(credentials.clone(), SystemTime::now())?;
        self.cached.store(Some(Arc::new(cached)));
        Ok(credentials)
    }
}

impl AwsSigV4Signer {
    pub(super) fn new(config: &AwsSigV4Config) -> Result<Self, &'static str> {
        let credentials = match &config.credentials {
            AwsSigV4Credentials::Static {
                access_key_id,
                secret_access_key,
                session_token,
            } => {
                if access_key_id.is_empty()
                    || secret_access_key.is_empty()
                    || session_token.as_ref().is_some_and(|token| {
                        token.is_empty() || HeaderValue::from_str(token).is_err()
                    })
                {
                    return Err("invalid static AWS credentials");
                }
                SigningCredentials::Static(Credentials::new(
                    access_key_id.clone(),
                    secret_access_key.clone(),
                    session_token.clone(),
                    None,
                    "hive-router",
                ))
            }
            AwsSigV4Credentials::DefaultChain {} => {
                SigningCredentials::DefaultChain(DefaultChain::default())
            }
        };
        Ok(Self {
            region: config.region.clone(),
            service_name: config.service_name.clone(),
            credentials,
        })
    }

    pub(super) async fn sign(&self, request: &mut Request<Bytes>) -> Result<(), &'static str> {
        let credentials = match &self.credentials {
            SigningCredentials::Static(credentials) => credentials.clone(),
            SigningCredentials::DefaultChain(chain) => chain.credentials(&self.region).await?,
        };
        self.sign_with_credentials(request, SystemTime::now(), credentials)
    }

    fn sign_with_credentials(
        &self,
        request: &mut Request<Bytes>,
        time: SystemTime,
        credentials: Credentials,
    ) -> Result<(), &'static str> {
        if credentials.access_key_id().is_empty() || credentials.secret_access_key().is_empty() {
            return Err("invalid AWS credentials");
        }
        let headers = request.headers_mut();
        // sign the authority sent by the transport, not an overridden host header.
        for header in [
            "host",
            "authorization",
            "x-amz-date",
            "x-amz-security-token",
            "x-amz-content-sha256",
        ] {
            headers.remove(header);
        }
        let mut settings = SigningSettings::default();
        if matches!(self.service_name.as_str(), "appsync" | "s3") {
            settings.payload_checksum_kind = PayloadChecksumKind::XAmzSha256;
        }
        if self.service_name == "s3" {
            settings.percent_encoding_mode = PercentEncodingMode::Single;
            settings.uri_path_normalization_mode = UriPathNormalizationMode::Disabled;
        }
        let excluded = settings.excluded_headers.as_deref().unwrap_or_default();
        let headers = request
            .headers()
            .iter()
            .filter(|(name, _)| {
                let name = name.as_str();
                !HOP_BY_HOP_HEADERS.contains(&name)
                    && !excluded.iter().any(|excluded| excluded == name)
            })
            .map(|(name, value)| {
                std::str::from_utf8(value.as_bytes()).map(|value| (name.as_str(), value))
            })
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| "AWS SigV4 requires UTF-8 header values")?;
        let signable = SignableRequest::new(
            request.method().as_str(),
            request.uri().to_string(),
            headers.into_iter(),
            SignableBody::Bytes(request.body()),
        )
        .map_err(|_| "could not build AWS SigV4 request")?;
        let identity = credentials.into();
        let params = SigningParams::builder()
            .identity(&identity)
            .region(&self.region)
            .name(&self.service_name)
            .time(time)
            .settings(settings)
            .build()
            .map_err(|_| "could not build AWS SigV4 signing parameters")?;
        // the sdk traces raw headers and query parameters before canonicalization.
        let (instructions, _) =
            tracing::subscriber::with_default(tracing::subscriber::NoSubscriber::default(), || {
                sign(signable, &params.into())
            })
            .map_err(|_| "could not sign AWS SigV4 request")?
            .into_parts();
        let (headers, _) = instructions.into_parts();
        for signed in headers {
            let mut value = HeaderValue::from_str(signed.value())
                .map_err(|_| "invalid AWS SigV4 header value")?;
            value.set_sensitive(
                signed.sensitive() || signed.name() == header::AUTHORIZATION.as_str(),
            );
            request.headers_mut().insert(signed.name(), value);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn reads_fresh_credentials_without_taking_the_refresh_lock() {
        let chain = DefaultChain::default();
        let credentials = Credentials::new("example", "secret", None, None, "test");
        let cached = CachedCredentials::new(credentials, SystemTime::now()).unwrap();
        chain.cached.store(Some(Arc::new(cached)));
        let _lock = chain.provider.lock().await;
        let credentials =
            tokio::time::timeout(Duration::from_secs(1), chain.credentials("us-east-1"))
                .await
                .unwrap()
                .unwrap();
        assert_eq!(credentials.access_key_id(), "example");
    }

    #[test]
    fn schedules_credentials_refresh_before_expiration() {
        let now = SystemTime::UNIX_EPOCH;
        for (ttl, refresh_after) in [(3600, 3300), (120, 60)] {
            let expiry = now + Duration::from_secs(ttl);
            let credentials = Credentials::new("example", "secret", None, Some(expiry), "test");
            let cached = CachedCredentials::new(credentials, now).unwrap();
            assert_eq!(
                cached.refresh_at,
                Some(now + Duration::from_secs(refresh_after))
            );
        }
    }

    #[test]
    fn signs_aws_query_order_test_vector() {
        // aws-sigv4/aws-signing-test-suite/v4/get-vanilla-query-order-key-case
        let credentials = Credentials::new(
            "AKIDEXAMPLE",
            "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY",
            None,
            None,
            "test",
        );
        let signer = AwsSigV4Signer {
            region: "us-east-1".into(),
            service_name: "service".into(),
            credentials: SigningCredentials::Static(credentials.clone()),
        };
        let mut request =
            Request::get("https://example.amazonaws.com/?Param2=value2&Param1=value1")
                .header("authorization", "stale")
                .header("x-amz-date", "stale")
                .header("x-amz-security-token", "stale")
                .body(Bytes::new())
                .unwrap();
        let time = "2015-08-30T12:36:00Z"
            .parse::<chrono::DateTime<chrono::Utc>>()
            .unwrap()
            .into();
        signer
            .sign_with_credentials(&mut request, time, credentials)
            .unwrap();
        assert_eq!(request.headers()["x-amz-date"], "20150830T123600Z");
        assert_eq!(request.headers()[header::AUTHORIZATION], "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20150830/us-east-1/service/aws4_request, SignedHeaders=host;x-amz-date, Signature=b97d918cfa904a5beff61c982a1b6f458b799221646efd99d3219ec94cdf2500");
        assert!(!request.headers().contains_key("x-amz-security-token"));
        assert_eq!(request.uri().query(), Some("Param2=value2&Param1=value1"));
    }
}
