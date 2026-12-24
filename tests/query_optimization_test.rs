use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::Ordering;
use yagdb::graph::{Graph, GraphElement};
use yagdb::property::PropertyValue;

fn rows(graph: &Graph, query: &str) -> Value {
    serde_json::from_str(&graph.execute(query).unwrap()).unwrap()
}
fn param_rows(graph: &Graph, query: &str, values: &[(&str, GraphElement)]) -> Value {
    serde_json::from_str(
        &graph
            .execute_with_params(
                query,
                values
                    .iter()
                    .map(|(key, value)| (key.to_string(), value.clone()))
                    .collect(),
            )
            .unwrap(),
    )
    .unwrap()
}
fn add(graph: &Graph, label: &str, properties: &[(&str, PropertyValue)]) -> usize {
    graph.add_node(
        graph.get_or_add_label(label),
        properties
            .iter()
            .map(|(key, value)| (key.to_string(), value.clone()))
            .collect(),
        0,
    )
}

#[test]
fn membership_and_plan_caches_follow_mutations() {
    let graph = Graph::new();
    for key in 0..10 {
        add(
            &graph,
            if key < 3 { "A" } else { "B" },
            &[("key", PropertyValue::Number(key as f64))],
        );
    }
    let query = "MATCH (n:A) RETURN COUNT(n) AS count";
    assert_eq!(rows(&graph, query), json!([{"count": 3.0}]));
    let hits = graph.metrics.plan_cache_hits.load(Ordering::Relaxed);
    assert_eq!(rows(&graph, query), json!([{"count": 3.0}]));
    assert_eq!(
        graph.metrics.plan_cache_hits.load(Ordering::Relaxed),
        hits + 1
    );
    graph.execute("MATCH (n:B {key: 3}) SET n:A").unwrap();
    assert_eq!(rows(&graph, query), json!([{"count": 4.0}]));
    graph.execute("MATCH (n:B {key: 3}) REMOVE n:A").unwrap();
    assert_eq!(rows(&graph, query), json!([{"count": 3.0}]));
    graph.execute("MATCH (n:A {key: 0}) DELETE n").unwrap();
    assert_eq!(rows(&graph, query), json!([{"count": 2.0}]));
    add(&graph, "A", &[("key", PropertyValue::Number(20.0))]);
    assert_eq!(rows(&graph, query), json!([{"count": 3.0}]));
    graph.clear();
    assert_eq!(rows(&graph, query), json!([{"count": 0.0}]));
}

#[test]
fn parameterized_seeks_and_cached_plans_follow_index_changes() {
    let graph = Graph::new();
    for key in 0..10 {
        add(&graph, "A", &[("key", PropertyValue::Number(key as f64))]);
    }
    let query = "MATCH (n:A) WHERE n.key = $key RETURN n.key AS key";
    for create in [
        "CREATE HASH INDEX ON :A(key)",
        "CREATE BTREE INDEX ON :A(key)",
    ] {
        graph.execute(create).unwrap();
        let compiled = graph.metrics.plan_compilations.load(Ordering::Relaxed);
        assert_eq!(
            param_rows(&graph, query, &[("key", GraphElement::Number(2.0))]),
            json!([{"key": 2.0}])
        );
        assert_eq!(
            param_rows(&graph, query, &[("key", GraphElement::Number(7.0))]),
            json!([{"key": 7.0}])
        );
        assert_eq!(
            graph.metrics.plan_compilations.load(Ordering::Relaxed),
            compiled + 1
        );
        assert!(graph
            .execute(&format!("EXPLAIN {}", query))
            .unwrap()
            .contains("NodeIndexSeek"));
        graph
            .execute("MATCH (n:A {key: 2}) SET n.key = 12")
            .unwrap();
        assert_eq!(
            param_rows(&graph, query, &[("key", GraphElement::Number(12.0))]),
            json!([{"key": 12.0}])
        );
        graph.execute("DROP INDEX ON :A(key)").unwrap();
        assert_eq!(
            param_rows(&graph, query, &[("key", GraphElement::Number(7.0))]),
            json!([{"key": 7.0}])
        );
        assert!(!graph
            .execute(&format!("EXPLAIN {}", query))
            .unwrap()
            .contains("NodeIndexSeek"));
        graph
            .execute("MATCH (n:A {key: 12}) SET n.key = 2")
            .unwrap();
    }
}

#[test]
fn equality_and_range_indexes_preserve_numeric_string_comparisons() {
    let graph = Graph::new();
    for value in [
        PropertyValue::Number(1.0),
        PropertyValue::Number(2.0),
        PropertyValue::Number(3.0),
        PropertyValue::String("01".into()),
        PropertyValue::String("2".into()),
        PropertyValue::String("10".into()),
        PropertyValue::String("foo".into()),
    ] {
        add(&graph, "A", &[("key", value)]);
    }
    let predicates = [
        ("n.key = 1", 2.0),
        ("n.key = '01'", 2.0),
        ("n.key > 1 AND n.key < 3", 2.0),
        ("n.key > '2' AND n.key < '10'", 1.0),
        ("n.key >= '01' AND n.key <= 2", 4.0),
        ("2 > n.key AND n.key >= 1", 2.0),
        ("n.key > 9 AND n.key < 1", 0.0),
    ];
    for (predicate, count) in predicates {
        let query = format!("MATCH (n:A) WHERE {} RETURN COUNT(n) AS count", predicate);
        let reference = rows(&graph, &query);
        assert_eq!(reference, json!([{"count": count}]), "{}", predicate);
        graph.execute("CREATE BTREE INDEX ON :A(key)").unwrap();
        assert_eq!(rows(&graph, &query), reference, "{}", predicate);
        graph.execute("DROP INDEX ON :A(key)").unwrap();
    }
}

#[test]
fn composite_indexes_survive_updates_exports_and_wal_replay() {
    let directory = std::env::temp_dir().join(format!("yagdb-composite-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&directory).unwrap();
    let snapshot = directory.join("graph.bin");
    let wal = directory.join("wal.bin");
    let query = "MATCH (n:Thing) WHERE n.type = 'x' AND n.value = $value RETURN n.value AS value";
    {
        let graph = Graph::load_or_create(snapshot.to_str().unwrap(), wal.to_str().unwrap());
        graph
            .execute("CREATE (a:Thing {type: 'x', value: 1}), (b:Thing {type: 'x', value: 2})")
            .unwrap();
        graph
            .execute("CREATE HASH INDEX ON :Thing(type, value)")
            .unwrap();
        assert!(graph
            .execute(&format!("EXPLAIN {}", query))
            .unwrap()
            .contains("type,value"));
        assert_eq!(
            param_rows(&graph, query, &[("value", GraphElement::Number(1.0))]),
            json!([{"value": 1.0}])
        );
        graph
            .execute("MATCH (n:Thing {value: 1}) SET n.value = 3")
            .unwrap();
        assert_eq!(
            param_rows(&graph, query, &[("value", GraphElement::Number(1.0))]),
            json!([])
        );
        assert_eq!(
            param_rows(&graph, query, &[("value", GraphElement::Number(3.0))]),
            json!([{"value": 3.0}])
        );
        graph
            .execute("CREATE (c:Thing {type: 'x', value: 4})")
            .unwrap();
        graph
            .execute("MATCH (n:Thing {value: 2}) REMOVE n.value")
            .unwrap();
        assert_eq!(
            param_rows(&graph, query, &[("value", GraphElement::Number(2.0))]),
            json!([])
        );
        let export = graph.export_csv().unwrap();
        let mut imported = Graph::new();
        imported
            .import_csv(&export.0, &export.1, &export.2, &export.3)
            .unwrap();
        assert_eq!(
            param_rows(&imported, query, &[("value", GraphElement::Number(4.0))]),
            json!([{"value": 4.0}])
        );
    }
    {
        let graph = Graph::load_or_create(snapshot.to_str().unwrap(), wal.to_str().unwrap());
        assert_eq!(
            param_rows(&graph, query, &[("value", GraphElement::Number(3.0))]),
            json!([{"value": 3.0}])
        );
        assert_eq!(
            param_rows(&graph, query, &[("value", GraphElement::Number(4.0))]),
            json!([{"value": 4.0}])
        );
        graph
            .execute("MATCH (n:Thing {value: 3}) DELETE n")
            .unwrap();
        assert_eq!(
            param_rows(&graph, query, &[("value", GraphElement::Number(3.0))]),
            json!([])
        );
        graph.execute("DROP INDEX ON :Thing(type, value)").unwrap();
        assert!(!graph
            .execute(&format!("EXPLAIN {}", query))
            .unwrap()
            .contains("NodeIndexSeek"));
    }
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn comma_joins_and_reverse_multihop_expansions_use_selective_plans() {
    let graph = Graph::new();
    let rel = graph.get_or_add_label("LINK");
    for key in 0..24 {
        let props = [("key", PropertyValue::Number(key as f64))];
        let a = add(&graph, "A", &props);
        let m = add(&graph, "M", &props);
        let b = add(&graph, "B", &props);
        graph.add_edge(a, m, vec![rel], HashMap::new(), 0);
        graph.add_edge(m, b, vec![rel], HashMap::new(), 0);
    }
    let join = "MATCH (a:A), (b:B) WHERE a.key = b.key RETURN COUNT(a) AS count";
    assert!(graph
        .execute(&format!("EXPLAIN {}", join))
        .unwrap()
        .contains("PropertyJoin"));
    assert_eq!(rows(&graph, join), json!([{"count": 24.0}]));
    graph.execute("CREATE INDEX ON :B(key)").unwrap();
    assert!(graph
        .execute(&format!("EXPLAIN {}", join))
        .unwrap()
        .contains("Apply"));
    assert_eq!(rows(&graph, join), json!([{"count": 24.0}]));
    let path = "MATCH p = (a:A)-[:LINK]->(m:M)-[:LINK]->(b:B) WHERE b.key = 7 RETURN a.key AS a, m.key AS m, b.key AS b, p";
    assert!(graph
        .execute(&format!("EXPLAIN {}", path))
        .unwrap()
        .contains("ReverseExpand"));
    let result = rows(&graph, path);
    assert_eq!(result[0]["a"], 7.0);
    assert_eq!(result[0]["m"], 7.0);
    assert_eq!(result[0]["b"], 7.0);
    assert_eq!(result[0]["p"].as_array().unwrap().len(), 5);
    assert_eq!(
        rows(
            &graph,
            "MATCH (b:B {key: 7}) MATCH (a:A)-[:LINK]->(m:M)-[:LINK]->(b) RETURN a.key AS a"
        ),
        json!([{"a": 7.0}])
    );
}

#[test]
fn streaming_aggregates_and_topk_preserve_nulls_groups_and_ties() {
    let graph = Graph::new();
    graph.execute("CREATE (a:T {key: 0}), (b:T {key: 1, rank: 2}), (c:T {key: 2, rank: 2}), (d:T {key: 3, rank: 1}), (e:T {key: 4, rank: 3})").unwrap();
    assert_eq!(rows(&graph, "MATCH (n:T) RETURN COUNT(*) AS rows, COUNT(n.rank) AS present, SUM(n.rank) AS sum, AVG(n.rank) AS avg, MIN(n.rank) AS min, MAX(n.rank) AS max"), json!([{"rows": 5.0, "present": 4.0, "sum": 8.0, "avg": 2.0, "min": 1.0, "max": 3.0}]));
    assert_eq!(rows(&graph, "MATCH (n:Missing) RETURN COUNT(*) AS rows, SUM(n.rank) AS sum, AVG(n.rank) AS avg, COLLECT(n.rank) AS values"), json!([{"rows": 0.0, "sum": 0.0, "avg": null, "values": []}]));
    assert_eq!(
        rows(
            &graph,
            "MATCH (n:T) RETURN n.rank AS rank, COUNT(n) AS count ORDER BY rank"
        ),
        json!([{"rank": null, "count": 1.0}, {"rank": 1.0, "count": 1.0}, {"rank": 2.0, "count": 2.0}, {"rank": 3.0, "count": 1.0}])
    );
    assert_eq!(
        rows(
            &graph,
            "MATCH (n:T) RETURN n.key AS key, n.rank AS rank ORDER BY rank DESC SKIP 1 LIMIT 2"
        ),
        json!([{"key": 1.0, "rank": 2.0}, {"key": 2.0, "rank": 2.0}])
    );
    assert_eq!(
        rows(
            &graph,
            "MATCH (n:T) WITH n ORDER BY n.key DESC LIMIT 3 WITH COUNT(n) AS count RETURN count"
        ),
        json!([{"count": 3.0}])
    );
    assert_eq!(
        rows(
            &graph,
            "MATCH (n:T) WITH n LIMIT 0 RETURN COUNT(n) AS count"
        ),
        json!([{"count": 0.0}])
    );
    let profile = rows(
        &graph,
        "PROFILE MATCH (n:T) RETURN n.key AS key ORDER BY key DESC LIMIT 2",
    );
    assert!(profile["profile"]
        .as_str()
        .unwrap()
        .contains("TopK (2 rows retained)"));
    assert_eq!(profile["results"], json!([{"key": 4.0}, {"key": 3.0}]));
}

#[test]
fn adjacency_cache_tracks_new_and_deleted_relationships() {
    let graph = Graph::new();
    graph
        .execute("CREATE (a:A {key: 1})-[:LINK]->(b:B {key: 1})")
        .unwrap();
    let query = "MATCH (a:A)-[:LINK]->(b:B) RETURN COUNT(b) AS count";
    assert_eq!(rows(&graph, query), json!([{"count": 1.0}]));
    graph
        .execute("MATCH (a:A), (b:B) CREATE (a)-[:LINK]->(b)")
        .unwrap();
    assert_eq!(rows(&graph, query), json!([{"count": 2.0}]));
    graph
        .execute("MATCH (a:A)-[r:LINK]->(b:B) DELETE r")
        .unwrap();
    assert_eq!(rows(&graph, query), json!([{"count": 0.0}]));
}

#[test]
fn nested_anonymous_patterns_and_aggregate_sort_expressions_keep_their_scope() {
    let graph = Graph::new();
    graph
        .execute("CREATE (:A), (:B), (:T {group: 1}), (:T {group: 1}), (:T {group: 2})")
        .unwrap();
    assert_eq!(
        rows(
            &graph,
            "MATCH (:A) WHERE EXISTS { MATCH (:B) } RETURN COUNT(*) AS count"
        ),
        json!([{"count": 1.0}])
    );
    assert_eq!(
        rows(
            &graph,
            "MATCH (n:T) RETURN n.group AS group, COUNT(n) AS count ORDER BY n.group DESC LIMIT 2"
        ),
        json!([{"group": 2.0, "count": 1.0}, {"group": 1.0, "count": 2.0}])
    );
    let profile = rows(
        &graph,
        "PROFILE MATCH (n:T) WITH n ORDER BY n.group DESC RETURN n.group AS group LIMIT 1",
    );
    assert!(profile["profile"]
        .as_str()
        .unwrap()
        .contains("TopK (1 rows retained)"));
    assert_eq!(profile["results"], json!([{"group": 2.0}]));
}

#[test]
fn nullable_bindings_are_not_rebound_and_runtime_caches_do_not_change_snapshots() {
    let graph = Graph::new();
    graph.execute("CREATE (:A), (:B)").unwrap();
    assert_eq!(
        rows(&graph, "MATCH (n:A) RETURN *, COUNT(n) AS count"),
        json!([{"count": 1.0}])
    );
    assert_eq!(
        rows(
            &graph,
            "MATCH (a:A) OPTIONAL MATCH (m:Missing) WITH m MATCH (m:B) RETURN COUNT(m) AS count"
        ),
        json!([{"count": 0.0}])
    );
    let snapshot = graph.backup().unwrap();
    let legacy =
        bincode::serialize(&(&graph.nodes, &graph.edges, &graph.labels, &graph.indices)).unwrap();
    assert_eq!(snapshot, legacy);
    graph.execute("MATCH (n:A) RETURN n").unwrap();
    graph.execute("MATCH (n:A) RETURN n").unwrap();
    assert_eq!(graph.backup().unwrap(), snapshot);
}

#[test]
fn reversed_variable_paths_keep_relationship_order_and_bound_shortest_paths_work() {
    let graph = Graph::new();
    graph.execute("CREATE (a:A {key: 0})-[:LINK {hop: 1}]->(m:M)-[:LINK {hop: 2}]->(b:B {key: 2}), (:A {key: 3})").unwrap();
    let query = "MATCH (b:B) MATCH (a:A)-[r:LINK*1..2]->(b) RETURN a.key AS key, r";
    let result = rows(&graph, query);
    assert_eq!(result.as_array().unwrap().len(), 1);
    assert_eq!(result[0]["key"], 0.0);
    assert_eq!(result[0]["r"][0]["properties"]["hop"], 1.0);
    assert_eq!(result[0]["r"][1]["properties"]["hop"], 2.0);
    assert_eq!(
        rows(
            &graph,
            "MATCH (b:B) MATCH p = shortestPath((a:A)-[:LINK*1..3]->(b)) RETURN a.key AS key"
        )
        .as_array()
        .unwrap()
        .len(),
        1
    );
}

#[test]
fn index_removal_does_not_make_running_or_cached_plans_lose_rows() {
    let graph = std::sync::Arc::new(Graph::new());
    for key in 0..32 {
        add(&graph, "A", &[("key", PropertyValue::Number(key as f64))]);
    }
    graph.execute("CREATE INDEX ON :A(key)").unwrap();
    assert_eq!(rows(&graph, "MATCH (n:A {key: 7}) DROP INDEX ON :A(key) MATCH (m:A) WHERE m.key = 7 RETURN m.key AS key"), json!([{"key": 7.0}]));
    let writer_graph = graph.clone();
    let writer = std::thread::spawn(move || {
        for _ in 0..32 {
            writer_graph.execute("CREATE INDEX ON :A(key)").unwrap();
            std::thread::yield_now();
            writer_graph.execute("DROP INDEX ON :A(key)").unwrap();
        }
    });
    for _ in 0..64 {
        assert_eq!(
            rows(&graph, "MATCH (n:A) WHERE n.key = 7 RETURN n.key AS key"),
            json!([{"key": 7.0}])
        );
    }
    writer.join().unwrap();
    assert_eq!(
        rows(&graph, "MATCH (n:A) WHERE n.key = 7 RETURN n.key AS key"),
        json!([{"key": 7.0}])
    );
}
