//! Row-at-a-time execution between materializing operations. Visitors return
//! Break when a downstream limit or disconnected consumer stops the producer.
use super::bound::{BoundCondition, BoundProjection};
use super::join::hash_key_value;
use super::reduce::ProjectionState;
use super::{Graph, GraphElement, ResultSet};
use crate::parser::{CompareOp, Expression, NodePattern, ProjectionItem, RelPattern};
use crate::planner::{ExecutionStep, PlanNode};
use crate::property::PropertyValue;
use std::cell::RefCell;
use std::collections::HashMap;
use std::ops::Bound;
use std::ops::ControlFlow::{self, Break, Continue};
use std::rc::Rc;
use std::sync::Arc;

pub(super) type VisitResult = Result<ControlFlow<()>, String>;
pub(super) type RowVisitor<'a> = dyn FnMut(&ResultSet) -> VisitResult + 'a;
type PropertyTable = HashMap<Vec<PropertyValue>, Vec<usize>>;

pub(super) fn can_pipeline(step: &ExecutionStep) -> bool {
    match step {
        ExecutionStep::Match(_, Some(_), ..) | ExecutionStep::Unwind(_) => true,
        ExecutionStep::With(distinct, items, Some(_), _, None)
        | ExecutionStep::Return(distinct, items, Some(_), _, None)
            if !distinct
                && !items
                    .iter()
                    .any(|item| matches!(item, ProjectionItem::Aggregate { .. })) =>
        {
            false
        }
        ExecutionStep::With(..) | ExecutionStep::Return(..) => true,
        _ => false,
    }
}

#[derive(Default)]
struct Lookup {
    ids: Vec<usize>,
    scanned: usize,
    complete: bool,
    visits: usize,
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
    profiling: bool,
    candidates: RefCell<HashMap<usize, Arc<Vec<usize>>>>,
    projections: RefCell<HashMap<usize, ProjectionState>>,
    bound_conditions: RefCell<HashMap<usize, Rc<BoundCondition>>>,
    bound_projections: RefCell<HashMap<usize, Rc<BoundProjection>>>,
    resolved_nodes: RefCell<HashMap<usize, Option<Option<usize>>>>,
    resolved_rels: RefCell<HashMap<usize, Option<Option<usize>>>>,
    #[cfg(not(target_arch = "wasm32"))]
    cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl Graph {
    pub(super) fn collect_plan(
        &self,
        plan: &PlanNode,
        input: &ResultSet,
        output: &mut ResultSet,
        profile: &mut Option<String>,
        limit: Option<usize>,
        txid: u64,
        params: &HashMap<String, GraphElement>,
    ) -> Result<(), String> {
        let pipeline = Pipeline {
            graph: self,
            txid,
            params,
            lookups: RefCell::new(HashMap::new()),
            property_tables: RefCell::new(HashMap::new()),
            windows: RefCell::new(Vec::new()),
            stats: RefCell::new(HashMap::new()),
            profiling: profile.is_some(),
            candidates: RefCell::new(HashMap::new()),
            projections: RefCell::new(HashMap::new()),
            bound_conditions: RefCell::new(HashMap::new()),
            bound_projections: RefCell::new(HashMap::new()),
            resolved_nodes: RefCell::new(HashMap::new()),
            resolved_rels: RefCell::new(HashMap::new()),
            #[cfg(not(target_arch = "wasm32"))]
            cancel: self.cancel_flag.read().clone(),
        };
        let mut row = ResultSet::new();
        for index in 0..input.rows {
            if limit.is_some_and(|limit| output.rows >= limit) {
                break;
            }
            row.clear();
            row.push_row_from(input, index, std::iter::empty::<(&str, GraphElement)>());
            if pipeline
                .visit_plan(plan, &row, &mut |row| {
                    output.push_row_from(row, 0, std::iter::empty::<(&str, GraphElement)>());
                    Ok(if limit.is_some_and(|limit| output.rows >= limit) {
                        Break(())
                    } else {
                        Continue(())
                    })
                })?
                .is_break()
            {
                break;
            }
        }
        if let Some(profile) = profile {
            pipeline.write_profile(plan, 0, profile);
        }
        pipeline.check_cancelled()
    }

    /// Visit typed projected rows without serializing or retaining a branch.
    pub(super) fn visit_pipeline(
        &self,
        steps: &[ExecutionStep],
        input: &ResultSet,
        profile: &mut Option<String>,
        txid: u64,
        params: &HashMap<String, GraphElement>,
        sink: &mut RowVisitor<'_>,
    ) -> VisitResult {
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
            profiling: profile.is_some(),
            candidates: RefCell::new(HashMap::new()),
            projections: RefCell::new(HashMap::new()),
            bound_conditions: RefCell::new(HashMap::new()),
            bound_projections: RefCell::new(HashMap::new()),
            resolved_nodes: RefCell::new(HashMap::new()),
            resolved_rels: RefCell::new(HashMap::new()),
            #[cfg(not(target_arch = "wasm32"))]
            cancel: self.cancel_flag.read().clone(),
        };
        let stopped = std::cell::Cell::new(false);
        let mut forward = |row: &ResultSet| {
            if stopped.get() {
                return Ok(Break(()));
            }
            let flow = sink(row)?;
            stopped.set(flow.is_break());
            Ok(flow)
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
                    .visit_steps(steps, 0, &single, &mut forward)?
                    .is_break()
                {
                    break;
                }
            }
        }
        if !stopped.get() {
            pipeline.flush(steps, &mut forward)?;
        }
        pipeline.check_cancelled()?;
        if let Some(profile) = profile {
            for step in steps {
                if let ExecutionStep::Match(_, Some(plan), ..) = step {
                    pipeline.write_profile(plan, 0, profile);
                }
            }
            for (index, step) in steps.iter().enumerate() {
                if let ExecutionStep::With(distinct, items, order, _, limit)
                | ExecutionStep::Return(distinct, items, order, _, limit) = step
                {
                    if let Some(state) = pipeline.projections.borrow().get(&index) {
                        if items
                            .iter()
                            .any(|item| matches!(item, ProjectionItem::Aggregate { .. }))
                        {
                            profile.push_str(&format!(
                                "Aggregate ({} groups retained)\n",
                                state.groups_retained
                            ));
                        }
                        if order.is_some() {
                            profile.push_str(&format!(
                                "{} ({} rows retained)\n",
                                if limit.is_some() { "TopK" } else { "Sort" },
                                state.retained
                            ));
                        }
                        if *distinct {
                            profile.push_str("Distinct\n");
                        }
                    }
                }
            }
        }
        Ok(if stopped.get() {
            Break(())
        } else {
            Continue(())
        })
    }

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

        let _ = self.visit_pipeline(steps, input, profile, txid, params, &mut sink)?;
        if emitted {
            output.push_str("\n]");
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
    fn matches(&self, condition: &crate::planner::PlannedCondition, row: &ResultSet) -> bool {
        let id = condition as *const _ as usize;
        let bound = self
            .bound_conditions
            .borrow_mut()
            .entry(id)
            .or_insert_with(|| Rc::new(BoundCondition::new(condition, row, self.graph)))
            .clone();
        bound.matches(self.graph, row, self.txid, self.params)
    }

    fn node_label(&self, pattern: &NodePattern) -> Option<Option<usize>> {
        *self
            .resolved_nodes
            .borrow_mut()
            .entry(pattern as *const _ as usize)
            .or_insert_with(|| self.graph.resolve_node_label(pattern))
    }

    fn rel_label(&self, pattern: &RelPattern) -> Option<Option<usize>> {
        *self
            .resolved_rels
            .borrow_mut()
            .entry(pattern as *const _ as usize)
            .or_insert_with(|| self.graph.resolve_rel_label(pattern))
    }

    fn forward(
        &self,
        steps: &[ExecutionStep],
        index: usize,
        row: &ResultSet,
        sink: &mut RowVisitor<'_>,
    ) -> VisitResult {
        {
            let mut windows = self.windows.borrow_mut();
            let window = &mut windows[index];
            if window.remaining == Some(0) {
                return Ok(Break(()));
            }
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
    }

    fn flush(&self, steps: &[ExecutionStep], sink: &mut RowVisitor<'_>) -> Result<(), String> {
        for (index, step) in steps.iter().enumerate() {
            if let ExecutionStep::With(distinct, items, order, skip, limit)
            | ExecutionStep::Return(distinct, items, order, skip, limit) = step
            {
                let aggregate = items
                    .iter()
                    .any(|item| matches!(item, ProjectionItem::Aggregate { .. }));
                if !aggregate && order.is_none() {
                    continue;
                }
                self.check_cancelled()?;
                let output = self
                    .projections
                    .borrow_mut()
                    .entry(index)
                    .or_insert_with(|| ProjectionState::new(order.as_deref(), *skip, *limit))
                    .finish(
                        self.graph,
                        items,
                        aggregate,
                        *distinct,
                        order.as_deref(),
                        self.params,
                    );
                for row in output {
                    if self.forward(steps, index, &row, sink)?.is_break() {
                        break;
                    }
                }
            }
        }
        Ok(())
    }

    fn estimate(&self, plan: &PlanNode, input: &ResultSet) -> usize {
        match plan {
            PlanNode::FullNodeScan { .. } => self.graph.nodes.len_items(),
            PlanNode::NodeLabelLookup { label, pattern }
            | PlanNode::NodeIndexLookup { label, pattern, .. }
            | PlanNode::NodeIndexSeek { label, pattern, .. } => {
                if pattern
                    .variable
                    .as_ref()
                    .is_some_and(|variable| input.get(0, variable).is_some())
                {
                    return 1;
                }
                self.graph
                    .labels
                    .read()
                    .get(label)
                    .copied()
                    .map(|label| self.graph.label_members(label).len())
                    .unwrap_or(0)
            }
            PlanNode::Filter { source, .. } => self.estimate(source, input) / 4 + 1,
            PlanNode::PathExpand { source, .. }
            | PlanNode::ReverseExpand { source, .. }
            | PlanNode::ShortestPath { source, .. } => self.estimate(source, input).saturating_mul(
                self.graph.edges.len_items() / self.graph.nodes.len_items().max(1) + 1,
            ),
            _ => self.graph.nodes.len_items(),
        }
    }

    fn visit_property_product(
        &self,
        left: &PlanNode,
        right: &PlanNode,
        keys: &[(Expression, Expression)],
        input: &ResultSet,
        emit: &mut RowVisitor<'_>,
    ) -> VisitResult {
        let build_left = self.estimate(left, input) <= self.estimate(right, input);
        let (build_plan, probe_plan) = if build_left {
            (left, right)
        } else {
            (right, left)
        };
        let mut build = ResultSet::new();
        let mut table: HashMap<Vec<PropertyValue>, Vec<usize>> = HashMap::new();
        let make_key = |row: &ResultSet, left: bool| {
            keys.iter()
                .map(|(a, b)| {
                    hash_key_value(self.graph.evaluate_expression(
                        if left { a } else { b },
                        row,
                        0,
                        self.params,
                    ))
                })
                .collect::<Option<Vec<_>>>()
        };
        let _ = self.visit_plan(build_plan, input, &mut |row| {
            if let Some(key) = make_key(row, build_left) {
                table.entry(key).or_default().push(build.rows);
                build.push_row_from(row, 0, std::iter::empty::<(&str, GraphElement)>());
            }
            Ok(Continue(()))
        })?;
        if build.is_empty() {
            return Ok(Continue(()));
        }
        let mut build_row = ResultSet::new();
        let mut merged = ResultSet::new();
        self.visit_plan(probe_plan, input, &mut |probe| {
            if let Some(rows) = make_key(probe, !build_left)
                .as_ref()
                .and_then(|key| table.get(key))
            {
                for &index in rows {
                    self.check_cancelled()?;
                    build_row.clear();
                    build_row.push_row_from(
                        &build,
                        index,
                        std::iter::empty::<(&str, GraphElement)>(),
                    );
                    let (a, b) = if build_left {
                        (&build_row, probe)
                    } else {
                        (probe, &build_row)
                    };
                    if compatible(a, b)
                        && keys.iter().all(|(left, right)| {
                            self.graph
                                .evaluate_expression(left, a, 0, self.params)
                                .compare(
                                    &self.graph.evaluate_expression(right, b, 0, self.params),
                                    &CompareOp::Eq,
                                )
                        })
                    {
                        merged.clear();
                        merged.push_merged_row(a, 0, b, 0);
                        if emit(&merged)?.is_break() {
                            return Ok(Break(()));
                        }
                    }
                }
            }
            Ok(Continue(()))
        })
    }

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
        let mut next = |row: &ResultSet| self.forward(steps, index, row, sink);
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
                    if condition
                        .as_ref()
                        .is_some_and(|condition| !self.matches(condition, candidate))
                    {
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
            ExecutionStep::With(distinct, items, order, skip, limit)
            | ExecutionStep::Return(distinct, items, order, skip, limit) => {
                let prepared = self
                    .bound_projections
                    .borrow_mut()
                    .entry(index)
                    .or_insert_with(|| Rc::new(BoundProjection::new(items, row)))
                    .clone();
                let aggregate = items
                    .iter()
                    .any(|item| matches!(item, ProjectionItem::Aggregate { .. }));
                if aggregate {
                    let fields = prepared.project(self.graph, row, self.params);
                    self.projections
                        .borrow_mut()
                        .entry(index)
                        .or_insert_with(|| ProjectionState::new(order.as_deref(), *skip, *limit))
                        .accumulate(self.graph, items, row, &fields, self.params);
                    prepared.recycle(fields);
                    Ok(Continue(()))
                } else {
                    let projected = prepared.project(self.graph, row, self.params);
                    if *distinct || order.is_some() {
                        let ready = self
                            .projections
                            .borrow_mut()
                            .entry(index)
                            .or_insert_with(|| {
                                ProjectionState::new(order.as_deref(), *skip, *limit)
                            })
                            .accept(
                                self.graph,
                                projected,
                                row,
                                items,
                                *distinct,
                                order.as_deref(),
                                self.params,
                            );
                        if let Some(ready) = ready {
                            let flow = next(&ready);
                            prepared.recycle(ready);
                            flow
                        } else {
                            Ok(Continue(()))
                        }
                    } else {
                        let flow = next(&projected);
                        prepared.recycle(projected);
                        flow
                    }
                }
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
                        ProjectionItem::Expression { expr, .. } => (
                            super::reduce::output_key(item),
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

    fn visit_plan(
        &self,
        plan: &PlanNode,
        input: &ResultSet,
        emit: &mut RowVisitor<'_>,
    ) -> VisitResult {
        self.check_cancelled()?;
        let id = plan as *const PlanNode as usize;
        if self.profiling {
            self.stats.borrow_mut().entry(id).or_default();
        }
        let mut counted = |row: &ResultSet| {
            if self.profiling {
                self.stats.borrow_mut().get_mut(&id).unwrap().rows += 1;
            }
            emit(row)
        };
        match plan {
            PlanNode::Filter { source, condition } => self.visit_plan(source, input, &mut |row| {
                if self.matches(condition, row) {
                    counted(row)
                } else {
                    Ok(Continue(()))
                }
            }),
            PlanNode::Apply { left, right } => self.visit_plan(left, input, &mut |row| {
                self.visit_plan(right, row, &mut counted)
            }),
            PlanNode::PropertyJoin { left, right, keys } => {
                self.visit_property_product(left, right, keys, input, &mut counted)
            }
            PlanNode::NodeIndexSeek {
                label,
                pattern,
                seek,
            } => {
                if let Some(bound) = pattern
                    .variable
                    .as_ref()
                    .and_then(|var| input.columns.get(var).and_then(|values| values.first()))
                {
                    if let GraphElement::Node(node) = bound {
                        if self.lookup_matches(plan, pattern, *node) {
                            return counted(input);
                        }
                    }
                    return Ok(Continue(()));
                }
                let value = |expr: &Expression| {
                    self.graph
                        .evaluate_expression_to_element(expr, input, 0, self.params)
                        .to_property_value()
                };
                let values = match seek
                    .equalities
                    .iter()
                    .map(value)
                    .collect::<Option<Vec<_>>>()
                {
                    Some(values) => values,
                    None => return Ok(Continue(())),
                };
                let make_bound =
                    |bound: &Option<(Expression, bool)>| -> Option<Bound<PropertyValue>> {
                        Some(match bound {
                            Some((expr, true)) => Bound::Included(value(expr)?),
                            Some((expr, false)) => Bound::Excluded(value(expr)?),
                            None => Bound::Unbounded,
                        })
                    };
                let (lower, mut upper) = match (make_bound(&seek.lower), make_bound(&seek.upper)) {
                    (Some(low), Some(high)) => (low, high),
                    _ => return Ok(Continue(())),
                };
                if let (
                    Bound::Included(a) | Bound::Excluded(a),
                    Bound::Included(b) | Bound::Excluded(b),
                ) = (&lower, &upper)
                {
                    if std::mem::discriminant(a) != std::mem::discriminant(b) {
                        upper = Bound::Unbounded;
                    }
                }
                let range =
                    (seek.lower.is_some() || seek.upper.is_some()).then_some((&lower, &upper));
                let ids =
                    self.graph
                        .index_candidates(label, &seek.property, &values, range, seek.strict);
                let mut row = ResultSet::new();
                for node in ids {
                    self.check_cancelled()?;
                    if !self.lookup_matches(plan, pattern, node) {
                        continue;
                    }
                    row.clear();
                    row.push_row_from(
                        input,
                        0,
                        pattern
                            .variable
                            .iter()
                            .map(|variable| (variable.as_str(), GraphElement::Node(node))),
                    );
                    if counted(&row)?.is_break() {
                        return Ok(Break(()));
                    }
                }
                Ok(Continue(()))
            }
            PlanNode::FullNodeScan { pattern }
            | PlanNode::NodeLabelLookup { pattern, .. }
            | PlanNode::NodeIndexLookup { pattern, .. } => {
                let mut row = ResultSet::new();
                if let Some(bound) = pattern
                    .variable
                    .as_ref()
                    .and_then(|var| input.columns.get(var).and_then(|values| values.first()))
                {
                    if let GraphElement::Node(node) = bound {
                        if self.lookup_matches(plan, pattern, *node) {
                            return counted(input);
                        }
                    }
                    return Ok(Continue(()));
                }
                let mut position = 0;
                {
                    let mut lookups = self.lookups.borrow_mut();
                    let lookup = lookups.entry(id).or_default();
                    lookup.visits += 1;
                    // Single-pass scans borrow the persistent candidate IDs.
                    // Cache filtered IDs only if a nested loop revisits a scan.
                    if lookup.visits == 2 {
                        lookup.scanned = 0;
                        lookup.complete = false;
                    }
                }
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
            PlanNode::ReverseExpand {
                source,
                source_node_pattern,
                rel_pattern,
                target_node_pattern,
            } => {
                if self.profiling
                    && source_node_pattern
                        .variable
                        .as_ref()
                        .is_some_and(|variable| input.get(0, variable).is_some())
                {
                    self.stats.borrow_mut().get_mut(&id).unwrap().bound_target = true;
                }
                self.visit_plan(source, input, &mut |row| {
                    if let Some(GraphElement::Node(node)) = source_node_pattern
                        .variable
                        .as_ref()
                        .and_then(|variable| row.get(0, variable))
                    {
                        self.visit_hops(
                            rel_pattern,
                            target_node_pattern,
                            *node,
                            row,
                            &mut Vec::new(),
                            true,
                            &mut counted,
                        )
                    } else {
                        Ok(Continue(()))
                    }
                })
            }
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
        let label = match self.node_label(pattern) {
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
        let cached = self.candidates.borrow().get(&id).cloned();
        let candidates = if let Some(cached) = cached {
            Some(cached)
        } else {
            let ids = match plan {
                PlanNode::NodeLabelLookup { label, .. } => Some(
                    self.graph
                        .labels
                        .read()
                        .get(label)
                        .copied()
                        .map(|label| self.graph.label_members(label))
                        .unwrap_or_default(),
                ),
                PlanNode::NodeIndexLookup {
                    label,
                    property,
                    value,
                    ..
                } => Some(Arc::new(self.graph.index_candidates(
                    label,
                    property,
                    &[value.clone()],
                    None,
                    pattern.properties.contains_key(property),
                ))),
                _ => None,
            };
            if let Some(ids) = &ids {
                self.candidates.borrow_mut().insert(id, ids.clone());
            }
            ids
        };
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
            let candidate = if let Some(ids) = &candidates {
                ids.get(scanned).copied()
            } else {
                (scanned < self.graph.nodes.len_items()).then_some(scanned)
            };
            if let Some(node) = candidate {
                if self.lookup_matches(plan, pattern, node) {
                    let mut lookups = self.lookups.borrow_mut();
                    let lookup = lookups.get_mut(&id).unwrap();
                    if lookup.visits < 2 {
                        return Ok(Some(node));
                    }
                    lookup.ids.push(node);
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
        if input
            .columns
            .get(variable)
            .and_then(|values| values.first())
            .is_some_and(|value| matches!(value, GraphElement::Null))
        {
            return Ok(Continue(()));
        }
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
            if self.profiling {
                self.stats
                    .borrow_mut()
                    .get_mut(&(plan as *const PlanNode as usize))
                    .unwrap()
                    .bound_target = true;
            }
            return flow;
        }
        self.visit_plan(source, input, &mut |row| {
            if let Some(GraphElement::Node(node)) = source_pattern
                .variable
                .as_ref()
                .and_then(|variable| row.get(0, variable))
            {
                self.visit_hops(rel, target, *node, row, &mut Vec::new(), false, emit)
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
        incoming: bool,
        emit: &mut RowVisitor<'_>,
    ) -> VisitResult {
        self.check_cancelled()?;
        if path.is_empty()
            && target
                .variable
                .iter()
                .chain(rel.variable.iter())
                .any(|variable| {
                    input
                        .columns
                        .get(variable)
                        .and_then(|values| values.first())
                        .is_some_and(|value| matches!(value, GraphElement::Null))
                })
        {
            return Ok(Continue(()));
        }
        let variable_length = rel.length.is_some();
        let (min, max) = rel.length.unwrap_or((1, Some(1)));
        let target_label = match self.node_label(target) {
            Some(target) => target,
            None => return Ok(Continue(())),
        };
        if path.len() >= min {
            let relationship = if variable_length {
                GraphElement::EdgeArray(if incoming {
                    path.iter().rev().copied().collect()
                } else {
                    path.clone()
                })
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
        let rel_label = match self.rel_label(rel) {
            Some(label) => label,
            None => return Ok(Continue(())),
        };
        let direction = if incoming {
            rel.direction.reversed()
        } else {
            rel.direction
        };
        for edge_id in self.graph.relationship_edges(node, direction, rel_label) {
            self.check_cancelled()?;
            if path.contains(&edge_id) {
                continue;
            }
            let end = self
                .graph
                .edges
                .with_item(edge_id, |edge| {
                    (edge.created_by <= self.txid
                        && !edge.deleted_by.is_some_and(|deleted| deleted <= self.txid)
                        && self.graph.edge_matches(edge, rel, rel_label))
                    .then(|| direction.target(edge.start, edge.end, node))
                    .flatten()
                })
                .flatten();
            if let Some(end) = end {
                path.push(edge_id);
                let flow = self.visit_hops(rel, target, end, input, path, incoming, emit)?;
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
            | PlanNode::Filter { source, .. }
            | PlanNode::ReverseExpand { source, .. }
            | PlanNode::PathExpand { source, .. }
            | PlanNode::ShortestPath { source, .. } => {
                self.write_profile(source, depth + 1, profile)
            }
            PlanNode::HashJoin { left, right, .. }
            | PlanNode::Apply { left, right }
            | PlanNode::PropertyJoin { left, right, .. }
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
                PlanNode::NodeIndexSeek { label, seek, .. } => format!(
                    "NodeIndexLookup({}.{}, {:?})",
                    label, seek.property, seek.equalities
                ),
                PlanNode::Filter { .. } => "Filter".to_string(),
                PlanNode::Apply { .. } => "Apply".to_string(),
                PlanNode::PropertyJoin { .. } => "PropertyHashJoin".to_string(),
                PlanNode::ReverseExpand { .. } => "PathExpand".to_string(),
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
