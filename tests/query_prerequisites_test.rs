use serde_json::{json, Value};
use yagdb::graph::{Graph, GraphElement};

fn rows(graph: &Graph, query: &str) -> Value {
    serde_json::from_str(&graph.execute(query).unwrap()).unwrap()
}

#[test]
fn boolean_conditions_and_label_predicates_compose_and_follow_label_changes() {
    let graph = Graph::new();
    graph
        .execute("CREATE (a:Org {key: 'a', enabled: true}), (b:Org {key: 'b', enabled: false})")
        .unwrap();
    graph
        .execute("MATCH (a:Org {key: 'a'}) SET a:Ignore")
        .unwrap();
    for (predicate, expected) in [
        ("TRUE", json!([{"key": "a"}, {"key": "b"}])),
        ("FALSE", json!([])),
        ("TRUE AND n:Ignore", json!([{"key": "a"}])),
        ("TRUE AND NOT n:Ignore", json!([{"key": "b"}])),
        ("n:Missing OR FALSE", json!([])),
        ("(n:Missing OR n:Ignore) AND TRUE", json!([{"key": "a"}])),
        ("n.enabled", json!([{"key": "a"}])),
        ("NOT n.enabled", json!([{"key": "b"}])),
        ("(n.enabled) = true", json!([{"key": "a"}])),
        (
            "(1 + 2) > 2 AND (FALSE OR n.enabled)",
            json!([{"key": "a"}]),
        ),
        ("NOT n:Org", json!([])),
    ] {
        assert_eq!(
            rows(
                &graph,
                &format!(
                    "MATCH (n:Org) WHERE {} RETURN n.key AS key ORDER BY key",
                    predicate
                )
            ),
            expected,
            "{}",
            predicate
        );
    }
    let query = "MATCH (n:Org) WHERE n:Ignore RETURN n.key AS key ORDER BY key";
    graph
        .execute("MATCH (b:Org {key: 'b'}) SET b:Ignore")
        .unwrap();
    assert_eq!(rows(&graph, query), json!([{"key": "a"}, {"key": "b"}]));
    graph
        .execute("MATCH (a:Org {key: 'a'}) REMOVE a:Ignore")
        .unwrap();
    assert_eq!(rows(&graph, query), json!([{"key": "b"}]));

    let result = graph
        .execute_with_params(
            "MATCH (n:Org) WHERE $enabled AND n.key = 'a' RETURN n.key AS key",
            [("enabled".into(), GraphElement::Boolean(true))]
                .iter()
                .cloned()
                .collect(),
        )
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&result).unwrap(),
        json!([{"key": "a"}])
    );
    assert_eq!(rows(&graph, "UNWIND [true, false] AS notable MATCH (n:Org) WHERE notable AND n.key = 'a' RETURN n.key AS key"), json!([{"key": "a"}]));
}

#[test]
fn angle_bracket_inequality_compares_scalars_and_entity_identities() {
    let graph = Graph::new();
    graph
        .execute("CREATE (a:Org {key: 'same'}), (b:Org {key: 'same'}), (a)-[:LINK]->(b)")
        .unwrap();
    for operator in ["<>", "!="] {
        assert_eq!(
            rows(
                &graph,
                &format!(
                    "MATCH (a:Org), (b:Org) WHERE TRUE AND a {} b RETURN COUNT(a) AS count",
                    operator
                )
            ),
            json!([{"count": 2.0}])
        );
        assert_eq!(
            rows(
                &graph,
                &format!(
                    "MATCH (a:Org)-[r:LINK]->(b:Org) WHERE a {} r RETURN COUNT(a) AS count",
                    operator
                )
            ),
            json!([{"count": 1.0}])
        );
        assert_eq!(
            rows(
                &graph,
                &format!("MATCH (a:Org) WHERE a {} a RETURN a", operator)
            ),
            json!([])
        );
        assert_eq!(
            rows(
                &graph,
                &format!("MATCH (a:Org) WHERE a.missing {} a.key RETURN a", operator)
            ),
            json!([])
        );
        assert_eq!(
            rows(
                &graph,
                &format!(
                    "MATCH (a:Org) WHERE a.key {} 'different' RETURN COUNT(a) AS count",
                    operator
                )
            ),
            json!([{"count": 2.0}])
        );
    }
    assert_eq!(rows(&graph, "MATCH (a:Org)-[r:LINK]->(b:Org) MATCH (a)-[s:LINK]->(b) WHERE r = s RETURN COUNT(r) AS count"), json!([{"count": 1.0}]));
}

#[test]
fn label_filters_prune_before_later_expansion() {
    let graph = Graph::new();
    graph.execute("CREATE (a:Org {key: 'a'})-[:LINK]->(b:Address)-[:LINK]->(c:Location), (x:Org {key: 'x'})-[:LINK]->(y:Address)-[:LINK]->(z:Location)").unwrap();
    graph
        .execute("MATCH (a:Org {key: 'x'})-[:LINK]->(b:Address) SET b:Ignore")
        .unwrap();
    let result: Value = serde_json::from_str(&graph.execute("PROFILE MATCH (a:Org)-[:LINK]->(b:Address)-[:LINK]->(c:Location) WHERE TRUE AND NOT b:Ignore RETURN a.key AS key").unwrap()).unwrap();
    assert_eq!(result["results"], json!([{"key": "a"}]));
    let profile = result["profile"].as_str().unwrap();
    assert!(profile.contains("Filter (1 rows)"), "{}", profile);
    assert!(profile.contains("PathExpand (1 rows)"), "{}", profile);
}

#[test]
fn strings_concatenate_in_lists_coalesce_filters_and_ordering_with_null_propagation() {
    let graph = Graph::new();
    graph.execute("CREATE (a:LeieCorp {name: 'Acme', uuid: 'a', firstname: 'Unused', middlename: 'M', lastname: 'Name'}), (b:LeieCorp {uuid: 'b', firstname: 'Jane', middlename: 'Q', lastname: 'Doe'}), (c:LeieCorp {uuid: 'c', firstname: 'Missing', lastname: 'Middle'}), (d:Address {line: '1 Main', city: 'Town', state: 'CA'})").unwrap();
    assert_eq!(rows(&graph, "MATCH (h:LeieCorp) RETURN [coalesce(h.name, h.firstname + ' ' + h.middlename + ' ' + h.lastname), h.uuid] AS person ORDER BY h.uuid"), json!([{"person": ["Acme", "a"]}, {"person": ["Jane Q Doe", "b"]}, {"person": [null, "c"]}]));
    assert_eq!(
        rows(
            &graph,
            "MATCH (a1:Address) RETURN a1.line + ', ' + a1.city + ' ' + a1.state AS address"
        ),
        json!([{"address": "1 Main, Town CA"}])
    );
    assert_eq!(rows(&graph, "MATCH (h:LeieCorp) WHERE h.firstname + ' ' + h.lastname = 'Jane Doe' RETURN h.uuid AS uuid"), json!([{"uuid": "b"}]));
    assert_eq!(rows(&graph, "RETURN 'hello' + ' world' AS text, 1 + 2 AS number, 'hello' + 1 AS invalid, 'hello' - 'world' AS subtraction"), json!([{"text": "hello world", "number": 3.0, "invalid": null, "subtraction": null}]));
}
