use std::collections::HashMap;
use yagdb::graph::Graph;
use yagdb::property::PropertyValue;

#[global_allocator]
static ALLOC: dhat::Alloc = dhat::Alloc;

#[test]
fn fetch_query_does_not_materialize_identifier_org_cross_product() {
    let graph = Graph::new();
    let case_label = graph.get_or_add_label("Case");
    let identifier_label = graph.get_or_add_label("Identifier");
    let org_label = graph.get_or_add_label("Organization");
    let rel_label = graph.get_or_add_label("IDENTIFIED_BY");
    let mut identifiers = Vec::new();
    for value in 0..256 {
        let mut properties = HashMap::from([
            (
                "type".to_string(),
                PropertyValue::String("test".to_string()),
            ),
            ("value".to_string(), PropertyValue::Number(value as f64)),
        ]);
        identifiers.push(graph.add_node(identifier_label, properties.clone(), 0));
        properties.insert(
            "status".to_string(),
            PropertyValue::String("Active".to_string()),
        );
        graph.add_node(case_label, properties, 0);
    }
    for value in 0..1024 {
        let org = graph.add_node(
            org_label,
            HashMap::from([("name".to_string(), PropertyValue::Number(value as f64))]),
            0,
        );
        graph.add_edge(
            org,
            // The first half of the identifiers have no organization. A limit
            // must not truncate the earlier MATCH clauses before expansion.
            identifiers[128 + value % 128],
            vec![rel_label],
            HashMap::new(),
            0,
        );
    }

    // Profile query allocations only. The fixture is deliberately small enough
    // that even a regression stays safe to run on a developer's computer.
    let _profiler = dhat::Profiler::builder().testing().build();
    let result = graph.execute("MATCH (n:Case) WHERE n.status = 'Active' MATCH (i:Identifier) WHERE i.type = n.type AND i.value = n.value MATCH (e:Organization)-[r]->(i) RETURN e.name, i.type, i.value LIMIT 5").unwrap();
    let rows: Vec<serde_json::Value> = serde_json::from_str(&result).unwrap();
    assert_eq!(rows.len(), 5);
    for row in rows {
        assert_eq!(row["i.type"], "test");
        let org = row["e.name"].as_f64().unwrap() as usize;
        assert_eq!(row["i.value"], (128 + org % 128) as f64);
    }
    let stats = dhat::HeapStats::get();
    eprintln!("fetch query peak heap: {} bytes", stats.max_bytes);
    assert!(
        stats.max_bytes < 2 * 1024 * 1024,
        "query used {} bytes of temporary heap",
        stats.max_bytes
    );
}
