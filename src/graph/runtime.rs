use super::{Graph, WalEntry};
use crate::node::Node;
use crate::parser::{parse_query, RelDirection};
use crate::planner::{QueryPlan, QueryPlanner};
use lru::LruCache;
use parking_lot::{MappedRwLockReadGuard, Mutex, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::collections::HashMap;
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

#[derive(Default)]
pub(super) struct LabelIndex {
    nodes: usize,
    members: HashMap<usize, Arc<Vec<usize>>>,
}

impl LabelIndex {
    pub(super) fn push(&mut self, node: &Node) {
        let id = self.nodes;
        self.nodes += 1;
        if !node.deleted {
            for &label in &node.labels {
                let ids = Arc::make_mut(self.members.entry(label).or_default());
                if ids.last() != Some(&id) {
                    ids.push(id);
                }
            }
        }
    }
}

type AdjacencyKey = (usize, bool, Option<usize>);
struct AdjacencyCache {
    entries: LruCache<AdjacencyKey, Arc<Vec<usize>>>,
    ids: usize,
}

impl AdjacencyCache {
    fn new() -> Self {
        Self {
            entries: LruCache::new(NonZeroUsize::new(4096).unwrap()),
            ids: 0,
        }
    }
    fn clear(&mut self) {
        self.entries.clear();
        self.ids = 0;
    }
    fn get(&mut self, key: &AdjacencyKey) -> Option<&Arc<Vec<usize>>> {
        self.entries.get(key)
    }
    fn pop(&mut self, key: &AdjacencyKey) {
        if let Some(ids) = self.entries.pop(key) {
            self.ids -= ids.len();
        }
    }
    fn put(&mut self, key: AdjacencyKey, ids: Arc<Vec<usize>>) {
        const MAX_IDS: usize = 1_000_000;
        if ids.len() > MAX_IDS {
            return;
        }
        self.pop(&key);
        while self.entries.len() >= 4096 || self.ids.saturating_add(ids.len()) > MAX_IDS {
            if let Some((_, old)) = self.entries.pop_lru() {
                self.ids -= old.len();
            } else {
                break;
            }
        }
        self.ids += ids.len();
        self.entries.put(key, ids);
    }
}

pub(crate) struct Runtime {
    pub(super) clock_ready: AtomicBool,
    clock_init: Mutex<()>,
    pub(super) composite_keys: Mutex<Option<super::index::CompositeKeys>>,
    pub(super) numeric_strings: Mutex<HashMap<(usize, String), Arc<super::index::NumericStrings>>>,
    labels: RwLock<Option<LabelIndex>>,
    adjacency: Mutex<AdjacencyCache>,
    adjacency_version: AtomicU64,
    plans: Mutex<LruCache<String, Arc<QueryPlan>>>,
    schema: AtomicU64,
}

impl Default for Runtime {
    fn default() -> Self {
        Self {
            clock_ready: AtomicBool::new(false),
            clock_init: Mutex::new(()),
            composite_keys: Mutex::new(None),
            numeric_strings: Mutex::new(HashMap::new()),
            labels: RwLock::new(None),
            adjacency: Mutex::new(AdjacencyCache::new()),
            adjacency_version: AtomicU64::new(0),
            plans: Mutex::new(LruCache::new(NonZeroUsize::new(1000).unwrap())),
            schema: AtomicU64::new(0),
        }
    }
}

impl Runtime {
    pub(super) fn from_snapshot(labels: LabelIndex) -> Self {
        Self {
            clock_ready: AtomicBool::new(true),
            labels: RwLock::new(Some(labels)),
            ..Self::default()
        }
    }
}

impl Graph {
    /// Discard derived state after direct storage changes or replacing a graph.
    pub fn invalidate_caches(&self) {
        self.runtime.clock_ready.store(false, Ordering::Release);
        *self.runtime.composite_keys.lock() = None;
        self.runtime.numeric_strings.lock().clear();
        *self.runtime.labels.write() = None;
        {
            let mut cache = self.runtime.adjacency.lock();
            self.runtime
                .adjacency_version
                .fetch_add(1, Ordering::AcqRel);
            cache.clear();
        }
        self.invalidate_plans();
    }

    pub(super) fn ensure_transaction_clock(&self) {
        if self.runtime.clock_ready.load(Ordering::Acquire) {
            return;
        }
        let _init = self.runtime.clock_init.lock();
        if self.runtime.clock_ready.load(Ordering::Acquire) {
            return;
        }
        let version = self.runtime.adjacency_version.load(Ordering::Acquire);
        let mut clock = 0;
        for id in 0..self.nodes.len_items() {
            self.nodes.with_item(id, |node| {
                clock = clock.max(node.created_by).max(node.deleted_by.unwrap_or(0));
            });
        }
        for id in 0..self.edges.len_items() {
            self.edges.with_item(id, |edge| {
                clock = clock.max(edge.created_by).max(edge.deleted_by.unwrap_or(0));
            });
        }
        self.next_txid
            .fetch_max(clock.saturating_add(1), Ordering::Relaxed);
        if self.runtime.adjacency_version.load(Ordering::Acquire) == version {
            self.runtime.clock_ready.store(true, Ordering::Release);
        }
    }

    pub(super) fn invalidate_plans(&self) {
        *self.runtime.composite_keys.lock() = None;
        self.runtime.numeric_strings.lock().clear();
        self.runtime.schema.fetch_add(1, Ordering::AcqRel);
        self.runtime.plans.lock().clear();
    }

    pub(super) fn label_members(&self, label: usize) -> Arc<Vec<usize>> {
        self.ensure_label_index()
            .members
            .get(&label)
            .cloned()
            .unwrap_or_default()
    }

    pub(super) fn invalidate_label_index(&self) {
        *self.runtime.labels.write() = None;
    }

    pub(super) fn ensure_label_index(&self) -> MappedRwLockReadGuard<'_, LabelIndex> {
        let nodes = self.nodes.len_items();
        let index = self.runtime.labels.read();
        if index.as_ref().is_some_and(|index| index.nodes == nodes) {
            return RwLockReadGuard::map(index, |index| index.as_ref().unwrap());
        }
        drop(index);
        let mut index = self.runtime.labels.write();
        if index.as_ref().is_none_or(|index| index.nodes != nodes) {
            let mut labels = LabelIndex::default();
            for id in 0..nodes {
                self.nodes.with_item(id, |node| labels.push(node));
            }
            *index = Some(labels);
        }
        RwLockReadGuard::map(RwLockWriteGuard::downgrade(index), |index| {
            index.as_ref().unwrap()
        })
    }

    pub(super) fn note_node_added(&self, label: usize, id: usize) {
        let mut index = self.runtime.labels.write();
        if let Some(index) = index.as_mut() {
            if index.nodes == id {
                Arc::make_mut(index.members.entry(label).or_default()).push(id);
                index.nodes += 1;
            } else if index.nodes != self.nodes.len_items() {
                *index = LabelIndex::default();
            }
        }
    }

    pub(super) fn note_mutation(&self, entry: &WalEntry) {
        match entry {
            WalEntry::SetNodeProperty { node_id, key, .. }
            | WalEntry::RemoveNodeProperty { node_id, key } => {
                let labels = self
                    .nodes
                    .with_item(*node_id, |node| node.labels.clone())
                    .unwrap_or_default();
                self.runtime
                    .numeric_strings
                    .lock()
                    .retain(|(label, property), _| !labels.contains(label) || property != key);
                let composite = labels.iter().any(|label| {
                    self.indices.read().get(label).is_some_and(|indices| {
                        indices.keys().any(|property| {
                            property.contains(',') && property.split(',').any(|part| part == key)
                        })
                    })
                });
                if composite {
                    self.refresh_composite_node(*node_id);
                }
            }
            WalEntry::SetNodeLabel { node_id, label_id }
            | WalEntry::RemoveNodeLabel { node_id, label_id } => {
                self.runtime
                    .numeric_strings
                    .lock()
                    .retain(|(label, _), _| label != label_id);
                self.refresh_composite_node(*node_id);
            }
            WalEntry::DeleteNode { node_id } => {
                let labels = self
                    .nodes
                    .with_item(*node_id, |node| node.labels.clone())
                    .unwrap_or_default();
                self.runtime
                    .numeric_strings
                    .lock()
                    .retain(|(label, _), _| !labels.contains(label));
                self.refresh_composite_node(*node_id);
            }
            WalEntry::AddNode { label: added, .. } => self
                .runtime
                .numeric_strings
                .lock()
                .retain(|(label, _), _| label != added),
            _ => {}
        }
        match entry {
            WalEntry::SetNodeLabel { .. }
            | WalEntry::RemoveNodeLabel { .. }
            | WalEntry::DeleteNode { .. } => self.invalidate_label_index(),
            WalEntry::AddEdge {
                start, end, labels, ..
            } => {
                let mut cache = self.runtime.adjacency.lock();
                self.runtime
                    .adjacency_version
                    .fetch_add(1, Ordering::AcqRel);
                cache.pop(&(*start, false, None));
                cache.pop(&(*end, true, None));
                for &label in labels {
                    cache.pop(&(*start, false, Some(label)));
                    cache.pop(&(*end, true, Some(label)));
                }
            }
            _ => {}
        }
    }

    /// Cache only adjacency IDs; visibility and property predicates are checked
    /// on every expansion, including after relationship deletion.
    pub(super) fn adjacency(
        &self,
        node: usize,
        incoming: bool,
        label: Option<usize>,
    ) -> Arc<Vec<usize>> {
        let key = (node, incoming, label);
        let version = self.runtime.adjacency_version.load(Ordering::Acquire);
        if let Some(edges) = self.runtime.adjacency.lock().get(&key).cloned() {
            return edges;
        }
        let edges = self
            .nodes
            .with_item(node, |node_data| {
                let mut edges = Vec::new();
                for &id in &node_data.edges {
                    if edges.last() == Some(&id) {
                        continue;
                    }
                    if self
                        .edges
                        .with_item(id, |edge| {
                            (if incoming {
                                edge.end == node
                            } else {
                                edge.start == node
                            }) && label.is_none_or(|label| edge.labels.contains(&label))
                        })
                        .unwrap_or(false)
                    {
                        edges.push(id);
                    }
                }
                edges
            })
            .unwrap_or_default();
        let edges = Arc::new(edges);
        let mut cache = self.runtime.adjacency.lock();
        if self.runtime.adjacency_version.load(Ordering::Acquire) == version {
            cache.put(key, edges.clone());
        }
        edges
    }

    /// Borrow the cached lists for the requested directions. Self-loops belong
    /// to both lists, but represent just one candidate in an undirected hop.
    pub(super) fn relationship_edges(
        &self,
        node: usize,
        direction: RelDirection,
        label: Option<usize>,
    ) -> impl Iterator<Item = usize> + '_ {
        let outgoing =
            (direction != RelDirection::Incoming).then(|| self.adjacency(node, false, label));
        let incoming =
            (direction != RelDirection::Outgoing).then(|| self.adjacency(node, true, label));
        let mut position = 0;
        let mut incoming_position = 0;
        std::iter::from_fn(move || {
            if let Some(id) = outgoing.as_ref().and_then(|ids| ids.get(position)) {
                position += 1;
                return Some(*id);
            }
            while let Some(id) = incoming.as_ref().and_then(|ids| ids.get(incoming_position)) {
                incoming_position += 1;
                if outgoing.is_some()
                    && self
                        .edges
                        .with_item(*id, |edge| edge.start == node)
                        .unwrap_or(false)
                {
                    continue;
                }
                return Some(*id);
            }
            None
        })
    }

    pub(super) fn cached_plan(&self, text: &str) -> Result<Arc<QueryPlan>, String> {
        let version = self.runtime.schema.load(Ordering::Acquire);
        if let Some(plan) = self.runtime.plans.lock().get(text).cloned() {
            self.metrics.plan_cache_hits.fetch_add(1, Ordering::Relaxed);
            return Ok(plan);
        }
        let cached = self.ast_cache.read().get(text).cloned();
        let query = match cached {
            Some(query) => query,
            None => {
                let (_, query) =
                    parse_query(text).map_err(|error| format!("Parse error: {}", error))?;
                let mut cache = self.ast_cache.write();
                if cache.len() >= 1000 {
                    cache.shift_remove_index(0);
                }
                cache.insert(text.to_string(), query.clone());
                query
            }
        };
        let mut plan = QueryPlanner::plan_query(query, &self.labels.read(), &self.indices.read());
        self.optimize_plan(&mut plan);
        super::union::validate(&plan, &Default::default())?;
        let plan = Arc::new(plan);
        self.metrics
            .plan_compilations
            .fetch_add(1, Ordering::Relaxed);
        let mut cache = self.runtime.plans.lock();
        if self.runtime.schema.load(Ordering::Acquire) == version {
            cache.put(text.to_string(), plan.clone());
        }
        Ok(plan)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::edge::Edge;
    use crate::graph::IndexType;
    use crate::property::PropertyValue;
    use serde_json::json;

    fn fixture() -> Graph {
        let graph = Graph::new();
        let a = graph.get_or_add_label("A");
        let b = graph.get_or_add_label("B");
        for (id, labels) in [vec![a, b, a], vec![a], vec![b], vec![a]]
            .iter()
            .enumerate()
        {
            let mut node = Node::new(
                id.to_string(),
                labels.clone(),
                Vec::new(),
                HashMap::from([("key".into(), PropertyValue::Number(id as f64))]),
                30 + id as u64,
            );
            if id == 3 {
                node.deleted = true;
                node.deleted_by = Some(70);
            }
            graph.nodes.push_item(node);
        }
        let mut edge = Edge::new("edge".into(), vec![], 0, 2, HashMap::new(), 80);
        edge.deleted = true;
        edge.deleted_by = Some(90);
        graph.edges.push_item(edge);
        graph
    }

    fn assert_ready(graph: &Graph, clock: u64, a: &[usize], b: &[usize]) {
        assert!(graph.runtime.clock_ready.load(Ordering::Acquire));
        assert_eq!(graph.next_txid.load(Ordering::Relaxed), clock);
        let index = graph.runtime.labels.read();
        let index = index.as_ref().expect("labels must be ready before a query");
        assert_eq!(index.nodes, graph.nodes.len_items());
        for (label, expected) in [("A", a), ("B", b)] {
            let label = graph.labels.read()[label];
            assert_eq!(index.members[&label].as_slice(), expected);
        }
    }

    #[test]
    fn snapshot_decoding_prepares_runtime_and_preserves_the_format() {
        let graph = fixture();
        // This is the preexisting snapshot layout, with no runtime metadata.
        let snapshot =
            bincode::serialize(&(&graph.nodes, &graph.edges, &graph.labels, &graph.indices))
                .unwrap();
        let graph: Graph = bincode::deserialize(&snapshot).unwrap();
        assert_ready(&graph, 91, &[0, 1], &[0, 2]);
        assert_eq!(
            graph.backup().unwrap(),
            bincode::serialize(&(&graph.nodes, &graph.edges, &graph.labels, &graph.indices))
                .unwrap()
        );

        let label = graph.labels.read()["A"];
        let members = graph.label_members(label);
        let rows = graph
            .execute("MATCH (n:A) RETURN COUNT(n) AS count")
            .unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&rows).unwrap(),
            json!([{"count": 2.0}])
        );
        assert!(Arc::ptr_eq(&members, &graph.label_members(label)));
        assert_eq!(graph.next_txid.load(Ordering::Relaxed), 92);
    }

    #[test]
    fn snapshot_clock_accounts_for_all_entity_timestamps() {
        for (node_created, node_deleted, edge_created, edge_deleted, expected) in [
            (100, None, 0, None, 101),
            (0, Some(200), 0, None, 201),
            (0, None, 300, None, 301),
            (0, None, 0, Some(400), 401),
            (0, None, 0, None, 1),
        ] {
            let graph = Graph::new();
            let mut node = Node::new("node".into(), vec![], vec![], HashMap::new(), node_created);
            node.deleted = node_deleted.is_some();
            node.deleted_by = node_deleted;
            graph.nodes.push_item(node);
            let mut edge = Edge::new("edge".into(), vec![], 0, 0, HashMap::new(), edge_created);
            edge.deleted = edge_deleted.is_some();
            edge.deleted_by = edge_deleted;
            graph.edges.push_item(edge);
            let restored: Graph = bincode::deserialize(&graph.backup().unwrap()).unwrap();
            assert!(restored.runtime.clock_ready.load(Ordering::Acquire));
            assert_eq!(restored.next_txid.load(Ordering::Relaxed), expected);
        }

        let empty: Graph = bincode::deserialize(&Graph::new().backup().unwrap()).unwrap();
        assert!(empty.runtime.clock_ready.load(Ordering::Acquire));
        assert_eq!(empty.next_txid.load(Ordering::Relaxed), 1);
        let labels = empty.runtime.labels.read();
        let labels = labels.as_ref().unwrap();
        assert_eq!(labels.nodes, 0);
        assert!(labels.members.is_empty());
    }

    #[test]
    fn snapshot_recovery_keeps_runtime_ready_after_wal_replay() {
        let directory =
            std::env::temp_dir().join(format!("yagdb-runtime-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&directory).unwrap();
        let snapshot = directory.join("graph.bin");
        let wal = directory.join("wal.bin");
        std::fs::write(&snapshot, fixture().backup().unwrap()).unwrap();
        std::fs::write(&wal, []).unwrap();
        {
            let graph = Graph::load_or_create(snapshot.to_str().unwrap(), wal.to_str().unwrap());
            assert_ready(&graph, 91, &[0, 1], &[0, 2]);
        }

        let entries = [
            WalEntry::AddNode {
                id: "new".into(),
                label: 0,
                properties: HashMap::from([("key".into(), PropertyValue::Number(4.0))]),
            },
            WalEntry::SetNodeLabel {
                node_id: 1,
                label_id: 1,
            },
            WalEntry::CreateIndex {
                label: 1,
                property: "key".into(),
                index_type: IndexType::Hash,
            },
            WalEntry::RemoveNodeLabel {
                node_id: 2,
                label_id: 1,
            },
            WalEntry::DeleteNode { node_id: 0 },
            WalEntry::AddEdge {
                id: "new-edge".into(),
                start: 1,
                end: 4,
                labels: vec![],
                properties: HashMap::new(),
            },
            WalEntry::CreateIndex {
                label: 0,
                property: "key".into(),
                index_type: IndexType::Hash,
            },
        ];
        let mut bytes = Vec::new();
        for entry in entries.iter() {
            let encoded = bincode::serialize(entry).unwrap();
            bytes.extend_from_slice(&(encoded.len() as u32).to_le_bytes());
            bytes.extend_from_slice(&encoded);
        }
        std::fs::write(&wal, bytes).unwrap();
        {
            let graph = Graph::load_or_create(snapshot.to_str().unwrap(), wal.to_str().unwrap());
            assert_ready(&graph, 91, &[1, 4], &[1]);
            for query in [
                "MATCH (n:A) RETURN n.key AS key ORDER BY key",
                "MATCH (n:A) WHERE n.key >= 0 RETURN n.key AS key ORDER BY key",
            ] {
                assert_eq!(
                    serde_json::from_str::<serde_json::Value>(&graph.execute(query).unwrap())
                        .unwrap(),
                    json!([{"key": 1.0}, {"key": 4.0}])
                );
            }
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(
                    &graph
                        .execute("MATCH (n:B {key: 1}) RETURN n.key AS key")
                        .unwrap()
                )
                .unwrap(),
                json!([{"key": 1.0}])
            );
            assert_eq!(std::fs::metadata(&wal).unwrap().len(), 0);
        }
        // Loading the checkpoint written by recovery must also stay ready.
        {
            let graph = Graph::load_or_create(snapshot.to_str().unwrap(), wal.to_str().unwrap());
            assert_ready(&graph, 91, &[1, 4], &[1]);
        }
        std::fs::remove_dir_all(directory).unwrap();
    }
}
