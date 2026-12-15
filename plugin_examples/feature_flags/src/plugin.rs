use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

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

/// This example shows how a plugin can be the router's only source of a supergraph
/// (`supergraph.source: plugin` in `router.config.yaml`) and pick a feature-flag-stripped variant
/// of it per request, in `on_http_request`.
///
/// The base supergraph is built once, in `on_plugin_init`. From then on, every request builds
/// (or reuses a cached) `Arc<Supergraph>` for its exact combination of `x-feature-flags`
/// header values, filtering out any `@feature`-tagged types/fields that aren't enabled -
/// affecting parsing, validation, planning, execution *and* introspection alike.
pub struct FeatureFlagsPlugin {
    supergraph: Supergraph,
    variants: Mutex<HashMap<String, Arc<Supergraph>>>,
}

#[async_trait]
impl RouterPlugin for FeatureFlagsPlugin {
    type Config = ();

    fn plugin_name() -> &'static str {
        "feature_flags"
    }

    fn on_plugin_init(payload: OnPluginInitPayload<Self>) -> OnPluginInitResult<Self> {
        let subgraphs_url = std::env::var("FEATURE_FLAGS_SUBGRAPHS_URL")
            .expect("FEATURE_FLAGS_SUBGRAPHS_URL must be set for tests");
        let sdl = SUPERGRAPH_SDL.replace("http://0.0.0.0:4200", &subgraphs_url);
        let supergraph = Supergraph::from_sdl("base", &sdl, SupergraphOptions::default())?;
        payload.initialize_plugin(Self {
            supergraph,
            variants: Mutex::new(HashMap::new()),
        })
    }

    fn on_http_request<'req>(
        &'req self,
        payload: OnHttpRequestHookPayload<'req>,
    ) -> OnHttpRequestHookFuture<'req> {
        Box::pin(async move {
            let feature_flags_header = payload
                .router_http_request
                .headers()
                .get("x-feature-flags")
                .and_then(|header_value| header_value.to_str().ok())
                .unwrap_or_default();

            if feature_flags_header == "skip" {
                // skip setting the supergraph to test NO_SUPERGRAPH_AVAILABLE
                return payload.proceed();
            }

            let mut feature_flags: Vec<String> = feature_flags_header
                .split(',')
                .map(|tag| tag.trim().to_string())
                .collect();

            // sort the feature flags so header order does not change the cache key
            feature_flags.sort();
            let cache_key = feature_flags.join(",");

            let mut variants = self.variants.lock().unwrap();
            let existing = variants.get(&cache_key).cloned();
            match existing {
                // (cheap) already constructed, serve from cache
                Some(selected) => payload.set_supergraph(selected),
                // (expensive) not constructed, build and cache it
                None => {
                    let mut options = SupergraphOptions::default();
                    options.traffic_shaping.all.forward_operation_name = !feature_flags.is_empty();
                    options.error_masking.redacted_error_message = format!(
                        "{} variant error",
                        if feature_flags.is_empty() {
                            "base"
                        } else {
                            "flagged"
                        }
                    );
                    options.hive_target = Some(
                        if feature_flags.is_empty() {
                            "example/router/base"
                        } else {
                            "example/router/flagged"
                        }
                        .to_string(),
                    );

                    let name = if feature_flags.is_empty() {
                        "base".to_string()
                    } else {
                        format!("flagged:{}", feature_flags.join(","))
                    };

                    let enabled = |element: &SchemaElement<'_>| {
                        element.directives().get_all("feature").all(|feature| {
                            feature
                                .argument("name")
                                .and_then(|name| name.as_str())
                                .is_none_or(|name| feature_flags.iter().any(|flag| flag == name))
                        })
                    };
                    match self.supergraph.filter_with(name, options, enabled) {
                        Ok(supergraph_data) => {
                            // build successful
                            let supergraph_data = Arc::new(supergraph_data);
                            variants.insert(cache_key, supergraph_data.clone());
                            payload.set_supergraph(supergraph_data);
                        }
                        Err(_) => {
                            // building the supergraph failed, you can optionally log, but
                            // intentionally not set the supergraph and let the router fail the
                            // request with an error coded NO_SUPERGRAPH_AVAILABLE
                        }
                    }
                }
            }

            payload.proceed()
        })
    }
}
