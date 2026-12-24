//! Incremental projection state: aggregates retain one accumulator per group;
//! ORDER BY/LIMIT retains only the best SKIP + LIMIT projected rows.
use super::bound::BoundExpr;
use super::{EvalValue, Graph, GraphElement, ResultSet};
use crate::parser::{Expression, OrderItem, ProjectionItem};
use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::sync::Arc;

pub(super) fn output_key(item: &ProjectionItem) -> String {
    match item {
        ProjectionItem::Variable(variable) => variable.clone(),
        ProjectionItem::AliasedVariable(_, alias)
        | ProjectionItem::AliasedProperty(_, _, alias) => alias.clone(),
        ProjectionItem::Property(variable, property) => format!("{}.{}", variable, property),
        ProjectionItem::Aggregate { func, expr, alias } => alias
            .clone()
            .unwrap_or_else(|| format!("{}({})", func, crate::parser::format_expr(expr))),
        ProjectionItem::Function { func, args, alias } => alias.clone().unwrap_or_else(|| {
            crate::parser::format_expr(&Expression::Function(func.clone(), args.clone()))
        }),
        ProjectionItem::Expression { expr, alias } => alias
            .clone()
            .unwrap_or_else(|| crate::parser::format_expr(expr)),
        ProjectionItem::Star => String::new(),
    }
}

#[derive(Default)]
struct Accumulator {
    count: usize,
    sum: f64,
    extreme: Option<GraphElement>,
    values: Vec<GraphElement>,
    unique: HashSet<GraphElement>,
}

impl Accumulator {
    fn add(&mut self, function: &str, value: GraphElement, star: bool) {
        if function == "COUNT" {
            self.count += usize::from(star || value != GraphElement::Null);
            return;
        }
        if value == GraphElement::Null {
            return;
        }
        match function {
            "SUM" | "AVG" => {
                if let GraphElement::Number(value) = value {
                    self.sum += value;
                    self.count += 1;
                }
            }
            "MIN" | "MAX" => {
                if self.extreme.as_ref().is_none_or(|current| {
                    value.partial_cmp(current)
                        == Some(if function == "MIN" {
                            Ordering::Less
                        } else {
                            Ordering::Greater
                        })
                }) {
                    self.extreme = Some(value);
                }
            }
            "COLLECT" => self.values.push(value),
            "UNIQUE" => {
                if self.unique.insert(value.clone()) {
                    self.values.push(value);
                }
            }
            _ => {}
        }
    }

    fn finish(self, function: &str) -> GraphElement {
        match function {
            "COUNT" => GraphElement::Number(self.count as f64),
            "SUM" => GraphElement::Number(self.sum),
            "AVG" if self.count > 0 => GraphElement::Number(self.sum / self.count as f64),
            "MIN" | "MAX" => self.extreme.unwrap_or(GraphElement::Null),
            "COLLECT" | "UNIQUE" => GraphElement::List(self.values),
            _ => GraphElement::Null,
        }
    }
}

struct Group {
    fields: Vec<GraphElement>,
    aggregates: Vec<Accumulator>,
}

impl Group {
    fn new(fields: Vec<GraphElement>, count: usize) -> Self {
        Self {
            fields,
            aggregates: (0..count).map(|_| Accumulator::default()).collect(),
        }
    }
}

pub(super) struct ProjectionState {
    expressions: Option<Vec<Option<BoundExpr>>>,
    keys: Vec<String>,
    grouping: Vec<usize>,
    group_key: Vec<GraphElement>,
    pub groups_retained: usize,
    groups: indexmap::IndexMap<Vec<GraphElement>, Group>,
    seen: HashSet<Vec<GraphElement>>,
    heap: BinaryHeap<SortRow>,
    all: Vec<SortRow>,
    directions: Arc<Vec<bool>>,
    keep: Option<usize>,
    sequence: usize,
    pub retained: usize,
}

impl ProjectionState {
    pub(super) fn new(
        order: Option<&[OrderItem]>,
        skip: Option<usize>,
        limit: Option<usize>,
    ) -> Self {
        Self {
            expressions: None,
            keys: Vec::new(),
            grouping: Vec::new(),
            group_key: Vec::new(),
            groups_retained: 0,
            groups: indexmap::IndexMap::new(),
            seen: HashSet::new(),
            heap: BinaryHeap::new(),
            all: Vec::new(),
            directions: Arc::new(
                order
                    .unwrap_or_default()
                    .iter()
                    .map(|item| item.asc)
                    .collect(),
            ),
            keep: limit.map(|limit| skip.unwrap_or(0).saturating_add(limit)),
            sequence: 0,
            retained: 0,
        }
    }

    pub(super) fn accumulate(
        &mut self,
        graph: &Graph,
        items: &[ProjectionItem],
        input: &ResultSet,
        projected: &ResultSet,
        params: &HashMap<String, GraphElement>,
    ) {
        if self.expressions.is_none() {
            self.keys = items.iter().map(output_key).collect();
            self.grouping = items
                .iter()
                .enumerate()
                .filter_map(|(index, item)| {
                    (!matches!(item, ProjectionItem::Aggregate { .. })).then_some(index)
                })
                .collect();
            self.expressions = Some(
                items
                    .iter()
                    .map(|item| {
                        if let ProjectionItem::Aggregate { expr, .. } = item {
                            Some(BoundExpr::new(expr.clone(), input))
                        } else {
                            None
                        }
                    })
                    .collect(),
            );
        }
        self.group_key.clear();
        for &index in &self.grouping {
            self.group_key.push(
                projected
                    .get(0, &self.keys[index])
                    .cloned()
                    .unwrap_or(GraphElement::Null),
            );
        }
        let index = if let Some(index) = self.groups.get_index_of(&self.group_key) {
            index
        } else {
            let fields = items
                .iter()
                .enumerate()
                .map(|(index, _)| {
                    projected
                        .get(0, &self.keys[index])
                        .cloned()
                        .unwrap_or(GraphElement::Null)
                })
                .collect();
            self.groups
                .insert_full(self.group_key.clone(), Group::new(fields, items.len()))
                .0
        };
        let group = self.groups.get_index_mut(index).unwrap().1;
        let expressions = self.expressions.as_ref().unwrap();
        for (index, item) in items.iter().enumerate() {
            if let ProjectionItem::Aggregate { func, expr, .. } = item {
                let star = matches!(expr, Expression::Variable(variable) if variable == "*");
                let value = if star {
                    GraphElement::Null
                } else {
                    expressions[index]
                        .as_ref()
                        .unwrap()
                        .element(graph, input, params)
                };
                group.aggregates[index].add(func, value, star);
            }
        }
        self.groups_retained = self.groups_retained.max(self.groups.len());
    }

    pub(super) fn accept(
        &mut self,
        graph: &Graph,
        row: ResultSet,
        source: &ResultSet,
        items: &[ProjectionItem],
        distinct: bool,
        order: Option<&[OrderItem]>,
        params: &HashMap<String, GraphElement>,
    ) -> Option<ResultSet> {
        if distinct {
            let key = if matches!(items, [ProjectionItem::Star]) {
                let mut keys: Vec<_> = row.columns.keys().collect();
                keys.sort();
                keys.iter()
                    .map(|key| row.get(0, key).cloned().unwrap_or(GraphElement::Null))
                    .collect()
            } else {
                items
                    .iter()
                    .map(|item| {
                        row.get(0, &output_key(item))
                            .cloned()
                            .unwrap_or(GraphElement::Null)
                    })
                    .collect()
            };
            if !self.seen.insert(key) {
                return None;
            }
        }
        if let Some(order) = order {
            let mut environment = None;
            let keys = order
                .iter()
                .map(|order| {
                    let key = match &order.expr {
                        Expression::Variable(variable) if row.columns.contains_key(variable) => {
                            Some(variable.clone())
                        }
                        expression => items.iter().find_map(|item| {
                            let matched = match item {
                                ProjectionItem::Property(variable, property)
                                | ProjectionItem::AliasedProperty(variable, property, _) => {
                                    *expression
                                        == Expression::Property(variable.clone(), property.clone())
                                }
                                ProjectionItem::Variable(variable)
                                | ProjectionItem::AliasedVariable(variable, _) => {
                                    *expression == Expression::Variable(variable.clone())
                                }
                                ProjectionItem::Expression { expr, .. } => expression == expr,
                                ProjectionItem::Function { func, args, .. } => {
                                    *expression == Expression::Function(func.clone(), args.clone())
                                }
                                _ => false,
                            };
                            matched.then(|| output_key(item))
                        }),
                    };
                    if let Some(key) = key {
                        if let Some(value) = row.columns.get(&key).and_then(|values| values.first())
                        {
                            return match value {
                                GraphElement::Node(_)
                                | GraphElement::Edge(_)
                                | GraphElement::EdgeArray(_)
                                | GraphElement::Path(_)
                                | GraphElement::List(_)
                                | GraphElement::Map(_) => {
                                    GraphElement::String(graph.format_element(value))
                                }
                                value => value.clone(),
                            };
                        }
                    }
                    let environment = environment.get_or_insert_with(|| {
                        let mut environment = ResultSet::new();
                        environment.push_merged_row(source, 0, &row, 0);
                        environment
                    });
                    owned(graph.evaluate_expression(&order.expr, environment, 0, params))
                })
                .collect();
            let sorted = SortRow {
                keys,
                row,
                sequence: self.sequence,
                directions: self.directions.clone(),
            };
            self.sequence += 1;
            if let Some(keep) = self.keep {
                if self.heap.len() < keep {
                    self.heap.push(sorted);
                } else if self.heap.peek().is_some_and(|worst| sorted < *worst) {
                    *self.heap.peek_mut().unwrap() = sorted;
                }
                self.retained = self.retained.max(self.heap.len());
            } else {
                self.all.push(sorted);
                self.retained = self.retained.max(self.all.len());
            }
            None
        } else {
            Some(row)
        }
    }

    pub(super) fn finish(
        &mut self,
        graph: &Graph,
        items: &[ProjectionItem],
        aggregate: bool,
        distinct: bool,
        order: Option<&[OrderItem]>,
        params: &HashMap<String, GraphElement>,
    ) -> Vec<ResultSet> {
        let mut output = Vec::new();
        if aggregate {
            if self.groups.is_empty()
                && items
                    .iter()
                    .all(|item| matches!(item, ProjectionItem::Aggregate { .. }))
            {
                self.groups.insert(
                    Vec::new(),
                    Group::new(vec![GraphElement::Null; items.len()], items.len()),
                );
            }
            for (_, mut group) in std::mem::take(&mut self.groups) {
                let bindings = items
                    .iter()
                    .enumerate()
                    .filter(|(_, item)| !matches!(item, ProjectionItem::Star))
                    .map(|(index, item)| {
                        let value = if let ProjectionItem::Aggregate { func, .. } = item {
                            std::mem::take(&mut group.aggregates[index]).finish(func)
                        } else {
                            std::mem::replace(&mut group.fields[index], GraphElement::Null)
                        };
                        (output_key(item), value)
                    });
                let mut row = ResultSet::new();
                row.push_row_from(&ResultSet::new(), 0, bindings);
                if let Some(row) =
                    self.accept(graph, row.clone(), &row, items, distinct, order, params)
                {
                    output.push(row);
                }
            }
        }
        if order.is_some() {
            let sorted = if self.keep.is_some() {
                std::mem::take(&mut self.heap).into_sorted_vec()
            } else {
                let mut all = std::mem::take(&mut self.all);
                all.sort();
                all
            };
            output.extend(sorted.into_iter().map(|row| row.row));
        }
        output
    }
}

struct SortRow {
    keys: Vec<GraphElement>,
    row: ResultSet,
    sequence: usize,
    directions: Arc<Vec<bool>>,
}

fn owned(value: EvalValue<'_>) -> GraphElement {
    match value {
        EvalValue::String(value) => GraphElement::String(value.into_owned()),
        EvalValue::Number(value) => GraphElement::Number(value),
        EvalValue::Boolean(value) => GraphElement::Boolean(value),
        EvalValue::Date(value) => GraphElement::Date(value),
        EvalValue::DateTime(value) => GraphElement::DateTime(value),
        EvalValue::Null => GraphElement::Null,
    }
}

fn borrowed(value: &GraphElement) -> EvalValue<'_> {
    match value {
        GraphElement::String(value) => EvalValue::String(value.as_str().into()),
        GraphElement::Number(value) => EvalValue::Number(*value),
        GraphElement::Boolean(value) => EvalValue::Boolean(*value),
        GraphElement::Date(value) => EvalValue::Date(*value),
        GraphElement::DateTime(value) => EvalValue::DateTime(*value),
        _ => EvalValue::Null,
    }
}

impl PartialEq for SortRow {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}
impl Eq for SortRow {}
impl PartialOrd for SortRow {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for SortRow {
    fn cmp(&self, other: &Self) -> Ordering {
        for ((a, b), asc) in self
            .keys
            .iter()
            .zip(&other.keys)
            .zip(self.directions.iter())
        {
            let comparison = borrowed(a)
                .partial_cmp(&borrowed(b))
                .unwrap_or(Ordering::Equal);
            let comparison = if *asc {
                comparison
            } else {
                comparison.reverse()
            };
            if comparison != Ordering::Equal {
                return comparison;
            }
        }
        self.sequence.cmp(&other.sequence)
    }
}
