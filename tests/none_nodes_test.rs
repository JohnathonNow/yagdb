use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use yagdb::graph::{Graph, GraphElement};

fn rows(graph: &Graph, query: &str) -> Value {
    serde_json::from_str(&graph.execute(query).unwrap()).unwrap()
}

#[test]
fn none_preserves_unknown_values_and_scoped_iterators() {
    let graph = Graph::new();
    for (list, expected) in [
        ("[]", json!(true)),
        ("[1, 2]", json!(true)),
        ("[1, 3]", json!(false)),
        ("[1, null]", Value::Null),
        ("[null, 3]", json!(false)),
    ] {
        assert_eq!(
            rows(
                &graph,
                &format!("RETURN NONE(x IN {} WHERE x = 3) AS result", list)
            ),
            json!([{"result": expected}])
        );
    }
    assert_eq!(
        rows(
            &graph,
            "WITH 9 AS n RETURN NONE(n IN [1, 2] WHERE n = 9) AS result, n"
        ),
        json!([{"result": true, "n": 9.0}])
    );
    assert_eq!(
        rows(
            &graph,
            "RETURN NONE(n IN [1] WHERE NOT NONE(n IN [2] WHERE n = 2)) AS result"
        ),
        json!([{"result": false}])
    );
    assert_eq!(
        rows(
            &graph,
            "RETURN NONE(n IN [null] WHERE FALSE AND n = 1) AS result"
        ),
        json!([{"result": true}])
    );
    assert_eq!(
        rows(
            &graph,
            "RETURN NONE(n IN [null] WHERE n = 1 OR TRUE) AS result"
        ),
        json!([{"result": false}])
    );
    let result = graph
        .execute_with_params(
            "RETURN NONE(n IN $items WHERE n = 1) AS result",
            HashMap::from([("items".into(), GraphElement::Null)]),
        )
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&result).unwrap(),
        json!([{"result": null}])
    );
    graph.execute("CREATE (:Row)").unwrap();
    assert_eq!(
        rows(
            &graph,
            "MATCH (r:Row) WHERE NOT NONE(n IN [null] WHERE n = 1) RETURN r"
        ),
        json!([])
    );
}

#[test]
fn none_short_circuits_and_does_not_evaluate_empty_lists() {
    let graph = Graph::new();
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    graph.functions.write().insert(
        "seen".into(),
        Arc::new(move |_| {
            counter.fetch_add(1, Ordering::SeqCst);
            Ok(GraphElement::Boolean(true))
        }),
    );
    assert_eq!(
        rows(&graph, "RETURN NONE(x IN [] WHERE seen(x)) AS result"),
        json!([{"result": true}])
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        rows(
            &graph,
            "RETURN NONE(x IN [1, 2, 3] WHERE seen(x)) AS result"
        ),
        json!([{"result": false}])
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[test]
fn none_scopes_its_source_and_nested_graph_predicates() {
    let graph = Graph::new();
    assert_eq!(
        rows(
            &graph,
            "WITH [1, 2] AS x, 2 AS target RETURN NONE(x IN x WHERE x = target) AS result, x"
        ),
        json!([{"result": false, "x": [1.0, 2.0]}])
    );
    graph.execute("CREATE (:A)-[:LINK]->(:B)").unwrap();
    for query in [
        "RETURN NONE(x IN [1] WHERE EXISTS { MATCH (a:A)--(b:B), (a)--(b) RETURN a }) AS result",
        "MATCH (:A)--(:B) RETURN NONE(x IN [1] WHERE EXISTS { MATCH (a:A)--(b:B), (a)--(b) RETURN a }) AS result",
        "MATCH (:A)--(:B) WHERE NONE(x IN [1] WHERE EXISTS { MATCH (a:A)--(b:B), (a)--(b) RETURN a }) RETURN TRUE AS result",
    ] {
        assert_eq!(rows(&graph, query), json!([{"result": true}]), "{}", query);
    }
}

fn node_names(result: &Value) -> Vec<&str> {
    result[0]["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|node| node["properties"]["name"].as_str().unwrap())
        .collect()
}

#[test]
fn nodes_includes_anonymous_and_variable_length_intermediates_in_query_order() {
    let graph = Graph::new();
    graph.execute("CREATE (a:A {name: 'a'})-[:LINK]->(b:B {name: 'b'}), (c:C {name: 'c'})-[:LINK]->(b), (c)-[:LINK]->(d:D {name: 'd'})").unwrap();
    for query in [
        "MATCH p=(a:A)--(:B)--(c:C)--(d:D) RETURN nodes(p) AS nodes",
        "MATCH p=(a:A)-[:LINK*3]-(d:D) RETURN nodes(p) AS nodes",
        "MATCH p=shortestPath((a:A)-[:LINK*]-(d:D)) RETURN nodes(p) AS nodes",
    ] {
        assert_eq!(node_names(&rows(&graph, query)), vec!["a", "b", "c", "d"]);
    }
    graph.execute("CREATE (:A), (:A)").unwrap();
    assert_eq!(
        node_names(&rows(
            &graph,
            "MATCH p=(a:A)-[:LINK*3]-(d:D) RETURN nodes(p) AS nodes"
        )),
        vec!["a", "b", "c", "d"]
    );
    assert_eq!(
        node_names(&rows(
            &graph,
            "MATCH p=(a:A {name: 'a'})-[:MISSING*0..0]-(a) RETURN nodes(p) AS nodes"
        )),
        vec!["a"]
    );
    graph.execute("MATCH (b:B) SET b:Ignore").unwrap();
    assert_eq!(
        rows(
            &graph,
            "MATCH p=(a:A)-[:LINK*3]-(d:D) WHERE NONE(n IN nodes(p) WHERE n:Ignore) RETURN d"
        ),
        json!([])
    );
    assert_eq!(
        rows(
            &graph,
            "MATCH p=(a:A {name: 'a'}) RETURN NONE(n IN nodes(p) WHERE n:Missing) AS result"
        ),
        json!([{"result": true}])
    );
    assert_eq!(
        rows(
            &graph,
            "MATCH p=(a:A {name: 'a'}) RETURN NONE(n IN nodes(p) WHERE n.missing = 1) AS result"
        ),
        json!([{"result": null}])
    );
    assert_eq!(
        rows(
            &graph,
            "MATCH (a:A {name: 'a'}) OPTIONAL MATCH p=(a)-[:MISSING]->() RETURN nodes(p) AS nodes"
        ),
        json!([{"nodes": null}])
    );
}
