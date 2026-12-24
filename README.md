# yagdb (Yet Another Graph Database)

`yagdb` is an experimental, in-memory graph database written in Rust. It implements a subset of the Cypher query language, features disk persistence via Write-Ahead Logging (WAL) and snapshots, and provides an HTTP API for query execution. It also supports compiling to WebAssembly (WASM) for use in browsers. The project was largely built as an exercise in using AI-tooling, and at this time should not be trusted for anything beyond goofing off. 

## Features

- **Cypher Query Support**: Implements a subset of Cypher using the `nom` parser combinator library.
  - **CREATE:** Creates new nodes and relationships.
    - Nodes: `CREATE (n:Person {name: 'Alice', age: 30})`
    - Relationships: `CREATE (a:User)-[:KNOWS]->(b:User)`
    - Mixed: `CREATE (a:Person {name: 'Alice'})-[:KNOWS]->(b:Person {name: 'Bob'})`
  - **MATCH:** Matches patterns in the graph.
    - Nodes: `MATCH (n:Person)`
    - Relationships: `MATCH (a)-[r:KNOWS]->(b)`
    - Incoming and undirected relationships: `MATCH (a)<-[:KNOWS]-(b)`, `MATCH (a)-[:KNOWS]-(b)`, `MATCH (a)--(b)`
    - Variable Length Paths: `MATCH (a)-[*1..3]->(b)`
    - Bound Variables to Paths: `MATCH p = (a)-[*1..3]->(b)`
    - A relationship can appear only once within a `MATCH`, including comma-separated patterns and variable-length segments. Nodes may repeat; separate `MATCH` clauses can reuse relationships.
  - **WHERE:** Filters results based on conditions. Supports AND, OR, NOT, and comparison operators (`=`, `!=`, `<>`, `<`, `>`, `<=`, `>=`, `=~`).
    - Property comparison: `MATCH (n:Person) WHERE n.age > 25`
    - Regex match: `MATCH (n:Person) WHERE n.name =~ '(?i)^a.*'`
    - Boolean logic: `MATCH (n:Person) WHERE n.age > 25 AND NOT n.name = 'Bob'`
    - Boolean expressions and label predicates: `MATCH (n:Person) WHERE TRUE AND NOT n:Ignore RETURN n`
    - Scoped list predicates: `MATCH p=(a)--(b) WHERE NONE(n IN nodes(p) WHERE n:Ignore) RETURN p`. `NONE` stops at the first true predicate, returns true for an empty list, and preserves null when the result is unknown.
  - **RETURN:** Specifies what to include in the query result. Supports aliasing.
    - Variables: `RETURN n, r`
    - Properties: `RETURN n.name, n.age`
    - Aliasing: `RETURN n.name AS personName`
    - All variables: `RETURN *`
    - Aggregations: `RETURN COUNT(n), COLLECT(n.name), UNIQUE(n.age)`
  - **WITH:** Chains query parts together, allowing you to manipulate the output before it is passed to the following clauses. Similar syntax to `RETURN`.
    - `MATCH (n:Person) WITH n, n.age AS age WHERE age > 25 RETURN n.name`
  - **ORDER BY:** Sorts the result set. Supports ASC and DESC.
    - `MATCH (n:Person) RETURN n ORDER BY n.age DESC`
  - **LIMIT:** Restricts the number of rows in the result set.
    - `MATCH (n:Person) RETURN n LIMIT 10`
  - **CREATE INDEX ON:** Creates an index on a specific node label and property for faster lookups.
    - `CREATE INDEX ON :Person(name)`
  - **SET:** Updates properties on existing nodes or relationships.
    - `MATCH (n:Person {name: 'Alice'}) SET n.age = 31`
  - **MERGE:** Matches an existing pattern or creates it if it doesn't exist.
    - `MERGE (n:Person {name: 'Charlie'})`
  - **DELETE:** Deletes nodes or relationships.
    - `MATCH (n:Person {name: 'Alice'})-[r]-() DELETE n, r`
  - **UNWIND:** Expands a list into a sequence of rows.
    - `UNWIND [1, 2, 3] AS x RETURN x`
  - **CALL:** Executes a subquery.
    - `MATCH (n:Person) CALL { WITH n MATCH (n)-[:KNOWS]->(m) RETURN m } RETURN n, m`
  - **UNION:** Combines independent query branches returning the same column names. `UNION` and `UNION DISTINCT` remove duplicate complete rows; `UNION ALL` preserves duplicates.
    - `MATCH (n:Person) RETURN n.name AS name UNION MATCH (n:Company) RETURN n.name AS name`
  - **Expressions:**
    - Property Access: `n.name`
    - Literals: Strings (`'Alice'`), Numbers (`42`, `3.14`), Booleans (`true`, `false`)
    - Variables: `n`, `r`, `p`
    - Functions: `rand()` is supported.
    - `nodes(p)` returns every node in path order, including anonymous nodes, repeated nodes, and variable-length intermediates. A null path produces null.
    - String concatenation: `n.firstname + ' ' + n.lastname` (a missing operand produces null).
  - **PROFILE:** Prefixing a query with `PROFILE` outputs the execution plan instead of executing the query.
    - `PROFILE MATCH (n:Person) RETURN n`
- **Graph Engine**: Native Rust graph execution engine utilizing Depth-First Search (DFS) for path finding.
- **Persistence**: Fast binary serialization of the database state and Write-Ahead Log (WAL) entries using `bincode` and `serde`. Automatically recovers state upon startup.
- **HTTP Server**: An asynchronous API server using `axum` and `tokio`. Exposes a POST endpoint to execute queries.
- **Observability**: Exposes Prometheus metrics at the `GET /metrics` endpoint for production monitoring, tracking query counts, duration, and graph sizes.
- **Clustering (Optional)**: Can be compiled with the `cluster` feature to enable distributed consensus using `openraft`. Extra experimental.
- **Disk Storage**: Experimental support for managing large graphs by caching nodes and serving from disk.
- **WASM Support**: Can be compiled to the `wasm32-unknown-unknown` target for browser embedding.

## Getting Started

### Prerequisites

- [Rust toolchain](https://rustup.rs/) (stable)

### Running the Server

To start the HTTP server, simply run:

```bash
cargo run
```

The server will start listening on `127.0.0.1:3000` by default. It will automatically create `graph.bin` and `wal.bin` in the current directory for persistence.

### Running with Clustering

To compile and run with Raft cluster support:

```bash
cargo run --features cluster
```

## Using the Database

You can interact with `yagdb` using HTTP POST requests to the `/query` endpoint. The body of the request should be the raw Cypher query string.

### Examples

**Create nodes and a relationship:**

```bash
curl -X POST -H "Content-Type: text/plain" -d "CREATE (a:User {name: 'Alice'})-[r:KNOWS]->(b:User {name: 'Bob'})" http://127.0.0.1:3000/query
```

**Match and return nodes:**

```bash
curl -X POST -H "Content-Type: text/plain" -d "MATCH (a:User)-[r:KNOWS]->(b:User) RETURN a, b" http://127.0.0.1:3000/query
```

**Create an index:**

```bash
curl -X POST -H "Content-Type: text/plain" -d "CREATE INDEX ON :User(name)" http://127.0.0.1:3000/query
```

**Stream query results:**

```bash
curl -N -X POST -H "Content-Type: text/plain" \
  -d "MATCH (a:User), (b:User) WHERE a.name = b.name RETURN a.name, b.name LIMIT 5" \
  http://127.0.0.1:3000/query_stream
```

Matching, cross products, filters, plain projections, and `UNWIND` pass rows incrementally between clauses. `SKIP` and `LIMIT` apply as qualifying rows arrive; a satisfied limit or disconnected stream stops upstream work. Node scans cache compact candidate IDs, and property joins retain a hash table of their build input.

`/query_stream` delivers rows as server-sent events through a bounded buffer. `/query` and the embedded `execute` API still build the final JSON response string, and cursors retain their final result rows. Aggregates retain accumulator state per group; `COLLECT` and `UNIQUE` also retain their returned values. `DISTINCT` emits new values as they arrive and can stop at a limit. `ORDER BY` with a limit keeps the best `SKIP + LIMIT` rows in a bounded heap. Sorting without a limit, `CALL`, writes, and large final results still need corresponding memory.

`UNION` streams projected rows and retains structural keys proportional to the number and size of distinct rows. There is no configured memory cap or disk spill for these keys. `UNION ALL` retains no deduplication set; either mode stops producing rows when its stream closes. Branch-local sorting, aggregates, `CALL`, writes, and cursor results retain their usual state. UNION queries support parameters, cached plans, cursors, `EXPLAIN`, and `PROFILE`.

Label scans use a reusable label membership directory. Equality joins, local filters, and selective path anchors are planned before execution; parameterized lookups can probe existing indexes for each incoming row. B-tree indexes support range predicates, and composite indexes support equality lookups:

```cypher
CREATE HASH INDEX ON :Identifier(type, value)
CREATE BTREE INDEX ON :Person(age)
MATCH (p:Person) WHERE p.age >= $minAge AND p.age < $maxAge RETURN p.name
DROP INDEX ON :Identifier(type, value)
```

On fixed-length paths, `WHERE NONE(n IN nodes(p) WHERE n:Ignore)` checks labels as each node is bound, rejecting excluded nodes before further expansion. This also supports anonymous nodes, reversed traversal, boolean combinations of iterator labels, and repeated correlation checks that are already required by the outer `WHERE` conjunction. Variable-length paths, shortest paths, checks on iterator properties, function predicates, and unproven correlations retain the complete path predicate to preserve their semantics.

Compiled plans are cached and invalidated when labels or index definitions change. Derived label and adjacency caches are rebuilt after recovery/import and kept current by graph mutations. They are not stored in snapshots. Applications that modify the public node/edge storage directly should call `invalidate_caches()` afterward. Disk storage uses a bounded read-through LRU cache and shares cached records during property reads.

**Profile a query:**

```bash
curl -X POST -H "Content-Type: text/plain" -d "PROFILE MATCH (a:User {name: 'Alice'}) RETURN a" http://127.0.0.1:3000/query
```

## Importing Neo4j Dumps

Import an offline `.dump` archive directly, without Java, APOC, or a running Neo4j server:

```bash
mkdir -p imported
cargo run --release --features export-import --bin import_neo4j -- \
  data/neo4j.dump imported/graph.bin imported/wal.bin
```

Start `yagdb` from the `imported` directory to use these database files. The importer requires new snapshot and WAL paths and refuses to overwrite existing files. It validates all imported entities before publishing the snapshot and empty WAL. Keep the server stopped while installing imported database files.

The import streams decompression, extracts only graph record stores to temporary files, and writes nodes and relationships directly without parsing Cypher or writing a WAL entry per entity. The CLI keeps compact ID mappings and adjacency lists in memory, processes properties one entity at a time, and streams a buffered snapshot. Use a release build for large dumps. Allow memory for the mappings and adjacency lists, plus temporary disk space for the uncompressed record stores. Set `TMPDIR` to choose the temporary directory. Loading the resulting snapshot into YAGDB still requires enough memory for the graph.

To inspect the store format and live entity counts without building the graph:

```bash
cargo run --release --features export-import --bin import_neo4j -- --info data/neo4j.dump
```

Supported archives are Neo4j gzip and Zstandard dumps, including the `DGV1` and `DZV1` wrappers. Supported stores are Neo4j 4.x standard (`SF4.0.0`, `SF4.3.0`) and aligned (`AF4.1.a`, `AF4.3.0`) formats, and Neo4j 5.x standard/aligned record format version 1.1. Block, high-limit, unknown versions, split archives, and `.backup` files are unsupported.

Original node and relationship IDs are preserved as entity IDs; sparse record IDs are compacted internally. Labels, relationship direction, self-loops, and properties are imported. Booleans, strings, numbers, dates, and datetimes use YAGDB's native types; datetimes are normalized to UTC. Integers outside the exact `f64` integer range are kept as decimal strings. Arrays and points are kept as JSON strings; local datetimes, times, durations, and non-finite scalar numbers are also preserved as strings. The import summary reports how many properties needed string conversion. Individual dynamic values are limited to 64 MiB, and arrays to one million elements. Neo4j indexes, constraints, schema, transaction history, and authentication settings are not imported; recreate any required YAGDB indexes afterward.

The library API is available with the same feature. Use `write_snapshot(writer)` for streaming output, or `into_graph()` to build an in-memory graph:

```rust
use yagdb::neo4j::Neo4jDump;

fn main() -> std::io::Result<()> {
    let (graph, stats) = Neo4jDump::open("data/neo4j.dump")?.into_graph()?;
    println!("Imported {} nodes and {} relationships", stats.nodes, stats.relationships);
    Ok(())
}
```

## Library Usage

You can also use `yagdb` as an embedded library in your own Rust applications.

```rust
use yagdb::graph::Graph;

fn main() {
    // Start an in-memory database without persistence for testing
    let mut g = Graph::new();

    // Execute queries
    g.execute("CREATE (n:Person {name: 'Alice'})").unwrap();
    let result = g.execute("MATCH (n:Person) RETURN n").unwrap();

    println!("{}", result);
}
```

## Testing

Run the test suite using standard Cargo commands:

```bash
cargo test
```

To test cluster features specifically:

```bash
cargo test --features cluster
```

## Benchmarks

`yagdb` includes a benchmark suite using the `criterion` crate.

```bash
cargo bench
```

The `query_workloads` benchmark covers label scans, joins, range and composite seeks, grouped aggregates, top-k sorting, distinct limits, reverse path expansion, repeated parameterized lookups, and path-label exclusions with and without repeated correlations:

```bash
cargo bench --bench query_workloads
```

To measure path pruning alone, run `cargo bench --bench query_workloads -- path_label_exclusions`. Its fixture has eight start nodes and three hops with a fan-out of eight per hop. Six of every eight first-hop nodes are excluded by `Ignore` or `POBox`; both cases verify that 1,024 of the 4,096 complete paths survive. These are synthetic measurements, not timings against a production snapshot. `tests/path_pruning_test.rs` also compares results with residual `NONE` evaluation and asserts reductions in per-expansion candidate counts.

## WebAssembly Build

To build the project for WASM:

```bash
wasm-pack build --target web
```

In WASM mode, disk persistence (WAL, snapshots) and the HTTP server are conditionally disabled. The library exposes a `wasm_bindgen` function `execute_query(query: &str) -> String` that operates on a globally shared in-memory graph.

## Roadmap to Production

To transition `yagdb` into a production-ready system, the following features would have to be implemented:

- **Strongly Typed Properties**: Transitioning from string-only properties to native support for integers, floats, booleans, and dates to improve performance and data integrity.
- **Authentication & Authorization**: Implementing user roles, credentials, and access control for the API.
- **Transactions**: Adding support for multi-statement ACID transactions with commit and rollback capabilities.
- **Expanded Cypher Support**: Adding advanced Cypher clauses like `OPTIONAL MATCH`, `REMOVE`, and string/math functions.
- **TLS/SSL Encryption**: Securing the HTTP server and Raft node-to-node communication.
- **Graph Algorithms**: Built-in procedures for PageRank, Shortest Path, and Community Detection.
- **Backup & Restore Tooling**: Dedicated utilities for point-in-time recovery, snapshot management, version migration, and hot backups.


