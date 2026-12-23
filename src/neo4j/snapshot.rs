use super::decode::{endpoints, slots, Decoder};
use super::{invalid, ImportStats, Neo4jDump};
use crate::graph::IndexMap;
use crate::node::Node;
use serde::ser::{Error, SerializeSeq, SerializeStruct};
use serde::{Serialize, Serializer};
use std::cell::RefCell;
use std::collections::HashMap;
use std::io::{self, BufWriter, Write};

struct Topology {
    node_ids: Vec<usize>,
    offsets: Vec<usize>,
    adjacency: Vec<usize>,
    nodes: usize,
    edges: usize,
}

impl Topology {
    fn build(decoder: &Decoder<'_>, progress: &mut impl FnMut(&str)) -> io::Result<Self> {
        progress("Mapping node IDs");
        let mut node_ids = slots(decoder.nodes.len(), usize::MAX)?;
        let mut nodes = 0;
        for (id, _) in decoder.nodes.records().filter(|(_, r)| r[0] & 1 != 0) {
            node_ids[id as usize] = nodes;
            nodes += 1;
        }
        progress(&format!("Counting adjacency for {nodes} nodes"));
        let mut offsets = slots(
            nodes
                .checked_add(1)
                .ok_or_else(|| invalid("Too many nodes"))?,
            0,
        )?;
        let mut edges = 0;
        for (id, record) in decoder
            .relationships
            .records()
            .filter(|(_, r)| r[0] & 1 != 0)
        {
            let (start, end) = endpoints(id, record, &node_ids)?;
            offsets[start + 1] = offsets[start + 1]
                .checked_add(1)
                .ok_or_else(|| invalid("Node degree overflow"))?;
            if start != end {
                offsets[end + 1] = offsets[end + 1]
                    .checked_add(1)
                    .ok_or_else(|| invalid("Node degree overflow"))?;
            }
            edges += 1;
        }
        for index in 1..offsets.len() {
            offsets[index] = offsets[index]
                .checked_add(offsets[index - 1])
                .ok_or_else(|| invalid("Adjacency size overflow"))?;
        }
        progress(&format!("Building adjacency for {edges} relationships"));
        let mut adjacency = slots(*offsets.last().unwrap(), 0)?;
        let mut cursors = slots(nodes, 0)?;
        cursors.copy_from_slice(&offsets[..nodes]);
        for (edge, (id, record)) in decoder
            .relationships
            .records()
            .filter(|(_, r)| r[0] & 1 != 0)
            .enumerate()
        {
            let (start, end) = endpoints(id, record, &node_ids)?;
            adjacency[cursors[start]] = edge;
            cursors[start] += 1;
            if start != end {
                adjacency[cursors[end]] = edge;
                cursors[end] += 1;
            }
        }
        Ok(Self {
            node_ids,
            offsets,
            adjacency,
            nodes,
            edges,
        })
    }

    fn edges_for(&self, node: usize) -> &[usize] {
        &self.adjacency[self.offsets[node]..self.offsets[node + 1]]
    }
}

struct State<'a, P> {
    decoder: Decoder<'a>,
    progress: P,
}

struct Snapshot<'a, P> {
    topology: Topology,
    state: RefCell<State<'a, P>>,
}

// Serialize exactly Graph's four persisted fields. Each entity and its
// properties is dropped after writing; only the compact CSR topology stays in
// memory. No snapshot bytes are retained in a separate serialization buffer.
impl<P: FnMut(&str)> Serialize for Snapshot<'_, P> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut graph = serializer.serialize_struct("Graph", 4)?;
        graph.serialize_field("nodes", &Nodes(self))?;
        graph.serialize_field("edges", &Edges(self))?;
        graph.serialize_field("labels", &self.state.borrow().decoder.labels)?;
        let indices = HashMap::<usize, HashMap<String, IndexMap>>::new();
        graph.serialize_field("indices", &indices)?;
        graph.end()
    }
}

struct Nodes<'s, 'a, P>(&'s Snapshot<'a, P>);
struct Edges<'s, 'a, P>(&'s Snapshot<'a, P>);

impl<P: FnMut(&str)> Serialize for Nodes<'_, '_, P> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let source = self.0;
        let store = source.state.borrow().decoder.nodes;
        let mut sequence = serializer.serialize_seq(Some(source.topology.nodes))?;
        for (dense_id, (id, record)) in store.records().filter(|(_, r)| r[0] & 1 != 0).enumerate() {
            let mut state = source.state.borrow_mut();
            let node = state.decoder.node(id, record).map_err(S::Error::custom)?;
            let count = state.decoder.stats.nodes;
            if count % 100_000 == 0 {
                (state.progress)(&format!("Wrote {count} nodes"));
            }
            drop(state);
            sequence.serialize_element(&NodeWithEdges {
                node: &node,
                edges: source.topology.edges_for(dense_id),
            })?;
        }
        sequence.end()
    }
}

impl<P: FnMut(&str)> Serialize for Edges<'_, '_, P> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let source = self.0;
        let store = source.state.borrow().decoder.relationships;
        let mut sequence = serializer.serialize_seq(Some(source.topology.edges))?;
        for (id, record) in store.records().filter(|(_, r)| r[0] & 1 != 0) {
            let mut state = source.state.borrow_mut();
            let edge = state
                .decoder
                .edge(id, record, &source.topology.node_ids)
                .map_err(S::Error::custom)?;
            let count = state.decoder.stats.relationships;
            if count % 100_000 == 0 {
                (state.progress)(&format!("Wrote {count} relationships"));
            }
            drop(state);
            sequence.serialize_element(&edge)?;
        }
        sequence.end()
    }
}

struct NodeWithEdges<'a> {
    node: &'a Node,
    edges: &'a [usize],
}

impl Serialize for NodeWithEdges<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut node = serializer.serialize_struct("Node", 7)?;
        node.serialize_field("id", &self.node.id)?;
        node.serialize_field("labels", &self.node.labels)?;
        node.serialize_field("edges", self.edges)?;
        node.serialize_field("properties", &self.node.properties)?;
        node.serialize_field("deleted", &self.node.deleted)?;
        node.serialize_field("created_by", &self.node.created_by)?;
        node.serialize_field("deleted_by", &self.node.deleted_by)?;
        node.end()
    }
}

pub(super) fn write<P: FnMut(&str)>(
    dump: &Neo4jDump,
    writer: impl Write,
    mut progress: P,
) -> io::Result<ImportStats> {
    let decoder = Decoder::new(dump)?;
    let topology = Topology::build(&decoder, &mut progress)?;
    progress("Writing nodes and properties to snapshot");
    let snapshot = Snapshot {
        topology,
        state: RefCell::new(State { decoder, progress }),
    };
    let mut writer = BufWriter::with_capacity(1024 * 1024, writer);
    bincode::serialize_into(&mut writer, &snapshot).map_err(|error| match *error {
        bincode::ErrorKind::Io(error) => error,
        error => invalid(error),
    })?;
    writer.flush()?;
    Ok(snapshot.state.into_inner().decoder.stats)
}
