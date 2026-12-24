use std::collections::HashMap;
use std::sync::Arc;
use yagdb::graph::Graph;
use yagdb::property::PropertyValue;

#[global_allocator]
static ALLOC: dhat::Alloc = dhat::Alloc;

#[test]
fn query_heap_does_not_grow_with_the_candidate_product() {
    let graph = Arc::new(Graph::new());
    for (label, count) in [("A", 64), ("B", 256)] {
        let label = graph.get_or_add_label(label);
        for key in 0..count {
            graph.add_node(
                label,
                HashMap::from([("key".to_string(), PropertyValue::Number(key as f64))]),
                0,
            );
        }
    }

    for (query, expected_rows) in [
        ("MATCH (a:A), (b:B) WHERE a.key = b.key RETURN a.key, b.key LIMIT 5", 5),
        ("MATCH (a:A) MATCH (b:B) WHERE a.key = b.key OR b.key = -1 RETURN a.key, b.key LIMIT 5", 5),
        ("MATCH (a:A), (b:B) WHERE a.key = b.key RETURN COUNT(a) AS count", 1),
        ("MATCH (a:A), (b:B) WHERE a.key = b.key RETURN a.key, b.key ORDER BY b.key DESC LIMIT 5", 5),
        ("MATCH (a:A), (b:B) WHERE a.key = b.key RETURN DISTINCT a.key LIMIT 5", 5),
    ] {
        let _profiler = dhat::Profiler::builder().testing().build();
        let result = graph.execute(query).unwrap();
        let rows: Vec<serde_json::Value> = serde_json::from_str(&result).unwrap();
        assert_eq!(rows.len(), expected_rows);
        let stats = dhat::HeapStats::get();
        eprintln!("peak {} bytes: {}", stats.max_bytes, query);
        assert!(stats.max_bytes < 256 * 1024, "query used {} bytes: {}", stats.max_bytes, query);
    }

    // No LIMIT: consume every output without retaining it on either side of
    // the bounded stream. This catches buffering hidden behind the HTTP API.
    let _profiler = dhat::Profiler::builder().testing().build();
    let (sender, mut receiver) = tokio::sync::mpsc::channel(1);
    let worker_graph = graph.clone();
    let worker = std::thread::spawn(move || {
        worker_graph.execute_stream("MATCH (a:A), (b:B) RETURN a.key, b.key", Some(sender))
    });
    let mut count = 0;
    while receiver.blocking_recv().is_some() {
        count += 1;
    }
    assert_eq!(count, 64 * 256);
    assert_eq!(worker.join().unwrap().unwrap(), "[]");
    let stats = dhat::HeapStats::get();
    eprintln!("unlimited stream peak: {} bytes", stats.max_bytes);
    assert!(
        stats.max_bytes < 256 * 1024,
        "stream used {} bytes",
        stats.max_bytes
    );
}
