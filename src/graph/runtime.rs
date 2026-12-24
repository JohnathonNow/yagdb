use super::{Graph, WalEntry};
use crate::parser::{parse_query, RelDirection};
use crate::planner::{QueryPlan, QueryPlanner};
use lru::LruCache;
use parking_lot::{Mutex, RwLock};
use std::collections::HashMap;
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

#[derive(Default)]
struct LabelIndex {
    nodes: usize,
    members: HashMap<usize, Arc<Vec<usize>>>,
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
        let nodes = self.nodes.len_items();
        {
            let index = self.runtime.labels.read();
            if let Some(index) = index.as_ref().filter(|index| index.nodes == nodes) {
                return index.members.get(&label).cloned().unwrap_or_default();
            }
        }
        let mut index = self.runtime.labels.write();
        if index.as_ref().is_none_or(|index| index.nodes != nodes) {
            let mut members: HashMap<usize, Arc<Vec<usize>>> = HashMap::new();
            for id in 0..nodes {
                self.nodes.with_item(id, |node| {
                    if !node.deleted {
                        for &label in &node.labels {
                            let ids = Arc::make_mut(members.entry(label).or_default());
                            if ids.last() != Some(&id) {
                                ids.push(id);
                            }
                        }
                    }
                });
            }
            *index = Some(LabelIndex { nodes, members });
        }
        index
            .as_ref()
            .unwrap()
            .members
            .get(&label)
            .cloned()
            .unwrap_or_default()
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
            | WalEntry::DeleteNode { .. } => *self.runtime.labels.write() = None,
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
