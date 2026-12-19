use std::{collections::HashMap, sync::Arc};

use bytes::Bytes;
use futures::{
    stream::{self, BoxStream, SelectAll},
    StreamExt,
};
use hive_router::{
    async_trait,
    executor::executors::event_provider::{
        EventMessage, EventProvider, EventProviderError, EventSubscription,
    },
    http::{Method, StatusCode},
    ntex::{
        http::Response,
        url::quoting::{unquote, Component},
    },
    plugins::{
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

pub(crate) struct EventProviderHttpServerPlugin {
    providers: HashMap<String, Bus>,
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
        payload.initialize_plugin(Self { providers })
    }

    fn on_http_request<'req>(
        &'req self,
        mut payload: OnHttpRequestHookPayload<'req>,
    ) -> OnHttpRequestHookFuture<'req> {
        Box::pin(async move {
            let request = &mut payload.router_http_request;
            if request.method() != Method::POST || !request.path().starts_with("/event-provider/") {
                return payload.proceed();
            }
            let mut body = request.take_payload();
            let Some((name, channel)) = request.path()["/event-provider/".len()..].split_once('/')
            else {
                return payload.end_with_response(Response::new(StatusCode::NOT_FOUND));
            };
            let (name, channel) = (
                unquote(name, Component::Path),
                unquote(channel, Component::Path),
            );
            let Some(bus) = self.providers.get(name.as_ref()) else {
                return payload.end_with_response(Response::new(StatusCode::NOT_FOUND));
            };

            let mut message = Vec::new();
            while let Some(chunk) = body.recv().await {
                message.extend_from_slice(&chunk.unwrap());
            }
            let sent = bus
                .senders
                .get(channel.as_ref())
                .is_some_and(|tx| tx.send(message.into()).is_ok());
            let status = if sent {
                StatusCode::ACCEPTED
            } else {
                StatusCode::NOT_FOUND
            };
            payload.end_with_response(Response::new(status))
        })
    }
}

#[derive(Clone, Default)]
struct Bus {
    senders: Arc<DashMap<String, broadcast::Sender<Bytes>>>,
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

        let subscription = Subscription {
            bus: self.clone(),
            channels: subscription.channels().to_vec(),
            receivers,
        };
        Ok(stream::unfold(subscription, |mut subscription| async move {
            loop {
                if let Ok(bytes) = subscription.receivers.next().await? {
                    return Some((Ok(EventMessage::new(bytes)), subscription));
                }
            }
        })
        .boxed())
    }
}
