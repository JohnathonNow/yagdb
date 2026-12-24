use serde_json::{json, Value};
use yagdb::graph::Graph;

fn rows(graph: &Graph, query: &str) -> Value {
    serde_json::from_str(&graph.execute(query).unwrap()).unwrap()
}

#[test]
fn a_relationship_cannot_be_reused_but_nodes_and_parallel_relationships_can() {
    let graph = Graph::new();
    graph.execute("CREATE (a:A)-[:LINK]->(b:B)").unwrap();
    assert_eq!(rows(&graph, "MATCH (a:A)--(b:B)--(a) RETURN a"), json!([]));
    assert_eq!(
        rows(&graph, "MATCH (a:A)-[r:LINK]-(b:B)-[r]-(a) RETURN a"),
        json!([])
    );
    assert_eq!(
        rows(&graph, "MATCH (a:A)-[:LINK*1]-(b:B)-[:LINK]-(a) RETURN a"),
        json!([])
    );
    graph
        .execute("MATCH (a:A), (b:B) CREATE (a)-[:LINK]->(b)")
        .unwrap();
    assert_eq!(
        rows(&graph, "MATCH (a:A)--(b:B)--(a) RETURN COUNT(a) AS count"),
        json!([{"count": 2.0}])
    );
    let path = rows(
        &graph,
        "MATCH p=(a:A)--(b:B)--(a) RETURN nodes(p) AS nodes LIMIT 1",
    );
    assert_eq!(path[0]["nodes"].as_array().unwrap().len(), 3);
    assert_eq!(path[0]["nodes"][0], path[0]["nodes"][2]);
}

#[test]
fn uniqueness_spans_comma_patterns_and_resets_at_each_match() {
    let graph = Graph::new();
    graph.execute("CREATE (a:A)-[:LINK]->(b:B)").unwrap();
    assert_eq!(
        rows(
            &graph,
            "MATCH (a:A)-[r:LINK]->(b:B), (a)-[s:LINK]->(b) RETURN a"
        ),
        json!([])
    );
    assert_eq!(
        rows(
            &graph,
            "MATCH (a:A)-[r:LINK]->(b:B) MATCH (a)-[r:LINK]->(b) RETURN COUNT(a) AS count"
        ),
        json!([{"count": 1.0}])
    );
    assert_eq!(
        rows(
            &graph,
            "MATCH (a:A) OPTIONAL MATCH (a)--(b:B)--(a) RETURN b"
        ),
        json!([{"b": null}])
    );
    assert_eq!(
        rows(
            &graph,
            "MATCH (a:A)-[:LINK*0..0]-(x:A)-[:LINK]->(b:B) RETURN COUNT(b) AS count"
        ),
        json!([{"count": 1.0}])
    );
    assert_eq!(
        rows(
            &graph,
            "MATCH (a:A)-[r:LINK*0..0]-(x:A)-[r:LINK*0..0]-(a) RETURN COUNT(a) AS count"
        ),
        json!([{"count": 1.0}])
    );
}

#[test]
fn variable_segments_do_not_overlap_and_reverse_plans_keep_the_same_rules() {
    let graph = Graph::new();
    graph
        .execute("CREATE (a:A)-[:LINK]->(b:B)-[:LINK]->(c:C)")
        .unwrap();
    assert_eq!(
        rows(
            &graph,
            "MATCH (a:A)-[:LINK*2]-(c:C)-[:LINK*1]-(b:B) RETURN a"
        ),
        json!([])
    );
    graph.execute("CREATE (:A), (:A)").unwrap();
    assert_eq!(
        rows(&graph, "MATCH (a:A)--(b:B)--(c:C)--(b) RETURN a"),
        json!([])
    );
    let result = rows(&graph, "MATCH (a:A)-[r:LINK*1]-(b:B) RETURN r");
    assert_eq!(result[0]["r"].as_array().unwrap().len(), 1);
    assert_eq!(
        rows(
            &graph,
            "MATCH p=shortestPath((a:A)-[:LINK*3]-(b:B)) RETURN p"
        ),
        json!([])
    );
}

#[test]
fn rejected_backtracking_paths_do_not_consume_a_return_limit() {
    let graph = Graph::new();
    graph
        .execute("CREATE (a:A)-[:LINK]->(b:B)-[:LINK]->(c:C {name: 'c'})")
        .unwrap();
    // The a-b-a candidate comes first in adjacency order but is invalid.
    let result = rows(
        &graph,
        "MATCH (a:A)--(b:B)--(c) RETURN c.name AS name LIMIT 1",
    );
    assert_eq!(result, json!([{"name": "c"}]));
}
