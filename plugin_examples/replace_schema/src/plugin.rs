use std::sync::Arc;

use hive_router::{
    async_trait,
    plugins::{
        hooks::{
            on_http_request::{OnHttpRequestHookFuture, OnHttpRequestHookPayload},
            on_plugin_init::{OnPluginInitPayload, OnPluginInitResult},
            on_supergraph_load::{Supergraph, SupergraphOptions},
        },
        plugin_trait::{RouterPlugin, StartHookPayload},
        schema_filter::SchemaElement,
    },
};

const SUPERGRAPH_SDL: &str = include_str!("../supergraph.graphql");

/// This example shows how a plugin can override the router's default, configured supergraph
/// (`supergraph.source: file` in `router.config.yaml`) with a different one, per request, in
/// `on_http_request`.
///
/// Overriding a supergraph also affects introspection, because introspection is built from the
/// same schema snapshot that parsing/validation/planning use.
///
/// Here we build one extra `Arc<Supergraph>` (filtering `@feature`-tagged types/fields out of
/// the *supergraph*, not the public schema - the public/consumer schema is derived by
/// the router from whatever we hand it) and swap it in only when the `x-schema-variant: basic`
/// request header is present. Without that header (or with any other value), the router's own
/// default supergraph is used unchanged.
pub struct ReplaceSchemaPlugin {
    basic_variant: Arc<Supergraph>,
}

#[async_trait]
impl RouterPlugin for ReplaceSchemaPlugin {
    type Config = ();

    fn plugin_name() -> &'static str {
        "replace_schema"
    }

    fn on_plugin_init(payload: OnPluginInitPayload<Self>) -> OnPluginInitResult<Self> {
        let subgraphs_url = std::env::var("REPLACE_SCHEMA_SUBGRAPHS_URL")
            .expect("REPLACE_SCHEMA_SUBGRAPHS_URL must be set for tests");
        let sdl = SUPERGRAPH_SDL.replace("http://0.0.0.0:4200", &subgraphs_url);
        let supergraph = Supergraph::from_sdl("full", &sdl, SupergraphOptions::default())?;

        let mut options = SupergraphOptions::default();
        options.traffic_shaping.all.forward_operation_name = true;
        options.error_masking.redacted_error_message = "Basic variant error".to_string();
        options.hive_target = Some("example/router/basic".to_string());

        let basic = supergraph.filter_with("basic", options, |element| {
            !has_disabled_feature(&["inStock", "shippingEstimate"], element)
        })?;
        let basic_variant = Arc::new(basic);
        payload.initialize_plugin(Self { basic_variant })
    }

    fn on_http_request<'req>(
        &'req self,
        payload: OnHttpRequestHookPayload<'req>,
    ) -> OnHttpRequestHookFuture<'req> {
        Box::pin(async move {
            let variant = payload
                .router_http_request
                .headers()
                .get("x-schema-variant")
                .and_then(|value| value.to_str().ok());

            if variant == Some("basic") {
                payload.set_supergraph(self.basic_variant.clone());
            }

            payload.proceed()
        })
    }
}

fn has_disabled_feature(disabled_features: &[&str], element: &SchemaElement<'_>) -> bool {
    element.directives().get_all("feature").any(|feature| {
        feature
            .argument("name")
            .and_then(|name| name.as_str())
            .is_some_and(|name| disabled_features.contains(&name))
    })
}
