use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use yagdb::graph::{Graph, GraphElement};

fn rows(graph: &Graph, query: &str) -> Value {
    serde_json::from_str(&graph.execute(query).unwrap()).unwrap()
}

#[test]
fn union_deduplicates_whole_structural_rows_and_all_preserves_duplicates() {
    let graph = Graph::new();
    assert_eq!(
        rows(
            &graph,
            "UNWIND [1, 1, 2] AS x RETURN x UNION UNWIND [2, 3, 3] AS x RETURN x"
        ),
        json!([{"x": 1.0}, {"x": 2.0}, {"x": 3.0}])
    );
    assert_eq!(
        rows(&graph, "RETURN 1 AS x UNION ALL RETURN 1 AS x"),
        json!([{"x": 1.0}, {"x": 1.0}])
    );
    assert_eq!(
        rows(
            &graph,
            "RETURN 1 AS x UNION ALL RETURN 1 AS x UNION RETURN 1 AS x UNION ALL RETURN 1 AS x"
        ),
        json!([{"x": 1.0}, {"x": 1.0}])
    );
    assert_eq!(rows(&graph, "RETURN [1, null, {a: 2, b: 3}] AS x UNION DISTINCT RETURN [1, null, {b: 3, a: 2}] AS x"), json!([{"x": [1.0, null, {"a": 2.0, "b": 3.0}]}]));
    assert_eq!(
        rows(&graph, "RETURN null AS x UNION RETURN null AS x"),
        json!([{"x": null}])
    );
    assert_eq!(
        rows(&graph, "RETURN 0 AS x UNION RETURN -0 AS x"),
        json!([{"x": 0.0}])
    );
    assert_eq!(
        rows(
            &graph,
            "RETURN 1 AS x, 'a' AS y UNION RETURN 1 AS x, 'b' AS y"
        ),
        json!([{"x": 1.0, "y": "a"}, {"x": 1.0, "y": "b"}])
    );
}

#[test]
fn union_keys_compare_paths_and_relationship_lists_by_their_contents() {
    let graph = Graph::new();
    graph
        .execute("CREATE (:A)-[:LINK]->(:B)-[:LINK]->(:C)")
        .unwrap();
    for query in [
        "MATCH p=(:A)--(:B)--(:C) RETURN p UNION MATCH p=(:A)-[:LINK*2]->(:C) RETURN p",
        "MATCH (:A)-[r:LINK*1]->(:B) RETURN r AS x UNION MATCH (:A)-[r:LINK]->(:B) RETURN [r] AS x",
        "MATCH (:A)-[r:LINK*1]->(:B) RETURN {relationships: [r]} AS x UNION MATCH (:A)-[r:LINK]->(:B) RETURN {relationships: [[r]]} AS x",
    ] {
        assert_eq!(rows(&graph, query).as_array().unwrap().len(), 1, "{}", query);
    }
    assert_eq!(
        rows(
            &graph,
            "MATCH p=(:A)--(:B)--(:C) RETURN p UNION MATCH p=(:C)--(:B)--(:A) RETURN p"
        )
        .as_array()
        .unwrap()
        .len(),
        2
    );
}

#[test]
fn branch_scopes_parameters_and_empty_schemas_are_independent() {
    let graph = Graph::new();
    assert_eq!(
        rows(
            &graph,
            "WITH 7 AS local RETURN local AS x UNION RETURN local AS x"
        ),
        json!([{"x": 7.0}, {"x": null}])
    );
    assert_eq!(
        rows(
            &graph,
            "MATCH (n:Missing) RETURN n AS x UNION RETURN 'UNION ALL' AS x"
        ),
        json!([{"x": "UNION ALL"}])
    );
    assert_eq!(
        rows(
            &graph,
            "MATCH (n:Missing) RETURN * UNION MATCH (n:Missing) RETURN *"
        ),
        json!([])
    );
    assert_eq!(
        rows(&graph, "RETURN 1 AS a, 2 AS b UNION RETURN 3 AS b, 4 AS a"),
        json!([{"a": 1.0, "b": 2.0}, {"a": 4.0, "b": 3.0}])
    );
    for query in [
        "RETURN 1 AS a UNION RETURN 2 AS b",
        "MATCH (n:Missing) RETURN n UNION RETURN 2 AS other",
        "RETURN 1 AS a UNION CREATE (:MustNotExist)",
        "CREATE (:MustNotExist) RETURN 1 AS a UNION RETURN 2 AS b",
    ] {
        assert!(
            graph.execute(query).unwrap_err().contains("UNION"),
            "{}",
            query
        );
    }
    assert_eq!(rows(&graph, "MATCH (n:MustNotExist) RETURN n"), json!([]));
    let query = "RETURN $value AS x union RETURN $value AS x";
    for value in [2.0, 5.0] {
        let result = graph
            .execute_with_params(
                query,
                HashMap::from([("value".into(), GraphElement::Number(value))]),
            )
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&result).unwrap(),
            json!([{"x": value}])
        );
    }
    for query in [
        "RETURN 1 AS x UNION",
        "UNION RETURN 1 AS x",
        "RETURN 1 AS x UNION ALL",
    ] {
        assert!(graph.execute(query).is_err());
    }
}

#[test]
fn invalid_unions_inside_scalar_predicates_fail_before_writes() {
    let graph = Graph::new();
    for query in [
        "CREATE (:MustNotExist) RETURN NONE(x IN [1] WHERE EXISTS { RETURN 1 AS a UNION RETURN 2 AS b }) AS result",
        "CREATE (:MustNotExist) WITH NONE(x IN [1] WHERE EXISTS { RETURN 1 AS a UNION RETURN 2 AS b }) AS result RETURN result",
        "CREATE (:MustNotExist) RETURN [NONE(x IN [1] WHERE EXISTS { RETURN 1 AS a UNION RETURN 2 AS b })] AS result",
        "CREATE (:MustNotExist) RETURN 1 AS result UNION RETURN NONE(x IN [1] WHERE EXISTS { RETURN 1 AS a UNION RETURN 2 AS b }) AS result",
    ] {
        assert!(graph.execute(query).unwrap_err().contains("UNION"), "{}", query);
    }
    assert_eq!(rows(&graph, "MATCH (n:MustNotExist) RETURN n"), json!([]));
}

#[test]
fn union_keeps_entity_identity_and_integrates_with_calls_cursors_and_profiles() {
    let graph = Graph::new();
    graph
        .execute("CREATE (:Row {key: 1}), (:Row {key: 1})")
        .unwrap();
    assert_eq!(
        rows(
            &graph,
            "MATCH (n:Row) RETURN n UNION MATCH (n:Row) RETURN n"
        )
        .as_array()
        .unwrap()
        .len(),
        2
    );
    assert_eq!(rows(&graph, "UNWIND [1, 2] AS outerValue CALL { RETURN outerValue AS x UNION RETURN outerValue + 10 AS x } RETURN outerValue, x ORDER BY outerValue, x"), json!([{"outerValue": 1.0, "x": 1.0}, {"outerValue": 1.0, "x": 11.0}, {"outerValue": 2.0, "x": 2.0}, {"outerValue": 2.0, "x": 12.0}]));
    let query = "UNWIND [3, 2, 1] AS x RETURN x ORDER BY x LIMIT 2 UNION RETURN 3 AS x";
    let cursor = graph.execute_cursor(query).unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&graph.fetch_cursor(&cursor, 2).unwrap()).unwrap(),
        json!([{"x": 1.0}, {"x": 2.0}])
    );
    assert_eq!(
        serde_json::from_str::<Value>(&graph.fetch_cursor(&cursor, 2).unwrap()).unwrap(),
        json!([{"x": 3.0}])
    );
    let profile = rows(&graph, &format!("PROFILE {}", query));
    assert_eq!(
        profile["results"],
        json!([{"x": 1.0}, {"x": 2.0}, {"x": 3.0}])
    );
    assert!(profile["profile"]
        .as_str()
        .unwrap()
        .contains("UnionDistinct"));
    assert!(profile["profile"]
        .as_str()
        .unwrap()
        .contains("Union branch 2"));
    assert!(graph
        .execute(&format!("EXPLAIN {}", query))
        .unwrap()
        .contains("unions:"));
    assert_eq!(rows(&graph, "CREATE (n:Written {key: 1}) RETURN n.key AS key UNION CREATE (n:Written {key: 2}) RETURN n.key AS key"), json!([{"key": 1.0}, {"key": 2.0}]));
}

#[test]
fn streaming_union_stops_upstream_and_skips_later_branches_when_closed() {
    let graph = Arc::new(Graph::new());
    for key in 0..20 {
        graph
            .execute(&format!("CREATE (:Row {{key: {}}})", key))
            .unwrap();
    }
    let seen = Arc::new(AtomicUsize::new(0));
    let counter = seen.clone();
    graph.functions.write().insert(
        "seen".into(),
        Arc::new(move |_| {
            counter.fetch_add(1, Ordering::SeqCst);
            Ok(GraphElement::Boolean(true))
        }),
    );
    let tail = Arc::new(AtomicUsize::new(0));
    let counter = tail.clone();
    graph.functions.write().insert(
        "tail".into(),
        Arc::new(move |_| {
            counter.fetch_add(1, Ordering::SeqCst);
            Ok(GraphElement::Number(99.0))
        }),
    );
    let worker_graph = graph.clone();
    let (sender, mut receiver) = tokio::sync::mpsc::channel(1);
    let worker = std::thread::spawn(move || {
        worker_graph.execute_stream(
            "MATCH (n:Row) WHERE seen(n.key) = true RETURN n.key AS x UNION RETURN tail() AS x",
            Some(sender),
        )
    });
    assert_eq!(receiver.blocking_recv(), Some(json!({"x": 0.0})));
    drop(receiver);
    assert_eq!(worker.join().unwrap().unwrap(), "[]");
    assert!(seen.load(Ordering::SeqCst) <= 3);
    assert_eq!(tail.load(Ordering::SeqCst), 0);
}

#[test]
fn a_closed_union_stream_does_not_execute_any_branch() {
    let graph = Graph::new();
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    graph.functions.write().insert(
        "seen".into(),
        Arc::new(move |_| {
            counter.fetch_add(1, Ordering::SeqCst);
            Ok(GraphElement::Number(1.0))
        }),
    );
    let (sender, receiver) = tokio::sync::mpsc::channel(1);
    drop(receiver);
    assert_eq!(
        graph
            .execute_stream(
                "RETURN seen() AS x UNION ALL CREATE (:MustNotExist) RETURN 2 AS x",
                Some(sender)
            )
            .unwrap(),
        "[]"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert_eq!(rows(&graph, "MATCH (n:MustNotExist) RETURN n"), json!([]));
}
