//! Bind names to numeric column slots once per operator. Name checks allow
//! reuse with nullable or reordered input schemas without stale slot reads.
use super::{EvalValue, Graph, GraphElement, ResultSet};
use crate::parser::{CompareOp, Expression, ProjectionItem};
use crate::planner::PlannedCondition;
use crate::property::PropertyValue;
use std::cell::RefCell;
use std::collections::HashMap;

pub(super) struct BoundExpr {
    expression: Expression,
    binding: Option<(String, Option<usize>)>,
}

impl BoundExpr {
    pub(super) fn new(expression: Expression, input: &ResultSet) -> Self {
        let binding = match &expression {
            Expression::Variable(variable) | Expression::Property(variable, _) => {
                Some((variable.clone(), input.columns.get_index_of(variable)))
            }
            _ => None,
        };
        Self {
            expression,
            binding,
        }
    }

    fn binding<'a>(&self, input: &'a ResultSet) -> Option<&'a GraphElement> {
        let (name, slot) = self.binding.as_ref()?;
        if let Some((key, values)) = slot.and_then(|slot| input.columns.get_index(slot)) {
            if key == name {
                return values
                    .first()
                    .filter(|value| !matches!(value, GraphElement::Null));
            }
        }
        input.get(0, name)
    }

    fn property(&self, graph: &Graph, input: &ResultSet, property: &str) -> GraphElement {
        let value = match self.binding(input) {
            Some(GraphElement::Node(id)) => graph
                .nodes
                .with_item(*id, |node| node.properties.get(property).cloned())
                .flatten(),
            Some(GraphElement::Edge(id)) => graph
                .edges
                .with_item(*id, |edge| edge.properties.get(property).cloned())
                .flatten(),
            _ => None,
        };
        match value {
            Some(PropertyValue::Number(value)) => GraphElement::Number(value),
            Some(PropertyValue::String(value)) => GraphElement::String(value),
            Some(PropertyValue::Boolean(value)) => GraphElement::Boolean(value),
            Some(PropertyValue::Date(value)) => GraphElement::Date(value),
            Some(PropertyValue::DateTime(value)) => GraphElement::DateTime(value),
            None => GraphElement::Null,
        }
    }

    pub(super) fn element(
        &self,
        graph: &Graph,
        input: &ResultSet,
        params: &HashMap<String, GraphElement>,
    ) -> GraphElement {
        match &self.expression {
            Expression::Variable(_) => self.binding(input).cloned().unwrap_or(GraphElement::Null),
            Expression::Property(_, property) => self.property(graph, input, property),
            expression => graph.evaluate_expression_to_element(expression, input, 0, params),
        }
    }

    fn scalar<'a>(
        &'a self,
        graph: &'a Graph,
        input: &'a ResultSet,
        params: &'a HashMap<String, GraphElement>,
    ) -> EvalValue<'a> {
        match &self.expression {
            Expression::Variable(_) => match self.binding(input) {
                Some(GraphElement::String(value)) => EvalValue::String(value.as_str().into()),
                Some(GraphElement::Number(value)) => EvalValue::Number(*value),
                Some(GraphElement::Boolean(value)) => EvalValue::Boolean(*value),
                Some(GraphElement::Date(value)) => EvalValue::Date(*value),
                Some(GraphElement::DateTime(value)) => EvalValue::DateTime(*value),
                Some(value) => EvalValue::String(graph.format_element(value).into()),
                None => EvalValue::Null,
            },
            Expression::Property(_, property) => match self.property(graph, input, property) {
                GraphElement::String(value) => EvalValue::String(value.into()),
                GraphElement::Number(value) => EvalValue::Number(value),
                GraphElement::Boolean(value) => EvalValue::Boolean(value),
                GraphElement::Date(value) => EvalValue::Date(value),
                GraphElement::DateTime(value) => EvalValue::DateTime(value),
                _ => EvalValue::Null,
            },
            expression => graph.evaluate_expression(expression, input, 0, params),
        }
    }
}

pub(super) enum BoundCondition {
    None {
        variable: String,
        list: BoundExpr,
        predicate: Box<Self>,
    },
    RelationshipsUnique(Vec<BoundExpr>),
    Boolean(BoundExpr),
    HasLabel(BoundExpr, Option<usize>),
    And(Box<Self>, Box<Self>),
    Or(Box<Self>, Box<Self>),
    Not(Box<Self>),
    Compare(BoundExpr, CompareOp, BoundExpr),
    In(BoundExpr, Vec<BoundExpr>),
    Null(BoundExpr, bool),
    Other(PlannedCondition),
}

impl BoundCondition {
    pub(super) fn new(condition: &PlannedCondition, row: &ResultSet, graph: &Graph) -> Self {
        match condition {
            PlannedCondition::None {
                variable,
                list,
                predicate,
            } => {
                let mut scope = row.clone();
                scope
                    .columns
                    .insert(variable.clone(), vec![GraphElement::Null]);
                Self::None {
                    variable: variable.clone(),
                    list: BoundExpr::new(list.clone(), row),
                    predicate: Box::new(Self::new(predicate, &scope, graph)),
                }
            }
            PlannedCondition::RelationshipsUnique(variables) => Self::RelationshipsUnique(
                variables
                    .iter()
                    .map(|variable| BoundExpr::new(Expression::Variable(variable.clone()), row))
                    .collect(),
            ),
            PlannedCondition::Boolean(expr) => Self::Boolean(BoundExpr::new(expr.clone(), row)),
            PlannedCondition::HasLabel { variable, label } => Self::HasLabel(
                BoundExpr::new(Expression::Variable(variable.clone()), row),
                graph.labels.read().get(label).copied(),
            ),
            PlannedCondition::And(left, right) => Self::And(
                Box::new(Self::new(left, row, graph)),
                Box::new(Self::new(right, row, graph)),
            ),
            PlannedCondition::Or(left, right) => Self::Or(
                Box::new(Self::new(left, row, graph)),
                Box::new(Self::new(right, row, graph)),
            ),
            PlannedCondition::Not(inner) => Self::Not(Box::new(Self::new(inner, row, graph))),
            PlannedCondition::Compare {
                left,
                op: CompareOp::In,
                right: Expression::List(items),
            } => Self::In(
                BoundExpr::new(left.clone(), row),
                items
                    .iter()
                    .cloned()
                    .map(|item| BoundExpr::new(item, row))
                    .collect(),
            ),
            PlannedCondition::Compare { left, op, right } => Self::Compare(
                BoundExpr::new(left.clone(), row),
                op.clone(),
                BoundExpr::new(right.clone(), row),
            ),
            PlannedCondition::IsNull(expr) => Self::Null(BoundExpr::new(expr.clone(), row), true),
            PlannedCondition::IsNotNull(expr) => {
                Self::Null(BoundExpr::new(expr.clone(), row), false)
            }
            other => Self::Other(other.clone()),
        }
    }

    pub(super) fn matches(
        &self,
        graph: &Graph,
        row: &ResultSet,
        txid: u64,
        params: &HashMap<String, GraphElement>,
    ) -> bool {
        self.value(graph, row, txid, params) == Some(true)
    }

    pub(super) fn value(
        &self,
        graph: &Graph,
        row: &ResultSet,
        txid: u64,
        params: &HashMap<String, GraphElement>,
    ) -> Option<bool> {
        match self {
            Self::None {
                variable,
                list,
                predicate,
            } => {
                let values = match list.element(graph, row, params) {
                    GraphElement::List(values) => values,
                    _ => return None,
                };
                let mut scope = row.clone();
                let mut unknown = false;
                scope
                    .columns
                    .insert(variable.clone(), vec![GraphElement::Null]);
                for value in values {
                    #[cfg(not(target_arch = "wasm32"))]
                    if graph
                        .cancel_flag
                        .read()
                        .load(std::sync::atomic::Ordering::Relaxed)
                    {
                        return None;
                    }
                    scope.columns.get_mut(variable).unwrap()[0] = value;
                    match predicate.value(graph, &scope, txid, params) {
                        Some(true) => return Some(false),
                        None => unknown = true,
                        Some(false) => {}
                    }
                }
                if unknown {
                    None
                } else {
                    Some(true)
                }
            }
            Self::RelationshipsUnique(expressions) => {
                for (index, expression) in expressions.iter().enumerate() {
                    let value = expression.binding(row)?;
                    if !value.unique_relationships() {
                        return Some(false);
                    }
                    for prior in &expressions[..index] {
                        if !value.relationships_disjoint(prior.binding(row)?) {
                            return Some(false);
                        }
                    }
                }
                Some(true)
            }
            Self::Boolean(expr) => match expr.scalar(graph, row, params) {
                EvalValue::Boolean(value) => Some(value),
                _ => None,
            },
            Self::HasLabel(expr, label) => match expr.binding(row) {
                Some(GraphElement::Node(id)) => Some(label.is_some_and(|label| {
                    graph
                        .nodes
                        .with_item(*id, |node| node.labels.contains(&label))
                        .unwrap_or(false)
                })),
                _ => None,
            },
            Self::And(a, b) => match a.value(graph, row, txid, params) {
                Some(false) => Some(false),
                Some(true) => b.value(graph, row, txid, params),
                None => b.value(graph, row, txid, params).filter(|value| !value),
            },
            Self::Or(a, b) => match a.value(graph, row, txid, params) {
                Some(true) => Some(true),
                Some(false) => b.value(graph, row, txid, params),
                None => b.value(graph, row, txid, params).filter(|value| *value),
            },
            Self::Not(inner) => inner.value(graph, row, txid, params).map(|value| !value),
            Self::Compare(a, op, b) => {
                if matches!(a.expression, Expression::Variable(_))
                    && matches!(b.expression, Expression::Variable(_))
                {
                    if let (Some(a), Some(b)) = (a.binding(row), b.binding(row)) {
                        if let Some(result) = a.compare_identity(b, op) {
                            return Some(result);
                        }
                    }
                }
                let a = a.scalar(graph, row, params);
                let b = b.scalar(graph, row, params);
                if matches!(a, EvalValue::Null) || matches!(b, EvalValue::Null) {
                    None
                } else {
                    Some(a.compare(&b, op))
                }
            }
            Self::In(value, items) => {
                let value = value.scalar(graph, row, params);
                let mut unknown = false;
                for item in items {
                    let item = item.scalar(graph, row, params);
                    if matches!(value, EvalValue::Null) || matches!(item, EvalValue::Null) {
                        unknown = true;
                    } else if value.compare(&item, &CompareOp::Eq) {
                        return Some(true);
                    }
                }
                if unknown {
                    None
                } else {
                    Some(false)
                }
            }
            Self::Null(expr, null) => {
                Some(matches!(expr.scalar(graph, row, params), EvalValue::Null) == *null)
            }
            Self::Other(condition) => graph.condition_value(condition, row, 0, txid, params),
        }
    }
}

enum Field {
    Expression(BoundExpr),
    Function(String, Vec<BoundExpr>),
}

pub(super) struct BoundProjection {
    fields: Vec<(usize, Field)>,
    star: bool,
    template: ResultSet,
    buffer: RefCell<Option<ResultSet>>,
}

impl BoundProjection {
    pub(super) fn new(items: &[ProjectionItem], input: &ResultSet) -> Self {
        let mut template = ResultSet {
            rows: 1,
            ..ResultSet::new()
        };
        let mut fields = Vec::new();
        for item in items {
            let field = match item {
                ProjectionItem::Variable(variable)
                | ProjectionItem::AliasedVariable(variable, _) => Field::Expression(
                    BoundExpr::new(Expression::Variable(variable.clone()), input),
                ),
                ProjectionItem::Property(variable, property)
                | ProjectionItem::AliasedProperty(variable, property, _) => {
                    Field::Expression(BoundExpr::new(
                        Expression::Property(variable.clone(), property.clone()),
                        input,
                    ))
                }
                ProjectionItem::Expression { expr, .. } => {
                    Field::Expression(BoundExpr::new(expr.clone(), input))
                }
                ProjectionItem::Function { func, args, .. } => Field::Function(
                    func.to_lowercase(),
                    args.iter()
                        .cloned()
                        .map(|expr| BoundExpr::new(expr, input))
                        .collect(),
                ),
                _ => continue,
            };
            let key = super::reduce::output_key(item);
            let slot = if let Some(slot) = template.columns.get_index_of(&key) {
                slot
            } else {
                let slot = template.columns.len();
                template.columns.insert(key, vec![GraphElement::Null]);
                slot
            };
            fields.push((slot, field));
        }
        Self {
            fields,
            star: matches!(items, [ProjectionItem::Star]),
            template,
            buffer: RefCell::new(None),
        }
    }

    pub(super) fn project(
        &self,
        graph: &Graph,
        input: &ResultSet,
        params: &HashMap<String, GraphElement>,
    ) -> ResultSet {
        if self.star {
            let mut row = input.clone();
            row.columns.retain(|key, _| !key.starts_with("_anon_"));
            return row;
        }
        let mut output = self
            .buffer
            .borrow_mut()
            .take()
            .unwrap_or_else(|| self.template.clone());
        for (slot, field) in &self.fields {
            let value = match field {
                Field::Expression(expression) => expression.element(graph, input, params),
                Field::Function(name, args) => {
                    let args: Vec<_> = args
                        .iter()
                        .map(|arg| arg.element(graph, input, params))
                        .collect();
                    if name == "nodes" {
                        output.columns.get_index_mut(*slot).unwrap().1[0] =
                            graph.path_nodes(args.first());
                        continue;
                    }
                    let function = graph.functions.read().get(name).cloned();
                    function
                        .map(|function| function(&args).unwrap_or(GraphElement::Null))
                        .unwrap_or_else(|| {
                            if name == "rand" {
                                GraphElement::Number(rand::random::<f64>())
                            } else {
                                GraphElement::Null
                            }
                        })
                }
            };
            output.columns.get_index_mut(*slot).unwrap().1[0] = value;
        }
        output
    }

    pub(super) fn recycle(&self, row: ResultSet) {
        if !self.star {
            *self.buffer.borrow_mut() = Some(row);
        }
    }
}
