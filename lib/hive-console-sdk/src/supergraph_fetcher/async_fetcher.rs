use recloser::AsyncRecloser;
use reqwest::header::{HeaderValue, IF_NONE_MATCH};
use reqwest_middleware::{ClientBuilder, ClientWithMiddleware};
use retry_policies::policies::ExponentialBackoff;
use tokio::sync::RwLock;

use crate::endpoint_rounds::{is_transient, try_endpoints, Failed};
use crate::supergraph_fetcher::{
    builder::SupergraphFetcherBuilder, SupergraphFetcher, SupergraphFetcherError,
};

#[derive(Debug)]
pub struct SupergraphFetcherAsyncState {
    endpoints_with_circuit_breakers: Vec<(String, AsyncRecloser)>,
    reqwest_client: ClientWithMiddleware,
    retry_policy: ExponentialBackoff,
}

impl SupergraphFetcher<SupergraphFetcherAsyncState> {
    pub async fn fetch_supergraph(&self) -> Result<Option<String>, SupergraphFetcherError> {
        let endpoints = &self.state.endpoints_with_circuit_breakers;
        let etag = self.get_latest_etag().await;
        let resp = try_endpoints(endpoints.len(), &self.state.retry_policy, |index| {
            let (endpoint, circuit_breaker) = &endpoints[index];
            self.fetch_from(endpoint, circuit_breaker, etag.clone())
        })
        .await?;

        if resp.status().as_u16() == 304 {
            return Ok(None);
        }

        let etag = resp.headers().get("etag");
        self.update_latest_etag(etag).await;
        let text = resp
            .text()
            .await
            .map_err(SupergraphFetcherError::ResponseParse)?;
        Ok(Some(text))
    }

    async fn fetch_from(
        &self,
        endpoint: &str,
        circuit_breaker: &AsyncRecloser,
        etag: Option<HeaderValue>,
    ) -> Result<reqwest::Response, Failed<SupergraphFetcherError>> {
        let mut req = self.state.reqwest_client.get(endpoint);
        if let Some(etag) = etag {
            req = req.header(IF_NONE_MATCH, etag);
        }
        let resp_fut = async {
            let resp = req
                .send()
                .await
                .map_err(|err| Failed::retryable(SupergraphFetcherError::Network(err)))?;
            let status = resp.status();
            // 4xx and 5xx both count as errors, for the circuit breaker too
            if !status.is_client_error() && !status.is_server_error() {
                return Ok(resp);
            }
            let error = SupergraphFetcherError::Network(reqwest_middleware::Error::Middleware(
                anyhow::anyhow!("CDN answered with {status}"),
            ));
            if is_transient(status) {
                Err(Failed::retryable(error))
            } else {
                Err(Failed::fatal(error))
            }
        };

        circuit_breaker.call(resp_fut).await.map_err(|e| match e {
            recloser::Error::Inner(failed) => failed,
            recloser::Error::Rejected => {
                Failed::fatal(SupergraphFetcherError::RejectedByCircuitBreaker)
            }
        })
    }

    async fn get_latest_etag(&self) -> Option<HeaderValue> {
        let guard = self.etag.read().await;

        guard.clone()
    }
    async fn update_latest_etag(&self, etag: Option<&HeaderValue>) -> () {
        let mut guard = self.etag.write().await;

        if let Some(etag_value) = etag {
            *guard = Some(etag_value.clone());
        } else {
            *guard = None;
        }
    }
}

impl SupergraphFetcherBuilder {
    /// Builds an asynchronous SupergraphFetcher
    pub fn build_async(
        self,
    ) -> Result<SupergraphFetcher<SupergraphFetcherAsyncState>, SupergraphFetcherError> {
        self.validate_endpoints()?;

        let headers = self.prepare_headers()?;

        let mut reqwest_agent = reqwest::Client::builder()
            .danger_accept_invalid_certs(self.accept_invalid_certs)
            .connect_timeout(self.connect_timeout)
            .timeout(self.request_timeout)
            .default_headers(headers);

        if let Some(user_agent) = self.user_agent {
            reqwest_agent = reqwest_agent.user_agent(user_agent);
        }

        let reqwest_agent = reqwest_agent
            .build()
            .map_err(SupergraphFetcherError::HTTPClientCreation)?;
        let reqwest_client = ClientBuilder::new(reqwest_agent).build();

        Ok(SupergraphFetcher {
            state: SupergraphFetcherAsyncState {
                reqwest_client,
                retry_policy: self.retry_policy,
                endpoints_with_circuit_breakers: self
                    .endpoints
                    .into_iter()
                    .map(|endpoint| {
                        let circuit_breaker = self
                            .circuit_breaker
                            .clone()
                            .unwrap_or_default()
                            .build_async()
                            .map_err(SupergraphFetcherError::CircuitBreakerCreation);
                        circuit_breaker.map(|cb| (endpoint, cb))
                    })
                    .collect::<Result<Vec<_>, _>>()?,
            },
            etag: RwLock::new(None),
        })
    }
}
