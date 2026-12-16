use std::fmt;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use arc_swap::ArcSwapOption;
use async_trait::async_trait;
use aws_config::default_provider::credentials::DefaultCredentialsChain;
#[cfg(feature = "aws-lc-rs")]
use aws_config::default_provider::region::DefaultRegionChain;
use aws_config::Region;
use aws_credential_types::provider::error::CredentialsError;
use aws_credential_types::provider::{ProvideCredentials, SharedCredentialsProvider};
use aws_credential_types::Credentials;
use aws_smithy_runtime_api::client::identity::Identity;
use http::HeaderValue;
use rand::prelude::*;
use tokio::sync::{watch, Notify};
use tracing::instrument::WithSubscriber;
use tracing::{debug, warn, Dispatch};

use super::AwsSigV4Error;
use crate::background_tasks::{BackgroundTask, CancellationToken};
use crate::telemetry::logging::targets;

const REFRESH_AHEAD: Duration = Duration::from_secs(5 * 60);

/// Leaves room for the providers' own retries, like the AWS SDK's identity cache (about 20s).
const LOAD_TIMEOUT: Duration = Duration::from_secs(30);

const MIN_RETRY_DELAY: Duration = Duration::from_secs(1);

const MAX_RETRY_DELAY: Duration = Duration::from_secs(60);

pub(crate) struct AwsCredentials {
    /// Converted to the identity the SDK signs with once per load, not on every request: the
    /// AWS providers attach properties to the credentials, which a conversion copies.
    cached: ArcSwapOption<Identity>,
    first_use: Notify,
    status: watch::Receiver<Status>,
}

#[derive(Debug, Clone, Copy)]
enum Status {
    Dormant,
    Loading,
    Loaded,
    Failed(AwsSigV4Error),
}

impl AwsCredentials {
    /// Without valid credentials, waits for the load in progress, but fails right away after a
    /// failed one.
    pub(super) async fn wait_until_ready(&self) -> Result<(), AwsSigV4Error> {
        if self.is_loaded() {
            return Ok(());
        }
        tokio::time::timeout(LOAD_TIMEOUT, self.wait_for_load())
            .await
            .unwrap_or(Err(AwsSigV4Error::CredentialsTimedOut))
    }

    async fn wait_for_load(&self) -> Result<(), AwsSigV4Error> {
        let mut status = self.status.clone();
        loop {
            // seen before the cache check, so a load that completes after it wakes `changed`
            let current = *status.borrow_and_update();
            if self.is_loaded() {
                return Ok(());
            }
            match current {
                Status::Dormant => self.first_use.notify_one(),
                Status::Loading | Status::Loaded => {}
                Status::Failed(error) => return Err(error),
            }
            // the task has stopped, e.g. on shutdown
            if status.changed().await.is_err() {
                return Err(AwsSigV4Error::CredentialsNotLoaded);
            }
        }
    }

    /// Whether credentials valid now are loaded.
    pub(super) fn is_loaded(&self) -> bool {
        self.with_identity_at(SystemTime::now(), |_| ()).is_some()
    }

    /// Calls `f` with the identity of the credentials if they're valid at `time`, borrowed from
    /// the cache, so concurrent requests share it without copying it or counting references.
    pub(super) fn with_identity_at<T>(
        &self,
        time: SystemTime,
        f: impl FnOnce(&Identity) -> T,
    ) -> Option<T> {
        let cached = self.cached.load();
        let identity = cached.as_deref()?;
        let valid = identity.expiration().is_none_or(|expiry| expiry > time);
        valid.then(|| f(identity))
    }
}

impl fmt::Debug for AwsCredentials {
    // never prints the credentials, not even the access key ID
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AwsCredentials")
            .field("loaded", &self.cached.load().is_some())
            .finish_non_exhaustive()
    }
}

/// Dormant until the first signed request, so routers that don't sign make no AWS call.
pub(crate) struct AwsCredentialsTask {
    credentials: Arc<AwsCredentials>,
    source: Source,
    status: watch::Sender<Status>,
}

enum Source {
    DefaultChain,
    #[cfg(any(test, feature = "testing"))]
    Provider(SharedCredentialsProvider),
    /// Builds the provider like the default chain does, which can take time.
    #[cfg(test)]
    Build(
        Box<
            dyn Fn() -> futures::future::BoxFuture<'static, SharedCredentialsProvider>
                + Send
                + Sync,
        >,
    ),
}

#[cfg(feature = "testing")]
tokio::task_local! {
    /// Credentials for the routers set up within its scope, in place of the default chain's.
    /// `None` leaves them without any. Tests use it so they don't depend on the environment.
    pub static TEST_CREDENTIALS: Option<Credentials>;
}

impl AwsCredentialsTask {
    pub(crate) fn new() -> (Arc<AwsCredentials>, Self) {
        #[cfg(feature = "testing")]
        if let Ok(credentials) = TEST_CREDENTIALS.try_with(Clone::clone) {
            return match credentials {
                Some(credentials) => Self::with_provider(credentials),
                None => Self::with_provider(
                    aws_credential_types::credential_fn::provide_credentials_fn(|| async {
                        Err(CredentialsError::not_loaded("no test credentials"))
                    }),
                ),
            };
        }
        Self::with_source(Source::DefaultChain)
    }

    #[cfg(any(test, feature = "testing"))]
    pub(crate) fn with_provider(
        provider: impl ProvideCredentials + 'static,
    ) -> (Arc<AwsCredentials>, Self) {
        Self::with_source(Source::Provider(SharedCredentialsProvider::new(provider)))
    }

    fn with_source(source: Source) -> (Arc<AwsCredentials>, Self) {
        let (status, receiver) = watch::channel(Status::Dormant);
        let credentials = Arc::new(AwsCredentials {
            cached: ArcSwapOption::empty(),
            first_use: Notify::new(),
            status: receiver,
        });
        let task = Self {
            credentials: credentials.clone(),
            source,
            status,
        };
        (credentials, task)
    }

    /// Resolves the region to log it, and passes it on so the chain doesn't resolve it again.
    async fn provider(&self) -> (SharedCredentialsProvider, Option<Region>) {
        match &self.source {
            Source::DefaultChain => {
                let builder = DefaultCredentialsChain::builder();
                #[cfg(feature = "aws-lc-rs")]
                let region = DefaultRegionChain::builder().build().region().await;
                #[cfg(not(feature = "aws-lc-rs"))]
                let (builder, region) = {
                    use aws_config::environment::EnvironmentVariableRegionProvider;
                    use aws_config::imds::region::ImdsRegionProvider;
                    use aws_config::meta::region::RegionProviderChain;
                    use aws_config::profile::ProfileFileRegionProvider;
                    use aws_config::provider_config::ProviderConfig;
                    use aws_smithy_http_client::tls::{rustls_provider::CryptoMode, Provider};

                    // The SDK's default HTTPS client requires AWS-LC. Use ring for both
                    // credentials and IMDS, keeping the SDK's default region lookup order.
                    let client = aws_smithy_http_client::Builder::new()
                        .tls_provider(Provider::Rustls(CryptoMode::Ring))
                        .build_https();
                    let config = ProviderConfig::default().with_http_client(client);
                    let region =
                        RegionProviderChain::first_try(EnvironmentVariableRegionProvider::new())
                            .or_else(ProfileFileRegionProvider::new())
                            .or_else(ImdsRegionProvider::builder().configure(&config).build())
                            .region()
                            .await;
                    (builder.configure(config), region)
                };
                let chain = builder.region(region.clone()).build().await;
                (SharedCredentialsProvider::new(chain), region)
            }
            #[cfg(any(test, feature = "testing"))]
            Source::Provider(provider) => (provider.clone(), None),
            #[cfg(test)]
            Source::Build(build) => (build().await, None),
        }
    }

    async fn load(
        &self,
        provider: &mut Option<(SharedCredentialsProvider, Option<Region>)>,
    ) -> Result<Credentials, AwsSigV4Error> {
        let (provider, _) = match provider {
            Some(provider) => provider,
            None => {
                // the SDK can log raw provider errors and requests
                let built = self.provider().with_subscriber(Dispatch::none()).await;
                debug!(
                    target: targets::HTTP_CLIENT,
                    aws_region = region_name(built.1.as_ref()),
                    "loading AWS credentials"
                );
                provider.insert(built)
            }
        };
        // inside the future, so the dispatcher also covers creating the provider's future
        let load = async { provider.provide_credentials().await }.with_subscriber(Dispatch::none());
        let credentials = load.await.map_err(|error| match error {
            CredentialsError::CredentialsNotLoaded(_) => AwsSigV4Error::CredentialsNotLoaded,
            CredentialsError::ProviderTimedOut(_) => AwsSigV4Error::CredentialsTimedOut,
            CredentialsError::InvalidConfiguration(_) => AwsSigV4Error::CredentialsConfiguration,
            _ => AwsSigV4Error::CredentialsLoadFailed,
        })?;
        validate(credentials)
    }

    fn store(&self, credentials: Credentials) -> Option<Duration> {
        let refresh_in = credentials.expiry().map(|expiry| {
            refresh_delay(expiry.duration_since(SystemTime::now()).unwrap_or_default())
        });
        debug!(
            target: targets::HTTP_CLIENT,
            expiry = ?credentials.expiry(),
            refresh_in = ?refresh_in,
            "loaded AWS credentials"
        );
        self.credentials
            .cached
            .store(Some(Arc::new(credentials.into())));
        self.status.send_replace(Status::Loaded);
        refresh_in
    }
}

#[async_trait]
impl BackgroundTask for AwsCredentialsTask {
    fn id(&self) -> &str {
        "aws-sigv4-credentials"
    }

    async fn run(&self, token: CancellationToken) {
        tokio::select! {
            _ = token.cancelled() => return,
            _ = self.credentials.first_use.notified() => {}
        }

        let mut provider = None;
        let mut failures = 0u32;
        loop {
            self.status.send_replace(Status::Loading);
            let loaded = tokio::select! {
                _ = token.cancelled() => return,
                loaded = tokio::time::timeout(LOAD_TIMEOUT, self.load(&mut provider)) => {
                    loaded.unwrap_or(Err(AwsSigV4Error::CredentialsTimedOut))
                }
            };
            let next_load = match loaded {
                Ok(credentials) => {
                    failures = 0;
                    self.store(credentials)
                }
                Err(error) => {
                    failures = failures.saturating_add(1);
                    let retry_in = jittered(retry_delay(failures));
                    let using_previous_credentials = self.credentials.is_loaded();
                    let aws_region = provider.as_ref().and_then(|(_, region)| region.as_ref());
                    warn!(
                        target: targets::HTTP_CLIENT,
                        %error,
                        using_previous_credentials,
                        retry_in = ?retry_in,
                        aws_region = region_name(aws_region),
                        "failed to load AWS credentials for SigV4 signing"
                    );
                    self.status.send_replace(Status::Failed(error));
                    // the chain remembers what it didn't find, like a missing credentials file,
                    // so it's built again until it loads credentials once
                    if self.credentials.cached.load().is_none() {
                        provider = None;
                    }
                    Some(retry_in)
                }
            };
            // credentials without an expiry are never refreshed
            let Some(next_load) = next_load else {
                token.cancelled().await;
                return;
            };
            tokio::select! {
                _ = token.cancelled() => return,
                _ = tokio::time::sleep(next_load) => {}
            }
        }
    }
}

fn region_name(region: Option<&Region>) -> &str {
    region.map_or("none", |region| region.as_ref())
}

/// Runs before caching, so unusable credentials never replace valid ones. IAM and STS access key
/// IDs are word characters, and some providers return an empty session token.
fn validate(credentials: Credentials) -> Result<Credentials, AwsSigV4Error> {
    if credentials
        .expiry()
        .is_some_and(|expiry| expiry <= SystemTime::now())
    {
        return Err(AwsSigV4Error::ExpiredCredentials);
    }
    let access_key_id = credentials.access_key_id();
    if access_key_id.is_empty()
        || !access_key_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        || credentials.secret_access_key().is_empty()
        || credentials.session_token().is_some_and(|token| {
            token.trim().is_empty() || HeaderValue::from_bytes(token.as_bytes()).is_err()
        })
    {
        return Err(AwsSigV4Error::InvalidCredentials);
    }
    Ok(credentials)
}

/// Halving short validities keeps a provider that returns the same credentials from being called
/// in a loop.
fn refresh_delay(remaining: Duration) -> Duration {
    remaining
        .saturating_sub(REFRESH_AHEAD)
        .max(remaining / 2)
        .max(MIN_RETRY_DELAY)
}

fn retry_delay(failures: u32) -> Duration {
    let doublings = failures.saturating_sub(1).min(6);
    (MIN_RETRY_DELAY * (1 << doublings)).min(MAX_RETRY_DELAY)
}

fn jittered(delay: Duration) -> Duration {
    delay.mul_f64(rand::rng().random_range(0.9..=1.0))
}

#[cfg(test)]
mod tests {
    use std::future::pending;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use futures::future::join_all;
    use futures::FutureExt;

    use super::*;
    use crate::executor::executors::aws_sigv4::tests::{
        hanging_provider, mock_provider, running, LogBuffer,
    };

    fn expiring_in(key: &str, ttl: Duration) -> Credentials {
        Credentials::new(
            key,
            "secret",
            Some("token".into()),
            Some(SystemTime::now() + ttl),
            "mock",
        )
    }

    fn expired() -> Credentials {
        Credentials::new(
            "EXPIRED",
            "secret",
            None,
            Some(SystemTime::UNIX_EPOCH),
            "mock",
        )
    }

    fn provider_error() -> CredentialsError {
        CredentialsError::provider_error("credentials endpoint unavailable")
    }

    fn calls(calls: &AtomicUsize) -> usize {
        calls.load(Ordering::SeqCst)
    }

    async fn settle() {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }

    /// Waits like a signed request, then gives the access key ID of the credentials it signs with.
    async fn ready_key(credentials: &AwsCredentials) -> Result<String, AwsSigV4Error> {
        credentials.wait_until_ready().await?;
        let key = credentials.with_identity_at(SystemTime::now(), |identity| {
            let credentials = identity.data::<Credentials>().expect("AWS credentials");
            credentials.access_key_id().to_owned()
        });
        Ok(key.expect("valid credentials once ready"))
    }

    const HOUR: Duration = Duration::from_secs(3600);

    #[test]
    fn refreshes_up_to_five_minutes_before_expiry() {
        for (remaining, refresh_in) in [
            (HOUR, Duration::from_secs(55 * 60)),
            (Duration::from_secs(10 * 60), Duration::from_secs(5 * 60)),
            (Duration::from_secs(6 * 60), Duration::from_secs(3 * 60)),
            (Duration::from_secs(4), Duration::from_secs(2)),
            (Duration::from_millis(500), MIN_RETRY_DELAY),
            (Duration::ZERO, MIN_RETRY_DELAY),
        ] {
            assert_eq!(refresh_delay(remaining), refresh_in, "{remaining:?}");
        }
        for (failures, retry_in) in [(1, 1), (2, 2), (6, 32), (7, 60), (u32::MAX, 60)] {
            assert_eq!(retry_delay(failures), Duration::from_secs(retry_in));
        }
        for _ in 0..100 {
            let delay = jittered(Duration::from_secs(10));
            assert!(delay >= Duration::from_secs(9) && delay <= Duration::from_secs(10));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn makes_no_call_before_the_first_signed_request() {
        let (provider, provider_calls) =
            mock_provider(Duration::ZERO, |_| Ok(expiring_in("A", HOUR)));
        let (credentials, _token, _task) = running(provider);

        tokio::time::advance(24 * HOUR).await;
        assert_eq!(calls(&provider_calls), 0);

        assert_eq!(ready_key(&credentials).await.unwrap(), "A");
        assert_eq!(calls(&provider_calls), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn concurrent_callers_share_a_single_load() {
        let (provider, provider_calls) =
            mock_provider(Duration::from_millis(100), |_| Ok(expiring_in("A", HOUR)));
        let (credentials, _token, _task) = running(provider);

        let results = join_all((0..50).map(|_| ready_key(&credentials))).await;

        assert!(results.iter().all(|result| result.as_ref().unwrap() == "A"));
        assert_eq!(calls(&provider_calls), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_load_completes_after_every_caller_gave_up() {
        let (provider, provider_calls) =
            mock_provider(Duration::from_millis(200), |_| Ok(expiring_in("A", HOUR)));
        let (credentials, _token, _task) = running(provider);

        let gave_up = join_all((0..20).map(|_| {
            tokio::time::timeout(Duration::from_millis(50), credentials.wait_until_ready())
        }))
        .await;
        assert!(gave_up.iter().all(Result::is_err));

        tokio::time::sleep(Duration::from_millis(200)).await;
        let cached = ready_key(&credentials)
            .now_or_never()
            .expect("served from the cache");
        assert_eq!(cached.unwrap(), "A");
        assert_eq!(calls(&provider_calls), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn refreshes_without_traffic() {
        let (provider, provider_calls) = mock_provider(Duration::ZERO, |call| match call {
            0 => Ok(expiring_in("A", HOUR)),
            _ => Ok(expiring_in("B", HOUR)),
        });
        let (credentials, _token, _task) = running(provider);
        assert_eq!(ready_key(&credentials).await.unwrap(), "A");

        tokio::time::advance(HOUR - REFRESH_AHEAD).await;
        settle().await;

        assert_eq!(calls(&provider_calls), 2);
        assert_eq!(ready_key(&credentials).await.unwrap(), "B");
    }

    #[tokio::test(start_paused = true)]
    async fn serves_valid_credentials_during_a_slow_refresh() {
        let (provider, provider_calls) =
            mock_provider(Duration::from_secs(20), |call| match call {
                0 => Ok(expiring_in("A", Duration::from_secs(4))),
                _ => Ok(expiring_in("B", HOUR)),
            });
        let (credentials, _token, _task) = running(provider);
        assert_eq!(ready_key(&credentials).await.unwrap(), "A");

        tokio::time::advance(Duration::from_secs(2)).await;
        settle().await;
        assert_eq!(calls(&provider_calls), 2);
        let during_refresh = ready_key(&credentials).now_or_never().expect("not waiting");
        assert_eq!(during_refresh.unwrap(), "A");

        tokio::time::advance(Duration::from_secs(20)).await;
        settle().await;
        assert_eq!(ready_key(&credentials).await.unwrap(), "B");
    }

    #[tokio::test(start_paused = true)]
    async fn backs_off_after_failures_and_recovers() {
        let (provider, provider_calls) = mock_provider(Duration::ZERO, |call| match call {
            0..=2 => Err(provider_error()),
            _ => Ok(expiring_in("A", HOUR)),
        });
        let (credentials, _token, _task) = running(provider);

        assert_eq!(
            credentials.wait_until_ready().await.unwrap_err(),
            AwsSigV4Error::CredentialsLoadFailed
        );
        let failed = credentials
            .wait_until_ready()
            .now_or_never()
            .expect("not waiting");
        assert_eq!(failed.unwrap_err(), AwsSigV4Error::CredentialsLoadFailed);
        assert_eq!(calls(&provider_calls), 1);

        for (retry_in, calls_after) in [(1, 2), (2, 3), (4, 4)] {
            tokio::time::advance(Duration::from_secs(retry_in)).await;
            settle().await;
            assert_eq!(calls(&provider_calls), calls_after);
        }
        assert_eq!(ready_key(&credentials).await.unwrap(), "A");

        // the backoff is reset
        tokio::time::advance(MAX_RETRY_DELAY).await;
        settle().await;
        assert_eq!(calls(&provider_calls), 4);
    }

    #[tokio::test(start_paused = true)]
    async fn short_lived_credentials_are_not_refreshed_in_a_loop() {
        // the same credentials every time
        let short_lived = expiring_in("A", Duration::from_secs(4));
        let (provider, provider_calls) =
            mock_provider(Duration::ZERO, move |_| Ok(short_lived.clone()));
        let (credentials, _token, _task) = running(provider);
        credentials.wait_until_ready().await.unwrap();

        tokio::time::sleep(Duration::from_secs(20)).await;

        // refreshed every 2s
        assert!(
            (10..=13).contains(&calls(&provider_calls)),
            "{provider_calls:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn rejects_unusable_credentials_without_caching_them() {
        let with_token = |access_key_id: &str, session_token: &str| {
            Credentials::new(
                access_key_id,
                "secret",
                Some(session_token.into()),
                None,
                "mock",
            )
        };
        for (unusable, error) in [
            (expired(), AwsSigV4Error::ExpiredCredentials),
            (
                with_token("AKID\nEXAMPLE", "valid-token"),
                AwsSigV4Error::InvalidCredentials,
            ),
            (
                with_token("AKIDEXAMPLE", "token\nvalue"),
                AwsSigV4Error::InvalidCredentials,
            ),
            (
                with_token("AKIDEXAMPLE", " "),
                AwsSigV4Error::InvalidCredentials,
            ),
        ] {
            let (provider, _) = mock_provider(Duration::ZERO, move |_| Ok(unusable.clone()));
            let (credentials, _token, _task) = running(provider);

            assert_eq!(credentials.wait_until_ready().await.unwrap_err(), error);
            assert!(credentials.cached.load().is_none());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn keeps_the_previous_credentials_until_a_refresh_succeeds() {
        let (provider, provider_calls) = mock_provider(Duration::ZERO, |call| match call {
            0 => Ok(expiring_in("A", Duration::from_secs(6 * 60))),
            1 => Err(provider_error()),
            2 => Ok(expired()),
            3 => Ok(Credentials::new(
                "AKID/EXAMPLE",
                "secret",
                None,
                None,
                "mock",
            )),
            4 => Ok(Credentials::new(
                "AKID",
                "secret",
                Some("  ".into()),
                None,
                "mock",
            )),
            _ => Ok(expiring_in("B", HOUR)),
        });
        let (credentials, task) = AwsCredentialsTask::with_provider(provider);
        let buffer = LogBuffer::default();
        tokio::spawn(
            async move { task.run(CancellationToken::new()).await }
                .with_subscriber(buffer.subscriber()),
        );

        // the test logs to the buffer too: with a single subscriber registered, tracing would
        // take a callsite's interest from the thread that hits it first, maybe another test's
        async {
            assert_eq!(ready_key(&credentials).await.unwrap(), "A");
            tokio::time::advance(Duration::from_secs(3 * 60)).await;
            for retry_in in [1, 2, 4, 8] {
                settle().await;
                assert_eq!(ready_key(&credentials).await.unwrap(), "A");
                tokio::time::advance(Duration::from_secs(retry_in)).await;
            }
            settle().await;
        }
        .with_subscriber(buffer.subscriber())
        .await;

        assert_eq!(calls(&provider_calls), 6);
        assert_eq!(ready_key(&credentials).await.unwrap(), "B");
        let logs = buffer.output();
        assert_eq!(logs.matches("using_previous_credentials=true").count(), 4);
    }

    #[tokio::test(start_paused = true)]
    async fn does_not_fall_back_to_expired_credentials() {
        let (provider, _) = mock_provider(Duration::ZERO, |_| Err(provider_error()));
        let (credentials, _token, _task) = running(provider);
        credentials.cached.store(Some(Arc::new(expired().into())));

        assert_eq!(
            credentials.wait_until_ready().await.unwrap_err(),
            AwsSigV4Error::CredentialsLoadFailed
        );
    }

    #[tokio::test(start_paused = true)]
    async fn credentials_without_expiry_are_never_reloaded() {
        let (provider, provider_calls) = mock_provider(Duration::ZERO, |_| {
            Ok(Credentials::new("A", "secret", None, None, "mock"))
        });
        let (credentials, _token, _task) = running(provider);
        credentials.wait_until_ready().await.unwrap();

        tokio::time::advance(24 * HOUR).await;
        settle().await;

        assert_eq!(calls(&provider_calls), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_provider_that_never_answers_times_out() {
        let (credentials, _token, _task) = running(hanging_provider());

        let error = credentials.wait_until_ready().await.unwrap_err();

        assert_eq!(error, AwsSigV4Error::CredentialsTimedOut);
    }

    #[tokio::test(start_paused = true)]
    async fn builds_the_provider_again_after_it_timed_out() {
        let (provider, provider_calls) =
            mock_provider(Duration::ZERO, |_| Ok(expiring_in("A", HOUR)));
        let provider = SharedCredentialsProvider::new(provider);
        let builds = Arc::new(AtomicUsize::new(0));
        let build = {
            let builds = builds.clone();
            move || {
                // the first build hangs, like a region lookup on an unreachable IMDS
                let hangs = builds.fetch_add(1, Ordering::SeqCst) == 0;
                let provider = provider.clone();
                async move {
                    if hangs {
                        pending::<()>().await;
                    }
                    provider
                }
                .boxed()
            }
        };
        let (credentials, task) = AwsCredentialsTask::with_source(Source::Build(Box::new(build)));
        tokio::spawn(async move { task.run(CancellationToken::new()).await });

        let error = credentials.wait_until_ready().await.unwrap_err();
        tokio::time::sleep(MAX_RETRY_DELAY).await;

        assert_eq!(error, AwsSigV4Error::CredentialsTimedOut);
        assert_eq!(ready_key(&credentials).await.unwrap(), "A");
        assert_eq!(calls(&builds), 2);
        assert_eq!(calls(&provider_calls), 1);
    }

    /// Counts the builds, and gives each one the provider `provider` returns for its number.
    fn counted_builds(
        provider: impl Fn(usize) -> SharedCredentialsProvider + Send + Sync + 'static,
    ) -> (Source, Arc<AtomicUsize>) {
        let builds = Arc::new(AtomicUsize::new(0));
        let build = {
            let builds = builds.clone();
            move || {
                let provider = provider(builds.fetch_add(1, Ordering::SeqCst));
                async move { provider }.boxed()
            }
        };
        (Source::Build(Box::new(build)), builds)
    }

    #[tokio::test(start_paused = true)]
    async fn builds_the_chain_again_until_it_loads_credentials() {
        // the first chain keeps failing, like one that found no credentials file at first
        let (source, builds) = counted_builds(|build| {
            let (provider, _) = mock_provider(Duration::ZERO, move |_| match build {
                0 => Err(provider_error()),
                _ => Ok(expiring_in("A", HOUR)),
            });
            SharedCredentialsProvider::new(provider)
        });
        let (credentials, task) = AwsCredentialsTask::with_source(source);
        tokio::spawn(async move { task.run(CancellationToken::new()).await });

        let error = credentials.wait_until_ready().await.unwrap_err();
        tokio::time::sleep(MAX_RETRY_DELAY).await;

        assert_eq!(error, AwsSigV4Error::CredentialsLoadFailed);
        assert_eq!(ready_key(&credentials).await.unwrap(), "A");
        assert_eq!(calls(&builds), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn keeps_the_chain_once_it_loaded_credentials() {
        let (provider, provider_calls) = mock_provider(Duration::ZERO, |call| match call {
            0 => Ok(expiring_in("A", 2 * REFRESH_AHEAD)),
            _ => Err(provider_error()),
        });
        let provider = SharedCredentialsProvider::new(provider);
        let (source, builds) = counted_builds(move |_| provider.clone());
        let (credentials, task) = AwsCredentialsTask::with_source(source);
        tokio::spawn(async move { task.run(CancellationToken::new()).await });

        credentials.wait_until_ready().await.unwrap();
        tokio::time::sleep(REFRESH_AHEAD + 3 * MAX_RETRY_DELAY).await;

        assert!(calls(&provider_calls) > 2);
        assert_eq!(calls(&builds), 1);
        assert_eq!(ready_key(&credentials).await.unwrap(), "A");
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_during_a_load_releases_the_callers() {
        let (credentials, token, task) = running(hanging_provider());
        let caller = tokio::spawn({
            let credentials = credentials.clone();
            async move { credentials.wait_until_ready().await }
        });
        settle().await;

        token.cancel();

        tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .expect("credential task did not stop")
            .expect("credential task failed");
        let released = tokio::time::timeout(Duration::from_secs(1), caller).await;
        assert_eq!(
            released.unwrap().unwrap().unwrap_err(),
            AwsSigV4Error::CredentialsNotLoaded
        );
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_while_waiting_to_refresh_keeps_the_valid_credentials() {
        let (provider, provider_calls) =
            mock_provider(Duration::ZERO, |_| Ok(expiring_in("A", HOUR)));
        let (credentials, token, task) = running(provider);
        credentials.wait_until_ready().await.unwrap();

        token.cancel();

        tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .expect("credential task did not stop")
            .expect("credential task failed");
        assert_eq!(ready_key(&credentials).await.unwrap(), "A");
        assert_eq!(calls(&provider_calls), 1);
    }

    #[tokio::test]
    async fn fails_without_a_running_task() {
        let (provider, _) = mock_provider(Duration::ZERO, |_| Ok(expiring_in("A", HOUR)));
        let (credentials, _) = AwsCredentialsTask::with_provider(provider);

        let error = credentials
            .wait_until_ready()
            .now_or_never()
            .expect("not waiting");

        assert_eq!(error.unwrap_err(), AwsSigV4Error::CredentialsNotLoaded);
    }

    #[tokio::test]
    async fn debug_output_does_not_expose_the_credentials() {
        let (provider, _) = mock_provider(Duration::ZERO, |_| {
            Ok(Credentials::new(
                "AKIDSECRETID",
                "very-secret-key",
                Some("very-secret-token".into()),
                None,
                "mock",
            ))
        });
        let (credentials, _token, _task) = running(provider);
        credentials.wait_until_ready().await.unwrap();

        let debug = format!("{credentials:?}");
        assert_eq!(debug, "AwsCredentials { loaded: true, .. }");
    }
}
