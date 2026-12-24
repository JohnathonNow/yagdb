use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use yagdb::graph::{Graph, GraphElement};
use yagdb::property::PropertyValue;

fn rows(graph: &Graph, query: &str) -> Value {
    serde_json::from_str(&graph.execute(query).unwrap()).unwrap()
}

fn fixture() -> Graph {
    let graph = Graph::new();
    let start = graph.get_or_add_label("Start");
    let middle = graph.get_or_add_label("Middle");
    let location = graph.get_or_add_label("Location");
    let end = graph.get_or_add_label("End");
    let link = graph.get_or_add_label("LINK");
    let start = graph.add_node(start, HashMap::new(), 0);
    for key in 0..4 {
        let middle = graph.add_node(
            middle,
            HashMap::from([("key".into(), PropertyValue::Number(key as f64))]),
            0,
        );
        graph.add_edge(start, middle, vec![link], HashMap::new(), 0);
        for _ in 0..4 {
            let location = graph.add_node(location, HashMap::new(), 0);
            graph.add_edge(middle, location, vec![link], HashMap::new(), 0);
            for _ in 0..4 {
                let end = graph.add_node(end, HashMap::new(), 0);
                graph.add_edge(location, end, vec![link], HashMap::new(), 0);
            }
        }
    }
    graph
        .execute("MATCH (n:Middle) WHERE n.key < 2 SET n:Ignore")
        .unwrap();
    graph
        .execute("MATCH (n:Middle {key: 2}) SET n:POBox")
        .unwrap();
    graph
}

fn expansion_rows(result: &Value) -> Vec<usize> {
    result["profile"]
        .as_str()
        .unwrap()
        .lines()
        .filter_map(|line| {
            line.trim()
                .strip_prefix("PathExpand (")
                .map(|line| line.split_whitespace().next().unwrap().parse().unwrap())
        })
        .collect()
}

const MATCH: &str = "MATCH p=(s:Start)--(:Middle)--(:Location)--(e:End)";
const EXCLUSIONS: &str = "TRUE AND NONE(n IN nodes(p) WHERE TRUE AND n:Ignore) AND NONE(n IN nodes(p) WHERE TRUE AND n:POBox)";

#[test]
fn exclusions_prune_anonymous_nodes_before_fanout_and_follow_label_changes() {
    let graph = fixture();
    let query = format!("{} WHERE {} RETURN COUNT(*) AS count", MATCH, EXCLUSIONS);
    // Double negation keeps the original NONE as a residual, independently
    // checking both output equivalence and the amount of traversal performed.
    let reference = query.replace("NONE(", "NOT NOT NONE(");
    let before = rows(&graph, &format!("PROFILE {}", reference));
    let after = rows(&graph, &format!("PROFILE {}", query));
    assert_eq!(before["results"], json!([{"count": 16.0}]));
    assert_eq!(after["results"], before["results"]);
    assert_eq!(expansion_rows(&before), vec![4, 16, 64]);
    assert_eq!(expansion_rows(&after), vec![4, 4, 16]);
    assert!(!graph
        .execute(&format!("EXPLAIN {}", query))
        .unwrap()
        .contains("None {"));

    graph.execute("MATCH (n:Start) SET n:Ignore").unwrap();
    let profile = rows(&graph, &format!("PROFILE {}", query));
    assert_eq!(profile["results"], json!([{"count": 0.0}]));
    assert_eq!(expansion_rows(&profile), vec![0, 0, 0]);
    graph.execute("MATCH (n:Start) REMOVE n:Ignore").unwrap();
    graph.execute("MATCH (n:Middle) REMOVE n:POBox").unwrap();
    assert_eq!(rows(&graph, &query), json!([{"count": 32.0}]));
    graph.execute("MATCH (n:End) SET n:Ignore").unwrap();
    assert_eq!(rows(&graph, &query), json!([{"count": 0.0}]));
    graph.execute("MATCH (n:End) REMOVE n:Ignore").unwrap();
    assert_eq!(rows(&graph, &query), json!([{"count": 32.0}]));
}

#[test]
fn correlated_guards_prune_only_when_implied_by_the_outer_conjunction() {
    let graph = fixture();
    for predicate in [
        "s <> e AND NONE(n IN nodes(p) WHERE s <> e AND TRUE AND n:Ignore) AND NONE(n IN nodes(p) WHERE s <> e AND n:POBox)",
        "NONE(n IN nodes(p) WHERE n:Ignore OR n:POBox)",
        "NONE(n IN nodes(p) WHERE NOT (NOT n:Ignore AND NOT n:POBox))",
    ] {
        let query = format!("{} WHERE {} RETURN COUNT(*) AS count", MATCH, predicate);
        let result = rows(&graph, &format!("PROFILE {}", query));
        assert_eq!(result["results"], json!([{"count": 16.0}]));
        assert_eq!(expansion_rows(&result), vec![4, 4, 16]);
        assert_eq!(
            rows(&graph, &query),
            rows(&graph, &query.replace("NONE(", "NOT NOT NONE("))
        );
    }
    // The correlation need not be available at the first hop: both bindings
    // will be checked by the outer WHERE before the row can survive.
    graph.execute("MATCH (s:Start) SET s.key = 9").unwrap();
    let query = "MATCH p=(s:Start)--(other:Middle)--(:Location)--(e:End) WHERE other.key <> s.key AND NONE(n IN nodes(p) WHERE other.key <> s.key AND TRUE AND n:Ignore) AND NONE(n IN nodes(p) WHERE other.key <> s.key AND n:POBox) RETURN COUNT(*) AS count";
    let result = rows(&graph, &format!("PROFILE {}", query));
    assert_eq!(result["results"], json!([{"count": 16.0}]));
    assert_eq!(expansion_rows(&result), vec![4, 4, 16]);

    for (guard, unguarded, guarded) in [
        (GraphElement::Boolean(true), 16.0, 16.0),
        (GraphElement::Boolean(false), 64.0, 0.0),
        (GraphElement::Null, 16.0, 0.0),
    ] {
        for (outer, expected) in [("", unguarded), ("allowed AND ", guarded)] {
            let query = format!("WITH $guard AS allowed {} WHERE {}NONE(n IN nodes(p) WHERE allowed AND n:Ignore) AND NONE(n IN nodes(p) WHERE allowed AND n:POBox) RETURN COUNT(*) AS count", MATCH, outer);
            for query in [query.clone(), query.replace("NONE(", "NOT NOT NONE(")] {
                let output = graph
                    .execute_with_params(&query, HashMap::from([("guard".into(), guard.clone())]))
                    .unwrap();
                assert_eq!(
                    serde_json::from_str::<Value>(&output).unwrap(),
                    json!([{"count": expected}]),
                    "{} with {:?}",
                    query,
                    guard
                );
            }
        }
    }
}

#[test]
fn residuals_preserve_shadowing_nulls_functions_and_hidden_intermediate_nodes() {
    let graph = fixture();
    for (prefix, pattern, predicate, expected) in [
        (
            "WITH TRUE AS n ",
            MATCH,
            "n AND NONE(n IN nodes(p) WHERE n AND n:Ignore)",
            32.0,
        ),
        (
            "",
            MATCH,
            "NONE(n IN nodes(p) WHERE n.missing = 1 AND n:Ignore)",
            32.0,
        ),
        (
            "",
            "MATCH p=(:Start)-[:LINK*3]->(:End)",
            "NONE(n IN nodes(p) WHERE n:Ignore OR n:POBox)",
            16.0,
        ),
        (
            "",
            "MATCH p=(:Start)--(:Middle)--(:Location)--(:End) MATCH (:Start)",
            "NONE(n IN nodes(p) WHERE n:Ignore OR n:POBox)",
            16.0,
        ),
    ] {
        let query = format!(
            "{}{} WHERE {} RETURN COUNT(*) AS count",
            prefix, pattern, predicate
        );
        assert!(
            graph
                .execute(&format!("EXPLAIN {}", query))
                .unwrap()
                .contains("None {"),
            "{}",
            query
        );
        assert_eq!(
            rows(&graph, &query),
            json!([{"count": expected}]),
            "{}",
            query
        );
    }

    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    graph.functions.write().insert(
        "seen".into(),
        Arc::new(move |_| {
            counter.fetch_add(1, Ordering::SeqCst);
            Ok(GraphElement::Boolean(true))
        }),
    );
    let query = format!(
        "{} WHERE NONE(n IN nodes(p) WHERE seen(n)) RETURN COUNT(*) AS count",
        MATCH
    );
    assert_eq!(rows(&graph, &query), json!([{"count": 0.0}]));
    assert_eq!(calls.load(Ordering::SeqCst), 64);

    // Rejecting the shortest path must not cause a longer clean path to win.
    let graph = Graph::new();
    graph.execute("CREATE (s:S)-[:LINK]->(bad:Bad)-[:LINK]->(e:E), (s)-[:LINK]->(:Good)-[:LINK]->(:Good)-[:LINK]->(e)").unwrap();
    graph.execute("MATCH (bad:Bad) SET bad:Ignore").unwrap();
    let query = "MATCH p=shortestPath((s:S)-[:LINK*]->(e:E)) WHERE NONE(n IN nodes(p) WHERE n:Ignore) RETURN p";
    assert!(graph
        .execute(&format!("EXPLAIN {}", query))
        .unwrap()
        .contains("None {"));
    assert_eq!(rows(&graph, query), json!([]));
}

#[test]
fn reversed_paths_optional_rows_and_exported_path_values_keep_their_semantics() {
    let graph = fixture();
    let forward = format!(
        "{} WHERE {} RETURN p, nodes(p) AS nodes LIMIT 1",
        MATCH, EXCLUSIONS
    );
    let reverse = format!("MATCH p=(e:End)<-[:LINK]-(:Location)<-[:LINK]-(:Middle)<-[:LINK]-(s:Start) WHERE {} RETURN p, nodes(p) AS nodes LIMIT 1", EXCLUSIONS);
    assert!(graph
        .execute(&format!("EXPLAIN {}", reverse))
        .unwrap()
        .contains("ReverseExpand"));
    let a = rows(&graph, &forward);
    let b = rows(&graph, &reverse);
    assert_eq!(a[0]["p"].as_array().unwrap().len(), 7);
    let mut reversed_nodes = b[0]["nodes"].as_array().unwrap().clone();
    reversed_nodes.reverse();
    assert_eq!(a[0]["nodes"], json!(reversed_nodes));
    let star = rows(
        &graph,
        &format!("{} WHERE {} RETURN * LIMIT 1", MATCH, EXCLUSIONS),
    );
    assert_eq!(star[0]["p"], a[0]["p"]);

    let query = format!(
        "{} WHERE {} RETURN s AS node LIMIT 1 UNION {} WHERE {} RETURN s AS node LIMIT 1",
        MATCH, EXCLUSIONS, MATCH, EXCLUSIONS
    );
    assert_eq!(rows(&graph, &query).as_array().unwrap().len(), 1);
    let cursor = graph.execute_cursor(&forward).unwrap();
    let batch: Value = serde_json::from_str(&graph.fetch_cursor(&cursor, 1).unwrap()).unwrap();
    assert_eq!(batch, a);

    graph.execute("MATCH (n:Middle) SET n:Ignore").unwrap();
    let optional = "MATCH (s:Start) OPTIONAL MATCH p=(s)--(:Middle)--(:Location)--(e:End) WHERE NONE(n IN nodes(p) WHERE n:Ignore) RETURN e, nodes(p) AS nodes";
    assert_eq!(rows(&graph, optional), json!([{"e": null, "nodes": null}]));
}

#[test]
fn single_nodes_cycles_and_label_conjunctions_preserve_path_membership() {
    let graph = fixture();
    let query = format!(
        "{} WHERE NONE(n IN nodes(p) WHERE n:Ignore AND n:POBox) RETURN COUNT(*) AS count",
        MATCH
    );
    assert_eq!(rows(&graph, &query), json!([{"count": 64.0}]));
    graph
        .execute("MATCH (n:Middle {key: 0}) SET n:POBox")
        .unwrap();
    assert_eq!(rows(&graph, &query), json!([{"count": 48.0}]));
    assert_eq!(
        rows(&graph, &query),
        rows(&graph, &query.replace("NONE(", "NOT NOT NONE("))
    );

    let graph = Graph::new();
    graph
        .execute("CREATE (a:A)-[:LINK]->(b:B)-[:LINK]->(a), (a)-[:LINK]->(a)")
        .unwrap();
    let cycle = "MATCH p=(a:A)--(:B)--(a) WHERE NONE(n IN nodes(p) WHERE n:Ignore) RETURN nodes(p) AS nodes";
    let paths = rows(&graph, cycle);
    assert_eq!(paths.as_array().unwrap().len(), 2);
    assert_eq!(paths[0]["nodes"][0], paths[0]["nodes"][2]);
    for query in [
        "MATCH p=(a:A) WHERE NONE(n IN nodes(p) WHERE n:Ignore) RETURN COUNT(*) AS count",
        "MATCH p=(a:A)--(a) WHERE NONE(n IN nodes(p) WHERE n:Ignore) RETURN COUNT(*) AS count",
    ] {
        assert_eq!(rows(&graph, query), json!([{"count": 1.0}]));
    }
    // Ignore did not exist when the previous plans were compiled.
    graph.execute("MATCH (b:B) SET b:Ignore").unwrap();
    assert_eq!(rows(&graph, cycle), json!([]));
}
