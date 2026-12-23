pub mod edge;
pub mod export;
pub mod graph;
#[cfg(all(feature = "export-import", not(target_arch = "wasm32")))]
pub mod neo4j;
pub mod node;
pub mod parser;
pub mod planner;
pub mod property;

#[cfg(not(target_arch = "wasm32"))]
pub mod auth;

#[cfg(feature = "cluster")]
pub mod raft;

#[cfg(target_arch = "wasm32")]
pub mod wasm {
    use crate::graph::Graph;
    use wasm_bindgen::prelude::*;

    static GRAPH: once_cell::sync::Lazy<Graph> = once_cell::sync::Lazy::new(|| Graph::new());

    #[wasm_bindgen]
    pub fn execute_query(query: &str) -> String {
        let g = &*GRAPH;
        match g.execute(query) {
            Ok(result) => result,
            Err(e) => format!("Error: {}", e),
        }
    }

    #[wasm_bindgen]
    pub fn clear_graph() {
        let g = &*GRAPH;
        g.clear();
    }
}
