use crate::executor::executors::http_callback::{
    CallbackFailure, CallbackMessage, CallbackSubscription, CallbackSubscriptionsMap,
    CALLBACK_PROTOCOL_VERSION, SUBSCRIPTION_PROTOCOL_HEADER,
};
use crate::executor::executors::subscription_buffer::{try_send_or_drop, SendOutcome};
use crate::executor::response::graphql_error::GraphQLError;
use crate::telemetry::logging::targets;
use crate::telemetry::metrics::subscription_metrics::SubscriptionTransport;
use crate::telemetry::TelemetryContext;
use crate::RouterAppState;
use bytes::Bytes as BytesLib;
use dashmap::mapref::one::Ref;
use http::StatusCode;
use ntex::util::Bytes;
use ntex::web::WebResponseError;
use ntex::web::{self, types::Path, HttpRequest, HttpResponse};
use serde::Deserialize;
use strum::EnumString;
use tracing::{debug, error, trace, warn};

#[derive(Debug, Deserialize, EnumString)]
#[serde(rename_all = "lowercase")]
#[strum(serialize_all = "lowercase")]
enum CallbackKind {
    Subscription,
}

#[derive(Debug, Deserialize, EnumString)]
#[serde(rename_all = "lowercase")]
#[strum(serialize_all = "lowercase")]
enum CallbackAction {
    Check,
    Next,
    Complete,
}

#[derive(Debug, Deserialize)]
struct CallbackPayload<'a> {
    // unused in code, but used for validation
    #[allow(unused)]
    kind: CallbackKind,
    action: CallbackAction,
    id: String,
    verifier: String,
    #[serde(borrow, default)]
    payload: Option<sonic_rs::LazyValue<'a>>,
    #[serde(default)]
    errors: Option<Vec<GraphQLError>>,
}

#[derive(thiserror::Error, Debug)]
pub enum CallbackError {
    #[error("Invalid or missing protocol header")]
    InvalidProtocolHeader,
    #[error("Failed to parse callback payload")]
    PayloadParseError(#[from] sonic_rs::Error),
    #[error("Subscription ID mismatch")]
    SubscriptionIdMismatch { path: String, body: String },
    #[error("Missing payload in next message for subscription ID")]
    MissingPayload { subscription_id: String },
    #[error("Subscription not found, may have been terminated for subscription ID")]
    SubscriptionNotFound { subscription_id: String },
    #[error("Invalid verifier for subscription ID")]
    InvalidVerifier { subscription_id: String },
    #[error("Subscription receiver dropped for subscription ID")]
    SubscriptionDropped { subscription_id: String },
}

impl CallbackError {
    fn log(&self) {
        match self {
            CallbackError::InvalidProtocolHeader => {
                warn!(target: targets::SUBSCRIPTIONS, "{}", self)
            }
            CallbackError::PayloadParseError(err) => {
                error!(target: targets::SUBSCRIPTIONS, error = ?err, "{}", self)
            }
            CallbackError::SubscriptionIdMismatch { path, body } => {
                warn!(target: targets::SUBSCRIPTIONS, path, body, "{}", self)
            }
            CallbackError::MissingPayload { subscription_id } => {
                warn!(target: targets::SUBSCRIPTIONS, subscription_id, "{}", self)
            }
            CallbackError::SubscriptionNotFound { subscription_id } => {
                warn!(target: targets::SUBSCRIPTIONS, subscription_id, "{}", self)
            }
            CallbackError::InvalidVerifier { subscription_id } => {
                warn!(target: targets::SUBSCRIPTIONS, subscription_id, "{}", self)
            }
            CallbackError::SubscriptionDropped { subscription_id } => {
                debug!(target: targets::SUBSCRIPTIONS, subscription_id, "{}", self)
            }
        }
    }
}

impl CallbackError {
    fn status_code(&self) -> StatusCode {
        match self {
            CallbackError::InvalidProtocolHeader
            | CallbackError::PayloadParseError(_)
            | CallbackError::MissingPayload { .. }
            | CallbackError::InvalidVerifier { .. } => StatusCode::BAD_REQUEST,
            CallbackError::SubscriptionNotFound { .. }
            | CallbackError::SubscriptionDropped { .. }
            | CallbackError::SubscriptionIdMismatch { .. } => StatusCode::NOT_FOUND,
        }
    }
}

// rendered for any app state, the response only depends on the error itself
impl<St> WebResponseError<St, web::DefaultError> for CallbackError {
    fn error_response(&self, _: &St) -> HttpResponse {
        self.log();
        HttpResponse::builder(self.status_code())
            .header(SUBSCRIPTION_PROTOCOL_HEADER, CALLBACK_PROTOCOL_VERSION)
            .build()
    }
}

fn validate_protocol(req: &HttpRequest) -> Result<(), CallbackError> {
    let protocol_header = req
        .headers()
        .get(SUBSCRIPTION_PROTOCOL_HEADER)
        .and_then(|v| v.to_str().ok());

    if protocol_header != Some(CALLBACK_PROTOCOL_VERSION) {
        return Err(CallbackError::InvalidProtocolHeader);
    }

    Ok(())
}

fn parse_payload(body: &Bytes) -> Result<CallbackPayload<'_>, CallbackError> {
    Ok(sonic_rs::from_slice(body)?)
}

fn validate_payload(
    payload: &CallbackPayload<'_>,
    subscription_id_from_path: &str,
) -> Result<(), CallbackError> {
    if payload.id != subscription_id_from_path {
        return Err(CallbackError::SubscriptionIdMismatch {
            path: subscription_id_from_path.to_string(),
            body: payload.id.to_string(),
        });
    }

    Ok(())
}

fn handle_check(subscription_id: &str, subscription: &Ref<'_, String, CallbackSubscription>) {
    trace!(target: targets::SUBSCRIPTIONS, subscription_id = %subscription_id, "Received check message");
    subscription.record_heartbeat();
}

fn handle_next(
    subscription_id: &str,
    payload: &CallbackPayload<'_>,
    subscription: Ref<'_, String, CallbackSubscription>,
    callback_subscriptions: &CallbackSubscriptionsMap,
    telemetry_context: &TelemetryContext,
) -> Result<(), CallbackError> {
    trace!(target: targets::SUBSCRIPTIONS, subscription_id = %subscription_id, "Received next message");

    let data = match &payload.payload {
        Some(p) => BytesLib::copy_from_slice(p.as_raw_str().as_bytes()),
        None => {
            return Err(CallbackError::MissingPayload {
                subscription_id: subscription_id.to_string(),
            });
        }
    };

    match try_send_or_drop(
        &subscription.sender,
        CallbackMessage::Next { payload: data },
        telemetry_context,
        SubscriptionTransport::HttpCallback,
        &subscription.subgraph_name,
        subscription_id,
    ) {
        // sent or dropped (consumer too slow): keep the subscription alive either way, same
        // as the websocket/http drainers, the dropped-message metric already covers this.
        SendOutcome::Sent | SendOutcome::Dropped => Ok(()),
        SendOutcome::Closed => {
            debug!(
                target: targets::SUBSCRIPTIONS,
                subscription_id, "Subscription receiver dropped"
            );

            drop(subscription);
            callback_subscriptions.remove(subscription_id);
            Err(CallbackError::SubscriptionDropped {
                subscription_id: subscription_id.to_string(),
            })
        }
    }
}

fn handle_complete(
    subscription_id: &str,
    errors: Option<Vec<GraphQLError>>,
    subscription: Ref<'_, String, CallbackSubscription>,
    callback_subscriptions: &CallbackSubscriptionsMap,
) -> Result<(), CallbackError> {
    trace!(target: targets::SUBSCRIPTIONS, subscription_id = %subscription_id, "Received complete message");
    drop(subscription);
    // a missed heartbeat can end it right before us, then this completion went nowhere
    let (_, subscription) = callback_subscriptions
        .remove(subscription_id)
        .ok_or_else(|| CallbackError::SubscriptionNotFound {
            subscription_id: subscription_id.to_string(),
        })?;
    let failure = errors
        .filter(|errors| !errors.is_empty())
        .map(CallbackFailure::Operation);
    // the subgraph can wait for this callback before answering the subscription post,
    // and the router only starts draining the buffer after that answer
    subscription
        .sender
        .finish(CallbackMessage::Complete(failure));
    Ok(())
}

pub async fn handler(
    state: &RouterAppState,
    _: (),
    req: HttpRequest,
    path: Path<String>,
    body: Bytes,
) -> Result<HttpResponse, CallbackError> {
    // the map is shared with the subgraph executors that register the subscriptions
    let callback_subscriptions = &state.schema.callback_subscriptions;
    let telemetry_context = &state.shared.telemetry_context;
    let subscription_id_from_path = path.into_inner();

    validate_protocol(&req)?;

    let payload = parse_payload(&body)?;

    validate_payload(&payload, &subscription_id_from_path)?;

    let subscription = match callback_subscriptions.get(&payload.id) {
        Some(sub) => sub,
        None => {
            return Err(CallbackError::SubscriptionNotFound {
                subscription_id: payload.id.clone(),
            });
        }
    };

    if subscription.verifier != payload.verifier {
        return Err(CallbackError::InvalidVerifier {
            subscription_id: payload.id.clone(),
        });
    }

    match payload.action {
        CallbackAction::Check => handle_check(&payload.id, &subscription),
        CallbackAction::Next => {
            handle_next(
                &payload.id,
                &payload,
                subscription,
                callback_subscriptions,
                telemetry_context,
            )?;
        }
        CallbackAction::Complete => handle_complete(
            &payload.id,
            payload.errors,
            subscription,
            callback_subscriptions,
        )?,
    };

    Ok(HttpResponse::NoContent()
        .header(SUBSCRIPTION_PROTOCOL_HEADER, CALLBACK_PROTOCOL_VERSION)
        .build())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::subscriptions::SubgraphBufferConfig;
    use crate::executor::executors::subscription_buffer::{channel, Sender};
    use std::time::{Duration, Instant};

    fn subscription(sender: Sender<CallbackMessage>) -> CallbackSubscription {
        CallbackSubscription {
            subgraph_name: "reviews".into(),
            verifier: "secret".into(),
            sender,
            created_at: Instant::now(),
            last_heartbeat: Default::default(),
        }
    }

    #[test]
    fn completion_after_a_heartbeat_timeout_returns_not_found() {
        // model the lookup before the timeout and the registry after it removed the subscription
        let before_timeout = CallbackSubscriptionsMap::default();
        let (sender, _receiver) = channel(SubgraphBufferConfig {
            capacity: 1,
            overflow: Default::default(),
        });
        before_timeout.insert("1".into(), subscription(sender));
        let after_timeout = CallbackSubscriptionsMap::default();

        assert!(matches!(
            handle_complete("1", None, before_timeout.get("1").unwrap(), &after_timeout),
            Err(CallbackError::SubscriptionNotFound { subscription_id }) if subscription_id == "1"
        ));
    }

    #[tokio::test]
    async fn full_callback_buffer_keeps_the_terminal_error_after_the_last_event() {
        let subscriptions = CallbackSubscriptionsMap::default();
        let (sender, mut receiver) = channel(SubgraphBufferConfig {
            capacity: 1,
            overflow: Default::default(),
        });
        assert!(matches!(
            sender.try_send(CallbackMessage::Next {
                payload: BytesLib::new(),
            }),
            SendOutcome::Sent
        ));
        subscriptions.insert("1".into(), subscription(sender));

        handle_complete(
            "1",
            Some(vec![GraphQLError::from_message_and_code(
                "failed", "FAILED",
            )]),
            subscriptions.get("1").unwrap(),
            &subscriptions,
        )
        .unwrap();
        assert!(subscriptions.is_empty());
        let (first, terminal) = tokio::time::timeout(Duration::from_secs(1), async {
            (receiver.recv().await, receiver.recv().await)
        })
        .await
        .unwrap();
        assert!(matches!(first, Some(CallbackMessage::Next { .. })));
        assert!(matches!(
            terminal,
            Some(CallbackMessage::Complete(Some(CallbackFailure::Operation(errors)))) if errors[0].message == "failed"
        ));
    }
}
