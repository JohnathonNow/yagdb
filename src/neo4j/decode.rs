use super::store::{be32, reference, Store};
use super::{intern, invalid, token, tokens, value, ImportStats, Neo4jDump, Properties};
use crate::{edge::Edge, node::Node};
use std::collections::HashMap;
use std::convert::TryInto;
use std::io;

pub(super) struct Decoder<'a> {
    pub nodes: Store<'a>,
    pub relationships: Store<'a>,
    pub labels: HashMap<String, usize>,
    pub stats: ImportStats,
    dynamic_labels: Store<'a>,
    label_names: HashMap<u64, String>,
    type_names: HashMap<u64, String>,
    properties: Properties<'a>,
}

impl<'a> Decoder<'a> {
    pub fn new(dump: &'a Neo4jDump) -> io::Result<Self> {
        Ok(Self {
            nodes: dump.store("neostore.nodestore.db", 15)?,
            relationships: dump.store("neostore.relationshipstore.db", 34)?,
            dynamic_labels: dump.dynamic("neostore.nodestore.db.labels")?,
            label_names: tokens(
                dump.store("neostore.labeltokenstore.db", 5)?,
                dump.dynamic("neostore.labeltokenstore.db.names")?,
            )?,
            type_names: tokens(
                dump.store("neostore.relationshiptypestore.db", 5)?,
                dump.dynamic("neostore.relationshiptypestore.db.names")?,
            )?,
            properties: Properties {
                records: dump.store("neostore.propertystore.db", 41)?,
                strings: dump.dynamic("neostore.propertystore.db.strings")?,
                arrays: dump.dynamic("neostore.propertystore.db.arrays")?,
                keys: tokens(
                    dump.store("neostore.propertystore.db.index", 9)?,
                    dump.dynamic("neostore.propertystore.db.index.keys")?,
                )?,
            },
            labels: HashMap::new(),
            stats: ImportStats::default(),
        })
    }

    pub fn node(&mut self, source_id: u64, record: &[u8]) -> io::Result<Node> {
        let field = u64::from(be32(&record[9..])) | (u64::from(record[13]) << 32);
        let source_labels = if field & (1 << 39) != 0 {
            if field & (7 << 36) != 0 {
                return Err(invalid("Invalid dynamic label pointer"));
            }
            let values =
                value::dynamic_array(&self.dynamic_labels.dynamic_value(field & ((1 << 36) - 1))?)?;
            if values.first().and_then(serde_json::Value::as_u64) != Some(source_id) {
                return Err(invalid(format!(
                    "Dynamic labels have the wrong owner for node {source_id}"
                )));
            }
            values[1..]
                .iter()
                .map(|v| {
                    v.as_u64()
                        .ok_or_else(|| invalid("Invalid dynamic label ID"))
                })
                .collect::<io::Result<Vec<_>>>()?
        } else {
            let count = (field >> 36) as usize;
            if count == 0 {
                Vec::new()
            } else {
                let width = 36 / count;
                (0..count)
                    .map(|i| (field >> (i * width)) & ((1 << width) - 1))
                    .collect()
            }
        };
        let mut node_labels = Vec::with_capacity(source_labels.len());
        for label in source_labels {
            let id = intern(&mut self.labels, token(&self.label_names, label, "label")?);
            if node_labels.contains(&id) {
                return Err(invalid("Duplicate node label"));
            }
            node_labels.push(id);
        }
        let properties = self
            .properties
            .read(
                reference(be32(&record[5..]), u64::from(record[0] & 0xf0) << 28),
                &mut self.stats,
            )
            .map_err(|e| invalid(format!("Node {source_id}: {e}")))?;
        self.stats.nodes += 1;
        Ok(Node::new(
            source_id.to_string(),
            node_labels,
            Vec::new(),
            properties,
            0,
        ))
    }

    pub fn edge(&mut self, source_id: u64, record: &[u8], node_ids: &[usize]) -> io::Result<Edge> {
        let (start, end) = endpoints(source_id, record, node_ids)?;
        let label = intern(
            &mut self.labels,
            token(
                &self.type_names,
                u64::from(be32(&record[9..]) & 65535),
                "relationship type",
            )?,
        );
        let properties = self
            .properties
            .read(
                reference(be32(&record[29..]), u64::from(record[0] & 0xf0) << 28),
                &mut self.stats,
            )
            .map_err(|e| invalid(format!("Relationship {source_id}: {e}")))?;
        self.stats.relationships += 1;
        Ok(Edge::new(
            source_id.to_string(),
            vec![label],
            start,
            end,
            properties,
            0,
        ))
    }
}

pub(super) fn endpoints(
    source_id: u64,
    record: &[u8],
    node_ids: &[usize],
) -> io::Result<(usize, usize)> {
    let type_field = be32(&record[9..]);
    let start = u64::from(be32(&record[1..])) | (u64::from(record[0] & 14) << 31);
    let end = u64::from(be32(&record[5..])) | (u64::from(type_field & 0x7000_0000) << 4);
    let endpoint = |id: u64| -> io::Result<usize> {
        let slot: usize = id.try_into().map_err(invalid)?;
        node_ids
            .get(slot)
            .copied()
            .filter(|&n| n != usize::MAX)
            .ok_or_else(|| {
                invalid(format!(
                    "Relationship {source_id} refers to missing node {id}"
                ))
            })
    };
    Ok((endpoint(start)?, endpoint(end)?))
}

pub(super) fn slots(length: usize, value: usize) -> io::Result<Vec<usize>> {
    let mut slots = Vec::new();
    slots.try_reserve_exact(length).map_err(invalid)?;
    slots.resize(length, value);
    Ok(slots)
}
