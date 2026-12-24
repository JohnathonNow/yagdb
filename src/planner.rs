use crate::parser::{Clause, CompareOp, Condition, Expression, OrderItem, ProjectionItem, Query};
use crate::parser::{NodePattern, Path, RelPattern};
use crate::property::PropertyValue;
use std::collections::HashMap;

#[derive(Debug, Clone, PartialEq)]
pub enum PlanNode {
    NodeIndexSeek {
        label: String,
        pattern: NodePattern,
        seek: IndexSeek,
    },
    Filter {
        source: Box<PlanNode>,
        condition: Box<PlannedCondition>,
    },
    Apply {
        left: Box<PlanNode>,
        right: Box<PlanNode>,
    },
    PropertyJoin {
        left: Box<PlanNode>,
        right: Box<PlanNode>,
        keys: Vec<(Expression, Expression)>,
    },
    ReverseExpand {
        source: Box<PlanNode>,
        source_node_pattern: NodePattern,
        rel_pattern: RelPattern,
        target_node_pattern: NodePattern,
    },
    FullNodeScan {
        pattern: NodePattern,
    },
    NodeLabelLookup {
        label: String,
        pattern: NodePattern,
    },
    NodeIndexLookup {
        label: String,
        property: String,
        value: crate::property::PropertyValue,
        pattern: NodePattern,
    },
    /// Join a node lookup to incoming rows using property equalities from WHERE.
    NodePropertyHashJoin {
        source: Box<PlanNode>,
        variable: String,
        join_keys: Vec<(String, Expression)>,
    },
    PathExpand {
        source: Box<PlanNode>,
        source_node_pattern: NodePattern,
        rel_pattern: RelPattern,
        target_node_pattern: NodePattern,
    },
    ShortestPath {
        source: Box<PlanNode>,
        source_node_pattern: NodePattern,
        rel_pattern: RelPattern,
        target_node_pattern: NodePattern,
    },
    Intersect {
        left: Box<PlanNode>,
        right: Box<PlanNode>,
    },
    Union {
        left: Box<PlanNode>,
        right: Box<PlanNode>,
    },
    HashJoin {
        left: Box<PlanNode>,
        right: Box<PlanNode>,
        join_keys: Vec<String>,
    },
    CrossProduct {
        left: Box<PlanNode>,
        right: Box<PlanNode>,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct IndexSeek {
    pub property: String,
    pub equalities: Vec<Expression>,
    pub lower: Option<(Expression, bool)>,
    pub upper: Option<(Expression, bool)>,
    pub strict: bool,
}

pub struct QueryPlanner;

impl QueryPlanner {
    pub fn plan_match_path(
        path: &Path,
        labels: &HashMap<String, usize>,
        indices: &HashMap<usize, HashMap<String, crate::graph::IndexMap>>,
        extracted_props: &HashMap<String, HashMap<String, PropertyValue>>,
    ) -> PlanNode {
        // Ensure the start node has a variable for chaining.
        let mut start_pattern = path.start.clone();
        if start_pattern.variable.is_none() {
            start_pattern.variable = Some("_anon_start".to_string());
        }

        // Build the start node plan
        let mut plan = Self::plan_node_lookup(&start_pattern, labels, indices, extracted_props);

        let mut prev_node_pattern = start_pattern.clone();
        let mut relationships = Vec::new();
        // Chain PathExpand for each edge
        for (idx, (rel, target_node)) in path.edges.iter().enumerate() {
            let mut target_pattern = target_node.clone();
            if target_pattern.variable.is_none() {
                target_pattern.variable = Some(format!("_anon_node_{}", idx));
            }

            let mut rel_pattern = rel.clone();
            if rel_pattern.variable.is_none() {
                rel_pattern.variable = Some(format!("_anon_rel_{}", idx));
            }
            relationships.push(rel_pattern.variable.clone().unwrap());

            if path.shortest_path {
                plan = PlanNode::ShortestPath {
                    source: Box::new(plan),
                    source_node_pattern: prev_node_pattern,
                    rel_pattern,
                    target_node_pattern: target_pattern.clone(),
                };
            } else {
                plan = PlanNode::PathExpand {
                    source: Box::new(plan),
                    source_node_pattern: prev_node_pattern,
                    rel_pattern,
                    target_node_pattern: target_pattern.clone(),
                };
            }
            prev_node_pattern = target_pattern;
            if relationships.len() > 1 || rel.length.is_some() {
                plan = PlanNode::Filter {
                    source: Box::new(plan),
                    condition: Box::new(PlannedCondition::RelationshipsUnique(
                        relationships.clone(),
                    )),
                };
            }
        }

        plan
    }

    fn extract_variables(path: &Path) -> std::collections::HashSet<String> {
        let mut vars = std::collections::HashSet::new();
        if let Some(v) = &path.start.variable {
            vars.insert(v.clone());
        }
        for (rel, node) in &path.edges {
            if let Some(v) = &rel.variable {
                vars.insert(v.clone());
            }
            if let Some(v) = &node.variable {
                vars.insert(v.clone());
            }
        }
        vars
    }

    pub fn plan_match_paths(
        paths: &[Path],
        labels: &HashMap<String, usize>,
        indices: &HashMap<usize, HashMap<String, crate::graph::IndexMap>>,
        extracted_props: &HashMap<String, HashMap<String, PropertyValue>>,
    ) -> Option<PlanNode> {
        if paths.is_empty() {
            return None;
        }
        let mut plan = Self::plan_match_path(&paths[0], labels, indices, extracted_props);
        let mut planned_vars = Self::extract_variables(&paths[0]);

        for path in paths.iter().skip(1) {
            let right_plan = Self::plan_match_path(path, labels, indices, extracted_props);
            let right_vars = Self::extract_variables(path);
            let mut join_keys: Vec<String> =
                planned_vars.intersection(&right_vars).cloned().collect();
            join_keys.sort(); // For determinism

            if !join_keys.is_empty() {
                plan = PlanNode::HashJoin {
                    left: Box::new(plan),
                    right: Box::new(right_plan),
                    join_keys,
                };
            } else {
                plan = PlanNode::CrossProduct {
                    left: Box::new(plan),
                    right: Box::new(right_plan),
                };
            }
            planned_vars.extend(right_vars);
        }
        if paths.len() > 1 {
            let variables = paths
                .iter()
                .flat_map(|path| path.edges.iter())
                .filter_map(|(rel, _)| rel.variable.clone())
                .collect::<Vec<_>>();
            if variables.len() > 1 {
                plan = PlanNode::Filter {
                    source: Box::new(plan),
                    condition: Box::new(PlannedCondition::RelationshipsUnique(variables)),
                };
            }
        }
        Some(plan)
    }

    fn plan_node_lookup(
        pattern: &NodePattern,
        labels: &HashMap<String, usize>,
        indices: &HashMap<usize, HashMap<String, crate::graph::IndexMap>>,
        extracted_props: &HashMap<String, HashMap<String, PropertyValue>>,
    ) -> PlanNode {
        if let Some(label_name) = &pattern.label {
            if let Some(label_id) = labels.get(label_name) {
                if let Some(label_indices) = indices.get(label_id) {
                    for (prop_name, prop_value) in &pattern.properties {
                        if label_indices.contains_key(prop_name) {
                            // We have an index for this property!
                            return PlanNode::NodeIndexLookup {
                                label: label_name.clone(),
                                property: prop_name.clone(),
                                value: prop_value.clone(),
                                pattern: pattern.clone(),
                            };
                        }
                    }
                    if let Some(var) = &pattern.variable {
                        if let Some(props) = extracted_props.get(var) {
                            for (prop_name, prop_value) in props {
                                if label_indices.contains_key(prop_name) {
                                    return PlanNode::NodeIndexLookup {
                                        label: label_name.clone(),
                                        property: prop_name.clone(),
                                        value: prop_value.clone(),
                                        pattern: pattern.clone(),
                                    };
                                }
                            }
                        }
                    }
                }
            }
            // No index found, but we have a label
            return PlanNode::NodeLabelLookup {
                label: label_name.clone(),
                pattern: pattern.clone(),
            };
        }

        // Fallback: full scan
        PlanNode::FullNodeScan {
            pattern: pattern.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum PlannedCondition {
    None {
        variable: String,
        list: Expression,
        predicate: Box<PlannedCondition>,
    },
    RelationshipsUnique(Vec<String>),
    Boolean(Expression),
    HasLabel {
        variable: String,
        label: String,
    },
    And(Box<PlannedCondition>, Box<PlannedCondition>),
    Or(Box<PlannedCondition>, Box<PlannedCondition>),
    Not(Box<PlannedCondition>),
    Compare {
        left: Expression,
        op: CompareOp,
        right: Expression,
    },
    IsNull(Expression),
    IsNotNull(Expression),
    Exists(Box<QueryPlan>),
}

#[derive(Debug, Clone, PartialEq)]
pub enum ExecutionStep {
    Create(Vec<Path>),
    // ⚡ Bolt Optimization: Boxing `PlanNode` (320 bytes) and `Condition` (120 bytes) options
    // reduces the overall size of `ExecutionStep` from 504 bytes to 104 bytes,
    // saving memory on large query plans and improving CPU cache locality during execution.
    Match(
        bool,
        Option<Box<PlanNode>>,
        Vec<Path>,
        Option<Box<PlannedCondition>>,
        Option<usize>,
        Option<usize>,
    ),
    Merge(Vec<(Option<PlanNode>, Path)>),
    Set(Vec<crate::parser::SetItem>),
    Remove(Vec<crate::parser::RemoveItem>),
    CreateIndex {
        label: String,
        property: String,
        index_type: crate::graph::IndexType,
    },
    DropIndex {
        label: String,
        property: String,
    },
    Return(
        bool, // distinct
        Vec<ProjectionItem>,
        Option<Vec<OrderItem>>,
        Option<usize>,
        Option<usize>,
    ),
    With(
        bool, // distinct
        Vec<ProjectionItem>,
        Option<Vec<OrderItem>>,
        Option<usize>,
        Option<usize>,
    ),
    Unwind(Vec<ProjectionItem>),
    Delete(Vec<String>),
    Call(Box<QueryPlan>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct QueryPlan {
    pub explain: bool,
    pub profile: bool,
    pub steps: Vec<ExecutionStep>,
    pub unions: Vec<(bool, QueryPlan)>,
}

impl QueryPlanner {
    fn extract_property_join_keys(
        condition: &Condition,
        variable: &str,
        join_keys: &mut Vec<(String, Expression)>,
    ) {
        match condition {
            Condition::And(left, right) => {
                Self::extract_property_join_keys(left, variable, join_keys);
                Self::extract_property_join_keys(right, variable, join_keys);
            }
            Condition::Compare {
                left: Expression::Property(left_var, left_prop),
                op: CompareOp::Eq,
                right: Expression::Property(right_var, right_prop),
            } if left_var != right_var => {
                if left_var == variable {
                    join_keys.push((
                        left_prop.clone(),
                        Expression::Property(right_var.clone(), right_prop.clone()),
                    ));
                } else if right_var == variable {
                    join_keys.push((
                        right_prop.clone(),
                        Expression::Property(left_var.clone(), left_prop.clone()),
                    ));
                }
            }
            // OR and NOT do not imply an equality for every matching row.
            _ => {}
        }
    }

    fn extract_props_from_condition(
        condition: &Condition,
        extracted_props: &mut HashMap<String, HashMap<String, PropertyValue>>,
    ) {
        match condition {
            Condition::And(left, right) => {
                Self::extract_props_from_condition(left, extracted_props);
                Self::extract_props_from_condition(right, extracted_props);
            }
            Condition::Compare { left, op, right } => {
                if *op == CompareOp::Eq {
                    if let Expression::Property(var, prop) = left {
                        if let Some(val) = Self::eval_literal(right) {
                            // ⚡ BOLT: Avoid unconditional String cloning by bypassing HashMap::entry for cache hits.
                            if let Some(entry) = extracted_props.get_mut(var) {
                                entry.insert(prop.clone(), val);
                            } else {
                                let mut map = std::collections::HashMap::new();
                                map.insert(prop.clone(), val);
                                extracted_props.insert(var.clone(), map);
                            }
                        }
                    } else if let Expression::Property(var, prop) = right {
                        if let Some(val) = Self::eval_literal(left) {
                            // ⚡ BOLT: Avoid unconditional String cloning by bypassing HashMap::entry for cache hits.
                            if let Some(entry) = extracted_props.get_mut(var) {
                                entry.insert(prop.clone(), val);
                            } else {
                                let mut map = std::collections::HashMap::new();
                                map.insert(prop.clone(), val);
                                extracted_props.insert(var.clone(), map);
                            }
                        }
                    }
                }
            }
            _ => {} // We only care about explicit ANDed equalities right now
        }
    }

    fn eval_literal(expr: &Expression) -> Option<PropertyValue> {
        match expr {
            Expression::StringLiteral(s) => Some(PropertyValue::String(s.clone())),
            Expression::NumberLiteral(n) => Some(PropertyValue::Number(*n)),
            Expression::BooleanLiteral(b) => Some(PropertyValue::Boolean(*b)),
            _ => None,
        }
    }

    pub fn plan_condition(
        condition: Condition,
        labels: &HashMap<String, usize>,
        indices: &HashMap<usize, HashMap<String, crate::graph::IndexMap>>,
    ) -> PlannedCondition {
        match condition {
            Condition::Boolean(Expression::None {
                variable,
                list,
                predicate,
            }) => PlannedCondition::None {
                variable,
                list: *list,
                predicate: Box::new(Self::plan_condition(*predicate, labels, indices)),
            },
            Condition::Boolean(expr) => PlannedCondition::Boolean(expr),
            Condition::HasLabel { variable, label } => {
                PlannedCondition::HasLabel { variable, label }
            }
            Condition::And(left, right) => PlannedCondition::And(
                Box::new(Self::plan_condition(*left, labels, indices)),
                Box::new(Self::plan_condition(*right, labels, indices)),
            ),
            Condition::Or(left, right) => PlannedCondition::Or(
                Box::new(Self::plan_condition(*left, labels, indices)),
                Box::new(Self::plan_condition(*right, labels, indices)),
            ),
            Condition::Not(inner) => {
                PlannedCondition::Not(Box::new(Self::plan_condition(*inner, labels, indices)))
            }
            Condition::Compare { left, op, right } => PlannedCondition::Compare { left, op, right },
            Condition::IsNull(expr) => PlannedCondition::IsNull(expr),
            Condition::IsNotNull(expr) => PlannedCondition::IsNotNull(expr),
            Condition::Exists(query) => {
                PlannedCondition::Exists(Box::new(Self::plan_query(*query, labels, indices)))
            }
        }
    }

    pub fn plan_query(
        query: Query,
        labels: &HashMap<String, usize>,
        indices: &HashMap<usize, HashMap<String, crate::graph::IndexMap>>,
    ) -> QueryPlan {
        let mut steps = Vec::new();
        for clause in query.clauses {
            let step = match clause {
                Clause::Create(paths) => ExecutionStep::Create(paths),
                Clause::Match(is_optional, paths, condition, skip, limit) => {
                    let mut extracted_props = HashMap::new();
                    if let Some(cond) = &condition {
                        Self::extract_props_from_condition(cond, &mut extracted_props);
                    }
                    let mut plan =
                        Self::plan_match_paths(&paths, labels, indices, &extracted_props);
                    if paths.len() == 1 && paths[0].edges.is_empty() {
                        if let (Some(variable), Some(condition)) =
                            (&paths[0].start.variable, &condition)
                        {
                            let mut join_keys = Vec::new();
                            Self::extract_property_join_keys(condition, variable, &mut join_keys);
                            if !join_keys.is_empty() {
                                plan = plan.map(|source| PlanNode::NodePropertyHashJoin {
                                    source: Box::new(source),
                                    variable: variable.clone(),
                                    join_keys,
                                });
                            }
                        }
                    }
                    ExecutionStep::Match(
                        is_optional,
                        plan.map(Box::new),
                        paths,
                        condition.map(|c| Box::new(Self::plan_condition(c, labels, indices))),
                        skip,
                        limit,
                    )
                }
                Clause::Merge(paths) => {
                    let mut planned_paths = Vec::new();
                    let empty_props = HashMap::new();
                    for path in paths {
                        let plan =
                            Self::plan_match_paths(&[path.clone()], labels, indices, &empty_props);
                        planned_paths.push((plan, path));
                    }
                    ExecutionStep::Merge(planned_paths)
                }
                Clause::Set(items) => ExecutionStep::Set(items),
                Clause::Remove(items) => ExecutionStep::Remove(items),
                Clause::CreateIndex {
                    label,
                    property,
                    index_type,
                } => ExecutionStep::CreateIndex {
                    label,
                    property,
                    index_type,
                },
                Clause::DropIndex { label, property } => {
                    ExecutionStep::DropIndex { label, property }
                }
                Clause::Return(distinct, items, order, skip, limit) => {
                    ExecutionStep::Return(distinct, items, order, skip, limit)
                }
                Clause::With(distinct, items, order, skip, limit) => {
                    ExecutionStep::With(distinct, items, order, skip, limit)
                }
                Clause::Unwind(items) => ExecutionStep::Unwind(items),
                Clause::Delete(items) => ExecutionStep::Delete(items),
                Clause::Call(query) => {
                    let plan = Self::plan_query(*query, labels, indices);
                    ExecutionStep::Call(Box::new(plan))
                }
            };
            steps.push(step);
        }
        // A plain projection preserves rows. Its limit can stop the preceding
        // MATCH early, but sorting, DISTINCT and aggregates need the full input.
        if let Some((ExecutionStep::Return(false, items, None, skip, Some(limit)), preceding)) =
            steps.split_last_mut()
        {
            if items.iter().all(|item| {
                matches!(
                    item,
                    ProjectionItem::Star
                        | ProjectionItem::Variable(_)
                        | ProjectionItem::AliasedVariable(_, _)
                        | ProjectionItem::Property(_, _)
                        | ProjectionItem::AliasedProperty(_, _, _)
                )
            }) {
                if let Some(ExecutionStep::Match(_, _, _, None, _, match_limit)) =
                    preceding.last_mut()
                {
                    let needed = skip.unwrap_or(0).saturating_add(*limit);
                    *match_limit = Some(match_limit.map_or(needed, |limit| limit.min(needed)));
                }
            }
        }
        QueryPlan {
            explain: query.explain,
            profile: query.profile,
            steps,
            unions: query
                .unions
                .into_iter()
                .map(|(all, branch)| (all, Self::plan_query(branch, labels, indices)))
                .collect(),
        }
    }
}
