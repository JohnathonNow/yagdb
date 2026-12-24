//! Row-at-a-time execution between materializing operations. Visitors return
//! Break when a downstream limit or disconnected consumer stops the producer.
use super::join::hash_key_value;
use super::{Graph, GraphElement, IndexMap, ResultSet};
use crate::parser::{CompareOp, Expression, NodePattern, ProjectionItem, RelPattern};
use crate::planner::{ExecutionStep, PlanNode};
use crate::property::PropertyValue;
use std::cell::RefCell;
use std::collections::HashMap;
use std::ops::ControlFlow::{self, Break, Continue};
use std::rc::Rc;

pub(super) type VisitResult = Result<ControlFlow<()>, String>;
pub(super) type RowVisitor<'a> = dyn FnMut(&ResultSet) -> VisitResult + 'a;
type PropertyTable = HashMap<Vec<PropertyValue>, Vec<usize>>;

pub(super) fn can_pipeline(step: &ExecutionStep) -> bool {
    match step {
        ExecutionStep::Match(_, Some(_), ..) | ExecutionStep::Unwind(_) => true,
        ExecutionStep::With(false, items, None, ..)
        | ExecutionStep::Return(false, items, None, ..) => items
            .iter()
            .all(|item| !matches!(item, ProjectionItem::Aggregate { .. })),
        _ => false,
    }
}

#[derive(Default)]
struct Lookup {
    ids: Vec<usize>,
    scanned: usize,
    complete: bool,
}

#[derive(Default)]
struct Window {
    skip: usize,
    remaining: Option<usize>,
}

#[derive(Default)]
struct OperatorStats {
    rows: usize,
    bound_target: bool,
}

struct Pipeline<'a> {
    graph: &'a Graph,
    txid: u64,
    params: &'a HashMap<String, GraphElement>,
    // Plan addresses are stable for this execution. Only compact node IDs and
    // property join build tables are cached, never Cartesian-product rows.
    lookups: RefCell<HashMap<usize, Lookup>>,
    property_tables: RefCell<HashMap<usize, Rc<PropertyTable>>>,
    windows: RefCell<Vec<Window>>,
    stats: RefCell<HashMap<usize, OperatorStats>>,
    #[cfg(not(target_arch = "wasm32"))]
    cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl Graph {
    pub(super) fn execute_pipeline(
        &self,
        steps: &[ExecutionStep],
        input: &mut ResultSet,
        profile: &mut Option<String>,
        txid: u64,
        output: &mut String,
        cursor_mode: bool,
        #[cfg(not(target_arch = "wasm32"))] sender: Option<
            &tokio::sync::mpsc::Sender<serde_json::Value>,
        >,
        params: &HashMap<String, GraphElement>,
    ) -> Result<Option<(ResultSet, Vec<String>, Vec<ProjectionItem>)>, String> {
        let pipeline = Pipeline {
            graph: self,
            txid,
            params,
            lookups: RefCell::new(HashMap::new()),
            property_tables: RefCell::new(HashMap::new()),
            windows: RefCell::new(
                steps
                    .iter()
                    .map(|step| {
                        let (skip, remaining) = match step {
                            ExecutionStep::Match(_, _, _, _, skip, limit)
                            | ExecutionStep::With(_, _, _, skip, limit)
                            | ExecutionStep::Return(_, _, _, skip, limit) => (*skip, *limit),
                            _ => (None, None),
                        };
                        Window {
                            skip: skip.unwrap_or(0),
                            remaining,
                        }
                    })
                    .collect(),
            ),
            stats: RefCell::new(HashMap::new()),
            #[cfg(not(target_arch = "wasm32"))]
            cancel: self.cancel_flag.read().clone(),
        };
        let returning = matches!(steps.last(), Some(ExecutionStep::Return(..)));
        let mut collected = ResultSet::new();
        let mut witness = ResultSet::new();
        let mut emitted = false;
        if returning {
            output.clear();
        }
        let mut sink = |row: &ResultSet| {
            if !returning || cursor_mode {
                collected.push_row_from(row, 0, std::iter::empty::<(&str, GraphElement)>());
            } else {
                if witness.is_empty() {
                    witness = row.clone();
                }
                let object = row
                    .columns
                    .iter()
                    .map(|(key, values)| (key.clone(), self.element_to_json(&values[0])))
                    .collect::<serde_json::Map<_, _>>();
                if !object.is_empty() {
                    #[cfg(not(target_arch = "wasm32"))]
                    if let Some(sender) = sender {
                        return Ok(
                            if sender
                                .blocking_send(serde_json::Value::Object(object))
                                .is_ok()
                            {
                                Continue(())
                            } else {
                                Break(())
                            },
                        );
                    }
                    let json = serde_json::to_string_pretty(&object)
                        .map_err(|error| format!("Serialization error: {}", error))?;
                    output.push_str(if emitted { ",\n  " } else { "[\n  " });
                    output.push_str(&json.replace('\n', "\n  "));
                    emitted = true;
                }
            }
            Ok(Continue(()))
        };

        // LIMIT 0 anywhere in this read-only segment needs no upstream work.
        if !pipeline
            .windows
            .borrow()
            .iter()
            .any(|window| window.remaining == Some(0))
        {
            for row in 0..input.rows {
                let mut single = ResultSet::new();
                single.push_row_from(input, row, std::iter::empty::<(&str, GraphElement)>());
                if pipeline
                    .visit_steps(steps, 0, &single, &mut sink)?
                    .is_break()
                {
                    break;
                }
            }
        }
        pipeline.check_cancelled()?;
        if emitted {
            output.push_str("\n]");
        }
        if let Some(profile) = profile {
            for step in steps {
                if let ExecutionStep::Match(_, Some(plan), ..) = step {
                    pipeline.write_profile(plan, 0, profile);
                }
            }
        }
        if returning && cursor_mode {
            let mut keys: Vec<_> = collected.columns.keys().cloned().collect();
            keys.sort();
            let items = keys.iter().cloned().map(ProjectionItem::Variable).collect();
            return Ok(Some((collected, keys, items)));
        }
        *input = if returning { witness } else { collected };
        Ok(None)
    }
}

impl Pipeline<'_> {
    fn check_cancelled(&self) -> Result<(), String> {
        #[cfg(not(target_arch = "wasm32"))]
        if self.cancel.load(std::sync::atomic::Ordering::Relaxed) {
            return Err("Query cancelled".to_string());
        }
        Ok(())
    }

    fn visit_steps(
        &self,
        steps: &[ExecutionStep],
        index: usize,
        row: &ResultSet,
        sink: &mut RowVisitor<'_>,
    ) -> VisitResult {
        self.check_cancelled()?;
        if index == steps.len() {
            return sink(row);
        }
        if self.windows.borrow()[index].remaining == Some(0) {
            return Ok(Break(()));
        }
        let mut next = |row: &ResultSet| {
            {
                let mut windows = self.windows.borrow_mut();
                let window = &mut windows[index];
                if window.skip > 0 {
                    window.skip -= 1;
                    return Ok(Continue(()));
                }
                if let Some(remaining) = &mut window.remaining {
                    *remaining -= 1;
                }
            }
            let flow = self.visit_steps(steps, index + 1, row, sink)?;
            Ok(if self.windows.borrow()[index].remaining == Some(0) {
                Break(())
            } else {
                flow
            })
        };
        match &steps[index] {
            ExecutionStep::Match(optional, Some(plan), paths, condition, ..) => {
                let mut found = false;
                let flow = self.visit_plan(plan, row, &mut |candidate| {
                    let mut bound;
                    let candidate = if paths.iter().any(|path| path.bound_variable.is_some()) {
                        bound = candidate.clone();
                        self.graph.bind_paths(paths, &mut bound, 0);
                        &bound
                    } else {
                        candidate
                    };
                    if condition.as_ref().is_some_and(|condition| {
                        !self.graph.evaluate_condition(
                            condition,
                            candidate,
                            0,
                            self.txid,
                            self.params,
                        )
                    }) {
                        return Ok(Continue(()));
                    }
                    found = true;
                    next(candidate)
                })?;
                if flow.is_break() {
                    return Ok(flow);
                }
                if *optional && !found {
                    // Keep the declared schema even before the first successful
                    // optional row, so RETURN * includes missing bindings.
                    let mut missing = row.clone();
                    for path in paths {
                        for variable in path
                            .bound_variable
                            .iter()
                            .chain(path.start.variable.iter())
                            .chain(path.edges.iter().flat_map(|(rel, node)| {
                                rel.variable.iter().chain(node.variable.iter())
                            }))
                        {
                            missing
                                .columns
                                .entry(variable.clone())
                                .or_insert_with(|| vec![GraphElement::Null]);
                        }
                    }
                    next(&missing)
                } else {
                    Ok(Continue(()))
                }
            }
            ExecutionStep::With(_, items, _, ..) | ExecutionStep::Return(_, items, _, ..) => {
                next(&self.project(items, row))
            }
            ExecutionStep::Unwind(items) => {
                let mut expanded = ResultSet::new();
                for item in items {
                    let (key, value) = match item {
                        ProjectionItem::Variable(variable) => {
                            (variable.clone(), row.get(0, variable).cloned())
                        }
                        ProjectionItem::Property(variable, property) => (
                            format!("{}.{}", variable, property),
                            self.graph
                                .get_property_as_element(row, 0, variable, property),
                        ),
                        ProjectionItem::AliasedProperty(variable, property, alias) => (
                            alias.clone(),
                            self.graph
                                .get_property_as_element(row, 0, variable, property),
                        ),
                        ProjectionItem::Expression { expr, alias } => (
                            alias.clone().unwrap_or_else(|| "expr".to_string()),
                            Some(self.graph.evaluate_expression_to_element(
                                expr,
                                row,
                                0,
                                self.params,
                            )),
                        ),
                        _ => continue,
                    };
                    let values = match value {
                        Some(GraphElement::List(values)) => values,
                        Some(value) => vec![value],
                        None => continue,
                    };
                    for value in values {
                        expanded.clear();
                        expanded.push_row_from(row, 0, [(key.as_str(), value)]);
                        if next(&expanded)?.is_break() {
                            return Ok(Break(()));
                        }
                    }
                }
                Ok(Continue(()))
            }
            _ => unreachable!("materializing step in a row pipeline"),
        }
    }

    fn project(&self, items: &[ProjectionItem], input: &ResultSet) -> ResultSet {
        if matches!(items, [ProjectionItem::Star]) {
            let mut projected = input.clone();
            projected
                .columns
                .retain(|key, _| !key.starts_with("_anon_"));
            return projected;
        }
        let mut bindings = Vec::with_capacity(items.len());
        for item in items {
            let (key, value) = match item {
                ProjectionItem::Variable(variable) => (
                    variable.clone(),
                    input
                        .get(0, variable)
                        .cloned()
                        .unwrap_or(GraphElement::Null),
                ),
                ProjectionItem::AliasedVariable(variable, alias) => (
                    alias.clone(),
                    input
                        .get(0, variable)
                        .cloned()
                        .unwrap_or(GraphElement::Null),
                ),
                ProjectionItem::Property(variable, property) => (
                    format!("{}.{}", variable, property),
                    self.graph
                        .get_property_as_element(input, 0, variable, property)
                        .unwrap_or(GraphElement::Null),
                ),
                ProjectionItem::AliasedProperty(variable, property, alias) => (
                    alias.clone(),
                    self.graph
                        .get_property_as_element(input, 0, variable, property)
                        .unwrap_or(GraphElement::Null),
                ),
                ProjectionItem::Function { func, args, alias } => {
                    let args: Vec<_> = args
                        .iter()
                        .map(|arg| {
                            self.graph
                                .evaluate_expression_to_element(arg, input, 0, self.params)
                        })
                        .collect();
                    let function = self
                        .graph
                        .functions
                        .read()
                        .get(&func.to_lowercase())
                        .cloned();
                    let value = if let Some(function) = function {
                        function(&args).unwrap_or(GraphElement::Null)
                    } else if func.eq_ignore_ascii_case("rand") {
                        GraphElement::Number(rand::random::<f64>())
                    } else {
                        GraphElement::Null
                    };
                    (
                        alias.clone().unwrap_or_else(|| format!("{}()", func)),
                        value,
                    )
                }
                ProjectionItem::Expression { expr, alias } => (
                    alias.clone().unwrap_or_else(|| "expr".to_string()),
                    self.graph
                        .evaluate_expression_to_element(expr, input, 0, self.params),
                ),
                ProjectionItem::Star => continue,
                ProjectionItem::Aggregate { .. } => unreachable!(),
            };
            bindings.push((key, value));
        }
        let mut projected = ResultSet::new();
        projected.push_row_from(&ResultSet::new(), 0, bindings);
        projected
    }

    fn visit_plan(
        &self,
        plan: &PlanNode,
        input: &ResultSet,
        emit: &mut RowVisitor<'_>,
    ) -> VisitResult {
        self.check_cancelled()?;
        let id = plan as *const PlanNode as usize;
        self.stats.borrow_mut().entry(id).or_default();
        let mut counted = |row: &ResultSet| {
            self.stats.borrow_mut().get_mut(&id).unwrap().rows += 1;
            emit(row)
        };
        match plan {
            PlanNode::FullNodeScan { pattern }
            | PlanNode::NodeLabelLookup { pattern, .. }
            | PlanNode::NodeIndexLookup { pattern, .. } => {
                let mut row = ResultSet::new();
                if let Some(bound) = pattern.variable.as_ref().and_then(|var| input.get(0, var)) {
                    if let GraphElement::Node(node) = bound {
                        if self.lookup_matches(plan, pattern, *node) {
                            return counted(input);
                        }
                    }
                    return Ok(Continue(()));
                }
                let mut position = 0;
                while let Some(node) = self.lookup_next(plan, pattern, position)? {
                    position += 1;
                    row.clear();
                    row.push_row_from(
                        input,
                        0,
                        pattern
                            .variable
                            .iter()
                            .map(|var| (var.as_str(), GraphElement::Node(node))),
                    );
                    if counted(&row)?.is_break() {
                        return Ok(Break(()));
                    }
                }
                Ok(Continue(()))
            }
            PlanNode::NodePropertyHashJoin {
                source,
                variable,
                join_keys,
            } => self.visit_property_join(plan, source, variable, join_keys, input, &mut counted),
            PlanNode::CrossProduct { left, right } => {
                let mut merged = ResultSet::new();
                self.visit_plan(left, input, &mut |left_row| {
                    self.visit_plan(right, input, &mut |right_row| {
                        if compatible(left_row, right_row) {
                            merged.clear();
                            merged.push_merged_row(left_row, 0, right_row, 0);
                            counted(&merged)
                        } else {
                            Ok(Continue(()))
                        }
                    })
                })
            }
            PlanNode::HashJoin {
                left,
                right,
                join_keys,
            } => {
                // A hash join retains one build input, then streams its probe
                // input and output. It never collects the joined result.
                let mut build = ResultSet::new();
                let mut table: HashMap<Vec<GraphElement>, Vec<usize>> = HashMap::new();
                let _ = self.visit_plan(right, input, &mut |row| {
                    let key = join_keys
                        .iter()
                        .map(|key| row.get(0, key).cloned().unwrap_or(GraphElement::Null))
                        .collect();
                    table.entry(key).or_default().push(build.rows);
                    build.push_row_from(row, 0, std::iter::empty::<(&str, GraphElement)>());
                    Ok(Continue(()))
                })?;
                let mut right_row = ResultSet::new();
                let mut merged = ResultSet::new();
                self.visit_plan(left, input, &mut |left_row| {
                    let key: Vec<_> = join_keys
                        .iter()
                        .map(|key| left_row.get(0, key).cloned().unwrap_or(GraphElement::Null))
                        .collect();
                    if let Some(matches) = table.get(&key) {
                        for &index in matches {
                            right_row.clear();
                            right_row.push_row_from(
                                &build,
                                index,
                                std::iter::empty::<(&str, GraphElement)>(),
                            );
                            if compatible(left_row, &right_row) {
                                merged.clear();
                                merged.push_merged_row(left_row, 0, &right_row, 0);
                                if counted(&merged)?.is_break() {
                                    return Ok(Break(()));
                                }
                            }
                        }
                    }
                    Ok(Continue(()))
                })
            }
            PlanNode::PathExpand {
                source,
                source_node_pattern,
                rel_pattern,
                target_node_pattern,
            } => self.visit_expand(
                plan,
                source,
                source_node_pattern,
                rel_pattern,
                target_node_pattern,
                input,
                &mut counted,
            ),
            PlanNode::Union { left, right } => {
                if self.visit_plan(left, input, &mut counted)?.is_break() {
                    return Ok(Break(()));
                }
                self.visit_plan(right, input, &mut counted)
            }
            // Shortest-path search needs its BFS state. Keep the established
            // implementation for that operator, scoped to one incoming row.
            PlanNode::ShortestPath { .. } | PlanNode::Intersect { .. } => {
                let mut rows = ResultSet::new();
                self.graph.execute_plan(
                    plan,
                    input,
                    &mut rows,
                    &mut None,
                    0,
                    None,
                    self.txid,
                    self.params,
                );
                let mut row = ResultSet::new();
                for index in 0..rows.rows {
                    self.check_cancelled()?;
                    row.clear();
                    row.push_row_from(&rows, index, std::iter::empty::<(&str, GraphElement)>());
                    if counted(&row)?.is_break() {
                        return Ok(Break(()));
                    }
                }
                Ok(Continue(()))
            }
        }
    }

    fn lookup_matches(&self, plan: &PlanNode, pattern: &NodePattern, id: usize) -> bool {
        let label = match self.graph.resolve_node_label(pattern) {
            Some(label) => label,
            None => return false,
        };
        self.graph
            .nodes
            .with_item(id, |node| {
                self.graph.node_matches(node, pattern, label, self.txid)
                    && match plan {
                        PlanNode::NodeIndexLookup {
                            property, value, ..
                        } => node.properties.get(property) == Some(value),
                        _ => true,
                    }
            })
            .unwrap_or(false)
    }

    fn lookup_next(
        &self,
        plan: &PlanNode,
        pattern: &NodePattern,
        position: usize,
    ) -> Result<Option<usize>, String> {
        let id = plan as *const PlanNode as usize;
        loop {
            self.check_cancelled()?;
            let scanned = {
                let mut lookups = self.lookups.borrow_mut();
                let lookup = lookups.entry(id).or_default();
                if let Some(&node) = lookup.ids.get(position) {
                    return Ok(Some(node));
                }
                if lookup.complete {
                    return Ok(None);
                }
                let scanned = lookup.scanned;
                lookup.scanned += 1;
                scanned
            };
            let candidate = match plan {
                PlanNode::NodeIndexLookup {
                    label,
                    property,
                    value,
                    ..
                } => self.graph.labels.read().get(label).and_then(|label| {
                    self.graph.indices.read().get(label).and_then(|indices| {
                        indices
                            .get(property)
                            .and_then(|index| match index {
                                IndexMap::Hash(index) => index.get(value),
                                IndexMap::BTree(index) => index.get(value),
                            })
                            .and_then(|ids| ids.get(scanned))
                            .copied()
                    })
                }),
                _ => (scanned < self.graph.nodes.len_items()).then_some(scanned),
            };
            if let Some(node) = candidate {
                if self.lookup_matches(plan, pattern, node) {
                    self.lookups
                        .borrow_mut()
                        .get_mut(&id)
                        .unwrap()
                        .ids
                        .push(node);
                }
            } else {
                self.lookups.borrow_mut().get_mut(&id).unwrap().complete = true;
            }
        }
    }

    fn visit_property_join(
        &self,
        plan: &PlanNode,
        source: &PlanNode,
        variable: &str,
        keys: &[(String, Expression)],
        input: &ResultSet,
        emit: &mut RowVisitor<'_>,
    ) -> VisitResult {
        let id = plan as *const PlanNode as usize;
        let cached = self.property_tables.borrow().get(&id).cloned();
        let table = if let Some(table) = cached {
            table
        } else {
            let mut table = PropertyTable::new();
            let seed = ResultSet {
                rows: 1,
                ..ResultSet::new()
            };
            let _ = self.visit_plan(source, &seed, &mut |row| {
                let key = keys
                    .iter()
                    .map(|(property, _)| {
                        hash_key_value(self.graph.evaluate_expression(
                            &Expression::Property(variable.to_string(), property.clone()),
                            row,
                            0,
                            self.params,
                        ))
                    })
                    .collect::<Option<Vec<_>>>();
                if let (Some(key), Some(GraphElement::Node(node))) = (key, row.get(0, variable)) {
                    table.entry(key).or_default().push(*node);
                }
                Ok(Continue(()))
            })?;
            let table = Rc::new(table);
            self.property_tables.borrow_mut().insert(id, table.clone());
            table
        };
        let key = keys
            .iter()
            .map(|(_, expression)| {
                hash_key_value(
                    self.graph
                        .evaluate_expression(expression, input, 0, self.params),
                )
            })
            .collect::<Option<Vec<_>>>();
        if let Some(nodes) = key.as_ref().and_then(|key| table.get(key)) {
            let mut joined = ResultSet::new();
            for &node in nodes {
                self.check_cancelled()?;
                if input
                    .get(0, variable)
                    .is_some_and(|bound| bound != &GraphElement::Node(node))
                {
                    continue;
                }
                joined.clear();
                joined.push_row_from(input, 0, [(variable, GraphElement::Node(node))]);
                // Hash normalization groups numeric strings with numbers;
                // verify equality using the original WHERE comparison rules.
                if keys.iter().all(|(property, expression)| {
                    self.graph
                        .evaluate_expression(expression, input, 0, self.params)
                        .compare(
                            &self.graph.evaluate_expression(
                                &Expression::Property(variable.to_string(), property.clone()),
                                &joined,
                                0,
                                self.params,
                            ),
                            &CompareOp::Eq,
                        )
                }) && emit(&joined)?.is_break()
                {
                    return Ok(Break(()));
                }
            }
        }
        Ok(Continue(()))
    }

    fn visit_expand(
        &self,
        plan: &PlanNode,
        source: &PlanNode,
        source_pattern: &NodePattern,
        rel: &RelPattern,
        target: &NodePattern,
        input: &ResultSet,
        emit: &mut RowVisitor<'_>,
    ) -> VisitResult {
        if let Some(flow) = self.graph.visit_bound_target_expand(
            source,
            source_pattern,
            rel,
            target,
            input,
            self.txid,
            emit,
        ) {
            self.stats
                .borrow_mut()
                .get_mut(&(plan as *const PlanNode as usize))
                .unwrap()
                .bound_target = true;
            return flow;
        }
        self.visit_plan(source, input, &mut |row| {
            if let Some(GraphElement::Node(node)) = source_pattern
                .variable
                .as_ref()
                .and_then(|variable| row.get(0, variable))
            {
                self.visit_hops(rel, target, *node, row, &mut Vec::new(), emit)
            } else {
                Ok(Continue(()))
            }
        })
    }

    fn visit_hops(
        &self,
        rel: &RelPattern,
        target: &NodePattern,
        node: usize,
        input: &ResultSet,
        path: &mut Vec<usize>,
        emit: &mut RowVisitor<'_>,
    ) -> VisitResult {
        self.check_cancelled()?;
        let variable_length = rel.length.is_some_and(|length| length != (1, Some(1)));
        let (min, max) = rel.length.unwrap_or((1, Some(1)));
        let target_label = match self.graph.resolve_node_label(target) {
            Some(target) => target,
            None => return Ok(Continue(())),
        };
        if path.len() >= min {
            let relationship = if variable_length {
                GraphElement::EdgeArray(path.clone())
            } else {
                GraphElement::Edge(path[0])
            };
            let matches = target
                .variable
                .as_ref()
                .and_then(|variable| input.get(0, variable))
                .is_none_or(|bound| bound == &GraphElement::Node(node))
                && rel
                    .variable
                    .as_ref()
                    .and_then(|variable| input.get(0, variable))
                    .is_none_or(|bound| bound == &relationship)
                && self
                    .graph
                    .nodes
                    .with_item(node, |node| {
                        self.graph
                            .node_matches(node, target, target_label, self.txid)
                    })
                    .unwrap_or(false);
            if matches {
                let mut row = ResultSet::new();
                let bindings = rel
                    .variable
                    .iter()
                    .map(|variable| (variable.as_str(), relationship.clone()))
                    .chain(
                        target
                            .variable
                            .iter()
                            .map(|variable| (variable.as_str(), GraphElement::Node(node))),
                    );
                row.push_row_from(input, 0, bindings);
                if emit(&row)?.is_break() {
                    return Ok(Break(()));
                }
            }
        }
        if max.is_some_and(|max| path.len() >= max) {
            return Ok(Continue(()));
        }
        // A zero-hop path can match without this relationship type existing.
        let rel_label = match self.graph.resolve_rel_label(rel) {
            Some(label) => label,
            None => return Ok(Continue(())),
        };
        let mut edges = self
            .graph
            .nodes
            .with_item(node, |node| node.edges.clone())
            .unwrap_or_default();
        edges.dedup();
        for edge_id in edges {
            self.check_cancelled()?;
            if path.contains(&edge_id) {
                continue;
            }
            let end = self
                .graph
                .edges
                .with_item(edge_id, |edge| {
                    (edge.start == node
                        && edge.created_by <= self.txid
                        && !edge.deleted_by.is_some_and(|deleted| deleted <= self.txid)
                        && self.graph.edge_matches(edge, rel, rel_label))
                    .then_some(edge.end)
                })
                .flatten();
            if let Some(end) = end {
                path.push(edge_id);
                let flow = self.visit_hops(rel, target, end, input, path, emit)?;
                path.pop();
                if flow.is_break() {
                    return Ok(flow);
                }
            }
        }
        Ok(Continue(()))
    }

    fn write_profile(&self, plan: &PlanNode, depth: usize, profile: &mut String) {
        match plan {
            PlanNode::NodePropertyHashJoin { source, .. }
            | PlanNode::PathExpand { source, .. }
            | PlanNode::ShortestPath { source, .. } => {
                self.write_profile(source, depth + 1, profile)
            }
            PlanNode::HashJoin { left, right, .. }
            | PlanNode::CrossProduct { left, right }
            | PlanNode::Union { left, right }
            | PlanNode::Intersect { left, right } => {
                self.write_profile(left, depth + 1, profile);
                self.write_profile(right, depth + 1, profile);
            }
            _ => {}
        }
        let stats = self.stats.borrow();
        if let Some(stats) = stats.get(&(plan as *const PlanNode as usize)) {
            let name = match plan {
                PlanNode::FullNodeScan { .. } => "FullNodeScan".to_string(),
                PlanNode::NodeLabelLookup { label, .. } => format!("NodeLabelLookup({})", label),
                PlanNode::NodeIndexLookup {
                    label,
                    property,
                    value,
                    ..
                } => format!("NodeIndexLookup({}.{}='{:?}')", label, property, value),
                PlanNode::NodePropertyHashJoin { .. } => "NodePropertyHashJoin".to_string(),
                PlanNode::PathExpand { .. } => "PathExpand".to_string(),
                PlanNode::ShortestPath { .. } => "ShortestPath".to_string(),
                PlanNode::Intersect { .. } => "Intersect".to_string(),
                PlanNode::Union { .. } => "Union".to_string(),
                PlanNode::HashJoin { .. } => "HashJoin".to_string(),
                PlanNode::CrossProduct { .. } => "CrossProduct".to_string(),
            };
            profile.push_str(&format!(
                "{}{} ({} rows{})\n",
                "  ".repeat(depth),
                name,
                stats.rows,
                if stats.bound_target {
                    ", bound target"
                } else {
                    ""
                }
            ));
        }
    }
}

fn compatible(left: &ResultSet, right: &ResultSet) -> bool {
    right.columns.iter().all(|(key, values)| {
        left.get(0, key)
            .is_none_or(|left| matches!(values[0], GraphElement::Null) || left == &values[0])
    })
}
