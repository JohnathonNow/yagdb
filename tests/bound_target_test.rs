use serde_json::{json, Value};
use yagdb::graph::Graph;

fn fixture() -> Graph {
    let graph = Graph::new();
    graph.execute("CREATE (a:Org {key: 'a'})-[:LINK {ok: true}]->(i:Identifier {value: 1}), (a)-[:LINK {ok: false}]->(i), (a)-[:OTHER {ok: true}]->(i), (b:Org {key: 'b'})-[:LINK {ok: true}]->(i), (c:Other {key: 'c'})-[:LINK {ok: true}]->(i), (i)-[:LINK {ok: true}]->(a), (j:Identifier {value: 2})").unwrap();
    graph
}

fn rows(graph: &Graph, query: &str) -> Vec<Value> {
    serde_json::from_str(&graph.execute(query).unwrap()).unwrap()
}

#[test]
fn incoming_expansion_preserves_constraints_and_path_bindings() {
    let graph = fixture();
    let result = rows(&graph, "MATCH (i:Identifier {value: 1}) MATCH p = (e:Org)-[r:LINK {ok: true}]->(i:Identifier {value: 1}) RETURN e.key AS key, p ORDER BY key");
    assert_eq!(result.len(), 2);
    assert_eq!(result[0]["key"], "a");
    assert_eq!(result[1]["key"], "b");
    for row in result {
        let path = row["p"].as_array().unwrap();
        assert_eq!(path.len(), 3);
        assert_eq!(path[0]["properties"]["key"], row["key"]);
        assert_eq!(path[1]["properties"]["ok"], true);
        assert_eq!(path[2]["properties"]["value"], 1.0);
    }

    // Check both source lookup types, including an index selected from WHERE.
    for create_index in [
        "CREATE HASH INDEX ON :Org(key)",
        "CREATE BTREE INDEX ON :Org(key)",
    ] {
        graph.execute("DROP INDEX ON :Org(key)").unwrap();
        graph.execute(create_index).unwrap();
        assert_eq!(rows(&graph, "MATCH (i:Identifier {value: 1}) MATCH (e:Org)-[:LINK]->(i) WHERE e.key = 'b' RETURN e.key AS key"), vec![json!({"key": "b"})]);
        assert_eq!(rows(&graph, "MATCH (i:Identifier {value: 1}) MATCH (e:Org {key: 'a'})-[:LINK {ok: true}]->(i) RETURN e.key AS key"), vec![json!({"key": "a"})]);
    }

    for pattern in [
        "(e:Missing)-[:LINK]->(i)",
        "(e:Org)-[:MISSING]->(i)",
        "(e:Org)-[:LINK]->(i:Missing)",
        "(e:Org)-[:LINK]->(i:Identifier {value: 2})",
    ] {
        assert!(rows(
            &graph,
            &format!("MATCH (i:Identifier {{value: 1}}) MATCH {pattern} RETURN e")
        )
        .is_empty());
    }
}

#[test]
fn incoming_expansion_preserves_bound_nodes_edges_and_duplicate_rows() {
    let graph = fixture();
    let result = rows(&graph, "MATCH (i:Identifier {value: 1}) MATCH (e:Org)-[r:LINK]->(i) MATCH (x:Org)-[r:LINK]->(i) RETURN e.key AS original, x.key AS repeated ORDER BY original");
    assert_eq!(
        result,
        vec![
            json!({"original": "a", "repeated": "a"}),
            json!({"original": "a", "repeated": "a"}),
            json!({"original": "b", "repeated": "b"})
        ]
    );

    assert_eq!(rows(&graph, "MATCH (e:Org {key: 'b'}), (i:Identifier {value: 1}) MATCH (e:Org)-[:LINK]->(i) RETURN e.key AS key"), vec![json!({"key": "b"})]);
    assert!(rows(&graph, "MATCH (e:Org {key: 'b'}), (i:Identifier {value: 1}) MATCH (e:Org {key: 'a'})-[:LINK]->(i) RETURN e").is_empty());
}

#[test]
fn incoming_expansion_handles_optional_matches_and_self_loops() {
    let graph = fixture();
    let result = rows(&graph, "MATCH (i:Identifier) OPTIONAL MATCH (e:Org)-[:LINK]->(i) RETURN i.value AS value, e.key AS key ORDER BY value, key");
    assert_eq!(
        result,
        vec![
            json!({"value": 1.0, "key": "a"}),
            json!({"value": 1.0, "key": "a"}),
            json!({"value": 1.0, "key": "b"}),
            json!({"value": 2.0, "key": null})
        ]
    );

    graph.execute("CREATE (n:Loop)-[:LOOP]->(n)").unwrap();
    assert_eq!(
        rows(&graph, "MATCH (n:Loop) MATCH (n)-[r:LOOP]->(n) RETURN r").len(),
        1
    );
}

#[test]
fn return_limit_stops_expansion_after_skip() {
    let graph = fixture();
    let profile: Value = serde_json::from_str(&graph.execute("PROFILE MATCH (i:Identifier) MATCH (e:Org)-[:LINK]->(i) RETURN e.key AS key SKIP 1 LIMIT 1").unwrap()).unwrap();
    assert_eq!(profile["results"], json!([{"key": "a"}]));
    assert!(profile["profile"]
        .as_str()
        .unwrap()
        .contains("PathExpand (2 rows, bound target)"));
    assert_eq!(rows(&graph, "MATCH (i:Identifier) MATCH (e:Org)-[:LINK]->(i) SKIP 1 LIMIT 2 RETURN e.key AS key SKIP 1 LIMIT 1"), vec![json!({"key": "b"})]);
    assert!(rows(
        &graph,
        "MATCH (i:Identifier) MATCH (e:Org)-[:LINK]->(i) RETURN e LIMIT 0"
    )
    .is_empty());
}

#[test]
fn return_limit_preserves_sorting_distinct_aggregation_filters_and_writes() {
    let graph = fixture();
    assert_eq!(rows(&graph, "MATCH (i:Identifier) MATCH (e:Org)-[:LINK]->(i) RETURN e.key AS key ORDER BY key DESC LIMIT 1"), vec![json!({"key": "b"})]);
    assert_eq!(
        rows(
            &graph,
            "MATCH (i:Identifier) MATCH (e:Org)-[:LINK]->(i) RETURN DISTINCT e.key AS key LIMIT 2"
        ),
        vec![json!({"key": "a"}), json!({"key": "b"})]
    );
    assert_eq!(
        rows(
            &graph,
            "MATCH (i:Identifier) MATCH (e:Org)-[:LINK]->(i) RETURN COUNT(e) AS count LIMIT 1"
        ),
        vec![json!({"count": 3.0})]
    );
    assert_eq!(rows(&graph, "MATCH (i:Identifier) MATCH (e:Org)-[:LINK]->(i) WHERE e.key = 'b' RETURN e.key AS key LIMIT 1"), vec![json!({"key": "b"})]);
    graph.execute("MATCH (i:Identifier) MATCH (e:Org)-[:LINK]->(i) SET e.seen = true RETURN e.key LIMIT 1").unwrap();
    assert_eq!(
        rows(
            &graph,
            "MATCH (e:Org) WHERE e.seen = true RETURN COUNT(e) AS count"
        ),
        vec![json!({"count": 2.0})]
    );
}
