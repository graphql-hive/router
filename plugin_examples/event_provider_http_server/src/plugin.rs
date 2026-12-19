use std::{collections::HashMap, sync::Arc, time::Duration};

use bytes::Bytes;
use futures::{
    stream::{self, SelectAll},
    StreamExt,
};
use hive_router::{
    async_trait,
    http::{Method, StatusCode},
    ntex::{
        http::Response,
        url::quoting::{unquote, Component},
    },
    plugins::{
        event_provider::{
            BoxStream, EventMessage, EventProvider, EventProviderError, EventSubscription,
        },
        hooks::{
            on_http_request::{OnHttpRequestHookFuture, OnHttpRequestHookPayload},
            on_plugin_init::{OnPluginInitPayload, OnPluginInitResult},
        },
        plugin_trait::{RouterPlugin, StartHookPayload},
    },
    DashMap,
};
use tokio::sync::broadcast;
use tokio_stream::wrappers::BroadcastStream;

/// Registers one independent bus per configured provider and accepts raw messages
/// at `POST /event-provider/{provider}/{channel}`. This example has no authentication
/// and is intended for local use only. The router's body size limit and whole-body
/// read timeout apply. A timeout returns HTTP 408, and a zero timeout disables it.
pub struct EventProviderHttpServerPlugin {
    providers: HashMap<String, Bus>,
    max_request_body_size: usize,
    body_read_timeout: Duration,
}

impl RouterPlugin for EventProviderHttpServerPlugin {
    type Config = ();

    fn plugin_name() -> &'static str {
        "event_provider_http_server"
    }

    fn on_plugin_init(mut payload: OnPluginInitPayload<Self>) -> OnPluginInitResult<Self> {
        let mut providers = HashMap::new();
        for name in payload.event_provider_names() {
            let bus = Bus::default();
            payload.register_event_provider(name, Arc::new(bus.clone()))?;
            providers.insert(name.to_owned(), bus);
        }
        let config = payload.router_config();
        payload.initialize_plugin(Self {
            providers,
            max_request_body_size: config.limits.max_request_body_size.to_bytes() as usize,
            body_read_timeout: config.traffic_shaping.router.body_read_timeout,
        })
    }

    fn on_http_request<'req>(
        &'req self,
        mut payload: OnHttpRequestHookPayload<'req>,
    ) -> OnHttpRequestHookFuture<'req> {
        Box::pin(async move {
            const PREFIX: &str = "/event-provider/";
            let request = &mut payload.router_http_request;
            if request.method() != Method::POST || !request.path().starts_with(PREFIX) {
                return payload.proceed();
            }
            let mut body = request.take_payload();
            let Some((name, channel)) = request.path()[PREFIX.len()..].split_once('/') else {
                return payload.end_with_response(Response::new(StatusCode::NOT_FOUND));
            };
            // the path is percent-encoded, decode each part once so channels stay literal
            let (name, channel) = (
                unquote(name, Component::Path),
                unquote(channel, Component::Path),
            );
            let Some(bus) = self.providers.get(name.as_ref()) else {
                return payload.end_with_response(Response::new(StatusCode::NOT_FOUND));
            };

            let read = async {
                let mut message = Vec::new();
                while let Some(chunk) = body.recv().await {
                    let chunk = chunk.map_err(|_| StatusCode::BAD_REQUEST)?;
                    if message.len() + chunk.len() > self.max_request_body_size {
                        return Err(StatusCode::PAYLOAD_TOO_LARGE);
                    }
                    message.extend_from_slice(&chunk);
                }
                Ok(Bytes::from(message))
            };
            let message = if self.body_read_timeout.is_zero() {
                read.await
            } else {
                tokio::time::timeout(self.body_read_timeout, read)
                    .await
                    .unwrap_or(Err(StatusCode::REQUEST_TIMEOUT))
            };
            let status = match message {
                Err(status) => status,
                Ok(message) => {
                    if bus.publish(&channel, message) {
                        StatusCode::ACCEPTED
                    } else {
                        StatusCode::NOT_FOUND
                    }
                }
            };
            payload.end_with_response(Response::new(status))
        })
    }
}

/// Each literal channel has one sender shared by all its subscribers.
#[derive(Clone, Default)]
struct Bus {
    senders: Arc<DashMap<String, broadcast::Sender<Bytes>>>,
}

impl Bus {
    fn publish(&self, channel: &str, message: Bytes) -> bool {
        self.senders
            .get(channel)
            .is_some_and(|tx| tx.send(message).is_ok())
    }
}

struct Subscription {
    bus: Bus,
    channels: Vec<String>,
    receivers: SelectAll<BroadcastStream<Bytes>>,
}

impl Drop for Subscription {
    fn drop(&mut self) {
        self.receivers.clear();
        for channel in &self.channels {
            // check and remove under the same lock so a concurrent subscriber keeps its sender
            self.bus
                .senders
                .remove_if(channel, |_, tx| tx.receiver_count() == 0);
        }
    }
}

#[async_trait]
impl EventProvider for Bus {
    async fn subscribe(
        &self,
        subscription: &EventSubscription<'_>,
    ) -> Result<BoxStream<'static, Result<EventMessage, EventProviderError>>, EventProviderError>
    {
        let receivers = stream::select_all(subscription.channels().iter().map(|channel| {
            let sender = self
                .senders
                .entry(channel.clone())
                .or_insert_with(|| broadcast::channel(128).0);
            BroadcastStream::new(sender.subscribe())
        }));
        // register before returning, and let the stream own cleanup even if never polled
        let subscription = Subscription {
            bus: self.clone(),
            channels: subscription.channels().to_vec(),
            receivers,
        };
        Ok(stream::unfold(subscription, |mut subscription| async move {
            loop {
                // a lagged receiver skips lost messages and resumes at the oldest available one
                if let Ok(bytes) = subscription.receivers.next().await? {
                    return Some((Ok(EventMessage::new(bytes)), subscription));
                }
            }
        })
        .boxed())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn dropping_an_unpolled_stream_keeps_shared_channels_alive() {
        let bus = Bus::default();
        let channels = ["a".into(), "b".into()];
        let first = bus
            .subscribe(&EventSubscription::new(&channels, "events"))
            .await
            .unwrap();
        let mut second = bus
            .subscribe(&EventSubscription::new(&channels[1..], "events"))
            .await
            .unwrap();

        drop(first);
        assert!(!bus.senders.contains_key("a"));
        assert!(bus.publish("b", Bytes::from_static(b"event")));
        let message = second.next().await.unwrap().unwrap();
        assert_eq!(message.payload(), "event");
        drop(second);
        assert!(bus.senders.is_empty());
    }

    #[tokio::test]
    async fn lagged_subscribers_resume_at_the_oldest_retained_message() {
        let bus = Bus::default();
        let channels = ["a".into()];
        let mut stream = bus
            .subscribe(&EventSubscription::new(&channels, "events"))
            .await
            .unwrap();
        for n in 0..131 {
            assert!(bus.publish("a", Bytes::from(vec![n])));
        }
        for n in [3, 4] {
            let message = stream.next().await.unwrap().unwrap();
            assert_eq!(message.payload().as_ref(), &[n]);
        }
    }
}
