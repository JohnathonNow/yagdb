use criterion::{black_box, criterion_group, criterion_main, Criterion};
use std::collections::HashMap;
use yagdb::graph::{Graph, GraphElement, IndexType};
use yagdb::property::PropertyValue;

fn fixture() -> Graph {
    let graph = Graph::new();
    let a = graph.get_or_add_label("A");
    let b = graph.get_or_add_label("B");
    let middle = graph.get_or_add_label("Middle");
    let other = graph.get_or_add_label("Other");
    let link = graph.get_or_add_label("LINK");
    for key in 0..10_000 {
        let properties = HashMap::from([
            ("key".to_string(), PropertyValue::Number(key as f64)),
            (
                "group".to_string(),
                PropertyValue::Number((key % 20) as f64),
            ),
            (
                "kind".to_string(),
                PropertyValue::String("test".to_string()),
            ),
        ]);
        graph.add_node(other, properties.clone(), 0);
        if key < 2_000 {
            let a = graph.add_node(a, properties.clone(), 0);
            let m = graph.add_node(middle, properties.clone(), 0);
            let b = graph.add_node(b, properties, 0);
            graph.add_edge(a, m, vec![link], HashMap::new(), 0);
            graph.add_edge(m, b, vec![link], HashMap::new(), 0);
        }
    }
    graph.create_index(b, "key".into(), IndexType::BTree);
    graph.create_composite_index(other, &["kind", "key"], IndexType::Hash);
    graph
}

// Most paths can be rejected at the first intermediate node, before the
// remaining two hops multiply the number of candidates.
fn path_exclusion_fixture() -> Graph {
    let graph = Graph::new();
    let start = graph.get_or_add_label("Start");
    let address = graph.get_or_add_label("Address");
    let location = graph.get_or_add_label("Location");
    let end = graph.get_or_add_label("End");
    let link = graph.get_or_add_label("LINK");
    graph.get_or_add_label("Ignore");
    graph.get_or_add_label("POBox");
    for _ in 0..8 {
        let start = graph.add_node(start, HashMap::new(), 0);
        for excluded in 0..8 {
            let address = graph.add_node(address, HashMap::new(), 0);
            if excluded < 6 {
                graph
                    .execute(&format!(
                        "MATCH (n:Address) WHERE id(n) = {} SET n:{}",
                        address,
                        if excluded < 3 { "Ignore" } else { "POBox" }
                    ))
                    .unwrap();
            }
            graph.add_edge(start, address, vec![link], HashMap::new(), 0);
            for _ in 0..8 {
                let location = graph.add_node(location, HashMap::new(), 0);
                graph.add_edge(address, location, vec![link], HashMap::new(), 0);
                for _ in 0..8 {
                    let end = graph.add_node(end, HashMap::new(), 0);
                    graph.add_edge(location, end, vec![link], HashMap::new(), 0);
                }
            }
        }
    }
    graph
}

fn query_workloads(c: &mut Criterion) {
    let graph = fixture();
    let cases = [
        ("label_count", "MATCH (n:A) RETURN COUNT(n) AS count"),
        ("property_hash_join", "MATCH (a:A), (m:Middle) WHERE a.key = m.key RETURN COUNT(a) AS count"),
        ("indexed_join", "MATCH (a:A), (b:B) WHERE a.key = b.key RETURN COUNT(a) AS count"),
        ("range_seek", "MATCH (n:B) WHERE n.key >= 100 AND n.key < 120 RETURN COUNT(n) AS count"),
        ("grouped_aggregate", "MATCH (n:Other) RETURN n.group AS group, COUNT(n) AS count, SUM(n.key) AS sum, AVG(n.key) AS avg"),
        ("top_k", "MATCH (n:Other) RETURN n.key AS key ORDER BY key DESC LIMIT 10"),
        ("distinct_limit", "MATCH (n:Other) RETURN DISTINCT n.group AS group LIMIT 5"),
        ("reverse_path", "MATCH (a:A)-[:LINK]->(m:Middle)-[:LINK]->(b:B) WHERE b.key = 777 RETURN a.key, m.key, b.key"),
        ("composite_seek", "MATCH (n:Other) WHERE n.kind = 'test' AND n.key = 777 RETURN n.key"),
    ];
    for (name, query) in cases {
        graph.execute(query).unwrap();
        c.bench_function(name, |b| {
            b.iter(|| graph.execute(black_box(query)).unwrap())
        });
    }
    let query = "MATCH (n:B) WHERE n.key = $key RETURN n.key";
    graph
        .execute_with_params(
            query,
            HashMap::from([("key".into(), GraphElement::Number(777.0))]),
        )
        .unwrap();
    c.bench_function("cached_parameter_seek", |b| {
        b.iter(|| {
            graph
                .execute_with_params(
                    black_box(query),
                    HashMap::from([("key".into(), GraphElement::Number(777.0))]),
                )
                .unwrap()
        })
    });
    let graph = path_exclusion_fixture();
    for (name, query) in [
        ("path_label_exclusions", "MATCH p=(:Start)--(:Address)--(:Location)--(:End) WHERE TRUE AND NONE(n IN nodes(p) WHERE TRUE AND n:Ignore) AND NONE(n IN nodes(p) WHERE TRUE AND n:POBox) RETURN COUNT(*) AS count"),
        ("correlated_path_label_exclusions", "MATCH p=(s:Start)--(:Address)--(:Location)--(e:End) WHERE s <> e AND NONE(n IN nodes(p) WHERE s <> e AND TRUE AND n:Ignore) AND NONE(n IN nodes(p) WHERE s <> e AND TRUE AND n:POBox) RETURN COUNT(*) AS count"),
    ] {
        let result: serde_json::Value =
            serde_json::from_str(&graph.execute(query).unwrap()).unwrap();
        assert_eq!(result, serde_json::json!([{"count": 1024.0}]));
        c.bench_function(name, |b| {
            b.iter(|| graph.execute(black_box(query)).unwrap())
        });
    }
}

criterion_group!(benches, query_workloads);
criterion_main!(benches);
