use serde_json::{json, Value};
use yagdb::graph::{Graph, GraphElement, ResultSet};
use yagdb::parser::{parse_query, Clause, RelDirection};
use yagdb::planner::QueryPlanner;

fn rows(graph: &Graph, query: &str) -> Value {
    serde_json::from_str(&graph.execute(query).unwrap()).unwrap()
}

fn fixture() -> Graph {
    let graph = Graph::new();
    graph.execute("CREATE (a:A {name: 'a'})-[:LINK {ok: true}]->(b:B {name: 'b'}), (b)-[:LINK {ok: true}]->(a), (a)-[:LINK {ok: false}]->(b), (b)-[:OTHER]->(a), (b)-[:LINK {ok: true}]->(c:C {name: 'c'}), (a)-[:LOOP]->(a)").unwrap();
    graph
}

#[test]
fn parses_relationship_directions_and_rejects_two_arrowheads() {
    for (relationship, expected) in [
        ("--", RelDirection::Undirected),
        ("-[r:LINK {ok: true}*1..2]-", RelDirection::Undirected),
        ("-->", RelDirection::Outgoing),
        ("-[r:LINK]->", RelDirection::Outgoing),
        ("<--", RelDirection::Incoming),
        ("<-[r:LINK]-", RelDirection::Incoming),
    ] {
        let query = format!("MATCH (a){}(b) RETURN a, b", relationship);
        let (_, parsed) = parse_query(&query).unwrap();
        match &parsed.clauses[0] {
            Clause::Match(_, paths, ..) => assert_eq!(paths[0].edges[0].0.direction, expected),
            _ => panic!("expected MATCH"),
        }
    }
    assert!(parse_query("MATCH (a)<-[r]->(b) RETURN a").is_err());
    assert!(parse_query("MATCH (a)<-->(b) RETURN a").is_err());
}

#[test]
fn undirected_hops_preserve_types_properties_parallel_edges_and_self_loops() {
    let graph = fixture();
    assert_eq!(
        rows(
            &graph,
            "MATCH (a:A)-[:LINK {ok: true}]-(b:B) RETURN COUNT(b) AS count"
        ),
        json!([{"count": 2.0}])
    );
    assert_eq!(
        rows(
            &graph,
            "MATCH (b:B)-[:LINK {ok: true}]-(a:A) RETURN COUNT(a) AS count"
        ),
        json!([{"count": 2.0}])
    );
    assert_eq!(
        rows(&graph, "MATCH (a:A)--(b:B) RETURN COUNT(b) AS count"),
        json!([{"count": 4.0}])
    );
    assert_eq!(
        rows(&graph, "MATCH (a:A)-[:LOOP]-(b:A) RETURN COUNT(b) AS count"),
        json!([{"count": 1.0}])
    );
    assert_eq!(
        rows(
            &graph,
            "MATCH (a:A)<-[:LINK {ok: true}]-(b:B) RETURN b.name AS name"
        ),
        json!([{"name": "b"}])
    );
    assert_eq!(
        rows(
            &graph,
            "MATCH (a:A)-[:LINK {ok: true}]->(b:B) RETURN b.name AS name"
        ),
        json!([{"name": "b"}])
    );
    assert_eq!(
        rows(&graph, "MATCH (a:A)-[:MISSING]-(b) RETURN b"),
        json!([])
    );

    graph
        .execute("MATCH (a:A)-[r:LINK {ok: true}]->(b:B) DELETE r")
        .unwrap();
    assert_eq!(
        rows(
            &graph,
            "MATCH (a:A)-[:LINK {ok: true}]-(b:B) RETURN COUNT(b) AS count"
        ),
        json!([{"count": 1.0}])
    );
}

#[test]
fn mixed_hops_bind_paths_in_query_order_when_the_plan_starts_at_the_end() {
    let graph = fixture();
    graph.execute("CREATE (:A), (:A), (:A)").unwrap();
    let query = "MATCH p=(a:A)-[:LINK {ok: true}]-(b:B)--(c:C) RETURN a.name AS name, p";
    assert!(graph
        .execute(&format!("EXPLAIN {}", query))
        .unwrap()
        .contains("ReverseExpand"));
    let result = rows(&graph, query);
    assert_eq!(result.as_array().unwrap().len(), 2);
    for row in result.as_array().unwrap() {
        let path = row["p"].as_array().unwrap();
        assert_eq!(path.len(), 5);
        assert_eq!(path[0]["properties"]["name"], "a");
        assert_eq!(path[2]["properties"]["name"], "b");
        assert_eq!(path[4]["properties"]["name"], "c");
    }
    assert_eq!(
        rows(
            &graph,
            "MATCH (c:C)<-[:LINK]-(b:B)<-[:LINK {ok: true}]-(a:A) RETURN a.name AS name"
        ),
        json!([{"name": "a"}])
    );
}

#[test]
fn bound_targets_check_both_directions_and_existing_relationship_bindings() {
    let graph = fixture();
    assert_eq!(
        rows(
            &graph,
            "MATCH (b:B) MATCH (a:A)-[:LINK {ok: true}]-(b) RETURN COUNT(a) AS count"
        ),
        json!([{"count": 2.0}])
    );
    assert_eq!(
        rows(
            &graph,
            "MATCH (a:A)-[r:LINK {ok: true}]-(b:B) MATCH (x:A)-[r]-(b) RETURN x.name AS name"
        ),
        json!([{"name": "a"}, {"name": "a"}])
    );

    // Exercise the bound-target fast path directly, independently of optimizer
    // reversal, for all three relationship directions.
    for (relationship, count) in [
        ("-[r:LINK {ok: true}]-", 2),
        ("-[r:LINK {ok: true}]->", 1),
        ("<-[r:LINK {ok: true}]-", 1),
    ] {
        let query = format!("MATCH (a:A){}(b:B) RETURN a", relationship);
        let (_, parsed) = parse_query(&query).unwrap();
        let paths = match &parsed.clauses[0] {
            Clause::Match(_, paths, ..) => paths,
            _ => unreachable!(),
        };
        let plan = QueryPlanner::plan_match_path(
            &paths[0],
            &graph.labels.read(),
            &graph.indices.read(),
            &Default::default(),
        );
        let mut input = ResultSet::new();
        input.push_row(
            &[("b".to_string(), GraphElement::Node(1))]
                .iter()
                .cloned()
                .collect(),
        );
        let mut output = ResultSet::new();
        graph.execute_plan(
            &plan,
            &input,
            &mut output,
            &mut None,
            0,
            None,
            u64::MAX,
            &Default::default(),
        );
        assert_eq!(output.rows, count, "{}", relationship);
    }
}

#[test]
fn variable_length_and_shortest_paths_follow_undirected_edges() {
    let graph = Graph::new();
    graph
        .execute(
            "CREATE (a:A {name: 'a'})-[:LINK]->(b:B {name: 'b'}), (c:C {name: 'c'})-[:LINK]->(b)",
        )
        .unwrap();
    let result = rows(
        &graph,
        "MATCH (a:A)-[r:LINK*2]-(c:C) RETURN c.name AS name, r",
    );
    assert_eq!(result[0]["name"], "c");
    assert_eq!(result[0]["r"].as_array().unwrap().len(), 2);
    assert_eq!(
        rows(
            &graph,
            "MATCH (a:A)-[:LINK*0..0]-(b:A) RETURN b.name AS name"
        ),
        json!([{"name": "a"}])
    );
    let result = rows(
        &graph,
        "MATCH p=shortestPath((a:A)-[r:LINK*]-(c:C)) RETURN c.name AS name, r",
    );
    assert_eq!(result[0]["name"], "c");
    assert_eq!(result[0]["r"].as_array().unwrap().len(), 2);
    graph.execute("CREATE (:A), (:A)").unwrap();
    let result = rows(
        &graph,
        "MATCH (a:A)-[r:LINK*2]-(c:C) RETURN a.name AS name, r",
    );
    assert_eq!(result[0]["name"], "a");
    assert_eq!(result[0]["r"].as_array().unwrap().len(), 2);
}

#[test]
fn undirected_expansion_stops_at_limits_and_creates_incoming_edges() {
    let graph = fixture();
    let profile: Value = serde_json::from_str(
        &graph
            .execute("PROFILE MATCH (a:A)--(b:B) RETURN b.name AS name LIMIT 1")
            .unwrap(),
    )
    .unwrap();
    assert_eq!(profile["results"], json!([{"name": "b"}]));
    assert!(profile["profile"]
        .as_str()
        .unwrap()
        .contains("PathExpand (1 rows)"));
    graph.execute("CREATE (x:X)<-[:LINK]-(y:Y)").unwrap();
    assert_eq!(
        rows(
            &graph,
            "MATCH (y:Y)-[:LINK]->(x:X) RETURN COUNT(x) AS count"
        ),
        json!([{"count": 1.0}])
    );
}
