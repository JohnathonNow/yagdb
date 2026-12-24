use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use yagdb::graph::{Graph, GraphElement};
use yagdb::property::PropertyValue;

fn fixture() -> Graph {
    let graph = Graph::new();
    for (label, size) in [("A", 4), ("B", 8), ("C", 3)] {
        let label = graph.get_or_add_label(label);
        for key in 0..size {
            graph.add_node(
                label,
                HashMap::from([("key".to_string(), PropertyValue::Number(key as f64))]),
                0,
            );
        }
    }
    graph
}

fn rows(graph: &Graph, query: &str) -> Value {
    serde_json::from_str(&graph.execute(query).unwrap()).unwrap()
}

fn count_candidates(graph: &Graph) -> Arc<AtomicUsize> {
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    graph.functions.write().insert(
        "seen".to_string(),
        Arc::new(move |_| {
            counter.fetch_add(1, Ordering::SeqCst);
            Ok(GraphElement::Boolean(true))
        }),
    );
    calls
}

#[test]
fn filter_skip_and_limit_stop_upstream_production() {
    let graph = fixture();
    let calls = count_candidates(&graph);
    assert_eq!(
        rows(&graph, "MATCH (a:A), (b:B) WHERE seen(a.key, b.key) = true RETURN a.key AS a, b.key AS b SKIP 5 LIMIT 3"),
        json!([{"a": 0.0, "b": 5.0}, {"a": 0.0, "b": 6.0}, {"a": 0.0, "b": 7.0}])
    );
    assert_eq!(calls.load(Ordering::SeqCst), 8);
    assert_eq!(
        rows(
            &graph,
            "MATCH (a:A), (b:B) WHERE seen(a.key, b.key) = true RETURN a LIMIT 0"
        ),
        json!([])
    );
    assert_eq!(calls.load(Ordering::SeqCst), 8);
}

#[test]
fn nested_products_and_consecutive_matches_preserve_bindings() {
    let graph = fixture();
    for patterns in [
        "MATCH (a:A), (b:B), (c:C) WHERE a.key = b.key AND b.key = c.key AND a.key > 0",
        "MATCH (a:A) MATCH (b:B) WHERE a.key = b.key MATCH (c:C) WHERE b.key = c.key AND a.key > 0",
    ] {
        assert_eq!(
            rows(
                &graph,
                &format!(
                    "{} RETURN a.key AS a, b.key AS b, c.key AS c LIMIT 2",
                    patterns
                )
            ),
            json!([{"a": 1.0, "b": 1.0, "c": 1.0}, {"a": 2.0, "b": 2.0, "c": 2.0}])
        );
    }
    assert_eq!(
        rows(&graph, "MATCH (a:A), (b:B) WHERE a.key = b.key WITH a.key AS key, b MATCH (c:C) WHERE c.key = key RETURN key, b.key AS b, c.key AS c SKIP 1 LIMIT 2"),
        json!([{"key": 1.0, "b": 1.0, "c": 1.0}, {"key": 2.0, "b": 2.0, "c": 2.0}])
    );
}

#[test]
fn blocking_steps_and_writes_consume_their_full_input() {
    let graph = fixture();
    assert_eq!(
        rows(
            &graph,
            "MATCH (a:A), (b:B) WHERE a.key = b.key RETURN a.key AS key ORDER BY key DESC LIMIT 2"
        ),
        json!([{"key": 3.0}, {"key": 2.0}])
    );
    assert_eq!(
        rows(
            &graph,
            "MATCH (a:A), (b:B) WHERE a.key = b.key RETURN COUNT(a) AS count LIMIT 1"
        ),
        json!([{"count": 4.0}])
    );
    assert_eq!(
        rows(
            &graph,
            "MATCH (a:A), (b:B) RETURN DISTINCT a.key AS key LIMIT 2"
        ),
        json!([{"key": 0.0}, {"key": 1.0}])
    );
    graph
        .execute("MATCH (a:A), (b:B) WHERE a.key = b.key SET a.seen = true RETURN a.key LIMIT 1")
        .unwrap();
    assert_eq!(
        rows(
            &graph,
            "MATCH (a:A) WHERE a.seen = true RETURN COUNT(a) AS count"
        ),
        json!([{"count": 4.0}])
    );
}

#[test]
fn call_preserves_outer_bindings_and_all_returned_rows() {
    let graph = fixture();
    assert_eq!(rows(&graph, "MATCH (a:A {key: 1}) CALL { WITH a MATCH (b:B), (c:C) WHERE b.key = c.key RETURN b.key AS key LIMIT 3 } RETURN a.key AS a, key"), json!([{"a": 1.0, "key": 0.0}, {"a": 1.0, "key": 1.0}, {"a": 1.0, "key": 2.0}]));
}

#[test]
fn stream_emits_before_completing_the_match_and_stops_when_closed() {
    let graph = Arc::new(fixture());
    let calls = count_candidates(&graph);
    let worker_graph = graph.clone();
    let (sender, mut receiver) = tokio::sync::mpsc::channel(1);
    let worker = std::thread::spawn(move || {
        worker_graph.execute_stream(
            "MATCH (a:A), (b:B) WHERE seen(a.key, b.key) = true RETURN a.key AS a, b.key AS b",
            Some(sender),
        )
    });
    assert_eq!(receiver.blocking_recv(), Some(json!({"a": 0.0, "b": 0.0})));
    // One delivered row, one queued row and one blocked producer at most.
    assert!(calls.load(Ordering::SeqCst) <= 3);
    drop(receiver);
    assert_eq!(worker.join().unwrap().unwrap(), "[]");
    assert!(calls.load(Ordering::SeqCst) <= 3);
}

#[test]
fn cancellation_propagates_while_producing_rows() {
    let graph = fixture();
    let cancel = graph.cancel_flag.read().clone();
    graph.functions.write().insert(
        "cancel".to_string(),
        Arc::new(move |_| {
            cancel.store(true, Ordering::Relaxed);
            Ok(GraphElement::Boolean(true))
        }),
    );
    assert_eq!(
        graph.execute("MATCH (a:A), (b:B) WHERE cancel() = true RETURN a, b"),
        Err("Query cancelled".to_string())
    );
}

#[test]
fn paths_optionals_unwind_and_cursor_keep_their_results() {
    let graph = fixture();
    graph
        .execute("MATCH (a:A), (b:B) WHERE a.key = b.key CREATE (a)-[:LINK]->(b)")
        .unwrap();
    assert_eq!(rows(&graph, "MATCH (a:A), p = (x:A)-[:LINK]->(b:B) WHERE a.key = x.key RETURN a.key AS a, b.key AS b, p LIMIT 2").as_array().unwrap().len(), 2);
    assert_eq!(rows(&graph, "MATCH (b:B) OPTIONAL MATCH (a:A)-[:LINK]->(b) WHERE a.key > 1 RETURN b.key AS b, a.key AS a SKIP 1 LIMIT 3"), json!([{"b": 1.0, "a": null}, {"b": 2.0, "a": 2.0}, {"b": 3.0, "a": 3.0}]));
    assert_eq!(rows(&graph, "UNWIND [1, 2] AS x MATCH (a:A), (b:B) WHERE a.key = x AND b.key = x RETURN x, a.key AS a, b.key AS b LIMIT 2"), json!([{"x": 1.0, "a": 1.0, "b": 1.0}, {"x": 2.0, "a": 2.0, "b": 2.0}]));
    let query = "MATCH (a:A), (b:B) WHERE a.key = b.key RETURN a.key AS a, b.key AS b LIMIT 3";
    let cursor = graph.execute_cursor(query).unwrap();
    let mut fetched: Vec<Value> =
        serde_json::from_str(&graph.fetch_cursor(&cursor, 2).unwrap()).unwrap();
    fetched.extend(
        serde_json::from_str::<Vec<Value>>(&graph.fetch_cursor(&cursor, 2).unwrap()).unwrap(),
    );
    assert_eq!(Value::Array(fetched), rows(&graph, query));
}

#[test]
fn optional_star_includes_nulls_and_zero_hop_paths_need_no_relationships() {
    let graph = fixture();
    let result = rows(
        &graph,
        "MATCH (a:A {key: 0}) OPTIONAL MATCH p = (a)-[r:MISSING]->(b:B) RETURN *",
    );
    assert!(result[0]["a"].is_object());
    for key in ["b", "r", "p"] {
        assert_eq!(result[0].get(key), Some(&Value::Null));
    }
    assert_eq!(
        rows(
            &graph,
            "MATCH (a:A {key: 0})-[r:MISSING*0..0]->(b:A) RETURN a.key AS a, b.key AS b, r"
        ),
        json!([{"a": 0.0, "b": 0.0, "r": []}])
    );
}
