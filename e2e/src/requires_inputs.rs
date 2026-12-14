/// `@requires(fields: "... on Product { price } ...")`: `price` is fetched for the representation
#[cfg(test)]
mod requires_with_fragment_parts {
    use serde_json::json;

    use crate::testkit::{
        mock_subgraphs::mock_subgraphs, ClientResponseExt, TestRouter, TestSubgraphs,
    };

    #[ntex::test]
    async fn requires_with_root_inline_fragments_fetches_its_input() {
        let subgraphs = TestSubgraphs::builder()
            .with_on_request(mock_subgraphs(json!({
                "products": {
                    "query": { "products": [{ "__typename": "Product", "upc": "1", "price": 500 }] }
                },
                "inventory": {
                    "entities": [{ "__typename": "Product", "upc": "1", "price": 500, "isExpensive": true }]
                }
            })))
            .build()
            .start()
            .await;
        let url = subgraphs.url();
        let router = TestRouter::builder()
            .inline_config(format!(
                r#"
                  supergraph:
                    source: file
                    path: ../bin/router/fixture/tests/requires-inapplicable-root-fragment.supergraph.graphql
                  override_subgraph_urls:
                    subgraphs:
                      products:
                        url: "{url}/products"
                      inventory:
                        url: "{url}/inventory"
                "#
            ))
            .build()
            .start()
            .await;

        let res = router
            .send_graphql_request("{ products { isExpensive } }", None, None)
            .await;
        let body: serde_json::Value = serde_json::from_str(&res.string_body().await).unwrap();
        assert_eq!(
            body,
            json!({ "data": { "products": [{ "isExpensive": true }] } })
        );

        let log = subgraphs.get_requests_log("inventory").unwrap_or_default();
        assert_eq!(log.len(), 1);
        let sent: serde_json::Value =
            serde_json::from_slice(log[0].body.as_deref().unwrap()).unwrap();
        assert_eq!(
            sent["variables"]["representations"][0],
            json!({ "__typename": "Product", "upc": "1", "price": 500 }),
            "the @requires input `price` is in the representation"
        );
    }
}

/// A hop key the parent field `@provides` is fetched for the jump to the subgraph that keys by it
#[cfg(test)]
mod requires_through_a_provided_key {
    use serde_json::json;

    use crate::testkit::{
        mock_subgraphs::mock_subgraphs, ClientResponseExt, TestRouter, TestSubgraphs,
    };

    #[ntex::test]
    async fn provided_key_is_fetched_for_the_requires_jump() {
        let subgraphs = TestSubgraphs::builder()
            .with_on_request(mock_subgraphs(json!({
                "source": {
                    "query": { "items": [{ "__typename": "Item", "code": "c1", "id": "i1" }] }
                },
                "other": {
                    "entities": [{ "__typename": "Item", "id": "i1", "weight": 5 }]
                },
                "head": {
                    "entities": [{ "__typename": "Item", "code": "c1", "weight": 5, "price": 50 }]
                }
            })))
            .build()
            .start()
            .await;
        let url = subgraphs.url();
        let router = TestRouter::builder()
            .inline_config(format!(
                r#"
                  supergraph:
                    source: file
                    path: ../bin/router/fixture/issues/requires-jump-key-provided.supergraph.graphql
                  override_subgraph_urls:
                    subgraphs:
                      source:
                        url: "{url}/source"
                      other:
                        url: "{url}/other"
                      head:
                        url: "{url}/head"
                "#
            ))
            .build()
            .start()
            .await;

        let res = router
            .send_graphql_request("{ items { price } }", None, None)
            .await;
        let body: serde_json::Value = serde_json::from_str(&res.string_body().await).unwrap();
        assert_eq!(body, json!({ "data": { "items": [{ "price": 50 }] } }));

        let other = subgraphs.get_requests_log("other").unwrap_or_default();
        assert_eq!(other.len(), 1, "one entity call to `other`");
        let sent: serde_json::Value =
            serde_json::from_slice(other[0].body.as_deref().unwrap()).unwrap();
        assert_eq!(
            sent["variables"]["representations"][0],
            json!({ "__typename": "Item", "id": "i1" })
        );
        let head = subgraphs.get_requests_log("head").unwrap_or_default();
        let sent: serde_json::Value =
            serde_json::from_slice(head[0].body.as_deref().unwrap()).unwrap();
        assert_eq!(
            sent["variables"]["representations"][0],
            json!({ "__typename": "Item", "code": "c1", "weight": 5 })
        );
    }
}

/// A `@requires` that selects a `@fromContext` field gets it from an entity fetch with the context
#[cfg(test)]
mod requires_reading_a_context {
    use serde_json::json;

    use crate::testkit::{
        mock_subgraphs::mock_subgraphs, ClientResponseExt, TestRouter, TestSubgraphs,
    };

    #[ntex::test]
    async fn requires_selecting_a_contextual_field() {
        let subgraphs = TestSubgraphs::builder()
            .with_on_request(mock_subgraphs(json!({
                "a": {
                    "query": {
                        "plan": {
                            "__typename": "Plan",
                            "id": "p1",
                            "tier": "gold",
                            "offer": { "__typename": "Offer", "id": "o1" }
                        }
                    },
                    "entities": [{ "__typename": "Offer", "id": "o1", "value": 10 }]
                },
                "b": {
                    "entities": [{
                        "__typename": "Plan",
                        "id": "p1",
                        "offer": { "value": 10 },
                        "discount": 3
                    }]
                }
            })))
            .build()
            .start()
            .await;
        let url = subgraphs.url();
        let router = TestRouter::builder()
            .inline_config(format!(
                r#"
                  supergraph:
                    source: file
                    path: ../bin/router/fixture/tests/context-with-directives.supergraph.graphql
                  override_subgraph_urls:
                    subgraphs:
                      a:
                        url: "{url}/a"
                      b:
                        url: "{url}/b"
                "#
            ))
            .build()
            .start()
            .await;

        let res = router
            .send_graphql_request("{ plan { discount } }", None, None)
            .await;
        let body: serde_json::Value = serde_json::from_str(&res.string_body().await).unwrap();
        assert_eq!(body, json!({ "data": { "plan": { "discount": 3 } } }));
        // the mock matches entities loosely, so the response alone proves little: check what was sent

        let a = subgraphs.get_requests_log("a").unwrap_or_default();
        let b = subgraphs.get_requests_log("b").unwrap_or_default();
        assert_eq!((a.len(), b.len()), (2, 1), "requests to a and b");
        let sent: serde_json::Value =
            serde_json::from_slice(b[0].body.as_deref().unwrap()).unwrap();
        // the required context field was fetched and sent along
        assert_eq!(
            sent["variables"]["representations"][0]["offer"]["value"],
            json!(10)
        );
    }
}

/// A context selection reaching a field with its own `@requires` fetches what that field needs
#[cfg(test)]
mod context_reading_a_required_field {
    use serde_json::json;

    use crate::testkit::{
        mock_subgraphs::mock_subgraphs, ClientResponseExt, TestRouter, TestSubgraphs,
    };

    #[ntex::test]
    async fn context_field_with_requires_gets_its_input() {
        let subgraphs = TestSubgraphs::builder()
            .with_on_request(mock_subgraphs(json!({
                "b": {
                    "query": {
                        "customer": {
                            "__typename": "Customer",
                            "id": "c1",
                            "mid": "m1",
                            "identifiers": {
                                "__typename": "Identifiers",
                                "id": "i1",
                                "id5": "5",
                                "id2": "2",
                                "id3": "3"
                            }
                        }
                    }
                },
                "a": {
                    "entities": [{ "__typename": "Identifiers", "id": "i1", "id2": "2", "id3": "3", "wid": "w" }]
                },
                "c": {
                    "entities": [{
                        "__typename": "Customer",
                        "id": "c1",
                        "accounts": { "__typename": "Accounts", "id": "acc1", "foo": { "id": "f" } }
                    }]
                },
                "d": {
                    "entities": [{ "__typename": "Accounts", "id": "acc1", "bar": { "id": "b" } }]
                }
            })))
            .build()
            .start()
            .await;
        let url = subgraphs.url();
        let router = TestRouter::builder()
            .inline_config(format!(
                r#"
                  supergraph:
                    source: file
                    path: ../bin/router/fixture/tests/context-merged-arguments.supergraph.graphql
                  override_subgraph_urls:
                    subgraphs:
                      a:
                        url: "{url}/a"
                      b:
                        url: "{url}/b"
                      c:
                        url: "{url}/c"
                      d:
                        url: "{url}/d"
                "#
            ))
            .build()
            .start()
            .await;

        let variables = sonic_rs::from_str(r#"{"a":true}"#).unwrap();
        let res = router
            .send_graphql_request(
                "query ($a: Boolean!) { customer { accounts @include(if: $a) { foo { id } bar { id } } } }",
                Some(variables),
                None,
            )
            .await;
        let body: serde_json::Value = serde_json::from_str(&res.string_body().await).unwrap();
        assert_eq!(
            body,
            json!({ "data": { "customer": { "accounts": { "foo": { "id": "f" }, "bar": { "id": "b" } } } } })
        );

        let a = subgraphs.get_requests_log("a").unwrap_or_default();
        assert_eq!(a.len(), 1, "one entity call to a for `wid`");
        let sent: serde_json::Value =
            serde_json::from_slice(a[0].body.as_deref().unwrap()).unwrap();
        assert_eq!(
            sent["variables"]["representations"][0],
            json!({ "__typename": "Identifiers", "id": "i1", "id2": "2", "id3": "3" })
        );
    }
}
