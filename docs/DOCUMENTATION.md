# YAGDB System Documentation

**YAGDB** (*Yet Another Graph Database*) is an experimental, labeled property graph database written in Rust. It implements a substantial subset of the Cypher query language, a cost-based query optimizer, a hybrid streaming/materializing execution engine, binary snapshot and Write-Ahead Log (WAL) persistence, an asynchronous HTTP/TLS API with Server-Sent Events (SSE) and cursor pagination, optional OpenRaft distributed consensus, an offline Neo4j binary dump importer, and a WebAssembly (WASM) browser build.

---

## Table of Contents

1. [High-Level Architecture](#1-high-level-architecture)
2. [Repository Layout & Build Configuration](#2-repository-layout--build-configuration)
3. [Core Data Model & Type System](#3-core-data-model--type-system)
4. [Storage Engine, Persistence & Crash Recovery](#4-storage-engine-persistence--crash-recovery)
5. [Runtime Caches, Indexing & MVCC Concurrency](#5-runtime-caches-indexing--mvcc-concurrency)
6. [Cypher Language & Parser](#6-cypher-language--parser)
7. [Query Planning, Optimization & Schema Validation](#7-query-planning-optimization--schema-validation)
8. [Query Execution Engine](#8-query-execution-engine)
9. [HTTP Server, Auth, Streaming, Cursors & Metrics](#9-http-server-auth-streaming-cursors--metrics)
10. [Distributed Clustering (OpenRaft)](#10-distributed-clustering-openraft)
11. [Import, Export & Offline Neo4j Dump Importer](#11-import-export--offline-neo4j-dump-importer)
12. [WebAssembly Build & Interactive Consoles](#12-webassembly-build--interactive-consoles)
13. [Testing, Benchmarking & Known Architectural Constraints](#13-testing-benchmarking--known-architectural-constraints)

---

## 1. High-Level Architecture

Every query enters YAGDB through one of four frontends—the standalone Axum HTTP server, the Raft cluster server, the embedded Rust library API (`Graph::execute*`), or the `wasm-bindgen` browser entrypoint—and flows through a unified compilation and execution pipeline.

```mermaid
flowchart TD
    subgraph Frontends
        HTTP["HTTP/TLS Server (Axum)<br/>/query, /query_stream, /cursor, /query/batch"]
        RAFT["Cluster Server (OpenRaft)<br/>Write Consensus + Local Reads"]
        RUST["Embedded Rust API<br/>Graph::execute / execute_stream / execute_cursor"]
        WASM["WASM Bindings<br/>execute_query / clear_graph"]
    end

    subgraph Compilation["Query Compilation & Caching"]
        PC["Plan Cache (LRU 1,000)<br/>Keyed by query string + schema version"]
        AC["AST Cache (FIFO 1,000)"]
        PARSE["Cypher Parser (nom)<br/>src/parser.rs"]
        PLAN["Logical Planner<br/>src/planner.rs"]
        OPT["Cost-Based Optimizer<br/>src/graph/optimizer.rs"]
        VAL["Schema & UNION Validator<br/>src/graph/union.rs"]
    end

    subgraph Execution["Query Execution Engine"]
        UNION["UNION Coordinator<br/>(DISTINCT / ALL)"]
        PIPE["Row-at-a-Time Streaming Pipeline<br/>src/graph/pipeline.rs + bound.rs + reduce.rs"]
        MAT["Materializing Executor<br/>Writes, CALL, Unbounded Sort, ShortestPath"]
    end

    subgraph Engine["Storage, Indexes & Derived Runtime State"]
        RT["Runtime Caches<br/>LabelIndex, AdjacencyCache (LRU),<br/>NumericStrings, CompositeKeys"]
        IDX["Property Indexes<br/>HashMap & BTreeMap (Single + Composite)"]
        STORE["ItemStorage&lt;Node&gt; / ItemStorage&lt;Edge&gt;<br/>In-Memory RwLock Vec OR DiskStorage (LRU)"]
        WAL["Persistence Layer<br/>wal.bin (append + sync_data)<br/>graph.bin (atomic bincode snapshot)"]
    end

    HTTP --> PC
    RAFT --> PC
    RUST --> PC
    WASM --> PC

    PC -- "Miss" --> AC
    AC -- "Miss" --> PARSE --> PLAN --> OPT --> VAL --> PC
    AC -- "Hit" --> PLAN

    PC -- "Arc&lt;QueryPlan&gt;" --> UNION
    UNION --> PIPE
    UNION --> MAT
    PIPE <--> RT
    PIPE <--> IDX
    PIPE <--> STORE
    MAT <--> RT
    MAT <--> IDX
    MAT <--> STORE
    MAT --> WAL
```

### Core Design Principles

- **Dense internal addressing**: Nodes and edges are stored in contiguous zero-indexed collections (`ItemStorage<Node>`, `ItemStorage<Edge>`). Internal `usize` indices are used everywhere in adjacency lists, indexes, and intermediate results, avoiding string-keyed hash lookups during graph traversal.
- **Label interning**: Node labels and relationship types are interned into a shared dictionary (`HashMap<String, usize>`) so label membership checks compare integers.
- **Single-format binary persistence**: Snapshots serialize only the four canonical fields (`nodes`, `edges`, `labels`, `indices`). All derived runtime structures (label membership directories, transaction clock, adjacency caches, compiled plans) are reconstructed transparently on load or on demand without altering the on-disk format.
- **Incremental pipelining with early stop**: Read-only clause sequences pass rows one at a time via visitor callbacks returning `ControlFlow<()>`. Satisfied `LIMIT` clauses or disconnected HTTP streams immediately halt upstream scans, joins, and path traversals.
- **Hybrid execution**: Operations that require full materialization or mutate graph state (`CREATE`, `MERGE`, `SET`, `REMOVE`, `DELETE`, `CALL`, index DDL, unbounded plain sorts, BFS `shortestPath`) execute via the batch executor while still interleaving seamlessly with pipelined segments.

---

## 2. Repository Layout & Build Configuration

### Source Tree

| Path | Responsibility |
| :--- | :--- |
| `src/lib.rs` | Crate root; exports public modules and defines the `wasm` module for `wasm32` targets. |
| `src/main.rs` | Standalone HTTP/TLS server (default) and Raft cluster binary entrypoint (`--features cluster`). |
| `src/node.rs` | `Node` entity structure (external UUID, labels, incident edge list, properties, MVCC/deletion metadata). |
| `src/edge.rs` | `Edge` entity structure (external UUID, labels/type, `start`/`end` node indices, properties, MVCC/deletion metadata). |
| `src/property.rs` | `PropertyValue` stored scalar enum (`Boolean`, `Number`, `String`, `Date`, `DateTime`) with total `Ord`, `Eq`, and normalized `Hash`. |
| `src/parser.rs` | Recursive-descent `nom` Cypher parser and AST definitions (`Query`, `Clause`, `Path`, `Expression`, `Condition`, etc.). |
| `src/planner.rs` | Translates Cypher AST into `QueryPlan`, `ExecutionStep`, `PlanNode`, and `PlannedCondition`. |
| `src/auth.rs` | Optional HTTP Basic-to-JWT authentication (`/auth`, `/refresh`, Bearer validation). |
| `src/export.rs` | JSON and 4-file CSV export/import methods on `Graph`. |
| `src/graph/mod.rs` | Central `Graph` struct, lifecycle (`new`, `load_or_create`, `clear`, `backup`), built-in function registry, WAL replay, write executors, expression evaluators, and cursor management. |
| `src/graph/types.rs` | `IndexType`, `IndexMap`, and `WalEntry` enum definitions. |
| `src/graph/element.rs` | Runtime `GraphElement` enum, `EvalValue<'a>` borrowed scalar type, type coercion, comparison operators, and cached regex matching. |
| `src/graph/result_set.rs` | Columnar `ResultSet` container (`IndexMap<String, Vec<GraphElement>>`) and row manipulation utilities. |
| `src/graph/storage.rs` | `ItemStorage<T>` (`Memory` vs `Disk`), `DiskStorage<T>` LRU-cached record file, and streaming `deserialize_items`. |
| `src/graph/snapshot.rs` | `LoadedGraph` custom serde deserializer that reconstructs `LabelIndex` and transaction clock in one pass during snapshot loading. |
| `src/graph/runtime.rs` | Derived runtime state: `LabelIndex`, `AdjacencyCache`, `Runtime`, schema/plan cache invalidation, and `cached_plan`. |
| `src/graph/index.rs` | Single-property and composite index maintenance, numeric-string equivalence cache, and B-tree range / hash exact lookups. |
| `src/graph/optimizer.rs` | Cost-based query optimizer: index seek selection, path reversal, join ordering, `Apply`/`PropertyJoin` choice, predicate pushdown, and `NONE(n IN nodes(p) ...)` path-label exclusion lowering. |
| `src/graph/pipeline.rs` | Push-based row-at-a-time streaming execution engine (`Pipeline`), visitor control flow, operator profiling, and cancellation checks. |
| `src/graph/bound.rs` | Slot-bound expressions (`BoundExpr`), conditions (`BoundCondition`), and projections (`BoundProjection`) with reusable row buffers. |
| `src/graph/expand.rs` | Bound-target reverse expansion optimization (`visit_bound_target_expand`). |
| `src/graph/join.rs` | Hash key normalization (`hash_key_value`) and `NodePropertyHashJoin` batch executor. |
| `src/graph/reduce.rs` | Incremental projection state (`ProjectionState`): grouped aggregation accumulators, streaming `DISTINCT`, and bounded Top-K `BinaryHeap` sorting. |
| `src/graph/paths.rs` | Compact path traversal (`visit_path`) and `nodes(p)` extraction. |
| `src/graph/union.rs` | Static column schema validator (`validate`) and streaming `UNION` / `UNION ALL` executor with structural deduplication. |
| `src/raft/` | Optional OpenRaft integration (`app.rs`, `network.rs`, `server.rs`, `store.rs`). |
| `src/neo4j/` | Offline Neo4j 4.x/5.x binary `.dump` importer (`archive.rs`, `store.rs`, `decode.rs`, `value.rs`, `snapshot.rs`). |
| `src/bin/` | CLI utilities: `import_neo4j`, `import_csv`, `export_csv`, `import_json`, `export_json`. |
| `console.html` / `index.html` | Remote HTTP query console and local WASM REPL, both with `vis-network` graph rendering. |
| `scripts/` | Helper shell scripts (`run_cluster.sh`, `test_query.sh`, `biggraph.sh`). |

### Cargo Feature Flags & Targets

`Cargo.toml` configures crate types `["cdylib", "rlib"]` (supporting both native linking and `wasm-pack` WebAssembly output) and three optional features:

| Feature | Dependencies Enabled | Purpose |
| :--- | :--- | :--- |
| `cluster` | `openraft`, `openraft-memstore`, `async-trait`, `reqwest`, `clap`, `env_logger` | Switches `src/main.rs` into a Raft cluster node accepting `--id` and `--addr`. |
| `export-import` | `flate2`, `zstd`, `tar`, `memmap2`, `tempfile` | Enables the `yagdb::neo4j` module and the five `import_*` / `export_*` CLI binaries. |
| `dhat-heap` | `dhat` (already a base dep; feature enables global allocator) | Installs `dhat::Alloc` as `#[global_allocator]` and activates heap profiling in `main()`. |

When targeting `wasm32`, Tokio, Axum, TLS, JWT auth, disk storage, WAL files, and `std::time::Instant` are conditionally compiled out via `#[cfg(not(target_arch = "wasm32"))]`.

---

## 3. Core Data Model & Type System

### Graph Entities (`Node` and `Edge`)

Both entities live in `src/node.rs` and `src/edge.rs` and are indexed by their `usize` position inside `Graph.nodes` and `Graph.edges`:

```rust
pub struct Node {
    pub id: String,                                  // UUIDv4 (or source ID from Neo4j import)
    pub labels: Vec<usize>,                          // Interned label IDs
    pub edges: Vec<usize>,                           // Incident edge indices (both in & out)
    pub properties: HashMap<String, PropertyValue>,
    pub deleted: bool,                               // Soft-delete tombstone
    pub created_by: u64,                             // Creating transaction ID (MVCC)
    pub deleted_by: Option<u64>,                     // Deleting transaction ID (MVCC)
}

pub struct Edge {
    pub id: String,
    pub labels: Vec<usize>,                          // Interned relationship type IDs
    pub start: usize,                                // Source node index
    pub end: usize,                                  // Target node index
    pub properties: HashMap<String, PropertyValue>,
    pub deleted: bool,
    pub created_by: u64,
    pub deleted_by: Option<u64>,
}
```

Key invariants:
- **Shared label namespace**: `Graph.labels: RwLock<HashMap<String, usize>>` assigns monotonically increasing `usize` IDs starting at `0` for both node labels and relationship types. Unlabeled created nodes default to `"Node"`; unlabeled created edges default to `"Rel"`.
- **Bidirectional adjacency**: When `Graph::add_edge` creates an edge from `start` to `end`, it pushes the new `edge_idx` onto both `nodes[start].edges` and `nodes[end].edges`. (For a self-loop created via Cypher, `edge_idx` is pushed twice; `Runtime::adjacency` deduplicates consecutive identical edge IDs, and `Runtime::relationship_edges` suppresses duplicate visits during undirected traversal.)
- **Append-only tombstones**: Deleting a node or edge marks `deleted = true` and records `deleted_by = Some(txid)`. Indices are never shifted, preserving referential integrity of all stored `usize` pointers in `Node.edges`, `Edge.start`, `Edge.end`, and property indexes.

### Stored Properties (`PropertyValue`)

Defined in `src/property.rs`:

```rust
pub enum PropertyValue {
    Boolean(bool),
    Number(f64),
    String(String),
    Date(chrono::NaiveDate),
    DateTime(chrono::DateTime<chrono::Utc>),
}
```

To allow `PropertyValue` to serve as keys in both `HashMap` (hash indexes and hash joins) and `BTreeMap` (B-tree indexes), YAGDB implements `Eq`, `Ord`, and `Hash` manually:
- **Cross-type ordering**: Variants are ordered by a numeric `type_index`: `Boolean (0) < Number (1) < String (2) < Date (3) < DateTime (4)`.
- **Floating-point total order & equality**: `NaN == NaN` for `Eq`, and `NaN` sorts `Less` than all non-`NaN` numbers in `Ord`.
- **Signed-zero normalization**: `-0.0` is normalized to `0.0` before calling `.to_bits().hash(state)` so `-0.0` and `+0.0` hash identically.

### Runtime Values (`GraphElement` and `EvalValue`)

During query execution (`src/graph/element.rs`), expressions produce `GraphElement` values—a superset of `PropertyValue` that includes graph references and composite structures:

- `Node(usize)` / `Edge(usize)`: compact entity handles.
- `EdgeArray(Vec<usize>)`: ordered list of edge IDs produced by variable-length hops (`-[r*1..3]->`) and `shortestPath(...)`.
- `Path(Vec<GraphElement>)`: compact alternating sequence `[Node, Edge|EdgeArray, Node, ...]`. Intermediate nodes inside an `EdgeArray` segment are reconstructed on demand by `Graph::visit_path` (`src/graph/paths.rs`).
- `List(Vec<GraphElement>)` / `Map(HashMap<String, GraphElement>)`: nested collections. `Hash` on `Map` sorts keys before hashing so equal maps hash identically regardless of iteration order.
- Scalar values (`Number`, `String`, `Boolean`, `Date`, `DateTime`) and `Null`.

For comparisons and sorting, `EvalValue<'a>` avoids unnecessary string allocations by storing `Cow<'a, str>`. Its comparison semantics (`EvalValue::compare`) implement:
- **Null propagation**: Comparing `Null` against anything yields `false` in `EvalValue::compare` (and `None` / unknown in three-valued `BoundCondition`).
- **Numeric-string coercion**: Comparing a `Number` with a `String` attempts `str::parse::<f64>()` and compares numerically if valid (e.g., `1 = '01'` evaluates to `true`, while `'01' = '1'` compares lexicographically as `false`).
- **Entity identity**: When comparing two variables where at least one is a `Node` or `Edge` with `=` or `<>`, `GraphElement::compare_identity` compares internal entity IDs directly rather than formatting strings.
- **Regex caching (`=~`)**: Uses a `thread_local!` 100-entry `LruCache<String, regex::Regex>` to avoid recompiling regular expressions on every row.

### Columnar `ResultSet`

Intermediate query results use a Structure-of-Arrays (columnar) container in `src/graph/result_set.rs`:

```rust
pub struct ResultSet {
    pub columns: indexmap::IndexMap<String, Vec<GraphElement>>,
    pub rows: usize,
}
```

- Using `IndexMap` preserves deterministic column order and enables O(1) numeric slot access (`get_index(slot)`) in `BoundExpr` / `BoundProjection`.
- All columns are kept strictly aligned to `self.rows`; newly introduced columns are backfilled with `GraphElement::Null`, and missing values in pushed rows are padded with `Null`.
- `ResultSet::get(row_idx, col_name)` treats `GraphElement::Null` as `None`, simplifying null checks throughout the engine.
- `retain_rows` compacts surviving rows in place using column-wise element swaps followed by `truncate`, avoiding full-table reallocation during batch filtering.

---

## 4. Storage Engine, Persistence & Crash Recovery

### `ItemStorage<T>` Abstraction

Defined in `src/graph/storage.rs`, both `Graph.nodes` and `Graph.edges` are stored behind `ItemStorage<T>`:

```rust
pub enum ItemStorage<T: Serialize + DeserializeOwned + Clone> {
    Memory(parking_lot::RwLock<Vec<parking_lot::RwLock<T>>>),
    #[cfg(not(target_arch = "wasm32"))]
    Disk(parking_lot::RwLock<DiskStorage<T>>),
}
```

#### Memory Mode (Default)
- Uses a two-tier locking strategy: an outer `RwLock<Vec<...>>` protects vector growth (`push_item`), while each element has its own inner `RwLock<T>`.
- `with_item(index, f)` acquires a shared read lock on the vector and a shared read lock on the record—zero clones during property reads or traversals.
- `with_mut_item(index, f)` acquires a shared read lock on the vector and an exclusive write lock only on the target record, allowing concurrent in-place mutations to disjoint nodes or edges without cloning the struct.

#### Disk Mode (`YAGDB_DISK_STORAGE`)
- Activated at startup if the `YAGDB_DISK_STORAGE` environment variable is set (calling `Graph::enable_disk_storage("nodes.bin", "edges.bin")`).
- `DiskStorage<T>` stores records in an append-only `bincode` file (`File`), keeping an in-memory `offsets: Vec<u64>` table mapping record index to byte offset.
- **Read-through LRU cache**: Holds up to `capacity` (default `10,000`) records as `HashMap<usize, Arc<T>>` tracked by an `LruCache<usize, ()>`. `with_item` borrows the `Arc<T>` directly without cloning.
- **Append-on-update**: `push` and `update` seek to EOF, serialize the record via `bincode::serialize_into`, call `file.sync_data()`, update `offsets[index]`, and insert the new `Arc<T>` into the cache. Old record versions remain in the file (no online compaction).

### Binary Snapshots & Single-Pass Decoding

`Graph` implements `Serialize` over exactly four fields—`nodes`, `edges`, `labels`, `indices`—skipping all runtime caches, locks, metrics, cursors, and WAL handles (`#[serde(skip)]`).

On deserialization, `#[serde(from = "snapshot::LoadedGraph")]` (`src/graph/snapshot.rs`) intercepts decoding:
1. `ItemStorage<T>`'s `deserialize_items` streams records from `bincode` directly into `Vec<RwLock<T>>`. Initial vector preallocation is capped at `1 MiB / size_of::<RwLock<T>>()` to prevent an invalid or adversarial snapshot header from causing an immediate OOM allocation.
2. As each `Node` is decoded, `load_nodes` feeds it to `LabelIndex::push` (recording all non-deleted node memberships) and updates the maximum observed transaction timestamp (`created_by` / `deleted_by`).
3. As each `Edge` is decoded, `load_edges` similarly tracks the maximum edge timestamp.
4. `From<LoadedGraph> for Graph` constructs a ready-to-serve `Graph` with `clock_ready = true`, `next_txid = max_clock + 1`, and a populated `LabelIndex`—requiring zero post-load rescans and zero changes to the snapshot file format.

### Write-Ahead Log (WAL) & Recovery Lifecycle

Every graph mutation calls `Graph::log_wal(&WalEntry)` (`src/graph/mod.rs`), which:
1. Calls `self.note_mutation(entry)` to keep derived runtime caches and composite indexes synchronized.
2. Serializes the `WalEntry` with `bincode`.
3. Writes a 4-byte little-endian length prefix (`u32`) followed by the serialized payload to `wal.bin`.
4. Calls `file.sync_data()` to flush the entry to disk.

The 13 `WalEntry` variants (`src/graph/types.rs`) are:
- `AddLabel`, `AddNode`, `AddEdge`
- `CreateIndex`, `DropIndex`
- `SetNodeProperty`, `RemoveNodeProperty`, `SetNodeLabel`, `RemoveNodeLabel`
- `SetEdgeProperty`, `RemoveEdgeProperty`
- `DeleteNode`, `DeleteEdge`

#### Startup Recovery (`Graph::load_or_create`)

```mermaid
flowchart LR
    A["Open graph.bin<br/>(if exists)"] --> B["Single-pass bincode decode<br/>(builds LabelIndex & clock)"]
    B --> C["Read wal.bin<br/>frame by frame"]
    C --> D["Apply each WalEntry<br/>(entities, labels, single indexes)"]
    D --> E["Ensure LabelIndex &<br/>rebuild composite indexes"]
    E --> F{"WAL non-empty<br/>or missing?"}
    F -- "Yes" --> G["Write graph.bin.tmp + sync_data<br/>Atomic rename -> graph.bin<br/>Truncate & sync wal.bin"]
    F -- "No" --> H["Open wal.bin in append mode"]
    G --> H
```

If `wal.bin` ends with a partial/torn frame (`read_exact` fails), replay stops cleanly at the last complete entry. Once replayed, YAGDB checkpoints the full state atomically using a temporary file (`graph.bin.tmp`) and `std::fs::rename`, then truncates `wal.bin` before opening it for append.

---

## 5. Runtime Caches, Indexing & MVCC Concurrency

### Derived Runtime State (`src/graph/runtime.rs`)

All transient acceleration structures live inside `Graph.runtime: Runtime`:

| Structure | Implementation | Maintenance & Invalidation |
| :--- | :--- | :--- |
| **Label Membership Directory** (`labels`) | `RwLock<Option<LabelIndex>>` mapping `label_id -> Arc<Vec<usize>>` of live node IDs. | Built during snapshot decode or lazily on first scan. Incrementally updated on `add_node` via copy-on-write (`Arc::make_mut`). Invalidated on `SetNodeLabel`, `RemoveNodeLabel`, and `DeleteNode`. |
| **Adjacency Cache** (`adjacency`) | `Mutex<AdjacencyCache>` bounded LRU of `4,096` entries and at most `1,000,000` total cached edge IDs, keyed by `(node_id, incoming: bool, label: Option<usize>)`. | Populated on first traversal from a node. On `AddEdge`, increments `adjacency_version: AtomicU64` and evicts affected `(start, false, ...)` and `(end, true, ...)` keys. Version check prevents stale concurrent fills. Stores IDs only; deletion/MVCC visibility is always re-checked during traversal. |
| **AST Cache** (`Graph.ast_cache`) | `RwLock<IndexMap<String, Query>>`, capped at `1,000` entries (FIFO eviction via `shift_remove_index(0)`). | Caches parsed Cypher ASTs keyed by raw query string. |
| **Compiled Plan Cache** (`plans`) | `Mutex<LruCache<String, Arc<QueryPlan>>>`, capped at `1,000` entries, guarded by `schema: AtomicU64`. | Caches fully planned, optimized, and validated `QueryPlan`s. Cleared and `schema` incremented whenever a new label is added or an index is created/dropped. |
| **Numeric-String Directory** (`numeric_strings`) | `Mutex<HashMap<(usize, String), Arc<BTreeMap<PropertyValue, Vec<usize>>>>>` | Lazily indexes numeric-looking `String` values inside a property index under their parsed `f64` value so non-strict `WHERE` equality and range seeks match `'30'` against `30`. Invalidated selectively per `(label, property)` on mutations. |
| **Composite Reverse Map** (`composite_keys`) | `Mutex<Option<HashMap<(usize, String), HashMap<usize, PropertyValue>>>>` | Maps `(label, composite_prop_spec) -> (node_id -> current composite key)` so updating a single property of a node can remove its old composite posting in O(1) without scanning the index. |

> **Direct-storage contract**: Because `Graph.nodes` and `Graph.edges` are `pub`, embedded Rust callers that mutate storage directly (bypassing Cypher/API helpers) must call `graph.invalidate_caches()` afterward to reset all derived structures and the transaction clock.

### Property Indexing (`src/graph/index.rs`)

YAGDB supports two index implementations per `(label_id, property_spec)`:
- **`IndexType::Hash`**: `HashMap<PropertyValue, Vec<usize>>` — supports exact equality lookups (default for `CREATE INDEX ON ...`).
- **`IndexType::BTree`**: `BTreeMap<PropertyValue, Vec<usize>>` — supports both exact equality lookups and ordered range scans (`<`, `<=`, `>`, `>=`).

#### Composite Indexes
Syntax: `CREATE HASH INDEX ON :Identifier(type, value)` or `CREATE BTREE INDEX ON :Label(a, b)`.
- The parser joins the column names with a comma (`"type,value"`).
- A node is indexed only if it possesses **all** constituent properties.
- Composite keys are normalized (numeric strings converted to `Number`, `-0.0` to `0.0`) and encoded as a canonical JSON array wrapped in `PropertyValue::String` (e.g., `["email","a@b.com"]`).
- When any constituent property, node label, or deletion state changes, `note_mutation` triggers `refresh_composite_node(node_id)`, removing the prior composite posting via `composite_keys` and inserting the new one if the node still matches.

#### Strict vs. Non-Strict Index Seeks
- Inline node pattern constraints (`MATCH (n:Person {age: 30})`) require exact type equality (`strict = true`), probing only the exact `PropertyValue`.
- `WHERE` predicates (`MATCH (n:Person) WHERE n.age = 30` or `WHERE n.age >= 20`) allow numeric-string coercion (`strict = false`). When probing with a `Number`, `index_candidates` also probes the lazy `numeric_strings` `BTreeMap`; when probing with a numeric `String`, it also probes the main index under the parsed `Number`.
- If an index is concurrently dropped while a compiled plan is running, `index_candidates` falls back gracefully to `label_members(label)`, leaving residual pattern and filter checks to enforce correctness.

### Concurrency Control & MVCC Snapshot Isolation

- **Transaction IDs**: Each query execution calls `ensure_transaction_clock()` (guaranteeing `next_txid` exceeds every entity's `created_by`/`deleted_by`) and atomically allocates a `txid = self.next_txid.fetch_add(1, SeqCst)`.
- **Visibility rule**:
  - Created entities record `created_by = txid`.
  - Soft-deleted entities set `deleted = true` and `deleted_by = Some(txid)`.
  - During `node_matches` and pipelined `visit_hops`, an entity is visible only if `!deleted && created_by <= txid && !deleted_by.is_some_and(|d| d <= txid)`.
- **Cooperative Query Cancellation**: On native targets, `Graph.cancel_flag: RwLock<Arc<AtomicBool>>` is checked inside scans, joins, path hops, `NONE` evaluations, and pipeline steps. When `true`, execution aborts with `Err("Query cancelled")`.

---

## 6. Cypher Language & Parser

The parser (`src/parser.rs`) is built with `nom 7.1.3` combinators. The top-level entrypoint `parse_query` enforces `all_consuming` parsing so trailing garbage always produces a parse error.

### Supported Query Prefixes & Composition

- `EXPLAIN <query>`: Compiles and optimizes the query and returns the pretty-printed `QueryPlan` without executing it.
- `PROFILE <query>`: Executes the query while recording per-operator row counts and memory-retention metrics, returning `{ "profile": "...", "results": [...] }`.
- `<branch1> UNION [ALL | DISTINCT] <branch2> ...`: Combines independent branches returning identical column sets.

### Supported Clauses

| Clause | Syntax Highlights | AST Variant |
| :--- | :--- | :--- |
| **MATCH** | `MATCH p = (a:Label {k: v})-[r:TYPE*1..3]->(b) WHERE ... [SKIP n] [LIMIT m]` | `Clause::Match(false, paths, cond, skip, limit)` |
| **OPTIONAL MATCH** | Left outer match; preserves incoming rows with `Null` bindings when unmatched. | `Clause::Match(true, paths, cond, skip, limit)` |
| **CREATE** | Creates nodes, relationships, and multi-hop paths; reuses already-bound node variables. | `Clause::Create(paths)` |
| **MERGE** | Matches each path against the current row; if unmatched, creates the path. | `Clause::Merge(paths)` |
| **SET** | `SET n.prop = expr`, `SET n:Label`, `SET n = {map}` (replace all props), `SET n += {map}` (merge props). Works on nodes and edges. | `Clause::Set(Vec<SetItem>)` |
| **REMOVE** | `REMOVE n.prop`, `REMOVE r.prop`, `REMOVE n:Label`. | `Clause::Remove(Vec<RemoveItem>)` |
| **DELETE** | Soft-deletes bound nodes and/or edges (`DELETE n, r`). | `Clause::Delete(Vec<String>)` |
| **WITH** | Pipes intermediate projected/aggregated/sorted/paginated rows to subsequent clauses. | `Clause::With(distinct, items, order, skip, limit)` |
| **RETURN** | Final projection (`*`, variables, properties, expressions, functions, aggregates, `AS` aliases), `DISTINCT`, `ORDER BY ... [ASC|DESC]`, `SKIP`, `LIMIT`. | `Clause::Return(distinct, items, order, skip, limit)` |
| **UNWIND** | Expands a list expression into one row per element (`UNWIND [1, 2, 3] AS x`). | `Clause::Unwind(Vec<ProjectionItem>)` |
| **CALL** | Executes a correlated subquery block (`CALL { ... }`) per incoming row and merges returned columns. | `Clause::Call(Box<Query>)` |
| **CREATE INDEX** | `CREATE [HASH \| BTREE] INDEX ON :Label(prop1 [, prop2, ...])` (defaults to `HASH`). | `Clause::CreateIndex { label, property, index_type }` |
| **DROP INDEX** | `DROP INDEX ON :Label(prop1 [, prop2, ...])`. | `Clause::DropIndex { label, property }` |

### Relationship Directions & Path Patterns

- **Outgoing**: `-[...]->` (`RelDirection::Outgoing`)
- **Incoming**: `<-[...]-` (`RelDirection::Incoming`)
- **Undirected**: `-[...]-` or `--` (`RelDirection::Undirected`)
- **Variable-length**: `[*]` (min 1, unbounded), `[*n]` (exact `n`), `[*min..]` (min to unbounded), `[*..max]` (1 to `max`), `[*min..max]`.
- **Shortest path**: `shortestPath((a)-[*1..5]->(b))` sets `Path.shortest_path = true`.

### Expression & Condition Precedence

**Expressions** (highest to lowest precedence):
1. `primary_expression`: `NONE(var IN list WHERE cond)`, `(expr)`, string/number/boolean literals, `var.prop`, `func(args...)`, `$param`, `var`, `[list]`, `{map}`.
2. `power_expression`: `^` (right-associative).
3. `factor_expression`: `*`, `/`, `%` (left-associative; division/modulo by `0.0` produces `Null`).
4. `math_expression`: `+`, `-` (left-associative; `+` performs string concatenation when both operands are strings, or numeric addition when both are numbers).

**Conditions** (highest to lowest precedence):
1. `condition_base`: `EXISTS { <subquery> }`, `NOT <cond>`, `<expr> IS NOT NULL`, `<expr> IS NULL`, `<expr> <op> <expr>` (`=`, `!=`, `<>`, `>`, `>=`, `<`, `<=`, `=~`, `STARTS WITH`, `ENDS WITH`, `CONTAINS`, `IN`), `var:Label`, `(<cond>)`, boolean `<expr>`.
2. `condition_and`: `AND` (left-associative).
3. `condition_or`: `OR` (left-associative).

### Built-in Functions & Aggregates

| Category | Functions |
| :--- | :--- |
| **Graph Introspection** | `nodes(path)` (all nodes in path order including variable-length intermediates), `labels(node)`, `type(rel)`, `id(entity)` |
| **Aggregates** | `COUNT(*)` / `COUNT(expr)`, `SUM(expr)`, `AVG(expr)`, `MIN(expr)`, `MAX(expr)`, `COLLECT(expr)`, `UNIQUE(expr)` |
| **Math** | `abs`, `round`, `ceil`, `floor`, `sqrt`, `sin`, `cos`, `tan`, `log` (natural log), `exp`, `power(base, exp)`, `rand()` |
| **String** | `toLower`, `toUpper`, `substring(s, start, len)`, `split(s, delim)`, `replace(s, search, repl)`, `trim`, `ltrim`, `rtrim`, `size(s \| list)` |
| **Temporal** | `date()` / `date('YYYY-MM-DD')`, `datetime()` / `datetime('RFC3339')` |
| **Type Conversion & Utility** | `toInteger`, `toFloat`, `toString`, `toBoolean`, `coalesce(...)`, `exists(expr)` |

Embedded Rust users can register custom scalar functions at runtime via `graph.register_function(name, Arc::new(|args: &[GraphElement]| -> Result<GraphElement, String> { ... }))`. Function lookup is case-insensitive.

---

## 7. Query Planning, Optimization & Schema Validation

Compilation happens inside `Graph::cached_plan` (`src/graph/runtime.rs`) in four stages:
1. **Parse** (or retrieve from `ast_cache`).
2. **Initial Plan Construction** (`QueryPlanner::plan_query` in `src/planner.rs`).
3. **Cost-Based Optimization** (`Graph::optimize_plan` in `src/graph/optimizer.rs`).
4. **Static Schema Validation** (`union::validate` in `src/graph/union.rs`).

### Plan Operator Algebra (`PlanNode`)

| Operator | Description |
| :--- | :--- |
| `FullNodeScan` | Scans every node slot `0..nodes.len_items()` matching optional inline properties. |
| `NodeLabelLookup` | Scans compact live node IDs from `LabelIndex` for a given label. |
| `NodeIndexLookup` | Exact lookup on a single property index with a compile-time literal value. |
| `NodeIndexSeek` | Generalized index seek supporting dynamic/parameterized equalities, composite keys, and B-tree lower/upper range bounds. |
| `PathExpand` | Forward single-hop or variable-length DFS expansion from `source_node_pattern` to `target_node_pattern`. |
| `ReverseExpand` | Reverse expansion anchored at the selective end of a path, traversing edges in `rel_pattern.direction.reversed()`. |
| `ShortestPath` | BFS shortest-path search between `source_node_pattern` and `target_node_pattern`. |
| `Filter` | Evaluates a `PlannedCondition` row-by-row (e.g., pushed-down `WHERE` predicates or `RelationshipsUnique`). |
| `Apply` | Nested-loop correlated join: evaluates `right` for each row emitted by `left`. |
| `HashJoin` | Equi-join on shared variable names across comma-separated patterns. |
| `PropertyJoin` | Hash join between two independent pattern branches on arbitrary pure `WHERE` equality expressions. |
| `NodePropertyHashJoin` | Hash join pairing an incoming row stream with a single-node lookup on `WHERE` property equalities. |
| `CrossProduct` | Cartesian product of two independent subplans (checking compatibility on any overlapping bindings). |
| `Union` / `Intersect` | Set-combination operators within a `PlanNode` tree. |

Note on memory efficiency: inside `ExecutionStep::Match`, both `PlanNode` and `PlannedCondition` are heap-boxed (`Option<Box<...>>`), shrinking `ExecutionStep` from 504 bytes down to 104 bytes for better cache locality.

### Initial Logical Planning (`src/planner.rs`)

- Extracts `AND`-ed `var.prop = <literal>` equalities from `WHERE` to select `NodeIndexLookup` when an index exists.
- Injects `PlannedCondition::RelationshipsUnique` whenever a path contains multiple edges, a variable-length segment, or multiple comma-separated paths with edges—enforcing Cypher's relationship-uniqueness semantics within a `MATCH` clause.
- Pushes `RETURN` `SKIP + LIMIT` down into an immediately preceding `MATCH` (when there is no `DISTINCT`, `ORDER BY`, `WHERE`, or aggregation).

### Cost-Based Optimization (`src/graph/optimizer.rs`)

`Graph::optimize_steps` walks the query steps while maintaining the set of currently `bound` variables and transforms every `MATCH` (plus nested `CALL`, `EXISTS`, `NONE`, and `UNION` branches):

#### 1. Scoped Anonymous Variable Naming
Assigns globally distinct synthetic names (`_anon_{scope}_start`, `_anon_{scope}_rel_{i}`, `_anon_{scope}_node_{i}`) so multi-pattern and subquery anonymous nodes never collide.

#### 2. Path-Label Exclusion Lowering (`lower_path_label_exclusions`)
When a `MATCH` has a `WHERE` conjunct of the form:
```cypher
MATCH p = (a)-[:R]->(b)-[:R]->(c)
WHERE NONE(n IN nodes(p) WHERE n:Ignore OR n:POBox)
```
and `p` is a **fixed-length**, non-`shortestPath` pattern with no variable-length segments or shadowed path name, the optimizer:
1. Flattens any `AND` conjuncts inside `NONE`'s predicate and drops pure outer conjuncts that are already proven by the outer `WHERE` conjunction (e.g., repeated correlation conditions).
2. Verifies the remaining predicate is purely a boolean combination (`AND`, `OR`, `NOT`, literals) of `HasLabel` checks on the iterator variable `n`.
3. Rewrites the single post-path `NONE(...)` filter into one `NOT <label-expr>` conjunct per node in the path (`a`, `b`, `c`, including anonymous nodes).

Combined with predicate pushdown, each node's exclusion check runs immediately as that node is bound, pruning excluded branches before expanding downstream hops. Complex `NONE` predicates (properties, functions, variable-length paths, `shortestPath`, unproven correlations) retain the original `NONE` filter unchanged to guarantee exact three-valued semantics.

#### 3. Index Seek Selection & Cost Model (`choose_seek`)
For every labeled node pattern, the optimizer collects:
- Inline pattern properties (`strict = true`) and pure `WHERE` equality predicates whose RHS variables are already bound (`strict = false`).
- Pure `WHERE` range bounds (`<`, `<=`, `>`, `>=`) for single-property `BTree` indexes.

It scores every applicable index (including composite indexes where all constituent keys have equalities) using:
- **Literal equality seek**: exact posting list length `index.exact(&key).len().max(1)`.
- **Dynamic/parameterized equality seek**: `index.average_posting_length()` (average of the first 32 posting lists).
- **B-tree range seek**: `(average_posting_length * distinct_values) / 3 + 1`.

Tie-breaking prefers lower cost, then more composite equality columns, then lexicographic property name.

#### 4. Selective Anchor Selection & Path Reversal (`optimized_path`)
For non-`shortestPath` patterns, `node_cost` estimates cardinality for both endpoints:
- Already bound in outer scope: cost `1`
- Index seek available: seek cost
- Labeled scan: `label_members(label).len()`
- Unlabeled scan: `nodes.len_items()`

If the target endpoint has a strictly lower cost than the start endpoint, the optimizer builds the plan in reverse: anchoring on the target endpoint and chaining `ReverseExpand` operators back toward the start node (with `RelationshipsUnique` filters preserved).

#### 5. Greedy Multi-Path Join Ordering & Operator Choice
When a `MATCH` contains multiple comma-separated patterns, the optimizer greedily selects the next pattern minimizing `(disconnected_penalty, path_cost)`:
- Patterns connected to already-available variables (by shared variable or a `WHERE` equality predicate) are always chosen before disconnected patterns.
- Two subplans are combined via:
  - **`Apply`** if they share variables or the right side depends on left-side bindings (e.g., parameterized `NodeIndexSeek` probing left-side properties).
  - **`PropertyJoin`** if they are independent but linked by one or more pure `WHERE` equality expressions (removing those consumed equalities from residual predicates).
  - **`CrossProduct`** if completely independent.
- A first single-node pattern with `WHERE` property equalities against outer-scope variables is wrapped in **`NodePropertyHashJoin`**.

#### 6. Predicate Pushdown (`push_filter`)
Pure conjuncts whose required variables are satisfied by a subplan are pushed as deep as possible—past `PathExpand` and `ReverseExpand` operators—so filtering happens immediately after the relevant variable is bound. (Pushdown does not cross a `PathExpand` whose target is already bound in outer scope, preserving the bound-target expansion optimization.)

#### 7. `WITH` Limit Pushdown
If a `RETURN` has `LIMIT` (no `DISTINCT`, `ORDER BY`, or aggregates) and is immediately preceded by `WITH`, the optimizer propagates `skip + limit` down into the `WITH` clause's limit.

### Compile-Time Schema Validation (`src/graph/union.rs::validate`)

Before caching a plan, `validate` walks every step (and recursively into `CALL`, `EXISTS`, `NONE`, and `UNION` branches) tracking the set of in-scope column names:
- Ensures every `UNION` branch ends with a `RETURN` clause.
- Expands `RETURN *` against the tracked scope and verifies all `UNION` branches produce the exact same set of output column names, failing fast even if a branch would yield zero rows at runtime.

---

## 8. Query Execution Engine

### Hybrid Dispatch (`execute_query_plan`)

`Graph::execute_query_plan` (`src/graph/mod.rs`) scans `plan.steps` and groups maximal contiguous runs of **pipelineable** steps (`pipeline::can_pipeline`):
- **Pipelineable**: `Match(_, Some(_), ..)`, `Unwind`, and `With` / `Return` (except unbounded `ORDER BY` without `DISTINCT` or aggregates, which falls back to the batch path).
- **Non-pipelineable (Materializing)**: `Create`, `Merge`, `Set`, `Remove`, `Delete`, `Call`, `CreateIndex`, `DropIndex`, and unbounded plain `ORDER BY`.

If `plan.unions` is non-empty, execution delegates directly to `Graph::execute_union`.

### Push-Based Streaming Pipeline (`src/graph/pipeline.rs`)

```mermaid
flowchart LR
    IN["Seed / Upstream Row"] --> S0["Step 0: MATCH<br/>(visit_plan -> Filter -> Window)"]
    S0 -- "RowVisitor(&ResultSet)" --> S1["Step 1: UNWIND<br/>(emit 1 row per item)"]
    S1 -- "RowVisitor(&ResultSet)" --> S2["Step 2: WITH / RETURN<br/>(BoundProjection -> ProjectionState -> Window)"]
    S2 -- "RowVisitor(&ResultSet)" --> SINK["JSON Buffer /<br/>SSE mpsc::Sender /<br/>Cursor ResultSet"]
    SINK -. "Break(()) on LIMIT or disconnect" .-> S0
```

Key mechanics:
- **Zero-allocation control flow**: Every operator pushes single-row `ResultSet`s downstream via `RowVisitor<'a> = dyn FnMut(&ResultSet) -> Result<ControlFlow<()>, String>`. Returning `Ok(Break(()))` unwinds the entire upstream call stack immediately.
- **Per-step `Window { skip, remaining }`**: Each step in the pipeline tracks its own `SKIP` and `LIMIT` counters. A `LIMIT 0` anywhere in a read-only pipeline short-circuits before scanning a single node.
- **Lazy scan caching (`Pipeline.lookups`)**: On a single-pass scan (`visits == 1`), `lookup_next` streams directly from `LabelIndex`'s `Arc<Vec<usize>>` or `0..nodes.len_items()` without copying IDs. Only if a nested loop (`CrossProduct` / `Apply`) revisits the same scan (`visits >= 2`) does it lazily populate a compact `Vec<usize>` of matching node IDs.
- **Slot-bound operators (`src/graph/bound.rs`)**:
  - `BoundExpr` resolves variable names to `IndexMap` slot indices on first encounter and verifies the slot key matches (falling back to name lookup if an optional/nullable schema reorders columns).
  - `BoundCondition` compiles `PlannedCondition` trees once per plan pointer address, resolving label names to `usize` IDs upfront and implementing strict Kleene three-valued logic (`Option<bool>`).
  - `BoundProjection` writes projected values into a recycled single-row `ResultSet` template (`buffer: RefCell<Option<ResultSet>>`) to minimize per-row allocations.

### Graph Traversal & Path Operators

1. **Bound-Target Reverse Expansion (`src/graph/expand.rs`)**:
   - When executing `PathExpand` for a fixed-length relationship whose `target_node_pattern` is already bound in the incoming row and whose `source` is a simple lookup (`FullNodeScan`, `NodeLabelLookup`, or `NodeIndexLookup`), `visit_bound_target_expand` skips scanning the source entirely.
   - Instead, it validates the bound target node, traverses `relationship_edges(target_id, rel.direction.reversed(), rel_label)`, checks edge/source constraints, and emits matching rows directly.
2. **DFS Expansion (`Pipeline::visit_hops`)**:
   - Handles both fixed-length hops (`min=1, max=1`) and variable-length hops (`*min..max`), as well as reversed hops (`incoming = true` for `ReverseExpand`).
   - Maintains a mutable `path: Vec<usize>` stack of visited edge IDs and skips any edge already in `path` (Cypher relationship uniqueness). For reversed variable-length segments, reverses `path` when constructing `GraphElement::EdgeArray` so edge order matches the query's left-to-right direction.
   - Supports zero-length hops (`*0..n`) even if the specified relationship type does not exist in `Graph.labels`.
3. **BFS Shortest Path (`PlanNode::ShortestPath`)**:
   - Executed per source node using a `VecDeque<(node_id, dist, path_edges)>` and a `visited: HashMap<usize, usize>` distance map.
   - Stops at the first target match with `dist >= min_len`. Unbounded `shortestPath` defaults to a maximum depth of `15`.
4. **Compact Path Materialization (`bind_paths` & `src/graph/paths.rs`)**:
   - Bound path variables (`p = ...`) store `[start_node, edge_or_edge_array, next_node, ...]`.
   - `visit_path` walks each segment—expanding `EdgeArray` IDs by following `Undirected.target(edge.start, edge.end, current)`—to power `nodes(p)` and canonical `UNION` deduplication.

### Join Operators

- **`HashJoin`** (shared variables): Builds `HashMap<Vec<GraphElement>, Vec<usize>>` on the right (pipelined) or smaller (batch) side, streams the probe side, verifies `compatible()` on non-join columns, and emits merged rows.
- **`PropertyJoin`** (independent patterns with `WHERE` equalities): Uses `Pipeline::estimate()` to build a hash table on the smaller estimated side. Keys are normalized via `hash_key_value` (in `src/graph/join.rs`) so numeric strings and numbers land in the same bucket; every hash match is then verified using exact `EvalValue::compare(&CompareOp::Eq)`.
- **`NodePropertyHashJoin`**: Builds a single reusable `Rc<PropertyTable>` (mapping normalized property key tuple -> `Vec<usize>` node IDs) once per query execution and probes it for every incoming outer row.

### Incremental Aggregation, `DISTINCT` & Top-K Sorting (`src/graph/reduce.rs`)

`ProjectionState` handles blocking and semi-blocking projection semantics inside the pipeline:
- **Grouped Aggregation**: Uses an `IndexMap<Vec<GraphElement>, Group>` keyed by non-aggregate projection fields. Each group holds one `Accumulator` per aggregate (`COUNT`, `SUM`, `AVG`, `MIN`, `MAX`, `COLLECT`, `UNIQUE`). When the input has zero rows and **all** projection items are aggregates (e.g., `RETURN COUNT(n)`), `finish()` synthesizes a single empty group so `COUNT` returns `0`.
- **Streaming `DISTINCT`**: Retains a `HashSet<Vec<GraphElement>>` of seen projected rows and emits new unique rows immediately downstream (allowing `RETURN DISTINCT ... LIMIT k` to stop upstream work after `k` distinct rows).
- **Bounded Top-K Sorting (`ORDER BY ... LIMIT`)**: When `LIMIT` is present, maintains a max-heap (`BinaryHeap<SortRow>`) bounded to `SKIP + LIMIT` rows. Incoming rows worse than the heap's root are discarded in O(1); better rows replace the root in O(log k). Stability for equal sort keys is guaranteed by a monotonic arrival `sequence` tie-breaker. Without `LIMIT`, rows are buffered in `Vec<SortRow>` and sorted on `flush()`.

### `UNION` Execution (`src/graph/union.rs`)

- Computes `distinct_through`: the branch index of the **last** `UNION` / `UNION DISTINCT` operator.
  - All branches up through `distinct_through` insert structural keys into a shared `HashSet<Vec<GraphElement>>` (ensuring a later `UNION DISTINCT` also deduplicates earlier `UNION ALL` branches, matching Cypher semantics).
  - Any trailing `UNION ALL` branches after `distinct_through` stream directly without retaining keys.
- `structural_key` normalizes `EdgeArray(ids)` into `List(Edge)` and expands compact `Path`s via `visit_path` so structurally identical values from fixed-length and variable-length branches deduplicate correctly.

### Write Operations

- **`CREATE` / `MERGE`**: `MERGE` runs each path's planned lookup against the current row; if any match is found it emits those rows, otherwise it creates the path via `execute_create_path`.
- **`SET` / `REMOVE`**: Tracks `(entity_id, key)` pairs in `updated_nodes` / `updated_edges` sets per step, applies in-place mutations via `with_mut_item`, updates affected single-property indexes inline, and calls `log_wal` (which also maintains composite indexes and derived caches). `SET n = {map}` first removes all existing properties (with WAL entries), then inserts the map entries; `SET n += {map}` merges into existing properties.
- **`DELETE`**: Deduplicates bound node and edge IDs, soft-deletes them in place (`deleted = true`, `deleted_by = Some(txid)`), purges deleted nodes from all property indexes, and writes `DeleteEdge` / `DeleteNode` WAL entries.

---

## 9. HTTP Server, Auth, Streaming, Cursors & Metrics

### Standalone Server (`src/main.rs`)

Runs on `127.0.0.1:3000` using `axum 0.6` and `tokio`:
- **Persistence initialization**: Calls `Graph::load_or_create("graph.bin", "wal.bin")`. If `YAGDB_DISK_STORAGE` is set, migrates storage to `nodes.bin` and `edges.bin`.
- **Middleware stack**: `TraceLayer::new_for_http()` (with `tracing_subscriber` defaulting to `yagdb=debug,tower_http=debug`), `CompressionLayer::new()` (gzip/br/deflate/zstd response compression), and `RequestDecompressionLayer::new()` (compressed request bodies).
- **TLS/HTTPS**: Automatically enabled if both `YAGDB_CERT` and `YAGDB_KEY` environment variables point to PEM files (`axum_server::bind_rustls`), with a 30-second graceful shutdown window on `Ctrl+C`.

### API Endpoints

| Method & Path | Auth | Request Format | Response Format |
| :--- | :--- | :--- | :--- |
| `POST /auth` | Basic | `Authorization: Basic <base64(user:pass)>` | `{ "access_token", "refresh_token", "expires_in": 3600 }` |
| `POST /refresh` | Refresh Bearer | `Authorization: Bearer <refresh_token>` | New token pair JSON |
| `POST /query` | Access Bearer | Raw Cypher text **or** JSON `{ "query": "...", "parameters": { ... } }` | Pretty-printed JSON array of row objects (or `{ "profile", "results" }` for `PROFILE`, debug text for `EXPLAIN`) |
| `POST /query/batch` | Access Bearer | JSON `["query1", "query2", ...]` | JSON array of per-query results (aborts on first error) |
| `POST /query_stream` | Access Bearer | Raw Cypher text or parameterized JSON | `text/event-stream` (SSE): one JSON row object per `data:` event; errors emitted on `event: error` |
| `POST /cursor` | Access Bearer | Raw Cypher text | `{ "cursor_id": "<uuid>" }` (or `"NO_CURSOR"` for non-returning writes) |
| `GET /cursor/:id?batch=N` | Access Bearer | Optional `batch` query param (default `100`) | JSON array of next `N` rows; auto-closes cursor when exhausted |
| `DELETE /cursor/:id` | Access Bearer | — | `200 OK` |
| `GET /backup` | Access Bearer | — | `application/octet-stream` (`backup.bin`, bincode snapshot) |
| `GET /metrics` | None | — | Prometheus text exposition format (`0.0.4`) |
| `GET /console` | None | — | Serves `console.html` |

### Query Streaming & Cancellation Mechanics

`/query_stream` bridges synchronous CPU-bound graph execution with async HTTP streaming:
1. Creates a bounded Tokio channel `mpsc::channel(100)` providing backpressure when the client reads slowly.
2. Spawns the query on Tokio's blocking thread pool (`spawn_blocking`), which calls `sender.blocking_send(row_json)` directly from the row-at-a-time pipeline sink.
3. Moves `CancelGuard` into the SSE `async_stream::stream!` response body. If the HTTP client disconnects, dropping the response body drops `CancelGuard`, setting `cancel_flag = true` and closing `rx`, which causes the upstream pipeline to exit immediately.

### Server-Side Cursors (`Graph::cursors`)

- `execute_cursor` runs the query in `cursor_mode = true`, storing the materialized `(ResultSet, keys, items_vec)` and a read `position` under a UUIDv4 key in `Graph.cursors`.
- **Resource bounds**: On cursor creation, any cursor older than **10 minutes** (`600s`) is pruned, and creation fails if more than **1,000** cursors remain active. `EXPLAIN` and `PROFILE` are disallowed in cursor mode.

### JWT Authentication (`src/auth.rs`)

- **Opt-in**: Authentication is completely bypassed when neither `YAGDB_USER` nor `YAGDB_PASSWORD` is set in the environment.
- **Signing key**: Reads `YAGDB_JWT_SECRET`; if unset, generates a cryptographically secure 32-byte random key via `ring::rand::SystemRandom`, base64-encodes it, and caches it in a `OnceLock<String>` for the process lifetime.
- **Token lifetimes**: Access tokens expire in **1 hour** (`token_type: "access"`); refresh tokens expire in **30 days** (`token_type: "refresh"`).

### Prometheus Metrics (`GET /metrics`)

Tracked atomically inside `Graph.metrics` (`Arc<Metrics>`):
- `yagdb_queries_total` (counter)
- `yagdb_queries_failed_total` (counter)
- `yagdb_query_duration_seconds_total` (counter, accumulated in microseconds)
- `yagdb_nodes_total` (gauge, `nodes.len_items()`)
- `yagdb_edges_total` (gauge, `edges.len_items()`)
- *(Internal metrics also track `plan_cache_hits` and `plan_compilations`.)*

---

## 10. Distributed Clustering (OpenRaft)

Compiled with `--features cluster`, YAGDB replaces the standalone server with an experimental Raft-replicated cluster node (`src/raft/`).

### Architecture & Bootstrapping

```mermaid
sequenceDiagram
    participant Client
    participant Follower as Node 2 (Follower :3002)
    participant Leader as Node 1 (Leader :3001)
    participant Follower3 as Node 3 (Follower :3003)

    Client->>Follower: POST /query (Write Cypher)
    Follower->>Follower: raft.client_write() -> ForwardToLeader(1)
    Follower->>Leader: HTTP POST http://127.0.0.1:3001/query
    Leader->>Follower: POST /raft/append (Log Entry: Cypher String)
    Leader->>Follower3: POST /raft/append (Log Entry: Cypher String)
    Follower-->>Leader: AppendEntries OK
    Follower3-->>Leader: AppendEntries OK
    Leader->>Leader: apply_to_state_machine -> Graph::execute()
    Follower->>Follower: apply_to_state_machine -> Graph::execute()
    Follower3->>Follower3: apply_to_state_machine -> Graph::execute()
    Leader-->>Follower: QueryRes JSON
    Follower-->>Client: QueryRes JSON
```

- **Startup**: `cargo run --features cluster -- --id <N> --addr "127.0.0.1:<PORT>"` opens node-local persistence files `graph_<N>.bin` and `wal_<N>.bin`.
- **Raft Config** (`src/raft/app.rs`): `heartbeat_interval = 500ms`, `election_timeout = 1500..3000ms`.
- **Storage Adapter** (`src/raft/store.rs`): `GraphStore` combines an in-memory `openraft_memstore::MemStore` (for Raft log & vote metadata) with `Arc<Graph>` (as the state machine), wrapped via `openraft::storage::Adaptor`.
- **Networking** (`src/raft/network.rs`): Uses `reqwest::Client` to send JSON-serialized OpenRaft RPCs to `http://127.0.0.1:{3000 + target_id}/raft/{append,vote,snapshot}`.
- **Membership Management** (`src/raft/server.rs`, `scripts/run_cluster.sh`):
  - `POST /raft/init`: Initializes a single-node cluster on the target node.
  - `POST /raft/add-learner` (`{"id": 2}`): Adds a non-voting learner node.
  - `POST /raft/change-membership` (`[1, 2, 3]`): Promotes learners into the voting quorum.

### State Machine Replication & Snapshots

- **Command replication**: Write queries are wrapped into `openraft_memstore::ClientRequest { client: "app", serial: 1, status: query_string }`. When committed, `GraphStore::apply_to_state_machine` runs `g.execute(&req.status)` on every node's local `Graph` and returns the JSON-encoded `Result<String, String>`.
- **Local reads**: Non-write queries execute directly against the receiving node's local `Graph` (eventual/local read consistency).
- **Snapshots**: `GraphSnapshotBuilder::build_snapshot` packages both `MemStore` snapshot bytes and `bincode::serialize(&*graph)` into `GraphSnapshotData`. On `install_snapshot`, the follower deserializes the new `Graph`, preserves its own local `wal_file` handle, and swaps state atomically via `Graph::replace_from`.

---

## 11. Import, Export & Offline Neo4j Dump Importer

### JSON & CSV Utilities (`src/export.rs` & `src/bin/`)

| Binary (`--features export-import`) | Usage | Behavior |
| :--- | :--- | :--- |
| `export_json` | `export_json <graph.bin> <wal.bin> <out.json>` | Loads/recovers DB and serializes full `Graph` via `serde_json`. |
| `import_json` | `import_json <in.json> <graph.bin> <wal.bin>` | Deserializes JSON `Graph`, writes `graph.bin`, truncates `wal.bin`. |
| `export_csv` | `export_csv <graph.bin> <wal.bin> <out_dir>` | Writes `nodes.csv`, `edges.csv`, `labels.csv`, `indices.csv` (JSON-encoding nested fields). |
| `import_csv` | `import_csv <in_dir> <graph.bin> <wal.bin>` | Reads the 4 CSVs, pads sparse `internal_id` holes with deleted dummy records to preserve edge indices, rebuilds indexes, writes snapshot, truncates WAL. |
| `import_neo4j` | `import_neo4j [--info] <file.dump> [<graph.bin> <wal.bin>]` | Inspects or bulk-imports a Neo4j 4.x/5.x `.dump` file directly into a YAGDB snapshot + empty WAL. |

### Offline Neo4j Dump Importer (`src/neo4j/`)

The Neo4j importer reads Neo4j's binary record-storage files directly in pure Rust—requiring no JVM, no APOC, no Cypher parsing, and no per-entity WAL writes.

```mermaid
flowchart LR
    DUMP["neo4j.dump<br/>(DGV1/DZV1/gzip/zstd)"] --> ARCH["Archive::open<br/>Stream extract 13 store files<br/>to TempDir + Mmap"]
    ARCH --> DEC["Decoder<br/>Parse tokens, 15B nodes,<br/>34B rels, 41B properties"]
    DEC --> TOPO["Topology::build<br/>Dense ID map + CSR adjacency<br/>(node_ids, offsets, adjacency)"]
    TOPO --> SNAP["snapshot::write<br/>Stream bincode Graph directly<br/>to BufWriter (1 MiB)"]
    SNAP --> PUB["Atomic Publication<br/>sync_all + persist_noclobber<br/>(graph.bin + empty wal.bin)"]
```

#### 1. Archive Extraction & Format Validation (`archive.rs`, `store.rs`)
- Detects raw gzip (`1f 8b`), raw Zstandard (`28 b5 2f fd`), and Neo4j's versioned `DGV1` / `DZV1` prefixes (plus Neo4j's 24-byte Zstandard metadata header `"zstd\x00\x00\x00\x01..."`).
- Streams the tar archive, extracting only the 13 required `neostore*` files into a private `tempfile::TempDir`, validating `neostore` metadata immediately upon encountering it so incompatible formats fail fast before decompressing gigabytes of data.
- Drains the compression stream to EOF so truncated archives or corrupt checksums are always detected, then memory-maps (`memmap2::Mmap`) each extracted file read-only.
- **Supported store formats**:
  - Neo4j 4.x legacy versions: `SF4.0.0`, `SF4.3.0` (standard/unaligned), `AF4.1.a`, `AF4.3.0` (aligned).
  - Neo4j 5.x store IDs (`0xcf1bbcdcb7a56463` marker): `record/standard 1.1` and `record/aligned 1.1`.
  - Record addressing accounts for Neo4j's 8,192-byte page alignment (`aligned` pads trailing page bytes; `standard` packs `records_per_page * size`).

#### 2. Binary Record & Value Decoding (`decode.rs`, `value.rs`)
- **Nodes (`15` bytes)** and **Relationships (`34` bytes)**: Live records have bit 0 set (`record[0] & 1 != 0`). Preserves original Neo4j record IDs as string `entity.id` while compacting sparse record slots into dense `usize` indices.
- **Node labels**: Decodes both inline bit-packed label fields (up to 36 bits split evenly by count) and dynamic label records (`neostore.nodestore.db.labels`, verifying the owner node ID header).
- **Property chains (`41` bytes)** and **Dynamic stores**: Walks linked record chains using **Brent's cycle detection algorithm** (`store::Cycle`), catching corrupted cycles in O(1) memory. Dynamic values are capped at **64 MiB** and arrays at **1,000,000 elements**.
- **Value type decoding & mapping**:
  - **Native YAGDB types**: Booleans, characters, UTF-8 dynamic strings, all 13 Neo4j bit-packed short-string codecs (4/5/6/7/8-bit alphabets), finite floats, integers within the exact `f64` integer range (`±2^53`), `Date` (epoch days), and zoned `DateTime` (normalized to UTC).
  - **Preserved as strings** (counted in `ImportStats.stringified_properties`): 64-bit integers outside `±2^53`, non-finite floats, primitive/string/geometry/temporal arrays (as JSON strings), 2D/3D points (`{"srid": ..., "coordinates": [...]}`), local datetimes, times/offset times, and durations (`{"months", "days", "seconds", "nanoseconds"}`).

#### 3. Low-Memory Streaming Snapshot Generation (`snapshot.rs`)
Rather than constructing a full in-memory `Graph` (as `Neo4jDump::into_graph` does), `Neo4jDump::write_snapshot` builds a compact Compressed Sparse Row (CSR) `Topology` (`node_ids`, `offsets`, `adjacency`), then implements `serde::Serialize` directly on streaming `Nodes` and `Edges` iterators. Each node and relationship's properties are decoded, serialized straight into a 1 MiB `BufWriter`, and dropped immediately. The CLI (`import_neo4j`) writes to temporary files in the target directory, `sync_all`s both, and publishes them via `persist_noclobber` so existing database files are never overwritten.

---

## 12. WebAssembly Build & Interactive Consoles

### WASM Library (`src/lib.rs`)

When compiled with `wasm-pack build --target web`, `yagdb::wasm` exposes a browser-friendly API backed by a global `once_cell::sync::Lazy<Graph>` instance:
- `execute_query(query: &str) -> String`: Executes a Cypher query against the in-memory graph, returning JSON or `"Error: ..."`.
- `clear_graph()`: Empties nodes, edges, labels, indexes, and caches.

### Browser Interfaces

- **`index.html` (WASM REPL)**: Loads `./pkg/yagdb.js`, includes a collapsible Cypher reference sidebar, executes newline-delimited queries locally in the browser, offers a random graph generator and clear button, and visualizes returned nodes and edges using `vis-network`.
- **`console.html` (Remote HTTP Console)**: Served at `GET /console` by the standalone Axum server; sends newline-delimited queries via `fetch('/query', { method: 'POST', ... })` and renders returned JSON blocks in both raw text and an interactive `vis-network` canvas.

---

## 13. Testing, Benchmarking & Known Architectural Constraints

### Verification & Profiling Tooling

- **Integration Tests (`tests/`)**: Over 40 dedicated test suites covering parsing, AST caching, WAL recovery, backups, export/import, disk LRU caching, index seeks, composite/B-tree indexes, `WHERE` three-valued logic, `NONE` path-label pruning (`path_pruning_test.rs`), `UNION`, `UNWIND`, `OPTIONAL MATCH`, `MERGE`/`SET`/`REMOVE`/`DELETE`, `ORDER BY`/`SKIP`/`LIMIT`, `DISTINCT`, aggregates, `EXPLAIN`/`PROFILE`, streaming/incremental memory bounds (`incremental_memory_test.rs`, `optimized_memory_test.rs`, `query_memory_test.rs`), cursors, parameters, date/time functions, undirected edges, variable-length paths, `shortestPath`, and relationship uniqueness.
- **Criterion Benchmarks (`benches/`)**:
  - `query_workloads.rs`: End-to-end benchmarks covering label scans, joins, range/composite seeks, grouped aggregates, top-k sorting, distinct limits, reverse path expansion, parameterized lookups, and path-label exclusion pruning.
  - Microbenchmarks: `performance.rs`, `throughput.rs`, `intersect_bench.rs`, and `hash_bench*.rs`.
- **Heap Profiling**: Compile with `--features dhat-heap` to trace allocations with `dhat`.

### Current Architectural Constraints & Nuances

Because YAGDB is an experimental database, several implementation details are important to understand when extending or operating the system:

1. **Shared Cancellation Flag**: `Graph.cancel_flag` is a single `RwLock<Arc<AtomicBool>>` field on `Graph` rather than a per-request execution context. Concurrent HTTP requests overwrite this field on entry and reset it on drop (`GraphGuard`), meaning cancellation is currently designed around single-request isolation rather than high-concurrency independent cancellation.
2. **Tombstone Retention & Disk Log Growth**: Soft-deleted nodes and edges remain allocated in `ItemStorage` vectors (and old record versions remain in `DiskStorage`'s append-only `.bin` files) because no vacuuming or ID-remapping compaction pass exists.
3. **Single-Statement Mutability**: There are no multi-statement ACID transactions (`BEGIN`/`COMMIT`/`ROLLBACK`); each `execute` call receives one `txid`, and individual WAL entries are synced immediately as write clauses run.
4. **MVCC Visibility Edge Cases**: Soft-deleted entities set `deleted = true` immediately alongside `deleted_by = Some(txid)`, and `node_matches` / `edge_matches` reject `deleted == true` unconditionally—meaning concurrent reads observe deletions immediately rather than strictly at their snapshot `txid`. Additionally, legacy non-pipelined helpers (`find_edges_and_nodes` and `match_var_length_edges`) pass `u64::MAX` for node visibility checks, whereas the pipelined executor checks `self.txid` consistently.
5. **WAL Replay Timestamps**: Replayed `WalEntry::AddNode` / `AddEdge` entries reconstruct entities with `created_by = 0`, and `DeleteNode` / `DeleteEdge` set `deleted = true` without recording `deleted_by`.
6. **Experimental Raft Limitations**: In `src/raft/server.rs`, `handle_batch` routes all mutating clause types (`CREATE`, `SET`, `DELETE`, `REMOVE`, `MERGE`, `CREATE/DROP INDEX`) through Raft consensus, whereas `handle_query` and `handle_query_stream` currently only detect `Clause::Create` for write routing. Peer discovery also assumes a hardcoded localhost port mapping (`127.0.0.1:{3000 + node_id}`).
7. **Unbounded Deduplication State**: `UNION [DISTINCT]` and `RETURN DISTINCT` keep their seen-key `HashSet` entirely in memory with no configured cap or disk spill.
