//! The plugins' `on_websocket_connection_init` hooks of a GraphQL over WebSocket connection.

use std::cell::RefCell;
use std::sync::Arc;
use std::time::Duration;

use ntex::web::{ws, HttpRequest};
use tokio::sync::Notify;
use tokio::time::Instant;
use tracing::{debug, warn};

use crate::executor::executors::graphql_transport_ws::{
    CloseCode, CloseFrame, ConnectionInitPayload,
};
use crate::executor::hooks::on_websocket_connection_init::{
    OnWebSocketConnectionInitEndHookPayload, OnWebSocketConnectionInitEndHookResult,
    OnWebSocketConnectionInitStartHookPayload,
};
use crate::executor::plugin_context::PluginContext;
use crate::executor::plugin_trait::{EndControlFlow, RouterPluginBoxed, StartControlFlow};
use crate::executor::plugins::hooks;
use crate::executor::request_context::SharedRequestContext;
use crate::telemetry::logging::targets;

/// How often the hooks check whether the client is gone while they run.
const CLIENT_GONE_CHECK_INTERVAL: Duration = Duration::from_millis(100);

type EndCallback = Box<
    dyn FnOnce(OnWebSocketConnectionInitEndHookPayload) -> OnWebSocketConnectionInitEndHookResult
        + Send,
>;

/// What the router acknowledges a connection with once every plugin proceeded.
pub(crate) struct AcceptedConnectionInit {
    /// The `connection_init` payload the plugins left, the router reads headers from it.
    pub init_payload: Option<ConnectionInitPayload>,
    /// The `connection_ack` payload, if a plugin set one.
    pub ack_payload: Option<sonic_rs::Object>,
}

impl AcceptedConnectionInit {
    /// A connection without hooks keeps the client's payload and gets a bare `connection_ack`.
    pub(crate) fn without_hooks(init_payload: Option<ConnectionInitPayload>) -> Self {
        Self {
            init_payload,
            ack_payload: None,
        }
    }
}

/// The hooks of one connection, on a router with plugins. A connection whose subprotocol was
/// refused has none, its hooks never run.
pub(crate) struct ConnectionInitHooks {
    plugins: Arc<Vec<RouterPluginBoxed>>,
    context: Arc<PluginContext>,
    /// When the connection init timeout fires, the hooks have to be done by then.
    deadline: Instant,
    /// Registered by the hooks, run in reverse order once the connection is closed.
    end_callbacks: RefCell<Vec<EndCallback>>,
    closed: Notify,
    /// The first close frame sent or received with a code, for the end callbacks.
    close: RefCell<Option<CloseFrame>>,
}

impl ConnectionInitHooks {
    pub(crate) fn new(
        plugins: Arc<Vec<RouterPluginBoxed>>,
        context: Arc<PluginContext>,
        deadline: Instant,
    ) -> Self {
        Self {
            plugins,
            context,
            deadline,
            end_callbacks: RefCell::default(),
            closed: Notify::new(),
            close: RefCell::default(),
        }
    }

    /// Runs the hooks for the client's `connection_init`, until they are done, the deadline
    /// passes or the connection starts closing, whichever comes first. The hooks' future is dropped in
    /// the last two cases. Returns what to acknowledge the connection with, or `None` when the
    /// connection is closed without an acknowledgement.
    pub(crate) async fn run(
        &self,
        req: &HttpRequest,
        sink: &ws::WsSink,
        request_context: &SharedRequestContext,
        init_payload: Option<ConnectionInitPayload>,
    ) -> Option<AcceptedConnectionInit> {
        let router_http_request = req.into();
        let payload = OnWebSocketConnectionInitStartHookPayload {
            router_http_request: &router_http_request,
            context: &self.context,
            request_context: request_context.for_plugin::<hooks::OnWebSocketConnectionInit>(),
            connection_init_payload: init_payload,
            connection_ack_payload: None,
        };

        // also when the hooks were cancelled: the plugins that returned get their end callbacks
        let outcome = tokio::select! {
            biased;
            // another frame may have closed the connection while a hook was running
            _ = self.closed.notified() => return None,
            result = run_hooks(&self.plugins, payload, &self.end_callbacks) => {
                (Instant::now() < self.deadline).then_some(result)
            }
            _ = tokio::time::sleep_until(self.deadline) => None,
            _ = client_gone(sink) => {
                debug!(target: targets::WEBSOCKET_SERVER, "websocket client disconnected while the connection_init hooks ran");
                return None;
            }
        };
        let io = sink.io();
        if !io.is_active() || io.is_read_eof() {
            return None;
        }

        match outcome {
            Some(Ok(payload)) => Some(AcceptedConnectionInit {
                init_payload: payload.connection_init_payload,
                ack_payload: payload.connection_ack_payload,
            }),
            Some(Err(close)) => {
                debug!(target: targets::WEBSOCKET_SERVER, code = close.code(), "websocket connection closed by a plugin before acknowledgement");
                self.send_close(sink, close.into()).await;
                None
            }
            None => {
                warn!(target: targets::WEBSOCKET_SERVER, "websocket connection_init hooks did not finish before the connection init timeout, closing connection");
                self.send_close(sink, CloseCode::ConnectionAcknowledgementTimeout.into())
                    .await;
                None
            }
        }
    }

    pub(super) async fn send_close(&self, sink: &ws::WsSink, message: ws::Message) {
        let frame = match &message {
            ws::Message::Close(Some(reason)) => Some(CloseFrame::from_close_reason(reason)),
            _ => None,
        };
        // fails when the connection is closing already, then that close is the one to report
        if sink.io().is_active() && sink.send(message).await.is_ok() {
            self.record(frame);
        }
    }

    /// Records a close frame received from the client.
    pub(crate) fn record_received(&self, frame: &ws::Frame) {
        if let ws::Frame::Close(reason) = frame {
            self.record(reason.as_ref().map(CloseFrame::from_close_reason));
        }
    }

    /// Records a close frame sent by the router.
    pub(crate) fn record_sent(&self, message: Option<&ws::Message>) {
        if let Some(ws::Message::Close(reason)) = message {
            self.record(reason.as_ref().map(CloseFrame::from_close_reason));
        }
    }

    fn record(&self, frame: Option<CloseFrame>) {
        self.closed.notify_one();
        let mut close = self.close.borrow_mut();
        if close.is_none() {
            *close = frame;
        }
    }

    /// Runs the end callbacks in reverse order, once the connection is closed. Runs them once,
    /// later calls find none.
    pub(crate) fn run_end_callbacks(
        &self,
        request_context: &SharedRequestContext,
        acknowledged: bool,
    ) {
        let callbacks = self.end_callbacks.take();
        if callbacks.is_empty() {
            return;
        }

        let mut payload = OnWebSocketConnectionInitEndHookPayload {
            context: self.context.clone(),
            request_context: request_context.for_plugin::<hooks::OnWebSocketConnectionInit>(),
            acknowledged,
            close: self.close.take(),
        };
        for callback in callbacks.into_iter().rev() {
            let result = callback(payload);
            payload = result.payload;
            if let EndControlFlow::EndWithResponse(close) = result.control_flow {
                // every callback still runs, they may hold resources to release
                debug!(target: targets::WEBSOCKET_SERVER, code = close.code(), "ignoring a close from an on_end callback, the websocket connection is closed already");
            }
        }
    }
}

/// Resolves once the client closed or dropped the connection. The connection's disconnect
/// waiter can't tell: the websocket dispatcher keeps the connection open until the frame being
/// handled, here the `connection_init` the hooks run for, is done.
async fn client_gone(sink: &ws::WsSink) {
    let io = sink.io();
    while io.is_active() && !io.is_read_eof() {
        tokio::time::sleep(CLIENT_GONE_CHECK_INTERVAL).await;
    }
}

/// Runs the plugins' hooks in order on one payload. Returns the payload the plugins left, or
/// the close of the first plugin that ended the hook, after which the others don't run. Every
/// end callback is pushed to `end_callbacks` as soon as its plugin returns.
async fn run_hooks<'exec>(
    plugins: &'exec [RouterPluginBoxed],
    mut payload: OnWebSocketConnectionInitStartHookPayload<'exec>,
    end_callbacks: &RefCell<Vec<EndCallback>>,
) -> Result<OnWebSocketConnectionInitStartHookPayload<'exec>, CloseCode> {
    for plugin in plugins {
        let result = plugin.on_websocket_connection_init(payload).await;
        payload = result.payload;
        match result.control_flow {
            StartControlFlow::Proceed => {}
            StartControlFlow::OnEnd(callback) => end_callbacks.borrow_mut().push(callback),
            StartControlFlow::EndWithResponse(close) => return Err(close),
        }
    }
    Ok(payload)
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Mutex;
    use std::time::Duration;

    use futures::FutureExt;
    use ntex::web::test::TestRequest;
    use sonic_rs::Value;

    use super::*;
    use crate::executor::hooks::on_plugin_init::{OnPluginInitPayload, OnPluginInitResult};
    use crate::executor::hooks::on_websocket_connection_init::OnWebSocketConnectionInitStartHookResult;
    use crate::executor::plugin_context::RouterHttpRequest;
    use crate::executor::plugin_trait::{
        EndHookPayload, FromGraphQLErrorToResponse, RouterPlugin, StartHookPayload,
    };
    use crate::executor::response::graphql_error::GraphQLError;

    /// What a plugin did, in the order it happened.
    type Log = Arc<Mutex<Vec<String>>>;

    /// What a test plugin does in its hook.
    enum Step {
        /// Adds `seen_by_<name>` to the payload and the plugin's name to the context.
        Proceed,
        /// Proceeds after checking that an earlier plugin's change is there.
        ExpectEarlier(&'static str),
        /// Registers an end callback that logs what it gets, and ends with `end` if given.
        OnEnd(Option<CloseCode>),
        /// Sets the `connection_ack` payload.
        Ack,
        Close(CloseCode),
        Yield,
        Pending,
    }

    struct Plugin {
        name: &'static str,
        step: Step,
        log: Log,
    }

    /// The names of the plugins whose hooks wrote to the context, in order.
    #[derive(Default)]
    struct Visited(Vec<&'static str>);

    #[async_trait::async_trait]
    impl RouterPlugin for Plugin {
        type Config = ();
        fn plugin_name() -> &'static str {
            "test"
        }
        fn on_plugin_init(_: OnPluginInitPayload<Self>) -> OnPluginInitResult<Self> {
            unreachable!("the tests build their plugins themselves")
        }
        async fn on_websocket_connection_init<'exec>(
            &'exec self,
            mut payload: OnWebSocketConnectionInitStartHookPayload<'exec>,
        ) -> OnWebSocketConnectionInitStartHookResult<'exec> {
            self.log
                .lock()
                .expect("log lock")
                .push(format!("hook {}", self.name));
            match &self.step {
                Step::Proceed => {
                    if let Some(init) = payload.connection_init_payload.as_mut() {
                        init.fields
                            .insert(format!("seen_by_{}", self.name), Value::from(true));
                    }
                    if payload.context.get_ref::<Visited>().is_none() {
                        payload.context.insert(Visited::default());
                    }
                    payload
                        .context
                        .get_mut::<Visited>()
                        .expect("inserted above")
                        .0
                        .push(self.name);
                    payload.proceed()
                }
                Step::ExpectEarlier(earlier) => {
                    let init = payload.connection_init_payload.as_ref().expect("a payload");
                    assert_eq!(
                        init.fields.get(&format!("seen_by_{earlier}")),
                        Some(&Value::from(true)),
                        "the earlier plugin's payload change"
                    );
                    let visited = payload
                        .context
                        .get_ref::<Visited>()
                        .expect("the earlier plugin's context value")
                        .0
                        .clone();
                    assert_eq!(visited, vec![*earlier]);
                    payload.proceed()
                }
                Step::OnEnd(end_with) => {
                    let (name, log, end_with) = (self.name, self.log.clone(), end_with.clone());
                    payload.on_end(move |end| {
                        log.lock().expect("log lock").push(format!(
                            "end {name} acknowledged={} close={:?}",
                            end.acknowledged,
                            end.close
                                .as_ref()
                                .map(|close| (close.code(), close.reason().to_string()))
                        ));
                        match end_with {
                            Some(close) => end.end_with_response(close),
                            None => end.proceed(),
                        }
                    })
                }
                Step::Ack => {
                    payload.connection_ack_payload =
                        sonic_rs::json!({ "by": self.name }).into_object();
                    payload.proceed()
                }
                Step::Close(close) => payload.end_with_response(close.clone()),
                Step::Yield => {
                    tokio::task::yield_now().await;
                    payload.proceed()
                }
                Step::Pending => std::future::pending().await,
            }
        }
    }

    struct Fixture {
        log: Log,
        plugins: Vec<RouterPluginBoxed>,
    }

    impl Fixture {
        fn new(steps: Vec<(&'static str, Step)>) -> Self {
            let log = Log::default();
            let plugins = steps
                .into_iter()
                .map(|(name, step)| {
                    Box::new(Plugin {
                        name,
                        step,
                        log: log.clone(),
                    }) as RouterPluginBoxed
                })
                .collect();
            Self { log, plugins }
        }

        fn log(&self) -> Vec<String> {
            self.log.lock().expect("log lock").clone()
        }

        fn hooks(self) -> (ConnectionInitHooks, Log) {
            let hooks = ConnectionInitHooks::new(
                Arc::new(self.plugins),
                Arc::new(PluginContext::default()),
                Instant::now() + Duration::from_secs(10),
            );
            (hooks, self.log)
        }
    }

    fn init_payload() -> Option<ConnectionInitPayload> {
        Some(ConnectionInitPayload::new(HashMap::from([(
            "token".to_string(),
            Value::from("abc"),
        )])))
    }

    /// Runs the plugins' hooks like the router, without a connection.
    async fn run(
        plugins: &[RouterPluginBoxed],
        context: &PluginContext,
        end_callbacks: &RefCell<Vec<EndCallback>>,
    ) -> Result<(Option<ConnectionInitPayload>, Option<sonic_rs::Object>), CloseCode> {
        let req = TestRequest::with_uri("/graphql").to_http_request();
        let router_http_request = RouterHttpRequest::from(&req);
        let payload = OnWebSocketConnectionInitStartHookPayload {
            router_http_request: &router_http_request,
            context,
            request_context: SharedRequestContext::default()
                .for_plugin::<hooks::OnWebSocketConnectionInit>(),
            connection_init_payload: init_payload(),
            connection_ack_payload: None,
        };
        run_hooks(plugins, payload, end_callbacks)
            .await
            .map(|payload| {
                (
                    payload.connection_init_payload,
                    payload.connection_ack_payload,
                )
            })
    }

    #[ntex::test]
    async fn later_plugins_see_what_earlier_plugins_changed() {
        let fixture = Fixture::new(vec![
            ("first", Step::Proceed),
            ("second", Step::ExpectEarlier("first")),
            ("third", Step::Ack),
        ]);
        let context = PluginContext::default();

        let (init, ack) = run(&fixture.plugins, &context, &RefCell::default())
            .await
            .expect("no plugin closes the connection");

        let init = init.expect("the client sent a payload");
        assert_eq!(init.fields.get("token"), Some(&Value::from("abc")));
        assert_eq!(init.fields.get("seen_by_first"), Some(&Value::from(true)));
        assert_eq!(
            ack.map(|ack| Value::from(ack)),
            Some(sonic_rs::json!({ "by": "third" }))
        );
        assert_eq!(fixture.log(), ["hook first", "hook second", "hook third"]);
    }

    #[ntex::test]
    async fn without_plugins_that_implement_the_hook_nothing_changes() {
        let (init, ack) = run(&[], &PluginContext::default(), &RefCell::default())
            .await
            .expect("no plugin closes the connection");

        let init = init.expect("the client sent a payload");
        assert_eq!(init.fields.len(), 1);
        assert_eq!(ack, None);
    }

    #[ntex::test]
    async fn the_first_close_wins_and_later_plugins_do_not_run() {
        let forbidden = CloseCode::Forbidden("Forbidden".into());
        let fixture = Fixture::new(vec![
            ("first", Step::OnEnd(None)),
            ("second", Step::Close(forbidden.clone())),
            ("third", Step::Proceed),
        ]);
        let end_callbacks = RefCell::default();

        let close = run(&fixture.plugins, &PluginContext::default(), &end_callbacks)
            .await
            .expect_err("a plugin closes the connection");

        assert_eq!(close, forbidden);
        assert_eq!(fixture.log(), ["hook first", "hook second"]);
        assert_eq!(
            end_callbacks.borrow().len(),
            1,
            "the callback of a plugin before the close is kept"
        );
    }

    async fn connection() -> (
        ntex::web::test::TestServer,
        ntex::ws::WsConnection<ntex::io::Sealed>,
    ) {
        use ntex::web;

        crate::init_rustls_crypto_provider();
        let server = web::test::server(async |()| {
            web::App::new().service(web::resource("/").route(web::to(async |req: HttpRequest| {
                let io = req.io().expect("connection").clone();
                let _ = ws::start(&req, None, async move |_: ws::Frame| {
                    io.close();
                    Ok::<_, std::io::Error>(None)
                })
                .await;
            })))
        });
        let connection = tokio::time::timeout(Duration::from_secs(5), server.ws())
            .await
            .expect("websocket connection timed out")
            .expect("websocket connection");
        (server, connection)
    }

    #[ntex::test]
    async fn a_ready_hook_cannot_acknowledge_after_read_eof() {
        let (_server, connection) = connection().await;
        let sink = connection.sink();
        let (io, codec, _) = connection.into_inner();
        tokio::time::timeout(Duration::from_secs(5), async {
            sink.send(ws::Message::Text("close".into())).await.unwrap();
            assert_eq!(io.recv(&codec).await.unwrap(), None);
        })
        .await
        .expect("the peer did not close the connection");
        assert!(sink.io().is_read_eof());
        assert!(sink.io().is_active());

        let (hooks, _) = Fixture::new(vec![("ready", Step::Proceed)]).hooks();
        let accepted = hooks
            .run(
                &TestRequest::with_uri("/graphql").to_http_request(),
                &sink,
                &SharedRequestContext::default(),
                init_payload(),
            )
            .await;
        assert!(accepted.is_none());
    }

    #[ntex::test]
    async fn a_hook_ready_at_the_deadline_times_out() {
        let (_server, connection) = connection().await;
        tokio::time::pause();
        let (mut hooks, _) = Fixture::new(vec![("ready", Step::Proceed)]).hooks();
        hooks.deadline = Instant::now();
        let accepted = hooks
            .run(
                &TestRequest::with_uri("/graphql").to_http_request(),
                &connection.sink(),
                &SharedRequestContext::default(),
                init_payload(),
            )
            .await;

        assert!(accepted.is_none());
        assert_eq!(
            hooks.close.borrow().as_ref().map(CloseFrame::code),
            Some(4504)
        );
    }

    #[ntex::test]
    async fn a_close_cancels_the_pending_hook_before_the_next_plugin_runs() {
        let (_server, connection) = connection().await;
        let (hooks, log) = Fixture::new(vec![
            ("first", Step::OnEnd(None)),
            ("second", Step::Yield),
            ("third", Step::Proceed),
        ])
        .hooks();
        let req = TestRequest::with_uri("/graphql").to_http_request();
        let sink = connection.sink();
        let context = SharedRequestContext::default();
        let mut run = std::pin::pin!(hooks.run(&req, &sink, &context, init_payload()));
        assert!(futures::poll!(&mut run).is_pending());
        hooks.record_sent(Some(&CloseCode::Unauthorized.into()));
        assert!(matches!(
            futures::poll!(&mut run),
            std::task::Poll::Ready(None)
        ));

        hooks.run_end_callbacks(&context, false);
        assert_eq!(
            *log.lock().expect("log lock"),
            [
                "hook first",
                "hook second",
                r#"end first acknowledged=false close=Some((4401, "Unauthorized"))"#,
            ]
        );
    }

    #[ntex::test]
    async fn dropping_a_pending_hook_keeps_earlier_end_callbacks() {
        let (hooks, log) = Fixture::new(vec![
            ("first", Step::OnEnd(None)),
            ("second", Step::Pending),
        ])
        .hooks();

        assert!(run(&hooks.plugins, &hooks.context, &hooks.end_callbacks)
            .now_or_never()
            .is_none());
        hooks.run_end_callbacks(&SharedRequestContext::default(), false);
        assert_eq!(
            *log.lock().expect("log lock"),
            [
                "hook first",
                "hook second",
                "end first acknowledged=false close=None"
            ]
        );
    }

    #[ntex::test]
    async fn end_callbacks_run_once_in_reverse_order_with_the_first_close() {
        let fixture = Fixture::new(vec![
            ("first", Step::OnEnd(None)),
            ("second", Step::OnEnd(Some(CloseCode::Unauthorized))),
            ("third", Step::OnEnd(None)),
        ]);
        let (hooks, log) = fixture.hooks();
        run(&hooks.plugins, &hooks.context, &hooks.end_callbacks)
            .await
            .expect("no plugin closes the connection");

        hooks.record_received(&ws::Frame::Close(Some(ws::CloseReason {
            code: ws::CloseCode::Normal,
            description: Some("bye".into()),
        })));
        // the router's answer to it isn't the first close
        hooks.record_sent(Some(&CloseCode::Unauthorized.into()));
        hooks.run_end_callbacks(&SharedRequestContext::default(), true);
        hooks.run_end_callbacks(&SharedRequestContext::default(), true);

        let ends: Vec<String> = log
            .lock()
            .expect("log lock")
            .iter()
            .filter(|entry| entry.starts_with("end"))
            .cloned()
            .collect();
        let close = r#"close=Some((1000, "bye"))"#;
        assert_eq!(
            ends,
            [
                format!("end third acknowledged=true {close}"),
                // its close is ignored, the callbacks before it still run
                format!("end second acknowledged=true {close}"),
                format!("end first acknowledged=true {close}"),
            ]
        );
    }

    #[test]
    fn only_close_frames_are_recorded() {
        let (hooks, _) = Fixture::new(vec![]).hooks();

        hooks.record_received(&ws::Frame::Text("{}".into()));
        hooks.record_sent(Some(&ws::Message::Text("{}".into())));
        hooks.record_sent(None);
        assert!(hooks.closed.notified().now_or_never().is_none());

        hooks.record_received(&ws::Frame::Close(None));
        assert!(hooks.closed.notified().now_or_never().is_some());
        assert_eq!(*hooks.close.borrow(), None);

        hooks.record_sent(Some(&CloseCode::Forbidden("no".into()).into()));
        assert_eq!(*hooks.close.borrow(), CloseFrame::new(4403, "no"));
    }

    #[test]
    fn graphql_errors_map_to_close_codes() {
        let close = |status: u16| {
            CloseCode::from_graphql_error_to_response(
                GraphQLError::from_message_and_code("Nope", "NOPE"),
                http::StatusCode::from_u16(status).expect("a valid status"),
            )
        };
        let wire = |status: u16| {
            let ws::Message::Close(Some(reason)) = close(status).into() else {
                panic!("expected a close frame");
            };
            (
                u16::from(reason.code),
                reason.description.expect("a reason"),
            )
        };

        assert_eq!(close(401), CloseCode::Unauthorized);
        assert_eq!(wire(401), (4401, "Unauthorized".to_string()));
        assert_eq!(close(403), CloseCode::Forbidden("Nope".into()));
        assert_eq!(wire(400), (4400, "Nope".to_string()));
        assert_eq!(wire(404), (4404, "Nope".to_string()));
        assert_eq!(wire(429), (4429, "Nope".to_string()));
        assert_eq!(
            close(500),
            CloseCode::InternalServerError(Some("Nope".into()))
        );
        assert_eq!(wire(503), (4503, "Nope".to_string()));
        assert_eq!(wire(599), (4599, "Nope".to_string()));
        for status in [200, 204, 302] {
            assert_eq!(wire(status), (4500, "Nope".to_string()), "{status}");
        }
    }

    #[test]
    fn the_hook_reads_headers_like_the_router() {
        let req = TestRequest::with_uri("/graphql").to_http_request();
        let router_http_request = RouterHttpRequest::from(&req);
        let context = PluginContext::default();
        let mut payload = OnWebSocketConnectionInitStartHookPayload {
            router_http_request: &router_http_request,
            context: &context,
            request_context: SharedRequestContext::default()
                .for_plugin::<hooks::OnWebSocketConnectionInit>(),
            connection_init_payload: Some(ConnectionInitPayload::new(HashMap::from([
                ("headers".to_string(), sonic_rs::json!({ "x-token": "abc" })),
                ("x-ignored".to_string(), Value::from("top-level")),
            ]))),
            connection_ack_payload: None,
        };

        let headers = payload.connection_init_headers();
        assert_eq!(headers.len(), 1);
        assert_eq!(headers.get("x-token").expect("the header"), "abc");

        payload.connection_init_payload = None;
        assert!(payload.connection_init_headers().is_empty());
    }
}
