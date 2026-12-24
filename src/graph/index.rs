use super::{Graph, IndexMap, IndexType};
use crate::property::PropertyValue;
use std::collections::{BTreeMap, HashMap};
use std::ops::Bound;
use std::sync::Arc;

pub(super) type NumericStrings = BTreeMap<PropertyValue, Vec<usize>>;
pub(super) type CompositeKeys = HashMap<(usize, String), HashMap<usize, PropertyValue>>;

pub(super) fn normalized(value: &PropertyValue) -> PropertyValue {
    match value {
        PropertyValue::String(value) => value
            .parse::<f64>()
            .ok()
            .filter(|number| !number.is_nan())
            .map(|number| PropertyValue::Number(if number == 0.0 { 0.0 } else { number }))
            .unwrap_or_else(|| PropertyValue::String(value.clone())),
        PropertyValue::Number(value) if *value == 0.0 => PropertyValue::Number(0.0),
        value => value.clone(),
    }
}

pub(super) fn composite_value(values: &[PropertyValue]) -> PropertyValue {
    PropertyValue::String(
        serde_json::to_string(&values.iter().map(normalized).collect::<Vec<_>>()).unwrap(),
    )
}

pub(super) fn property_key(
    property: &str,
    properties: &HashMap<String, PropertyValue>,
) -> Option<PropertyValue> {
    if !property.contains(',') {
        return properties.get(property).cloned();
    }
    let values = property
        .split(',')
        .map(|property| properties.get(property).cloned())
        .collect::<Option<Vec<_>>>()?;
    Some(composite_value(&values))
}

impl IndexMap {
    pub(super) fn insert_id(&mut self, value: PropertyValue, id: usize) {
        let ids = match self {
            Self::Hash(map) => map.entry(value).or_default(),
            Self::BTree(map) => map.entry(value).or_default(),
        };
        ids.push(id);
    }

    pub(super) fn exact(&self, value: &PropertyValue) -> Option<&Vec<usize>> {
        match self {
            Self::Hash(map) => map.get(value),
            Self::BTree(map) => map.get(value),
        }
    }

    pub(super) fn distinct_values(&self) -> usize {
        match self {
            Self::Hash(map) => map.len(),
            Self::BTree(map) => map.len(),
        }
    }
    pub(super) fn average_posting_length(&self) -> usize {
        let lengths: Vec<_> = match self {
            Self::Hash(map) => map.values().take(32).map(Vec::len).collect(),
            Self::BTree(map) => map.values().take(32).map(Vec::len).collect(),
        };
        (lengths.iter().sum::<usize>() / lengths.len().max(1)).max(1)
    }
}

impl Graph {
    pub fn create_composite_index(&self, label: usize, properties: &[&str], kind: IndexType) {
        self.create_index(label, properties.join(","), kind);
    }

    pub(super) fn refresh_composite_node(&self, node_id: usize) {
        let mut indices = self.indices.write();
        if !indices
            .values()
            .any(|indices| indices.keys().any(|key| key.contains(',')))
        {
            return;
        }
        let mut reverse = self.runtime.composite_keys.lock();
        let reverse = reverse.get_or_insert_with(|| {
            indices
                .iter()
                .flat_map(|(&label, indices)| {
                    indices.iter().filter_map(move |(property, index)| {
                        if !property.contains(',') {
                            return None;
                        }
                        let mut keys = HashMap::new();
                        match index {
                            IndexMap::Hash(map) => {
                                for (key, ids) in map {
                                    for &id in ids {
                                        keys.insert(id, key.clone());
                                    }
                                }
                            }
                            IndexMap::BTree(map) => {
                                for (key, ids) in map {
                                    for &id in ids {
                                        keys.insert(id, key.clone());
                                    }
                                }
                            }
                        }
                        Some(((label, property.clone()), keys))
                    })
                })
                .collect()
        });
        self.nodes.with_item(node_id, |node| {
            for (&label, indices) in indices.iter_mut() {
                for (property, index) in indices
                    .iter_mut()
                    .filter(|(property, _)| property.contains(','))
                {
                    let keys = reverse.entry((label, property.clone())).or_default();
                    if let Some(old) = keys.remove(&node_id) {
                        let ids = match index {
                            IndexMap::Hash(map) => map.get_mut(&old),
                            IndexMap::BTree(map) => map.get_mut(&old),
                        };
                        if let Some(ids) = ids {
                            ids.retain(|&id| id != node_id);
                        }
                    }
                    if !node.deleted && node.labels.contains(&label) {
                        if let Some(key) = property_key(property, &node.properties) {
                            index.insert_id(key.clone(), node_id);
                            keys.insert(node_id, key);
                        }
                    }
                }
            }
        });
    }

    pub(super) fn rebuild_composites(&self) {
        let definitions: Vec<_> = self
            .indices
            .read()
            .iter()
            .flat_map(|(&label, indices)| {
                indices
                    .iter()
                    .filter(|(key, _)| key.contains(','))
                    .map(move |(key, index)| {
                        (
                            label,
                            key.clone(),
                            match index {
                                IndexMap::Hash(_) => IndexType::Hash,
                                IndexMap::BTree(_) => IndexType::BTree,
                            },
                        )
                    })
            })
            .collect();
        for (label, property, kind) in definitions {
            self.create_index_internal(label, property, kind);
        }
    }

    /// Numeric strings and numbers compare equal in WHERE. Keep a secondary
    /// ordered directory of numeric string keys so seeks preserve that behavior.
    fn numeric_strings(
        &self,
        label: usize,
        property: &str,
        index: &IndexMap,
    ) -> Arc<NumericStrings> {
        let key = (label, property.to_string());
        let mut cache = self.runtime.numeric_strings.lock();
        cache
            .entry(key)
            .or_insert_with(|| {
                let mut numbers = NumericStrings::new();
                let mut add = |value: &PropertyValue, ids: &Vec<usize>| {
                    if matches!(value, PropertyValue::String(_)) {
                        if let PropertyValue::Number(number) = normalized(value) {
                            numbers
                                .entry(PropertyValue::Number(number))
                                .or_default()
                                .extend(ids);
                        }
                    }
                };
                match index {
                    IndexMap::Hash(map) => {
                        for (value, ids) in map {
                            add(value, ids);
                        }
                    }
                    IndexMap::BTree(map) => {
                        for (value, ids) in map {
                            add(value, ids);
                        }
                    }
                }
                Arc::new(numbers)
            })
            .clone()
    }

    pub(super) fn index_candidates(
        &self,
        label: &str,
        property: &str,
        values: &[PropertyValue],
        range: Option<(&Bound<PropertyValue>, &Bound<PropertyValue>)>,
        strict: bool,
    ) -> Vec<usize> {
        let label = match self.labels.read().get(label).copied() {
            Some(label) => label,
            None => return Vec::new(),
        };
        let indices = self.indices.read();
        let index = match indices
            .get(&label)
            .and_then(|indices| indices.get(property))
        {
            Some(index) => index,
            None => {
                drop(indices);
                // A running plan may outlive a concurrent DROP INDEX. Its
                // pattern and residual predicates still validate these IDs.
                return self.label_members(label).as_ref().clone();
            }
        };
        let mut ids = Vec::new();
        if let Some((lower, upper)) = range {
            if let IndexMap::BTree(map) = index {
                let sample = match (lower, upper) {
                    (Bound::Included(value) | Bound::Excluded(value), _)
                    | (_, Bound::Included(value) | Bound::Excluded(value)) => Some(value),
                    _ => None,
                };
                if valid_bounds(lower, upper) {
                    for (value, found) in map.range((lower.clone(), upper.clone())) {
                        if sample.is_none_or(|sample| {
                            std::mem::discriminant(sample) == std::mem::discriminant(value)
                        }) {
                            ids.extend(found);
                        }
                    }
                }
                if !strict {
                    let numeric_bound = |bound: &Bound<PropertyValue>| match bound {
                        Bound::Included(value) => Bound::Included(normalized(value)),
                        Bound::Excluded(value) => Bound::Excluded(normalized(value)),
                        Bound::Unbounded => Bound::Unbounded,
                    };
                    match sample {
                        Some(PropertyValue::Number(_)) if valid_bounds(lower, upper) => {
                            for (_, found) in self
                                .numeric_strings(label, property, index)
                                .range((lower.clone(), upper.clone()))
                            {
                                ids.extend(found);
                            }
                        }
                        Some(value @ PropertyValue::String(_))
                            if matches!(normalized(value), PropertyValue::Number(_)) =>
                        {
                            let low = numeric_bound(lower);
                            let high = numeric_bound(upper);
                            if valid_bounds(&low, &high) {
                                for (value, found) in map.range((low, high)) {
                                    if matches!(value, PropertyValue::Number(_)) {
                                        ids.extend(found);
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
        } else if property.contains(',') {
            if let Some(found) = index.exact(&composite_value(values)) {
                ids.extend(found);
            }
        } else if let Some(value) = values.first() {
            if let Some(found) = index.exact(value) {
                ids.extend(found);
            }
            if !strict {
                match value {
                    PropertyValue::Number(_) => {
                        if let Some(found) = self.numeric_strings(label, property, index).get(value)
                        {
                            ids.extend(found);
                        }
                    }
                    PropertyValue::String(_) => {
                        if let number @ PropertyValue::Number(_) = normalized(value) {
                            if let Some(found) = index.exact(&number) {
                                ids.extend(found);
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        ids.sort_unstable();
        ids.dedup();
        ids
    }
}

fn valid_bounds(lower: &Bound<PropertyValue>, upper: &Bound<PropertyValue>) -> bool {
    match (lower, upper) {
        (Bound::Included(a), Bound::Included(b)) => a <= b,
        (Bound::Included(a) | Bound::Excluded(a), Bound::Included(b) | Bound::Excluded(b)) => a < b,
        _ => true,
    }
}
