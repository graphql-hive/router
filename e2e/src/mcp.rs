#[cfg(test)]
mod mcp_e2e_tests {
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use jsonwebtoken::{encode, EncodingKey};
    use sonic_rs::{json, JsonContainerTrait, JsonValueTrait, Value};

    use crate::testkit::{some_header_map, ClientResponseExt, TestRouter, TestSubgraphs};

    fn fixtures(dir: &str) -> String {
        format!("{}/fixtures/{dir}", env!("CARGO_MANIFEST_DIR"))
    }

    fn rpc(method: &str, params: Value) -> Value {
        json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params })
    }

    fn call(name: &str, arguments: Value) -> Value {
        rpc(
            "tools/call",
            json!({ "name": name, "arguments": arguments }),
        )
    }

    fn sign(claims: Value) -> String {
        encode(
            &jsonwebtoken::Header {
                alg: jsonwebtoken::Algorithm::RS512,
                kid: Some("test_id".to_string()),
                ..Default::default()
            },
            &claims,
            &EncodingKey::from_rsa_pem(include_bytes!("../jwks.rsa512.pem")).unwrap(),
        )
        .unwrap()
    }

    fn exp() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + 3600
    }

    /// A token issued for `https://api.example.com/mcp`.
    fn token(sub: &str) -> String {
        sign(
            json!({ "sub": sub, "iat": 1516239022, "exp": exp(), "aud": "https://api.example.com/mcp" }),
        )
    }

    fn bearer(token: String) -> Option<http::HeaderMap> {
        some_header_map! { http::header::AUTHORIZATION => format!("Bearer {token}") }
    }

    fn tool_names(list: &Value) -> Vec<String> {
        list["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_string())
            .collect()
    }

    #[ntex::test]
    async fn lists_and_calls_operation_tools() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(format!(
                r#"
                mcp:
                  enabled: true
                  instructions: Use get_user for people.
                  operations:
                    - directory: {}
                "#,
                fixtures("mcp")
            ))
            .build()
            .start()
            .await;

        let init = router
            .send_post_request(
                "/mcp",
                rpc("initialize", json!({ "protocolVersion": "2025-11-25" })),
                None,
            )
            .await
            .json_body()
            .await;
        assert_eq!(init["result"]["protocolVersion"], "2025-11-25");
        assert_eq!(init["result"]["instructions"], "Use get_user for people.");

        let list = router
            .send_post_request("/mcp", rpc("tools/list", json!({})), None)
            .await
            .json_body()
            .await;
        assert_eq!(tool_names(&list), vec!["get_user", "list_users"]);

        let get_user = &list["result"]["tools"][0];
        assert_eq!(get_user["description"], "Look up one user by id.");
        assert_eq!(get_user["title"], "GetUser");
        assert_eq!(
            get_user["annotations"],
            json!({ "readOnlyHint": true, "openWorldHint": false })
        );
        assert_eq!(get_user["inputSchema"]["required"], json!(["id"]));
        assert_eq!(
            get_user["inputSchema"]["properties"]["id"]["description"],
            "The user's id."
        );
        assert_eq!(get_user["outputSchema"]["type"], "object");
        // list_users narrows to a list, MCP output schemas must be objects
        assert!(list["result"]["tools"][1].get("outputSchema").is_none());

        let res = router
            .send_post_request("/mcp", call("get_user", json!({ "id": "1" })), None)
            .await
            .json_body()
            .await;
        let result = &res["result"];
        assert_eq!(result["isError"], false, "{res}");
        assert_eq!(result["structuredContent"]["user"]["id"], "1");
        let text: Value =
            sonic_rs::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(text["user"]["id"], "1");

        // the fragment goes along with the operation, `output_path` picks the list
        let res = router
            .send_post_request("/mcp", call("list_users", json!({})), None)
            .await
            .json_body()
            .await;
        let text: Value =
            sonic_rs::from_str(res["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert!(text.as_array().unwrap().len() > 1, "{res}");
        assert!(text[0].get("username").is_some(), "{res}");

        let res = router
            .send_post_request("/mcp", call("nope", json!({})), None)
            .await
            .json_body()
            .await;
        assert_eq!(res["error"]["code"], -32602);

        // notifications get no body
        let res = router
            .send_post_request(
                "/mcp",
                json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
                None,
            )
            .await;
        assert_eq!(res.status().as_u16(), 202);
    }

    #[ntex::test]
    async fn explore_tools() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(
                r#"
                mcp:
                  enabled: true
                  explore:
                    enabled: true
                    execute: queries
                "#,
            )
            .build()
            .start()
            .await;

        let list = router
            .send_post_request("/mcp", rpc("tools/list", json!({})), None)
            .await
            .json_body()
            .await;
        assert_eq!(
            tool_names(&list),
            vec!["search", "introspect", "validate", "execute"]
        );

        let text = |res: &Value| {
            res["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .to_string()
        };

        let res = router
            .send_post_request("/mcp", call("search", json!({ "terms": "user" })), None)
            .await
            .json_body()
            .await;
        assert!(text(&res).contains("type User"), "{res}");

        let res = router
            .send_post_request(
                "/mcp",
                call("introspect", json!({ "type": "User", "depth": 0 })),
                None,
            )
            .await
            .json_body()
            .await;
        assert!(text(&res).starts_with("type User"), "{res}");

        // a guessed field gets the real type back as a hint
        let res = router
            .send_post_request(
                "/mcp",
                call("execute", json!({ "query": "{ me { nme } }" })),
                None,
            )
            .await
            .json_body()
            .await;
        assert_eq!(res["result"]["isError"], true);
        assert!(text(&res).contains("Types mentioned above"), "{res}");
        assert!(text(&res).contains("username"), "{res}");

        let res = router
            .send_post_request(
                "/mcp",
                call("execute", json!({ "query": "{ me { id } }" })),
                None,
            )
            .await
            .json_body()
            .await;
        assert_eq!(res["result"]["isError"], false, "{res}");

        let res = router
            .send_post_request(
                "/mcp",
                call(
                    "execute",
                    json!({ "query": "mutation { reentryTest { __typename } }" }),
                ),
                None,
            )
            .await
            .json_body()
            .await;
        assert_eq!(res["result"]["isError"], true);
        assert!(text(&res).contains("mutations aren't allowed"), "{res}");
    }

    #[ntex::test]
    async fn jwt_challenge_discovery_and_inject() {
        let jwks = format!("{}/jwks.rsa512.json", env!("CARGO_MANIFEST_DIR"));
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(format!(
                r#"
                jwt:
                  enabled: true
                  require_authentication: true
                  jwks_providers:
                    - source: file
                      path: {jwks}
                mcp:
                  enabled: true
                  operations:
                    - directory: {ops}
                  auth:
                    resource: https://api.example.com/mcp
                    authorization_servers: [https://auth.example.com]
                    scopes_supported: [graph:read]
                "#,
                jwks = jwks,
                ops = fixtures("mcp-jwt"),
            ))
            .build()
            .start()
            .await;

        let res = router
            .send_post_request("/mcp", rpc("tools/list", json!({})), None)
            .await;
        assert_eq!(res.status().as_u16(), 401);
        assert_eq!(
            res.headers()
                .get("www-authenticate")
                .unwrap()
                .to_str()
                .unwrap(),
            r#"Bearer resource_metadata="https://api.example.com/.well-known/oauth-protected-resource/mcp""#
        );

        let metadata = router
            .serv()
            .get("/.well-known/oauth-protected-resource/mcp")
            .send()
            .await
            .unwrap()
            .json_body()
            .await;
        assert_eq!(metadata["resource"], "https://api.example.com/mcp");
        assert_eq!(
            metadata["authorization_servers"],
            json!(["https://auth.example.com"])
        );
        assert_eq!(metadata["scopes_supported"], json!(["graph:read"]));

        let headers = || {
            some_header_map! {
                http::header::AUTHORIZATION => format!("Bearer {}", token("2"))
            }
        };
        let list = router
            .send_post_request("/mcp", rpc("tools/list", json!({})), headers())
            .await
            .json_body()
            .await;
        // `$id` is injected, so the agent sees no inputs
        let me = &list["result"]["tools"][0];
        assert_eq!(me["name"], "me");
        assert!(me["inputSchema"]["properties"]
            .as_object()
            .unwrap()
            .is_empty());

        // even when the agent tries, the id comes from the token
        let res = router
            .send_post_request("/mcp", call("me", json!({ "id": "1" })), headers())
            .await
            .json_body()
            .await;
        assert_eq!(res["result"]["structuredContent"]["id"], "2", "{res}");
    }

    /// `jwt.require_authentication: false` lets GraphQL in without a token, but with
    /// `mcp.auth` the MCP endpoint told clients to log in, so it must not.
    #[ntex::test]
    async fn mcp_auth_requires_a_token_even_when_jwt_is_optional() {
        let jwks = format!("{}/jwks.rsa512.json", env!("CARGO_MANIFEST_DIR"));
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(format!(
                r#"
                jwt:
                  enabled: true
                  require_authentication: false
                  jwks_providers:
                    - source: file
                      path: {jwks}
                mcp:
                  enabled: true
                  operations:
                    - directory: {ops}
                  auth:
                    resource: https://api.example.com/mcp
                    authorization_servers: [https://auth.example.com]
                "#,
                ops = fixtures("mcp"),
            ))
            .build()
            .start()
            .await;

        let res = router
            .send_post_request("/mcp", call("get_user", json!({ "id": "1" })), None)
            .await;
        assert_eq!(res.status().as_u16(), 401);

        // plain GraphQL still works without one, that's what the jwt config says
        let res = router
            .send_graphql_request("{ me { id } }", None, None)
            .await;
        assert!(res.status().is_success());

        let headers = some_header_map! {
            http::header::AUTHORIZATION => format!("Bearer {}", token("1"))
        };
        let res = router
            .send_post_request("/mcp", call("get_user", json!({ "id": "1" })), headers)
            .await
            .json_body()
            .await;
        assert_eq!(res["result"]["isError"], false, "{res}");
    }

    #[ntex::test]
    async fn picks_up_operation_changes() {
        let dir = std::env::temp_dir().join(format!(
            "hive-router-mcp-e2e-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.graphql"), "query A { me { id } }").unwrap();

        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(format!(
                r#"
                mcp:
                  enabled: true
                  poll_interval: 100ms
                  operations:
                    - directory: {}
                "#,
                dir.display()
            ))
            .build()
            .start()
            .await;

        let list = || async {
            tool_names(
                &router
                    .send_post_request("/mcp", rpc("tools/list", json!({})), None)
                    .await
                    .json_body()
                    .await,
            )
        };
        assert_eq!(list().await, vec!["a"]);

        // a broken operation is skipped, the good one stays
        std::fs::write(dir.join("b.graphql"), "query B { me { nope } }").unwrap();
        std::fs::write(dir.join("c.graphql"), "query C { users { id } }").unwrap();
        ntex::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(list().await, vec!["a", "c"]);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[ntex::test]
    async fn hive_app_deployment_source() {
        let mut cdn = mockito::Server::new_async().await;
        let manifest = |active: bool| {
            json!({
                "id": "1",
                "appName": "web",
                "appVersion": "1.0.0",
                "isActive": active,
                "documentHashes": ["h1", "h2"]
            })
            .to_string()
        };
        let active = cdn
            .mock("GET", "/apps/web/1.0.0")
            .match_header("x-hive-cdn-key", "cdn_key")
            .with_body(manifest(true))
            .create();
        // documents are fetched once, the manifest on every poll
        let h1 = cdn
            .mock("GET", "/apps/web/1.0.0/h1")
            .with_body(
                r#"
                """
                Every user.
                """
                query Users { users { id } }
                "#,
            )
            .expect(1)
            .create();
        let h2 = cdn
            .mock("GET", "/apps/web/1.0.0/h2")
            .with_body("query Me { me { id } }")
            .expect(1)
            .create();

        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(format!(
                r#"
                mcp:
                  enabled: true
                  poll_interval: 100ms
                  operations:
                    - hive:
                        app: web
                        version: 1.0.0
                        endpoint: http://{}
                        key: cdn_key
                "#,
                cdn.host_with_port()
            ))
            .build()
            .start()
            .await;

        let list = || async {
            router
                .send_post_request("/mcp", rpc("tools/list", json!({})), None)
                .await
                .json_body()
                .await
        };
        let tools = list().await;
        assert_eq!(tool_names(&tools), vec!["me", "users"], "{tools}");
        assert_eq!(tools["result"]["tools"][1]["description"], "Every user.");

        let res = router
            .send_post_request("/mcp", call("users", json!({})), None)
            .await
            .json_body()
            .await;
        assert_eq!(res["result"]["isError"], false, "{res}");

        ntex::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(tool_names(&list().await), vec!["me", "users"]);
        h1.assert();
        h2.assert();

        // a retired version serves nothing
        active.remove();
        cdn.mock("GET", "/apps/web/1.0.0")
            .with_body(manifest(false))
            .create();
        ntex::time::sleep(Duration::from_millis(150)).await;
        assert!(tool_names(&list().await).is_empty());
    }

    /// With `mcp.auth`, a token has to be issued for the MCP resource, and a tool that needs more
    /// scopes gets a 403 that says which ones to ask for.
    #[ntex::test]
    async fn mcp_auth_audience_and_scopes() {
        let jwks = format!("{}/jwks.rsa512.json", env!("CARGO_MANIFEST_DIR"));
        // `price` needs the read:price scope, `weight` a policy no one grants here
        let supergraph = format!("{}/supergraph-policy.graphql", env!("CARGO_MANIFEST_DIR"));
        let resource = "https://api.example.com/graph/mcp";
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(format!(
                r#"
                supergraph:
                  source: file
                  path: {supergraph}
                jwt:
                  enabled: true
                  jwks_providers:
                    - source: file
                      path: {jwks}
                mcp:
                  enabled: true
                  operations:
                    - directory: {ops}
                  auth:
                    resource: {resource}
                    authorization_servers: [https://auth.example.com]
                    scopes_supported: [read:price, read:shipping]
                "#,
                ops = fixtures("mcp-scopes"),
            ))
            .build()
            .start()
            .await;

        // a proxy serves the router's /mcp at /graph/mcp, the challenge points to the metadata
        // for that path, so the router serves it too
        let metadata = router
            .serv()
            .get("/.well-known/oauth-protected-resource/graph/mcp")
            .send()
            .await
            .unwrap()
            .json_body()
            .await;
        assert_eq!(metadata["resource"], resource);

        let call_named = |name: &'static str, token: String| {
            router.send_post_request("/mcp", call(name, json!({})), bearer(token))
        };
        let token_with = |aud: &str, scope: &str| {
            sign(json!({ "sub": "1", "exp": exp(), "aud": aud, "scope": scope }))
        };
        let call_tool = |token: String| call_named("top_products", token);
        let www_authenticate = |res: &ntex::client::ClientResponse| {
            res.headers()
                .get("www-authenticate")
                .unwrap()
                .to_str()
                .unwrap()
                .to_string()
        };

        // a token for another API of the same issuer
        let res = call_tool(token_with("https://api.example.com/other", "read:price")).await;
        assert_eq!(res.status().as_u16(), 401);
        assert!(www_authenticate(&res).contains(r#"error="invalid_token""#));

        // the right audience, without the price scope
        let res = call_tool(token_with(resource, "openid")).await;
        assert_eq!(res.status().as_u16(), 403);
        assert_eq!(
            www_authenticate(&res),
            r#"Bearer resource_metadata="https://api.example.com/.well-known/oauth-protected-resource/graph/mcp", error="insufficient_scope", scope="openid read:price""#
        );

        // a policy denial isn't fixed by logging in again, it stays a tool error
        let res = call_named("top_weights", token_with(resource, "openid")).await;
        assert_eq!(res.status().as_u16(), 200);
        let res = res.json_body().await;
        assert_eq!(res["result"]["isError"], true, "{res}");

        // a trailing slash in `aud` is the same resource
        let res = call_tool(token_with(&format!("{resource}/"), "read:price"))
            .await
            .json_body()
            .await;
        assert_eq!(res["result"]["isError"], false, "{res}");
        assert!(
            res["result"]["structuredContent"]["topProducts"][0]["price"].is_number(),
            "{res}"
        );
    }
}
