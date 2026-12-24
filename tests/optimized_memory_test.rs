use std::collections::HashMap;
use yagdb::graph::Graph;
use yagdb::property::PropertyValue;

#[global_allocator]
static ALLOC: dhat::Alloc = dhat::Alloc;

#[test]
fn aggregate_and_topk_memory_depend_on_groups_and_limit() {
    let graph = Graph::new();
    let label = graph.get_or_add_label("Row");
    for key in 0..4096 {
        graph.add_node(
            label,
            HashMap::from([
                ("key".to_string(), PropertyValue::Number(key as f64)),
                ("group".to_string(), PropertyValue::Number((key % 4) as f64)),
            ]),
            0,
        );
    }
    // Warm the reusable label directory before measuring execution state.
    graph.execute("MATCH (n:Row) RETURN n.key LIMIT 1").unwrap();
    for (query, expected) in [
        ("MATCH (n:Row) RETURN COUNT(n) AS count", 1),
        (
            "MATCH (n:Row) RETURN n.group AS group, COUNT(n) AS count, SUM(n.key) AS sum",
            4,
        ),
        (
            "MATCH (n:Row) RETURN n.key AS key ORDER BY key DESC LIMIT 5",
            5,
        ),
        (
            "MATCH (n:Row) WITH n ORDER BY n.key DESC RETURN n.key AS key LIMIT 5",
            5,
        ),
    ] {
        let _profiler = dhat::Profiler::builder().testing().build();
        let output = graph.execute(query).unwrap();
        let rows: Vec<serde_json::Value> = serde_json::from_str(&output).unwrap();
        assert_eq!(rows.len(), expected);
        let stats = dhat::HeapStats::get();
        eprintln!("{} bytes: {}", stats.max_bytes, query);
        assert!(
            stats.max_bytes < 192 * 1024,
            "{} bytes: {}",
            stats.max_bytes,
            query
        );
    }
}
