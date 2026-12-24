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
    And(Box<Self>, Box<Self>),
    Or(Box<Self>, Box<Self>),
    Not(Box<Self>),
    Compare(BoundExpr, CompareOp, BoundExpr),
    In(BoundExpr, Vec<BoundExpr>),
    Null(BoundExpr, bool),
    Other(PlannedCondition),
}

impl BoundCondition {
    pub(super) fn new(condition: &PlannedCondition, row: &ResultSet) -> Self {
        match condition {
            PlannedCondition::And(left, right) => Self::And(
                Box::new(Self::new(left, row)),
                Box::new(Self::new(right, row)),
            ),
            PlannedCondition::Or(left, right) => Self::Or(
                Box::new(Self::new(left, row)),
                Box::new(Self::new(right, row)),
            ),
            PlannedCondition::Not(inner) => Self::Not(Box::new(Self::new(inner, row))),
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
        match self {
            Self::And(a, b) => {
                a.matches(graph, row, txid, params) && b.matches(graph, row, txid, params)
            }
            Self::Or(a, b) => {
                a.matches(graph, row, txid, params) || b.matches(graph, row, txid, params)
            }
            Self::Not(inner) => !inner.matches(graph, row, txid, params),
            Self::Compare(a, op, b) => a
                .scalar(graph, row, params)
                .compare(&b.scalar(graph, row, params), op),
            Self::In(value, items) => {
                let value = value.scalar(graph, row, params);
                items
                    .iter()
                    .any(|item| value.compare(&item.scalar(graph, row, params), &CompareOp::Eq))
            }
            Self::Null(expr, null) => {
                matches!(expr.scalar(graph, row, params), EvalValue::Null) == *null
            }
            Self::Other(condition) => graph.evaluate_condition(condition, row, 0, txid, params),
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
