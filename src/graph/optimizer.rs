use super::{Graph, IndexMap};
use crate::parser::{CompareOp, Expression, NodePattern, Path, ProjectionItem};
use crate::planner::{
    ExecutionStep, IndexSeek, PlanNode, PlannedCondition, QueryPlan, QueryPlanner,
};
use crate::property::PropertyValue;
use std::collections::{HashMap, HashSet};

pub(super) fn expression_variables(expression: &Expression) -> HashSet<String> {
    match expression {
        Expression::Property(variable, _) | Expression::Variable(variable) => {
            HashSet::from([variable.clone()])
        }
        Expression::Math(left, _, right) => expression_variables(left)
            .union(&expression_variables(right))
            .cloned()
            .collect(),
        Expression::Function(_, args) | Expression::List(args) => {
            args.iter().flat_map(expression_variables).collect()
        }
        Expression::Map(map) => map.values().flat_map(expression_variables).collect(),
        _ => HashSet::new(),
    }
}

fn pure(expression: &Expression) -> bool {
    match expression {
        Expression::Function(..) | Expression::None { .. } => false,
        Expression::Math(left, _, right) => pure(left) && pure(right),
        Expression::List(items) => items.iter().all(pure),
        Expression::Map(items) => items.values().all(pure),
        _ => true,
    }
}

fn condition_variables(condition: &PlannedCondition) -> Option<HashSet<String>> {
    match condition {
        PlannedCondition::Boolean(expr) if pure(expr) => Some(expression_variables(expr)),
        PlannedCondition::HasLabel { variable, .. } => Some(HashSet::from([variable.clone()])),
        PlannedCondition::RelationshipsUnique(variables) => {
            Some(variables.iter().cloned().collect())
        }
        PlannedCondition::And(left, right) | PlannedCondition::Or(left, right) => Some(
            condition_variables(left)?
                .union(&condition_variables(right)?)
                .cloned()
                .collect(),
        ),
        PlannedCondition::Not(condition) => condition_variables(condition),
        PlannedCondition::Compare { left, right, .. } if pure(left) && pure(right) => Some(
            expression_variables(left)
                .union(&expression_variables(right))
                .cloned()
                .collect(),
        ),
        PlannedCondition::IsNull(expr) | PlannedCondition::IsNotNull(expr) if pure(expr) => {
            Some(expression_variables(expr))
        }
        _ => None,
    }
}

fn conjuncts(condition: PlannedCondition, out: &mut Vec<PlannedCondition>) {
    match condition {
        PlannedCondition::And(left, right) => {
            conjuncts(*left, out);
            conjuncts(*right, out);
        }
        // TRUE is an identity even when another conjunct is null.
        PlannedCondition::Boolean(Expression::BooleanLiteral(true)) => {}
        condition => out.push(condition),
    }
}

fn conjunction(conditions: Vec<PlannedCondition>) -> Option<Box<PlannedCondition>> {
    conditions
        .into_iter()
        .reduce(|left, right| PlannedCondition::And(Box::new(left), Box::new(right)))
        .map(Box::new)
}

/// Only rewrite label expressions over the iterator. Properties, functions,
/// nested scopes and arbitrary correlated predicates keep the original NONE.
fn node_label_condition(
    condition: &PlannedCondition,
    iterator: &str,
    node: &str,
) -> Option<PlannedCondition> {
    Some(match condition {
        PlannedCondition::HasLabel { variable, label } if variable == iterator => {
            PlannedCondition::HasLabel {
                variable: node.to_string(),
                label: label.clone(),
            }
        }
        PlannedCondition::Boolean(Expression::BooleanLiteral(value)) => {
            PlannedCondition::Boolean(Expression::BooleanLiteral(*value))
        }
        PlannedCondition::And(left, right) => PlannedCondition::And(
            Box::new(node_label_condition(left, iterator, node)?),
            Box::new(node_label_condition(right, iterator, node)?),
        ),
        PlannedCondition::Or(left, right) => PlannedCondition::Or(
            Box::new(node_label_condition(left, iterator, node)?),
            Box::new(node_label_condition(right, iterator, node)?),
        ),
        PlannedCondition::Not(inner) => {
            PlannedCondition::Not(Box::new(node_label_condition(inner, iterator, node)?))
        }
        _ => return None,
    })
}

fn lower_path_label_exclusions(
    predicates: Vec<PlannedCondition>,
    paths: &[Path],
    bound: &HashSet<String>,
) -> Vec<PlannedCondition> {
    if !predicates
        .iter()
        .any(|condition| matches!(condition, PlannedCondition::None { .. }))
    {
        return predicates;
    }
    let lower = |condition: &PlannedCondition| -> Option<Vec<PlannedCondition>> {
        let (iterator, args, predicate) = match condition {
            PlannedCondition::None {
                variable,
                list: Expression::Function(name, args),
                predicate,
            } if name.eq_ignore_ascii_case("nodes") && args.len() == 1 => {
                (variable, args, predicate)
            }
            _ => return None,
        };
        let path_name = match &args[0] {
            Expression::Variable(name) if !bound.contains(name) => name,
            _ => return None,
        };
        let mut matches = paths
            .iter()
            .filter(|path| path.bound_variable.as_ref() == Some(path_name));
        let path = matches.next()?;
        // Variable-length segments contain hidden intermediate nodes. Filtering
        // shortestPath inputs could select a different path. Keep both residuals.
        if matches.next().is_some()
            || path.shortest_path
            || path.edges.iter().any(|(rel, _)| rel.length.is_some())
            || paths.iter().any(|path| {
                path.start.variable.as_ref() == Some(path_name)
                    || path.edges.iter().any(|(rel, node)| {
                        rel.variable.as_ref() == Some(path_name)
                            || node.variable.as_ref() == Some(path_name)
                    })
            })
        {
            return None;
        }
        let mut inner = Vec::new();
        conjuncts((**predicate).clone(), &mut inner);
        inner.retain(|part| {
            // A pure outer conjunct is true for every surviving MATCH row.
            // It cannot refer to the iterator, which shadows outer bindings.
            !condition_variables(part)
                .is_some_and(|vars| !vars.contains(iterator) && predicates.contains(part))
        });
        let inner = conjunction(inner)?;
        // A fixed MATCH path is a nonempty sequence of bound nodes. NONE over
        // their labels is equivalent to checking NOT predicate at every node.
        std::iter::once(&path.start)
            .chain(path.edges.iter().map(|(_, node)| node))
            .map(|node| {
                Some(PlannedCondition::Not(Box::new(node_label_condition(
                    &inner,
                    iterator,
                    node.variable.as_deref()?,
                )?)))
            })
            .collect()
    };
    predicates
        .iter()
        .flat_map(|condition| lower(condition).unwrap_or_else(|| vec![condition.clone()]))
        .collect()
}

fn path_variables(path: &Path) -> HashSet<String> {
    path.start
        .variable
        .iter()
        .chain(path.bound_variable.iter())
        .chain(
            path.edges
                .iter()
                .flat_map(|(rel, node)| rel.variable.iter().chain(node.variable.iter())),
        )
        .filter(|variable| !variable.starts_with("_anon_"))
        .cloned()
        .collect()
}

fn literal(value: &PropertyValue) -> Option<Expression> {
    match value {
        PropertyValue::Number(value) => Some(Expression::NumberLiteral(*value)),
        PropertyValue::String(value) => Some(Expression::StringLiteral(value.clone())),
        PropertyValue::Boolean(value) => Some(Expression::BooleanLiteral(*value)),
        PropertyValue::Date(value) => Some(Expression::Function(
            "date".into(),
            vec![Expression::StringLiteral(value.to_string())],
        )),
        PropertyValue::DateTime(value) => Some(Expression::Function(
            "datetime".into(),
            vec![Expression::StringLiteral(value.to_rfc3339())],
        )),
    }
}

fn literal_value(expr: &Expression) -> Option<PropertyValue> {
    match expr {
        Expression::NumberLiteral(value) => Some(PropertyValue::Number(*value)),
        Expression::StringLiteral(value) => Some(PropertyValue::String(value.clone())),
        Expression::BooleanLiteral(value) => Some(PropertyValue::Boolean(*value)),
        _ => None,
    }
}

impl Graph {
    pub(super) fn optimize_plan(&self, plan: &mut QueryPlan) {
        self.optimize_steps(plan, &mut HashSet::new(), &mut 0);
    }

    fn optimize_steps(
        &self,
        plan: &mut QueryPlan,
        bound: &mut HashSet<String>,
        anonymous: &mut usize,
    ) {
        let branch_scope = bound.clone();
        for step in plan.steps.iter_mut() {
            match step {
                ExecutionStep::Match(optional, planned, paths, condition, ..) => {
                    // Give anonymous bindings a distinct scope per pattern.
                    for path in paths.iter_mut() {
                        let scope = *anonymous;
                        *anonymous += 1;
                        path.start
                            .variable
                            .get_or_insert_with(|| format!("_anon_{}_start", scope));
                        for (edge_id, (rel, node)) in path.edges.iter_mut().enumerate() {
                            rel.variable
                                .get_or_insert_with(|| format!("_anon_{}_rel_{}", scope, edge_id));
                            node.variable
                                .get_or_insert_with(|| format!("_anon_{}_node_{}", scope, edge_id));
                        }
                    }
                    if let Some(condition) = condition {
                        let scope = paths
                            .iter()
                            .flat_map(path_variables)
                            .chain(bound.iter().cloned())
                            .collect();
                        self.optimize_condition(condition, &scope, anonymous);
                    }
                    let mut predicates = Vec::new();
                    if let Some(condition) = condition.take() {
                        conjuncts(*condition, &mut predicates);
                    }
                    let mut predicates = lower_path_label_exclusions(predicates, paths, bound);
                    if paths.len() > 1 {
                        let relationships = paths
                            .iter()
                            .flat_map(|path| path.edges.iter())
                            .filter_map(|(rel, _)| rel.variable.clone())
                            .collect::<Vec<_>>();
                        if relationships.len() > 1 {
                            predicates.push(PlannedCondition::RelationshipsUnique(relationships));
                        }
                    }
                    let mut remaining: Vec<_> = (0..paths.len()).collect();
                    let outer = bound.clone();
                    let mut available = outer.clone();
                    let mut root = None;
                    while !remaining.is_empty() {
                        let choice = remaining
                            .iter()
                            .enumerate()
                            .min_by_key(|(_, &id)| {
                                let path = &paths[id];
                                let vars = path_variables(path);
                                let connected = !available.is_disjoint(&vars)
                                    || predicates.iter().any(|condition| {
                                        if let PlannedCondition::Compare {
                                            left,
                                            op: CompareOp::Eq,
                                            right,
                                        } = condition
                                        {
                                            let a = expression_variables(left);
                                            let b = expression_variables(right);
                                            (!a.is_disjoint(&available) && !b.is_disjoint(&vars))
                                                || (!b.is_disjoint(&available)
                                                    && !a.is_disjoint(&vars))
                                        } else {
                                            false
                                        }
                                    });
                                (
                                    (!connected && root.is_some()) as usize,
                                    self.path_cost(path, &predicates, &available),
                                )
                            })
                            .map(|(position, _)| position)
                            .unwrap();
                        let id = remaining.remove(choice);
                        let path = &paths[id];
                        let vars = path_variables(path);
                        let mut right = self.optimized_path(path, &predicates, &available);
                        if root.is_none() && path.edges.is_empty() && !depends_on(&right, &outer) {
                            if let Some(variable) = &path.start.variable {
                                let keys: Vec<_> = predicates
                                    .iter()
                                    .filter_map(|condition| {
                                        if let PlannedCondition::Compare {
                                            left: Expression::Property(a, a_prop),
                                            op: CompareOp::Eq,
                                            right: Expression::Property(b, b_prop),
                                        } = condition
                                        {
                                            if a == variable && outer.contains(b) {
                                                Some((
                                                    a_prop.clone(),
                                                    Expression::Property(b.clone(), b_prop.clone()),
                                                ))
                                            } else if b == variable && outer.contains(a) {
                                                Some((
                                                    b_prop.clone(),
                                                    Expression::Property(a.clone(), a_prop.clone()),
                                                ))
                                            } else {
                                                None
                                            }
                                        } else {
                                            None
                                        }
                                    })
                                    .collect();
                                if !keys.is_empty() {
                                    right = PlanNode::NodePropertyHashJoin {
                                        source: Box::new(right),
                                        variable: variable.clone(),
                                        join_keys: keys,
                                    };
                                }
                            }
                        }
                        // Push pure predicates as soon as all their bindings exist.
                        let right_available: HashSet<_> = available
                            .union(&vars)
                            .cloned()
                            .chain(plan_variables(&right))
                            .collect();
                        let mut retained = Vec::new();
                        for predicate in predicates {
                            if condition_variables(&predicate).is_some_and(|vars| {
                                vars.is_subset(&right_available)
                                    && vars.is_subset(
                                        &plan_variables(&right).union(&outer).cloned().collect(),
                                    )
                            }) {
                                right = push_filter(right, predicate, &outer);
                            } else {
                                retained.push(predicate);
                            }
                        }
                        predicates = retained;
                        root = Some(match root {
                            None => right,
                            Some(left) => {
                                let keys: Vec<_> = predicates
                                    .iter()
                                    .filter_map(|condition| {
                                        if let PlannedCondition::Compare {
                                            left: a,
                                            op: CompareOp::Eq,
                                            right: b,
                                        } = condition
                                        {
                                            let a_vars = expression_variables(a);
                                            let b_vars = expression_variables(b);
                                            if a_vars.is_empty()
                                                || b_vars.is_empty()
                                                || !pure(a)
                                                || !pure(b)
                                            {
                                                return None;
                                            }
                                            if a_vars.is_subset(&available)
                                                && b_vars.is_subset(&vars)
                                            {
                                                Some((a.clone(), b.clone()))
                                            } else if b_vars.is_subset(&available)
                                                && a_vars.is_subset(&vars)
                                            {
                                                Some((b.clone(), a.clone()))
                                            } else {
                                                None
                                            }
                                        } else {
                                            None
                                        }
                                    })
                                    .collect();
                                if !available.is_disjoint(&vars) || depends_on(&right, &available) {
                                    PlanNode::Apply {
                                        left: Box::new(left),
                                        right: Box::new(right),
                                    }
                                } else if !keys.is_empty() {
                                    predicates.retain(|condition| {
                                        if let PlannedCondition::Compare {
                                            left: a,
                                            op: CompareOp::Eq,
                                            right: b,
                                        } = condition
                                        {
                                            !keys.iter().any(|(left, right)| {
                                                (a == left && b == right)
                                                    || (a == right && b == left)
                                            })
                                        } else {
                                            true
                                        }
                                    });
                                    PlanNode::PropertyJoin {
                                        left: Box::new(left),
                                        right: Box::new(right),
                                        keys,
                                    }
                                } else {
                                    PlanNode::CrossProduct {
                                        left: Box::new(left),
                                        right: Box::new(right),
                                    }
                                }
                            }
                        });
                        available.extend(vars);
                    }
                    *planned = root.map(Box::new);
                    *condition = conjunction(predicates);
                    // OPTIONAL introduces nullable bindings, but they remain in scope.
                    let _ = optional;
                    *bound = available;
                }
                ExecutionStep::With(_, items, ..) => *bound = projection_scope(items, bound),
                ExecutionStep::Unwind(items) => bound.extend(projection_scope(items, bound)),
                ExecutionStep::Create(paths) => {
                    for path in paths {
                        bound.extend(path_variables(path));
                    }
                }
                ExecutionStep::Call(subplan) => {
                    self.optimize_steps(subplan, &mut bound.clone(), anonymous);
                    if let Some(ExecutionStep::Return(_, items, ..)) = subplan.steps.last() {
                        bound.extend(projection_scope(items, bound));
                    }
                }
                _ => {}
            }
        }
        for (_, branch) in &mut plan.unions {
            self.optimize_steps(branch, &mut branch_scope.clone(), anonymous);
        }
        if let Some((ExecutionStep::Return(false, items, None, skip, Some(limit)), prior)) =
            plan.steps.split_last_mut()
        {
            if items
                .iter()
                .all(|item| !matches!(item, ProjectionItem::Aggregate { .. }))
            {
                if let Some(ExecutionStep::With(_, _, _, _, prior_limit)) = prior.last_mut() {
                    let needed = skip.unwrap_or(0).saturating_add(*limit);
                    *prior_limit = Some(prior_limit.map_or(needed, |limit| limit.min(needed)));
                }
            }
        }
    }

    pub(super) fn optimize_condition(
        &self,
        condition: &mut PlannedCondition,
        scope: &HashSet<String>,
        anonymous: &mut usize,
    ) {
        match condition {
            PlannedCondition::None {
                variable,
                predicate,
                ..
            } => {
                let mut inner = scope.clone();
                inner.insert(variable.clone());
                self.optimize_condition(predicate, &inner, anonymous);
            }
            PlannedCondition::And(a, b) | PlannedCondition::Or(a, b) => {
                self.optimize_condition(a, scope, anonymous);
                self.optimize_condition(b, scope, anonymous);
            }
            PlannedCondition::Not(inner) => self.optimize_condition(inner, scope, anonymous),
            PlannedCondition::Exists(plan) => {
                self.optimize_steps(plan, &mut scope.clone(), anonymous)
            }
            _ => {}
        }
    }

    fn node_cost(
        &self,
        node: &NodePattern,
        predicates: &[PlannedCondition],
        bound: &HashSet<String>,
    ) -> usize {
        if node
            .variable
            .as_ref()
            .is_some_and(|variable| bound.contains(variable))
        {
            return 1;
        }
        if let Some((_, cost)) = self.choose_seek(node, predicates, bound) {
            return cost;
        }
        if let Some(label) = &node.label {
            self.labels
                .read()
                .get(label)
                .copied()
                .map(|label| self.label_members(label).len())
                .unwrap_or(0)
        } else {
            self.nodes.len_items()
        }
    }

    fn path_cost(
        &self,
        path: &Path,
        predicates: &[PlannedCondition],
        bound: &HashSet<String>,
    ) -> usize {
        let forward = self.node_cost(&path.start, predicates, bound);
        path.edges
            .last()
            .filter(|_| !path.shortest_path)
            .map(|(_, target)| forward.min(self.node_cost(target, predicates, bound)))
            .unwrap_or(forward)
    }

    fn optimized_path(
        &self,
        path: &Path,
        predicates: &[PlannedCondition],
        bound: &HashSet<String>,
    ) -> PlanNode {
        let reverse = !path.shortest_path
            && path.edges.last().is_some_and(|(_, target)| {
                self.node_cost(target, predicates, bound)
                    < self.node_cost(&path.start, predicates, bound)
            });
        if reverse {
            let nodes: Vec<_> = std::iter::once(&path.start)
                .chain(path.edges.iter().map(|(_, node)| node))
                .collect();
            let mut plan = self.optimized_lookup(nodes.last().unwrap(), predicates, bound);
            let mut relationships = Vec::new();
            for i in (0..path.edges.len()).rev() {
                relationships.push(path.edges[i].0.variable.clone().unwrap());
                plan = PlanNode::ReverseExpand {
                    source: Box::new(plan),
                    source_node_pattern: nodes[i + 1].clone(),
                    rel_pattern: path.edges[i].0.clone(),
                    target_node_pattern: nodes[i].clone(),
                };
                if relationships.len() > 1 || path.edges[i].0.length.is_some() {
                    plan = PlanNode::Filter {
                        source: Box::new(plan),
                        condition: Box::new(PlannedCondition::RelationshipsUnique(
                            relationships.clone(),
                        )),
                    };
                }
            }
            plan
        } else {
            let mut plan = QueryPlanner::plan_match_path(
                path,
                &self.labels.read(),
                &self.indices.read(),
                &HashMap::new(),
            );
            replace_lookup(&mut plan, &mut |pattern| {
                self.optimized_lookup(pattern, predicates, bound)
            });
            plan
        }
    }

    fn optimized_lookup(
        &self,
        pattern: &NodePattern,
        predicates: &[PlannedCondition],
        bound: &HashSet<String>,
    ) -> PlanNode {
        if let (Some(label), Some((seek, _))) =
            (&pattern.label, self.choose_seek(pattern, predicates, bound))
        {
            PlanNode::NodeIndexSeek {
                label: label.clone(),
                pattern: pattern.clone(),
                seek,
            }
        } else if let Some(label) = &pattern.label {
            PlanNode::NodeLabelLookup {
                label: label.clone(),
                pattern: pattern.clone(),
            }
        } else {
            PlanNode::FullNodeScan {
                pattern: pattern.clone(),
            }
        }
    }

    fn choose_seek(
        &self,
        pattern: &NodePattern,
        predicates: &[PlannedCondition],
        bound: &HashSet<String>,
    ) -> Option<(IndexSeek, usize)> {
        let label = *self.labels.read().get(pattern.label.as_ref()?)?;
        let indices = self.indices.read();
        let indices = indices.get(&label)?;
        let mut equals: HashMap<String, (Expression, bool)> = pattern
            .properties
            .iter()
            .filter_map(|(key, value)| literal(value).map(|value| (key.clone(), (value, true))))
            .collect();
        let mut ranges: HashMap<String, (Option<(Expression, bool)>, Option<(Expression, bool)>)> =
            HashMap::new();
        let variable = pattern.variable.as_ref()?;
        for condition in predicates {
            if let PlannedCondition::Compare { left, op, right } = condition {
                let (property, expr, swapped) = match (left, right) {
                    (Expression::Property(var, property), expression) if var == variable => {
                        (property, expression, false)
                    }
                    (expression, Expression::Property(var, property)) if var == variable => {
                        (property, expression, true)
                    }
                    _ => continue,
                };
                if !pure(expr) || !expression_variables(expr).is_subset(bound) {
                    continue;
                }
                match op {
                    CompareOp::Eq => {
                        equals
                            .entry(property.clone())
                            .or_insert_with(|| (expr.clone(), false));
                    }
                    CompareOp::Gt | CompareOp::Gte | CompareOp::Lt | CompareOp::Lte => {
                        let range = ranges.entry(property.clone()).or_default();
                        let inclusive = matches!(op, CompareOp::Gte | CompareOp::Lte);
                        let lower = matches!(op, CompareOp::Gt | CompareOp::Gte) != swapped;
                        if lower {
                            range.0.get_or_insert((expr.clone(), inclusive));
                        } else {
                            range.1.get_or_insert((expr.clone(), inclusive));
                        }
                    }
                    _ => {}
                }
            }
        }
        indices
            .iter()
            .filter_map(|(property, index)| {
                let keys: Vec<_> = property.split(',').collect();
                if let Some(expressions) = keys
                    .iter()
                    .map(|key| equals.get(*key))
                    .collect::<Option<Vec<_>>>()
                {
                    let strict = expressions.iter().all(|(_, strict)| *strict);
                    let equalities: Vec<_> =
                        expressions.iter().map(|(expr, _)| expr.clone()).collect();
                    let values = equalities
                        .iter()
                        .map(literal_value)
                        .collect::<Option<Vec<_>>>();
                    let cost = if let Some(values) = values {
                        let key = if keys.len() > 1 {
                            super::index::composite_value(&values)
                        } else {
                            values[0].clone()
                        };
                        index.exact(&key).map_or(1, |ids| ids.len().max(1))
                    } else {
                        index.average_posting_length()
                    };
                    Some((
                        IndexSeek {
                            property: property.clone(),
                            equalities,
                            lower: None,
                            upper: None,
                            strict,
                        },
                        cost,
                    ))
                } else if keys.len() == 1 && matches!(index, IndexMap::BTree(_)) {
                    ranges.get(property).map(|(lower, upper)| {
                        (
                            IndexSeek {
                                property: property.clone(),
                                equalities: Vec::new(),
                                lower: lower.clone(),
                                upper: upper.clone(),
                                strict: false,
                            },
                            index
                                .average_posting_length()
                                .saturating_mul(index.distinct_values())
                                / 3
                                + 1,
                        )
                    })
                } else {
                    None
                }
            })
            .min_by_key(|(seek, cost)| {
                (
                    *cost,
                    std::cmp::Reverse(seek.equalities.len()),
                    seek.property.clone(),
                )
            })
    }
}

fn projection_scope(items: &[ProjectionItem], input: &HashSet<String>) -> HashSet<String> {
    items
        .iter()
        .flat_map(|item| match item {
            ProjectionItem::Star => input.iter().cloned().collect::<Vec<_>>(),
            item => vec![super::reduce::output_key(item)],
        })
        .collect()
}

fn replace_lookup(plan: &mut PlanNode, replace: &mut dyn FnMut(&NodePattern) -> PlanNode) {
    match plan {
        PlanNode::FullNodeScan { pattern }
        | PlanNode::NodeLabelLookup { pattern, .. }
        | PlanNode::NodeIndexLookup { pattern, .. } => *plan = replace(pattern),
        PlanNode::PathExpand { source, .. }
        | PlanNode::ShortestPath { source, .. }
        | PlanNode::Filter { source, .. } => replace_lookup(source, replace),
        _ => {}
    }
}

fn plan_variables(plan: &PlanNode) -> HashSet<String> {
    match plan {
        PlanNode::FullNodeScan { pattern }
        | PlanNode::NodeLabelLookup { pattern, .. }
        | PlanNode::NodeIndexLookup { pattern, .. }
        | PlanNode::NodeIndexSeek { pattern, .. } => pattern.variable.iter().cloned().collect(),
        PlanNode::Filter { source, .. } | PlanNode::NodePropertyHashJoin { source, .. } => {
            plan_variables(source)
        }
        PlanNode::PathExpand {
            source,
            rel_pattern,
            target_node_pattern,
            ..
        }
        | PlanNode::ReverseExpand {
            source,
            rel_pattern,
            target_node_pattern,
            ..
        }
        | PlanNode::ShortestPath {
            source,
            rel_pattern,
            target_node_pattern,
            ..
        } => plan_variables(source)
            .into_iter()
            .chain(rel_pattern.variable.iter().cloned())
            .chain(target_node_pattern.variable.iter().cloned())
            .collect(),
        _ => HashSet::new(),
    }
}

fn push_filter(plan: PlanNode, condition: PlannedCondition, outer: &HashSet<String>) -> PlanNode {
    let deps = condition_variables(&condition).unwrap_or_default();
    match plan {
        PlanNode::Filter {
            source,
            condition: prior,
        } => PlanNode::Filter {
            source: Box::new(push_filter(*source, condition, outer)),
            condition: prior,
        },
        PlanNode::PathExpand {
            source,
            source_node_pattern,
            rel_pattern,
            target_node_pattern,
        } if !target_node_pattern
            .variable
            .as_ref()
            .is_some_and(|variable| outer.contains(variable))
            && deps.is_subset(&plan_variables(&source).union(outer).cloned().collect()) =>
        {
            PlanNode::PathExpand {
                source: Box::new(push_filter(*source, condition, outer)),
                source_node_pattern,
                rel_pattern,
                target_node_pattern,
            }
        }
        PlanNode::ReverseExpand {
            source,
            source_node_pattern,
            rel_pattern,
            target_node_pattern,
        } if deps.is_subset(&plan_variables(&source).union(outer).cloned().collect()) => {
            PlanNode::ReverseExpand {
                source: Box::new(push_filter(*source, condition, outer)),
                source_node_pattern,
                rel_pattern,
                target_node_pattern,
            }
        }
        source => PlanNode::Filter {
            source: Box::new(source),
            condition: Box::new(condition),
        },
    }
}

fn depends_on(plan: &PlanNode, available: &HashSet<String>) -> bool {
    match plan {
        PlanNode::NodeIndexSeek { seek, .. } => seek
            .equalities
            .iter()
            .chain(seek.lower.iter().map(|(expr, _)| expr))
            .chain(seek.upper.iter().map(|(expr, _)| expr))
            .any(|expr| !expression_variables(expr).is_disjoint(available)),
        PlanNode::Filter { source, .. }
        | PlanNode::PathExpand { source, .. }
        | PlanNode::ReverseExpand { source, .. }
        | PlanNode::ShortestPath { source, .. } => depends_on(source, available),
        _ => false,
    }
}
