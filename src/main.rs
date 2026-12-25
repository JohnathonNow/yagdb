#[cfg(all(feature = "dhat-heap", not(target_arch = "wasm32")))]
#[global_allocator]
static ALLOC: dhat::Alloc = dhat::Alloc;

#[cfg(not(target_arch = "wasm32"))]
use axum::{
    extract::State,
    http::StatusCode,
    response::{sse::Event, sse::Sse, IntoResponse},
    routing::post,
    Router,
};
#[cfg(not(target_arch = "wasm32"))]
use std::sync::Arc;
#[cfg(not(target_arch = "wasm32"))]
#[cfg(not(feature = "cluster"))]
use tower_http::services::ServeFile;

#[cfg(not(target_arch = "wasm32"))]
use axum::error_handling::HandleErrorLayer;
#[cfg(not(target_arch = "wasm32"))]
use axum::BoxError;
#[cfg(not(target_arch = "wasm32"))]
use tower::ServiceBuilder;
#[cfg(not(target_arch = "wasm32"))]
use tower_http::compression::CompressionLayer;
#[cfg(not(target_arch = "wasm32"))]
use tower_http::decompression::RequestDecompressionLayer;
#[cfg(not(target_arch = "wasm32"))]
use tower_http::trace::TraceLayer;
#[cfg(not(target_arch = "wasm32"))]
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

#[cfg(not(target_arch = "wasm32"))]
use yagdb::graph::Graph;

#[cfg(not(target_arch = "wasm32"))]
#[cfg(not(feature = "cluster"))]
use tokio::signal;

#[cfg(not(target_arch = "wasm32"))]
#[cfg(not(feature = "cluster"))]
type SharedGraph = Arc<Graph>;

#[cfg(not(target_arch = "wasm32"))]
use yagdb::auth::{check_auth, handle_auth, handle_refresh};

#[cfg(not(target_arch = "wasm32"))]
#[cfg(not(feature = "cluster"))]
struct CancelGuard(std::sync::Arc<std::sync::atomic::AtomicBool>);
#[cfg(not(target_arch = "wasm32"))]
#[cfg(not(feature = "cluster"))]
impl Drop for CancelGuard {
    fn drop(&mut self) {
        self.0.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}
#[cfg(not(target_arch = "wasm32"))]
#[cfg(not(feature = "cluster"))]
struct GraphGuard {
    g: Arc<Graph>,
}
#[cfg(not(target_arch = "wasm32"))]
#[cfg(not(feature = "cluster"))]
impl Drop for GraphGuard {
    fn drop(&mut self) {
        *self.g.cancel_flag.write() =
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[cfg(not(feature = "cluster"))]
fn build_router(graph: SharedGraph) -> Router {
    Router::new()
        .route("/query", post(handle_query))
        .route("/query/batch", post(handle_batch))
        .route("/query_stream", post(handle_query_stream))
        .route("/cursor", post(handle_cursor_create))
        .route("/cursor/:id", axum::routing::get(handle_cursor_fetch))
        .route("/cursor/:id", axum::routing::delete(handle_cursor_close))
        .route("/backup", axum::routing::get(handle_backup))
        .route("/metrics", axum::routing::get(handle_metrics))
        .route(
            "/console",
            axum::routing::get_service(ServeFile::new("console.html")),
        )
        .route(
            "/vendor/vis-network.min.js",
            axum::routing::get_service(ServeFile::new("vendor/vis-network.min.js")),
        )
        .layer(TraceLayer::new_for_http())
        .layer(CompressionLayer::new())
        .layer(
            ServiceBuilder::new()
                .layer(HandleErrorLayer::new(|err: BoxError| async move {
                    (
                        StatusCode::BAD_REQUEST,
                        format!("Decompression error: {}", err),
                    )
                }))
                .layer(RequestDecompressionLayer::new()),
        )
        .with_state(graph)
        .route("/auth", post(handle_auth))
        .route("/refresh", post(handle_refresh))
}

#[cfg(not(target_arch = "wasm32"))]
#[cfg(not(feature = "cluster"))]
#[tokio::main]
async fn main() {
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "yagdb=debug,tower_http=debug".into()),
        )
        .with(tracing_subscriber::fmt::layer())
        .init();

    #[cfg(feature = "dhat-heap")]
    let _profiler = dhat::Profiler::new_heap();
    let mut g = Graph::load_or_create("graph.bin", "wal.bin");
    if std::env::var("YAGDB_DISK_STORAGE").is_ok() {
        g.enable_disk_storage("nodes.bin", "edges.bin");
    }
    let graph = Arc::new(g);

    let app = build_router(graph);

    tracing::info!("Starting server...");
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], 3000));
    tracing::info!("Listening on {}", addr);

    let cert = std::env::var("YAGDB_CERT").ok();
    let key = std::env::var("YAGDB_KEY").ok();

    if let (Some(cert_path), Some(key_path)) = (cert, key) {
        let config = axum_server::tls_rustls::RustlsConfig::from_pem_file(cert_path, key_path)
            .await
            .unwrap();

        let handle = axum_server::Handle::new();
        let shutdown_handle = handle.clone();

        tokio::spawn(async move {
            _shutdown_signal().await;
            shutdown_handle.graceful_shutdown(Some(std::time::Duration::from_secs(30)));
        });

        axum_server::bind_rustls(addr, config)
            .handle(handle)
            .serve(app.into_make_service())
            .await
            .unwrap();
    } else {
        axum::Server::bind(&addr)
            .serve(app.into_make_service())
            .with_graceful_shutdown(_shutdown_signal())
            .await
            .unwrap();
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[cfg(feature = "cluster")]
#[tokio::main]
async fn main() {
    use clap::Parser;

    #[derive(Parser, Debug)]
    #[command(author, version, about, long_about = None)]
    struct Args {
        #[arg(short, long)]
        id: u64,

        #[arg(short, long)]
        addr: String,
    }

    let args = Args::parse();
    env_logger::init();

    let graph = Arc::new(Graph::load_or_create(
        &format!("graph_{}.bin", args.id),
        &format!("wal_{}.bin", args.id),
    ));

    let app: Arc<yagdb::raft::app::App> =
        Arc::new(yagdb::raft::app::App::new(args.id, args.addr.clone(), graph).await);

    let router = yagdb::raft::server::create_router().with_state(app.clone());

    println!("Listening on {}", args.addr);

    let addr: std::net::SocketAddr = args.addr.parse().unwrap();
    axum::Server::bind(&addr)
        .serve(router.into_make_service())
        .await
        .unwrap();
}

#[cfg(not(target_arch = "wasm32"))]
#[cfg(not(feature = "cluster"))]
async fn handle_cursor_create(
    headers: axum::http::HeaderMap,
    State(graph): State<SharedGraph>,
    body: String,
) -> impl IntoResponse {
    if let Err(e) = check_auth(&headers) {
        return e.into_response();
    }

    let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let _guard = CancelGuard(cancel.clone());
    let g = graph.clone();
    *g.cancel_flag.write() = cancel;
    let guard = GraphGuard { g };
    let res = tokio::task::spawn_blocking(move || guard.g.execute_cursor(&body))
        .await
        .unwrap_or_else(|_| Err("Query cancelled".to_string()));

    match res {
        Ok(cursor_id) => {
            let json = serde_json::json!({ "cursor_id": cursor_id });
            (StatusCode::OK, axum::Json(json)).into_response()
        }
        Err(e) => (StatusCode::BAD_REQUEST, format!("Error: {}", e)).into_response(),
    }
}

#[derive(serde::Deserialize)]
struct CursorQuery {
    batch: Option<usize>,
}

#[cfg(not(target_arch = "wasm32"))]
#[cfg(not(feature = "cluster"))]
async fn handle_cursor_fetch(
    headers: axum::http::HeaderMap,
    State(graph): State<SharedGraph>,
    axum::extract::Path(cursor_id): axum::extract::Path<String>,
    axum::extract::Query(query): axum::extract::Query<CursorQuery>,
) -> impl IntoResponse {
    if let Err(e) = check_auth(&headers) {
        return e.into_response();
    }

    let batch_size = query.batch.unwrap_or(100);
    let g = graph.clone();
    let res = tokio::task::spawn_blocking(move || {
        let guard = GraphGuard { g };
        guard.g.fetch_cursor(&cursor_id, batch_size)
    })
    .await
    .unwrap_or_else(|_| Err("Fetch cancelled".to_string()));

    match res {
        Ok(result) => {
            let parsed: Result<serde_json::Value, _> = serde_json::from_str(&result);
            match parsed {
                Ok(json) => (StatusCode::OK, axum::Json(json)).into_response(),
                Err(_) => (StatusCode::OK, result).into_response(),
            }
        }
        Err(e) => (StatusCode::BAD_REQUEST, format!("Error: {}", e)).into_response(),
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[cfg(not(feature = "cluster"))]
async fn handle_cursor_close(
    headers: axum::http::HeaderMap,
    State(graph): State<SharedGraph>,
    axum::extract::Path(cursor_id): axum::extract::Path<String>,
) -> impl IntoResponse {
    if let Err(e) = check_auth(&headers) {
        return e.into_response();
    }

    let g = graph.clone();
    let res = tokio::task::spawn_blocking(move || {
        let guard = GraphGuard { g };
        guard.g.close_cursor(&cursor_id)
    })
    .await
    .unwrap_or_else(|_| Err("Close cancelled".to_string()));

    match res {
        Ok(_) => StatusCode::OK.into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, format!("Error: {}", e)).into_response(),
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[cfg(not(feature = "cluster"))]
fn parse_query_request(
    body: &str,
) -> (
    String,
    std::collections::HashMap<String, yagdb::graph::element::GraphElement>,
) {
    if let Ok(json) = serde_json::from_str::<serde_json::Value>(body) {
        if json.is_object() && json.get("query").is_some() {
            let query = json
                .get("query")
                .unwrap()
                .as_str()
                .unwrap_or("")
                .to_string();
            let mut params = std::collections::HashMap::new();
            if let Some(p) = json.get("parameters") {
                if let Some(obj) = p.as_object() {
                    for (k, v) in obj {
                        let el = match v {
                            serde_json::Value::Number(n) => {
                                if let Some(f) = n.as_f64() {
                                    yagdb::graph::element::GraphElement::Number(f)
                                } else {
                                    yagdb::graph::element::GraphElement::Null
                                }
                            }
                            serde_json::Value::String(s) => {
                                yagdb::graph::element::GraphElement::String(s.clone())
                            }
                            serde_json::Value::Bool(b) => {
                                yagdb::graph::element::GraphElement::Boolean(*b)
                            }
                            serde_json::Value::Null => yagdb::graph::element::GraphElement::Null,
                            _ => yagdb::graph::element::GraphElement::Null,
                        };
                        params.insert(k.clone(), el);
                    }
                }
            }
            return (query, params);
        }
    }
    (body.to_string(), std::collections::HashMap::new())
}

#[cfg(not(target_arch = "wasm32"))]
#[cfg(not(feature = "cluster"))]
async fn handle_query(
    headers: axum::http::HeaderMap,
    State(graph): State<SharedGraph>,
    body: String,
) -> impl IntoResponse {
    if let Err(e) = check_auth(&headers) {
        return e.into_response();
    }

    let (q, params) = parse_query_request(&body);
    let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let _guard = CancelGuard(cancel.clone());
    let g = graph.clone();
    *g.cancel_flag.write() = cancel;
    let guard = GraphGuard { g };
    let res = tokio::task::spawn_blocking(move || guard.g.execute_with_params(&q, params))
        .await
        .unwrap_or_else(|_| Err("Query cancelled".to_string()));

    match res {
        Ok(result) => (StatusCode::OK, result).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, format!("Error: {}", e)).into_response(),
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[cfg(not(feature = "cluster"))]
async fn handle_batch(
    headers: axum::http::HeaderMap,
    axum::extract::State(graph): axum::extract::State<SharedGraph>,
    axum::Json(queries): axum::Json<Vec<String>>,
) -> impl axum::response::IntoResponse {
    if let Err(e) = check_auth(&headers) {
        return e.into_response();
    }

    let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let _guard = CancelGuard(cancel.clone());
    let g = graph.clone();
    *g.cancel_flag.write() = cancel;

    let res = tokio::task::spawn_blocking(move || {
        let guard = GraphGuard { g };
        let mut results = Vec::with_capacity(queries.len());
        for query in queries {
            match guard.g.execute(&query) {
                Ok(r) => {
                    let parsed: serde_json::Value =
                        serde_json::from_str(&r).unwrap_or(serde_json::Value::String(r));
                    results.push(parsed);
                }
                Err(e) => return Err(e),
            }
        }
        Ok(results)
    })
    .await
    .unwrap_or_else(|_| Err("Query cancelled".to_string()));

    match res {
        Ok(results) => (axum::http::StatusCode::OK, axum::Json(results)).into_response(),
        Err(e) => (axum::http::StatusCode::BAD_REQUEST, format!("Error: {}", e)).into_response(),
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[cfg(not(feature = "cluster"))]
async fn handle_metrics(State(graph): State<SharedGraph>) -> impl IntoResponse {
    let mut output = String::new();

    output.push_str("# HELP yagdb_queries_total Total number of Cypher queries executed\n");
    output.push_str("# TYPE yagdb_queries_total counter\n");
    output.push_str(&format!(
        "yagdb_queries_total {}\n",
        graph
            .metrics
            .queries_total
            .load(std::sync::atomic::Ordering::Relaxed)
    ));

    output.push_str("# HELP yagdb_queries_failed_total Total number of failed Cypher queries\n");
    output.push_str("# TYPE yagdb_queries_failed_total counter\n");
    output.push_str(&format!(
        "yagdb_queries_failed_total {}\n",
        graph
            .metrics
            .queries_failed_total
            .load(std::sync::atomic::Ordering::Relaxed)
    ));

    output.push_str("# HELP yagdb_query_duration_seconds_total Total duration of all Cypher queries in seconds\n");
    output.push_str("# TYPE yagdb_query_duration_seconds_total counter\n");
    let micros = graph
        .metrics
        .query_duration_micros_total
        .load(std::sync::atomic::Ordering::Relaxed);
    let seconds = (micros as f64) / 1_000_000.0;
    output.push_str(&format!("yagdb_query_duration_seconds_total {}\n", seconds));

    output.push_str("# HELP yagdb_nodes_total Total number of nodes in the graph\n");
    output.push_str("# TYPE yagdb_nodes_total gauge\n");
    output.push_str(&format!("yagdb_nodes_total {}\n", graph.nodes.len_items()));

    output.push_str("# HELP yagdb_edges_total Total number of edges in the graph\n");
    output.push_str("# TYPE yagdb_edges_total gauge\n");
    output.push_str(&format!("yagdb_edges_total {}\n", graph.edges.len_items()));

    (
        StatusCode::OK,
        [(
            axum::http::header::CONTENT_TYPE,
            "text/plain; version=0.0.4",
        )],
        output,
    )
}

#[cfg(not(target_arch = "wasm32"))]
#[cfg(not(feature = "cluster"))]
async fn handle_backup(
    headers: axum::http::HeaderMap,
    State(graph): State<SharedGraph>,
) -> impl IntoResponse {
    if let Err(e) = check_auth(&headers) {
        return e.into_response();
    }

    let g = graph.clone();
    match g.backup() {
        Ok(bytes) => {
            let mut headers = axum::http::HeaderMap::new();
            headers.insert(
                axum::http::header::CONTENT_TYPE,
                axum::http::HeaderValue::from_static("application/octet-stream"),
            );
            headers.insert(
                axum::http::header::CONTENT_DISPOSITION,
                axum::http::HeaderValue::from_static("attachment; filename=\"backup.bin\""),
            );
            (StatusCode::OK, headers, bytes).into_response()
        }
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, format!("Error: {}", e)).into_response(),
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[cfg(not(feature = "cluster"))]
async fn handle_query_stream(
    headers: axum::http::HeaderMap,
    State(graph): State<SharedGraph>,
    body: String,
) -> impl IntoResponse {
    if let Err(e) = check_auth(&headers) {
        return e.into_response();
    }

    let (q, params) = parse_query_request(&body);
    let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let cancel_guard = CancelGuard(cancel.clone());
    let g = graph.clone();
    *g.cancel_flag.write() = cancel;
    let guard = GraphGuard { g };
    let (tx, mut rx) = tokio::sync::mpsc::channel(100);

    let handle = tokio::task::spawn_blocking(move || {
        guard.g.execute_stream_with_params(&q, params, Some(tx))
    });

    let stream = async_stream::stream! {
        // The response body owns cancellation until completion or disconnect.
        let _cancel_guard = cancel_guard;
        loop {
            match rx.recv().await {
                Some(val) => {
                    yield Ok::<_, std::convert::Infallible>(
                        Event::default().data(serde_json::to_string(&val).unwrap()),
                    );
                }
                None => {
                    match handle.await {
                        Ok(Ok(output)) => {
                            if !output.is_empty() {
                                yield Ok::<_, std::convert::Infallible>(
                                    Event::default().data(output),
                                );
                            }
                        }
                        Ok(Err(e)) => {
                            yield Ok::<_, std::convert::Infallible>(
                                Event::default().event("error").data(e),
                            );
                        }
                        Err(join_err) => {
                             yield Ok::<_, std::convert::Infallible>(
                                Event::default().event("error").data(format!("Task failed: {}", join_err)),
                            );
                        }
                    }
                    break;
                }
            }
        }
    };

    Sse::new(stream).into_response()
}

#[cfg(target_arch = "wasm32")]
fn main() {}

#[cfg(test)]
#[cfg(not(target_arch = "wasm32"))]
mod tests {
    use super::*;

    #[cfg(not(feature = "cluster"))]
    #[tokio::test]
    async fn serves_console_and_vendored_vis_network() {
        use axum::body::Body;
        use axum::http::Request;
        use tower::ServiceExt;

        let app = build_router(Arc::new(Graph::new()));

        let console_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/console")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(console_res.status(), StatusCode::OK);

        let vis_res = app
            .oneshot(
                Request::builder()
                    .uri("/vendor/vis-network.min.js")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(vis_res.status(), StatusCode::OK);
        let content_type = vis_res
            .headers()
            .get(axum::http::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(
            content_type.contains("javascript"),
            "unexpected content-type: {}",
            content_type
        );
    }

    #[cfg(not(feature = "cluster"))]
    #[tokio::test]
    async fn query_stream_stays_active_until_the_response_body_is_dropped() {
        use axum::body::HttpBody;
        use std::collections::HashMap;
        use std::sync::atomic::Ordering;
        use yagdb::property::PropertyValue;

        let graph = Arc::new(Graph::new());
        for label in ["A", "B"] {
            let label = graph.get_or_add_label(label);
            for key in 0..20 {
                graph.add_node(
                    label,
                    HashMap::from([("key".to_string(), PropertyValue::Number(key as f64))]),
                    0,
                );
            }
        }
        let response = handle_query_stream(
            axum::http::HeaderMap::new(),
            State(graph.clone()),
            "MATCH (a:A), (b:B) RETURN a.key AS a, b.key AS b".to_string(),
        )
        .await
        .into_response();
        let cancel = graph.cancel_flag.read().clone();
        let mut body = response.into_body();
        let first = tokio::time::timeout(std::time::Duration::from_secs(5), body.data())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(std::str::from_utf8(&first).unwrap().contains("\"a\""));
        assert!(!cancel.load(Ordering::Relaxed));
        drop(body);
        assert!(cancel.load(Ordering::Relaxed));
    }

    #[test]
    fn test_cypher_create_and_match() {
        let g = Graph::new();
        g.execute("CREATE (a:User {id: '1'})-[r:FOLLOWS]->(b:User {id: '2'})")
            .unwrap();

        let result = g
            .execute(
                "MATCH (u1:User {id: '1'})-[rel:FOLLOWS]->(u2:User {id: '2'}) RETURN u1, rel, u2",
            )
            .unwrap();

        assert!(result.contains("\"u1\": {"));
        assert!(result.contains("\"rel\": {"));
        assert!(result.contains("\"u2\": {"));
        assert!(result.contains(r#""id": "1""#));
        assert!(result.contains(r#""id": "2""#));
    }

    #[test]
    fn test_no_match_on_missing_label() {
        let g = Graph::new();
        g.execute("CREATE (a:User {id: '1'})").unwrap();

        let result = g.execute("MATCH (a:Admin {id: '1'}) RETURN a").unwrap();
        assert_eq!(result.trim(), "[]");
    }

    #[test]
    fn test_trailing_garbage_fails() {
        let g = Graph::new();
        let res = g.execute("CREATE (n) BAD SYNTAX");
        assert!(res.is_err());
    }

    #[test]
    fn test_optional_match() {
        let g = Graph::new();
        g.execute("CREATE (a:User {id: '1'})").unwrap();
        g.execute("CREATE (a:User {id: '2'})-[r:FOLLOWS]->(b:User {id: '3'})")
            .unwrap();

        let result = g.execute("MATCH (u:User) OPTIONAL MATCH (u)-[r:FOLLOWS]->(v) RETURN u.id, v.id ORDER BY u.id").unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&result).unwrap();
        let arr = parsed.as_array().unwrap();

        assert_eq!(arr.len(), 3);

        // Node 1: no follows relationship
        assert_eq!(arr[0].get("u.id").unwrap().as_str().unwrap(), "1");
        assert!(arr[0].get("v.id").unwrap().is_null());

        // Node 2: follows Node 3
        assert_eq!(arr[1].get("u.id").unwrap().as_str().unwrap(), "2");
        assert_eq!(arr[1].get("v.id").unwrap().as_str().unwrap(), "3");

        // Node 3: no follows relationship
        assert_eq!(arr[2].get("u.id").unwrap().as_str().unwrap(), "3");
        assert!(arr[2].get("v.id").unwrap().is_null());
    }

    #[test]
    fn test_limit_clause() {
        let g = Graph::new();
        g.execute("CREATE (a:User {id: '1'})").unwrap();
        g.execute("CREATE (a:User {id: '2'})").unwrap();
        g.execute("CREATE (a:User {id: '3'})").unwrap();

        let result_all = g.execute("MATCH (u:User) RETURN u").unwrap();
        let parsed_all: serde_json::Value = serde_json::from_str(&result_all).unwrap();
        assert_eq!(parsed_all.as_array().unwrap().len(), 3);

        let result_limit = g.execute("MATCH (u:User) RETURN u LIMIT 2").unwrap();
        let parsed_limit: serde_json::Value = serde_json::from_str(&result_limit).unwrap();
        assert_eq!(parsed_limit.as_array().unwrap().len(), 2);

        let result_limit_large = g.execute("MATCH (u:User) RETURN u LIMIT 10").unwrap();
        let parsed_limit_large: serde_json::Value =
            serde_json::from_str(&result_limit_large).unwrap();
        assert_eq!(parsed_limit_large.as_array().unwrap().len(), 3);
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[cfg(not(feature = "cluster"))]
async fn _shutdown_signal() {
    // Wait for the Ctrl+C signal
    let ctrl_c = async {
        signal::ctrl_c()
            .await
            .expect("failed to install Ctrl+C handler");
    };
    tokio::select! {
        _ = ctrl_c => {},
    }

    println!("Signal received, starting graceful shutdown...");
}
