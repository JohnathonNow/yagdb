//! Offline bulk import of Neo4j 4.x/5.x standard and aligned record-store dumps.
//!
//! The record layouts follow Neo4j's GPL-3.0 sources, pinned to 5.26.0:
//! <https://github.com/neo4j/neo4j/tree/5.26.0/community/record-storage-engine/src/main/java/org/neo4j/kernel/impl/store>.
//! Archives are streamed to private temporary files, then read through mappings.
//! Nodes and relationships are constructed directly, without Cypher or WAL writes.

mod archive;
mod decode;
mod snapshot;
mod store;
mod value;

use crate::graph::{Graph, ItemStorage};
use crate::node::Node;
use crate::property::PropertyValue;
use archive::Archive;
use parking_lot::RwLock;
use std::collections::HashMap;
use std::io;
use std::path::Path;
use store::{be32, be64, reference, Cycle, Store, StoreFormat};

fn invalid(message: impl std::fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.to_string())
}

#[derive(Debug, Clone)]
pub struct DumpInfo {
    pub format: String,
    pub node_slots: usize,
    pub relationship_slots: usize,
    pub nodes: usize,
    pub relationships: usize,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ImportStats {
    pub nodes: usize,
    pub relationships: usize,
    pub properties: usize,
    /// Values represented as strings because YAGDB has no matching native type.
    pub stringified_properties: usize,
}

/// An extracted dump. Temporary stores are removed when this value is dropped.
pub struct Neo4jDump {
    archive: Archive,
    format: StoreFormat,
}

impl Neo4jDump {
    pub fn open(path: impl AsRef<Path>) -> io::Result<Self> {
        Self::open_with_progress(path, |_| {})
    }

    pub fn open_with_progress(
        path: impl AsRef<Path>,
        mut progress: impl FnMut(&str),
    ) -> io::Result<Self> {
        let archive = Archive::open(path.as_ref(), &mut progress)?;
        let format = archive.format()?;
        progress(&format!("Store format: {}", format.description));
        Ok(Self { archive, format })
    }

    fn store(&self, name: &str, size: usize) -> io::Result<Store<'_>> {
        Store::new(self.archive.bytes(name), size, self.format.aligned)
    }

    fn dynamic(&self, name: &str) -> io::Result<Store<'_>> {
        Store::dynamic(self.archive.bytes(name), self.format.aligned)
    }

    /// Counts live records without allocating graph entities or decoding properties.
    pub fn info(&self) -> io::Result<DumpInfo> {
        let nodes = self.store("neostore.nodestore.db", 15)?;
        let relationships = self.store("neostore.relationshipstore.db", 34)?;
        Ok(DumpInfo {
            format: self.format.description.clone(),
            node_slots: nodes.len(),
            relationship_slots: relationships.len(),
            nodes: nodes.records().filter(|(_, r)| r[0] & 1 != 0).count(),
            relationships: relationships
                .records()
                .filter(|(_, r)| r[0] & 1 != 0)
                .count(),
        })
    }

    pub fn into_graph(self) -> io::Result<(Graph, ImportStats)> {
        self.into_graph_with_progress(|_| {})
    }

    pub fn into_graph_with_progress(
        self,
        mut progress: impl FnMut(&str),
    ) -> io::Result<(Graph, ImportStats)> {
        let mut decoder = decode::Decoder::new(&self)?;
        let node_store = decoder.nodes;
        let edge_store = decoder.relationships;
        let mut node_ids = decode::slots(node_store.len(), usize::MAX)?;
        let mut nodes = Vec::<RwLock<Node>>::new();
        let mut edges = Vec::new();
        progress("Importing nodes");
        for (id, record) in node_store.records().filter(|(_, r)| r[0] & 1 != 0) {
            let node = decoder.node(id, record)?;
            node_ids[id as usize] = nodes.len();
            nodes.push(RwLock::new(node));
            if decoder.stats.nodes % 100_000 == 0 {
                progress(&format!("Imported {} nodes", decoder.stats.nodes));
            }
        }
        progress(&format!(
            "Imported {} nodes; importing relationships",
            decoder.stats.nodes
        ));
        for (id, record) in edge_store.records().filter(|(_, r)| r[0] & 1 != 0) {
            let edge = decoder.edge(id, record, &node_ids)?;
            nodes[edge.start].get_mut().edges.push(edges.len());
            if edge.start != edge.end {
                nodes[edge.end].get_mut().edges.push(edges.len());
            }
            edges.push(RwLock::new(edge));
            if decoder.stats.relationships % 100_000 == 0 {
                progress(&format!(
                    "Imported {} relationships",
                    decoder.stats.relationships
                ));
            }
        }
        let mut graph = Graph::new();
        graph.nodes = ItemStorage::Memory(RwLock::new(nodes));
        graph.edges = ItemStorage::Memory(RwLock::new(edges));
        graph.labels = RwLock::new(decoder.labels);
        Ok((graph, decoder.stats))
    }

    /// Stream a compatible YAGDB snapshot without constructing a resident Graph.
    /// Memory is proportional to the source node ID map and adjacency lists.
    pub fn write_snapshot(self, writer: impl io::Write) -> io::Result<ImportStats> {
        self.write_snapshot_with_progress(writer, |_| {})
    }

    pub fn write_snapshot_with_progress(
        self,
        writer: impl io::Write,
        progress: impl FnMut(&str),
    ) -> io::Result<ImportStats> {
        snapshot::write(&self, writer, progress)
    }
}

fn tokens(records: Store<'_>, names: Store<'_>) -> io::Result<HashMap<u64, String>> {
    let mut result = HashMap::new();
    for (id, record) in records.records().filter(|(_, r)| r[0] & 1 != 0) {
        let name_id = be32(&record[record.len() - 4..]);
        let name = String::from_utf8(names.dynamic_value(u64::from(name_id))?).map_err(invalid)?;
        result.insert(id, name);
    }
    Ok(result)
}

fn token<'a>(tokens: &'a HashMap<u64, String>, id: u64, kind: &str) -> io::Result<&'a str> {
    tokens
        .get(&id)
        .map(String::as_str)
        .ok_or_else(|| invalid(format!("Unknown Neo4j {kind} token {id}")))
}

fn intern(labels: &mut HashMap<String, usize>, name: &str) -> usize {
    if let Some(&id) = labels.get(name) {
        return id;
    }
    let next = labels.len();
    *labels.entry(name.to_owned()).or_insert(next)
}

struct Properties<'a> {
    records: Store<'a>,
    strings: Store<'a>,
    arrays: Store<'a>,
    keys: HashMap<u64, String>,
}

impl Properties<'_> {
    fn read(
        &self,
        mut id: Option<u64>,
        stats: &mut ImportStats,
    ) -> io::Result<HashMap<String, PropertyValue>> {
        let mut properties = HashMap::new();
        let mut previous = None;
        let mut cycle = Cycle::new(id.unwrap_or(0));
        while let Some(current) = id {
            let record = self.records.record(current)?;
            if reference(be32(&record[1..]), u64::from(record[0] & 0xf0) << 28) != previous {
                return Err(invalid(format!(
                    "Broken property chain at record {current}"
                )));
            }
            let words = [
                be64(&record[9..]),
                be64(&record[17..]),
                be64(&record[25..]),
                be64(&record[33..]),
            ];
            let mut offset = 0;
            while offset < 4 && words[offset] != 0 {
                let key = token(&self.keys, words[offset] & 0xff_ffff, "property key")?;
                let value = value::decode(&words[offset..], self.strings, self.arrays)?;
                if properties.insert(key.to_owned(), value.value).is_some() {
                    return Err(invalid(format!("Duplicate property {key:?}")));
                }
                stats.properties += 1;
                stats.stringified_properties += usize::from(value.stringified);
                offset += value.blocks;
            }
            if offset == 0 {
                return Err(invalid(format!(
                    "Property chain refers to unused record {current}"
                )));
            }
            previous = id;
            id = reference(be32(&record[5..]), u64::from(record[0] & 15) << 32);
            if let Some(next) = id {
                cycle.advance(next)?;
            }
        }
        Ok(properties)
    }
}
