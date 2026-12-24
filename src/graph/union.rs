//! UNION consumes projected typed rows; DISTINCT retains only structural keys.
use super::pipeline::{can_pipeline, RowVisitor, VisitResult};
use super::reduce::output_key;
use super::{Graph, GraphElement, ResultSet};
use crate::parser::{Condition, Expression, Path, ProjectionItem, SetItem};
use crate::planner::{ExecutionStep, PlannedCondition, QueryPlan, QueryPlanner};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::ops::ControlFlow::{Break, Continue};

/// Compact relationship arrays and path segments represent the same query
/// values as explicit lists and individual hops. Keep output values unchanged.
fn structural_key(graph: &Graph, value: &GraphElement) -> GraphElement {
    match value {
        GraphElement::EdgeArray(ids) => {
            GraphElement::List(ids.iter().copied().map(GraphElement::Edge).collect())
        }
        GraphElement::List(values) => GraphElement::List(
            values
                .iter()
                .map(|value| structural_key(graph, value))
                .collect(),
        ),
        GraphElement::Map(values) => GraphElement::Map(
            values
                .iter()
                .map(|(key, value)| (key.clone(), structural_key(graph, value)))
                .collect(),
        ),
        GraphElement::Path(_) => {
            let mut elements = Vec::new();
            match graph.visit_path(Some(value), |element| elements.push(element)) {
                Some(()) => GraphElement::Path(elements),
                None => value.clone(),
            }
        }
        _ => value.clone(),
    }
}

fn add_paths(scope: &mut BTreeSet<String>, paths: &[Path]) {
    for path in paths {
        scope.extend(
            path.start
                .variable
                .iter()
                .chain(path.bound_variable.iter())
                .cloned(),
        );
        for (rel, node) in &path.edges {
            scope.extend(rel.variable.iter().chain(node.variable.iter()).cloned());
        }
    }
    scope.retain(|name| !name.starts_with("_anon_"));
}

fn projected(items: &[ProjectionItem], scope: &BTreeSet<String>) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    for item in items {
        if matches!(item, ProjectionItem::Star) {
            names.extend(scope.iter().cloned());
        } else {
            names.insert(output_key(item));
        }
    }
    names
}

fn validate_expression(expression: &Expression, scope: &BTreeSet<String>) -> Result<(), String> {
    match expression {
        Expression::None { .. } => {
            // Scalar predicates retain their AST until evaluation. Planning for
            // schema validation needs no graph labels or index definitions.
            let condition = QueryPlanner::plan_condition(
                Condition::Boolean(expression.clone()),
                &HashMap::new(),
                &HashMap::new(),
            );
            validate_condition(&condition, scope)?;
        }
        Expression::Function(_, items) | Expression::List(items) => {
            for item in items {
                validate_expression(item, scope)?;
            }
        }
        Expression::Map(items) => {
            for item in items.values() {
                validate_expression(item, scope)?;
            }
        }
        Expression::Math(a, _, b) => {
            validate_expression(a, scope)?;
            validate_expression(b, scope)?;
        }
        _ => {}
    }
    Ok(())
}

fn validate_projection(items: &[ProjectionItem], scope: &BTreeSet<String>) -> Result<(), String> {
    for item in items {
        match item {
            ProjectionItem::Aggregate { expr, .. } | ProjectionItem::Expression { expr, .. } => {
                validate_expression(expr, scope)?;
            }
            ProjectionItem::Function { args, .. } => {
                for arg in args {
                    validate_expression(arg, scope)?;
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn validate_condition(
    condition: &PlannedCondition,
    scope: &BTreeSet<String>,
) -> Result<(), String> {
    match condition {
        PlannedCondition::Exists(query) => {
            validate(query, scope)?;
        }
        PlannedCondition::And(a, b) | PlannedCondition::Or(a, b) => {
            validate_condition(a, scope)?;
            validate_condition(b, scope)?;
        }
        PlannedCondition::Not(inner) => validate_condition(inner, scope)?,
        PlannedCondition::None {
            variable,
            list,
            predicate,
        } => {
            validate_expression(list, scope)?;
            let mut scope = scope.clone();
            scope.insert(variable.clone());
            validate_condition(predicate, &scope)?;
        }
        PlannedCondition::Compare { left, right, .. } => {
            validate_expression(left, scope)?;
            validate_expression(right, scope)?;
        }
        PlannedCondition::Boolean(expr)
        | PlannedCondition::IsNull(expr)
        | PlannedCondition::IsNotNull(expr) => validate_expression(expr, scope)?,
        _ => {}
    }
    Ok(())
}

/// Validate schemas before execution, including empty branches and RETURN *.
pub(super) fn validate(
    plan: &QueryPlan,
    incoming: &BTreeSet<String>,
) -> Result<Option<BTreeSet<String>>, String> {
    let mut scope = incoming.clone();
    scope.retain(|name| !name.starts_with("_anon_"));
    let mut returned = None;
    for step in &plan.steps {
        match step {
            ExecutionStep::Match(_, _, paths, condition, ..) => {
                add_paths(&mut scope, paths);
                if let Some(condition) = condition {
                    validate_condition(condition, &scope)?;
                }
            }
            ExecutionStep::Create(paths) => add_paths(&mut scope, paths),
            ExecutionStep::Merge(paths) => {
                for (_, path) in paths {
                    add_paths(&mut scope, std::slice::from_ref(path));
                }
            }
            ExecutionStep::With(_, items, order, ..)
            | ExecutionStep::Return(_, items, order, ..) => {
                validate_projection(items, &scope)?;
                let columns = projected(items, &scope);
                if let Some(order) = order {
                    let order_scope = scope.union(&columns).cloned().collect();
                    for item in order {
                        validate_expression(&item.expr, &order_scope)?;
                    }
                }
                if matches!(step, ExecutionStep::With(..)) {
                    scope = columns;
                } else {
                    returned = Some(columns);
                }
            }
            ExecutionStep::Unwind(items) => {
                validate_projection(items, &scope)?;
                scope.extend(projected(items, &scope));
            }
            ExecutionStep::Set(items) => {
                for item in items {
                    match item {
                        SetItem::Property(_, _, expr)
                        | SetItem::PropertiesMap(_, expr)
                        | SetItem::PropertiesMapAdd(_, expr) => validate_expression(expr, &scope)?,
                        SetItem::Label(..) => {}
                    }
                }
            }
            ExecutionStep::Call(query) => {
                if let Some(columns) = validate(query, &scope)? {
                    scope.extend(columns);
                }
            }
            _ => {}
        }
    }
    if !plan.unions.is_empty() {
        if !matches!(plan.steps.last(), Some(ExecutionStep::Return(..))) {
            return Err("Each UNION branch must end with RETURN".into());
        }
        for (_, branch) in &plan.unions {
            if !matches!(branch.steps.last(), Some(ExecutionStep::Return(..))) {
                return Err("Each UNION branch must end with RETURN".into());
            }
            if validate(branch, incoming)? != returned {
                return Err("UNION branches must return the same column names".into());
            }
        }
    }
    Ok(returned)
}

impl Graph {
    fn visit_union_branch(
        &self,
        branch: &QueryPlan,
        input: &ResultSet,
        profile: &mut Option<String>,
        txid: u64,
        params: &HashMap<String, GraphElement>,
        sink: &mut RowVisitor<'_>,
    ) -> VisitResult {
        if branch.steps.iter().all(can_pipeline) {
            return self.visit_pipeline(&branch.steps, input, profile, txid, params, sink);
        }
        // The general executor already materializes writes, CALL and blocking
        // projections. Retain typed values through its cursor result.
        let single_branch = QueryPlan {
            explain: false,
            profile: false,
            steps: branch.steps.clone(),
            unions: Vec::new(),
        };
        let mut input = input.clone();
        let result = self.execute_query_plan(
            &single_branch,
            &mut input,
            profile,
            txid,
            &mut String::new(),
            true,
            #[cfg(not(target_arch = "wasm32"))]
            None,
            params,
        )?;
        if let Some((rows, _, _)) = result {
            let mut row = ResultSet::new();
            for index in 0..rows.rows {
                #[cfg(not(target_arch = "wasm32"))]
                if self
                    .cancel_flag
                    .read()
                    .load(std::sync::atomic::Ordering::Relaxed)
                {
                    return Err("Query cancelled".into());
                }
                row.clear();
                row.push_row_from(&rows, index, std::iter::empty::<(&str, GraphElement)>());
                if sink(&row)?.is_break() {
                    return Ok(Break(()));
                }
            }
        }
        Ok(Continue(()))
    }

    pub(super) fn execute_union(
        &self,
        plan: &QueryPlan,
        input: &mut ResultSet,
        profile: &mut Option<String>,
        txid: u64,
        output: &mut String,
        cursor_mode: bool,
        #[cfg(not(target_arch = "wasm32"))] sender: Option<
            tokio::sync::mpsc::Sender<serde_json::Value>,
        >,
        params: &HashMap<String, GraphElement>,
    ) -> Result<Option<(ResultSet, Vec<String>, Vec<ProjectionItem>)>, String> {
        let keys: Vec<_> = validate(plan, &input.columns.keys().cloned().collect())?
            .ok_or("Each UNION branch must end with RETURN")?
            .into_iter()
            .collect();
        // A later DISTINCT also removes duplicates from preceding ALL branches;
        // ALL branches after the last DISTINCT append without deduplication.
        let distinct_through = plan
            .unions
            .iter()
            .rposition(|(all, _)| !all)
            .map(|index| index + 1);
        let mut seen = HashSet::<Vec<GraphElement>>::new();
        let mut collected = ResultSet::new();
        let mut witness = ResultSet::new();
        let mut emitted = 0;
        output.clear();
        for (index, branch) in std::iter::once(plan)
            .chain(plan.unions.iter().map(|(_, branch)| branch))
            .enumerate()
        {
            #[cfg(not(target_arch = "wasm32"))]
            if sender.as_ref().is_some_and(|sender| sender.is_closed()) {
                break;
            }
            #[cfg(not(target_arch = "wasm32"))]
            if self
                .cancel_flag
                .read()
                .load(std::sync::atomic::Ordering::Relaxed)
            {
                return Err("Query cancelled".into());
            }
            if let Some(profile) = profile.as_mut() {
                profile.push_str(&format!("Union branch {}\n", index + 1));
            }
            let flow =
                self.visit_union_branch(branch, input, profile, txid, params, &mut |row| {
                    #[cfg(not(target_arch = "wasm32"))]
                    if sender.as_ref().is_some_and(|sender| sender.is_closed()) {
                        return Ok(Break(()));
                    }
                    if distinct_through.is_some_and(|last| index <= last) {
                        let key = keys
                            .iter()
                            .map(|key| {
                                structural_key(self, row.get(0, key).unwrap_or(&GraphElement::Null))
                            })
                            .collect();
                        if !seen.insert(key) {
                            return Ok(Continue(()));
                        }
                    }
                    if cursor_mode {
                        collected.push_row_from(row, 0, std::iter::empty::<(&str, GraphElement)>());
                    } else {
                        if witness.is_empty() {
                            witness = row.clone();
                        }
                        let object = keys
                            .iter()
                            .map(|key| {
                                (
                                    key.clone(),
                                    row.get(0, key)
                                        .map(|value| self.element_to_json(value))
                                        .unwrap_or(serde_json::Value::Null),
                                )
                            })
                            .collect::<serde_json::Map<_, _>>();
                        #[cfg(not(target_arch = "wasm32"))]
                        if let Some(sender) = &sender {
                            return Ok(
                                if sender
                                    .blocking_send(serde_json::Value::Object(object))
                                    .is_ok()
                                {
                                    emitted += 1;
                                    Continue(())
                                } else {
                                    Break(())
                                },
                            );
                        }
                        if emitted == 0 {
                            output.push('[');
                        } else {
                            output.push(',');
                        }
                        output.push_str(
                            &serde_json::to_string(&object).map_err(|error| error.to_string())?,
                        );
                    }
                    emitted += 1;
                    Ok(Continue(()))
                })?;
            if flow.is_break() {
                break;
            }
        }
        if let Some(profile) = profile.as_mut() {
            profile.push_str(&format!(
                "{} ({} rows, {} distinct keys retained)\n",
                if distinct_through.is_some() {
                    "UnionDistinct"
                } else {
                    "UnionAll"
                },
                emitted,
                seen.len()
            ));
        }
        if !output.is_empty() {
            output.push(']');
        }
        if cursor_mode {
            let items = keys.iter().cloned().map(ProjectionItem::Variable).collect();
            return Ok(Some((collected, keys, items)));
        }
        *input = witness;
        Ok(None)
    }
}
