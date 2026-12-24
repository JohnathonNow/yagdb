use super::pipeline::{RowVisitor, VisitResult};
use super::{Graph, GraphElement, ResultSet};
use crate::parser::{NodePattern, RelPattern};
use crate::planner::PlanNode;
use std::ops::ControlFlow::{Break, Continue};

impl Graph {
    /// Expand incoming edges from an already bound target instead of first
    /// materializing every input row paired with every possible source node.
    /// Return false when the plan needs the general path executor.
    pub(super) fn execute_bound_target_expand(
        &self,
        source: &PlanNode,
        source_pattern: &NodePattern,
        rel_pattern: &RelPattern,
        target_pattern: &NodePattern,
        input: &ResultSet,
        out: &mut ResultSet,
        limit: Option<usize>,
        txid: u64,
    ) -> bool {
        self.visit_bound_target_expand(
            source,
            source_pattern,
            rel_pattern,
            target_pattern,
            input,
            txid,
            &mut |row| {
                out.push_row_from(row, 0, std::iter::empty::<(&str, GraphElement)>());
                Ok(if limit.is_some_and(|limit| out.rows >= limit) {
                    Break(())
                } else {
                    Continue(())
                })
            },
        )
        .is_some()
    }

    /// None means the general path executor must handle this pattern.
    pub(super) fn visit_bound_target_expand(
        &self,
        source: &PlanNode,
        source_pattern: &NodePattern,
        rel_pattern: &RelPattern,
        target_pattern: &NodePattern,
        input: &ResultSet,
        txid: u64,
        emit: &mut RowVisitor<'_>,
    ) -> Option<VisitResult> {
        let index_constraint = match source {
            PlanNode::FullNodeScan { pattern } | PlanNode::NodeLabelLookup { pattern, .. }
                if pattern == source_pattern =>
            {
                None
            }
            PlanNode::NodeIndexLookup {
                pattern,
                property,
                value,
                ..
            } if pattern == source_pattern => Some((property, value)),
            _ => return None,
        };
        if rel_pattern
            .length
            .is_some_and(|length| length != (1, Some(1)))
        {
            return None;
        }
        let targets = match target_pattern
            .variable
            .as_ref()
            .and_then(|var| input.columns.get(var))
        {
            Some(targets)
                if targets
                    .iter()
                    .all(|target| matches!(target, GraphElement::Node(_))) =>
            {
                targets
            }
            _ => return None,
        };
        let (source_label, rel_label, target_label) = match (
            self.resolve_node_label(source_pattern),
            self.resolve_rel_label(rel_pattern),
            self.resolve_node_label(target_pattern),
        ) {
            (Some(source), Some(rel), Some(target)) => (source, rel, target),
            _ => return Some(Ok(Continue(()))),
        };

        #[cfg(not(target_arch = "wasm32"))]
        let cancel_flag = self.cancel_flag.read().clone();

        let mut result = ResultSet::new();
        for (row, target) in targets.iter().enumerate() {
            #[cfg(not(target_arch = "wasm32"))]
            if cancel_flag.load(std::sync::atomic::Ordering::Relaxed) {
                return Some(Err("Query cancelled".to_string()));
            }
            let target_id = match target {
                GraphElement::Node(id) => *id,
                _ => unreachable!(),
            };
            let mut edges = match self
                .nodes
                .with_item(target_id, |node| {
                    self.node_matches(node, target_pattern, target_label, txid)
                        .then(|| node.edges.clone())
                })
                .flatten()
            {
                Some(edges) => edges,
                None => continue,
            };
            // add_edge records self-loops at both endpoints, which are the
            // same node. A relationship still contributes only one match.
            edges.dedup();
            for edge_id in edges {
                #[cfg(not(target_arch = "wasm32"))]
                if cancel_flag.load(std::sync::atomic::Ordering::Relaxed) {
                    return Some(Err("Query cancelled".to_string()));
                }
                if let Some(bound) = rel_pattern
                    .variable
                    .as_ref()
                    .and_then(|var| input.get(row, var))
                {
                    if bound != &GraphElement::Edge(edge_id) {
                        continue;
                    }
                }
                let source_id = match self
                    .edges
                    .with_item(edge_id, |edge| {
                        (edge.end == target_id
                            && edge.created_by <= txid
                            && !edge.deleted_by.is_some_and(|deleted| deleted <= txid)
                            && self.edge_matches(edge, rel_pattern, rel_label))
                        .then_some(edge.start)
                    })
                    .flatten()
                {
                    Some(id) => id,
                    None => continue,
                };
                if let Some(bound) = source_pattern
                    .variable
                    .as_ref()
                    .and_then(|var| input.get(row, var))
                {
                    if bound != &GraphElement::Node(source_id) {
                        continue;
                    }
                }
                let matches = self
                    .nodes
                    .with_item(source_id, |node| {
                        self.node_matches(node, source_pattern, source_label, txid)
                            && index_constraint.is_none_or(|(property, value)| {
                                node.properties.get(property) == Some(value)
                            })
                    })
                    .unwrap_or(false);
                if matches {
                    let node = source_pattern
                        .variable
                        .as_ref()
                        .map(|var| (var.as_str(), GraphElement::Node(source_id)));
                    let rel = rel_pattern
                        .variable
                        .as_ref()
                        .map(|var| (var.as_str(), GraphElement::Edge(edge_id)));
                    result.clear();
                    result.push_row_from(input, row, node.into_iter().chain(rel));
                    match emit(&result) {
                        Ok(Continue(())) => {}
                        stopped => return Some(stopped),
                    }
                }
            }
        }
        Some(Ok(Continue(())))
    }
}
