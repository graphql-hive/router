use std::future::Future;

use ntex::{
    time::sleep,
    util::{select, Either},
    web,
};

use crate::{
    pipeline::error::{ClientPipelineError, PipelineError},
    RouterSharedState,
};

#[inline]
pub async fn handle_timeout<TFuture: Future<Output = Result<web::HttpResponse, PipelineError>>>(
    res_fut: TFuture,
    shared_state: &RouterSharedState,
) -> TFuture::Output {
    let timeout = sleep(
        shared_state
            .router_config
            .traffic_shaping
            .router
            .request_timeout,
    );

    match select(timeout, res_fut).await {
        // If the timeout future completes first, return a timeout error response.
        Either::Left(_) => Err(ClientPipelineError::TimeoutError.into()),
        // If the request handler future completes first, return its response.
        Either::Right(res) => res,
    }
}

/// Like [`handle_timeout`], on Tokio's timer instead of ntex's, so the returned future is
/// `Send` when `res_fut` is. For operations executed off the ntex runtime.
#[inline]
pub async fn handle_timeout_on_tokio<
    TFuture: Future<Output = Result<web::HttpResponse, PipelineError>>,
>(
    res_fut: TFuture,
    shared_state: &RouterSharedState,
) -> TFuture::Output {
    let timeout = shared_state
        .router_config
        .traffic_shaping
        .router
        .request_timeout;

    match tokio::time::timeout(timeout, res_fut).await {
        Ok(res) => res,
        Err(_) => Err(ClientPipelineError::TimeoutError.into()),
    }
}
