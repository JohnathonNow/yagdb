use super::{EvalValue, Graph, GraphElement, ResultSet};
use crate::parser::{CompareOp, Expression};
use crate::planner::PlanNode;
use crate::property::PropertyValue;
use std::collections::HashMap;

// Numeric strings can compare equal to numbers in WHERE. Use a common hash
// bucket, then check the original values: '01' = 1, but '01' != '1'.
pub(super) fn hash_key_value(value: EvalValue<'_>) -> Option<PropertyValue> {
    match value {
        EvalValue::String(value) => match value.parse::<f64>() {
            Ok(number) if !number.is_nan() => Some(PropertyValue::Number(number)),
            _ => Some(PropertyValue::String(value.into_owned())),
        },
        EvalValue::Number(number) if !number.is_nan() => Some(PropertyValue::Number(number)),
        EvalValue::Boolean(value) => Some(PropertyValue::Boolean(value)),
        EvalValue::Date(value) => Some(PropertyValue::Date(value)),
        EvalValue::DateTime(value) => Some(PropertyValue::DateTime(value)),
        // NULL and NaN never compare equal in WHERE.
        _ => None,
    }
}

impl Graph {
    pub(super) fn execute_node_property_hash_join(
        &self,
        source: &PlanNode,
        variable: &str,
        join_keys: &[(String, Expression)],
        in_res: &ResultSet,
        out: &mut ResultSet,
        profile: &mut Option<String>,
        depth: usize,
        limit: Option<usize>,
        txid: u64,
        params: &HashMap<String, GraphElement>,
    ) {
        if in_res.is_empty() || limit.is_some_and(|limit| out.rows >= limit) {
            return;
        }

        // Run the node lookup once, without multiplying it by the incoming rows.
        let seed = ResultSet {
            rows: 1,
            ..ResultSet::new()
        };
        let mut nodes = ResultSet::new();
        self.execute_plan(
            source,
            &seed,
            &mut nodes,
            profile,
            depth + 1,
            None,
            txid,
            params,
        );

        let input_exprs: Vec<_> = join_keys.iter().map(|(_, expr)| expr.clone()).collect();
        let node_exprs: Vec<_> = join_keys
            .iter()
            .map(|(property, _)| Expression::Property(variable.to_string(), property.clone()))
            .collect();

        let (build, build_exprs, probe, probe_exprs, build_is_input) = if in_res.rows <= nodes.rows
        {
            (in_res, &input_exprs, &nodes, &node_exprs, true)
        } else {
            (&nodes, &node_exprs, in_res, &input_exprs, false)
        };

        let make_key = |rows: &ResultSet, row, expressions: &[Expression]| {
            expressions
                .iter()
                .map(|expr| hash_key_value(self.evaluate_expression(expr, rows, row, params)))
                .collect::<Option<Vec<_>>>()
        };

        #[cfg(not(target_arch = "wasm32"))]
        let cancel_flag = self.cancel_flag.read().clone();

        let mut table: HashMap<Vec<PropertyValue>, Vec<usize>> = HashMap::new();
        for row in 0..build.rows {
            #[cfg(not(target_arch = "wasm32"))]
            if cancel_flag.load(std::sync::atomic::Ordering::Relaxed) {
                return;
            }
            if let Some(key) = make_key(build, row, build_exprs) {
                table.entry(key).or_default().push(row);
            }
        }

        for probe_row in 0..probe.rows {
            #[cfg(not(target_arch = "wasm32"))]
            if cancel_flag.load(std::sync::atomic::Ordering::Relaxed) {
                return;
            }
            let key = match make_key(probe, probe_row, probe_exprs) {
                Some(key) => key,
                None => continue,
            };
            if let Some(build_rows) = table.get(&key) {
                for &build_row in build_rows {
                    let (input_row, node_row) = if build_is_input {
                        (build_row, probe_row)
                    } else {
                        (probe_row, build_row)
                    };
                    if let Some(bound) = in_res.get(input_row, variable) {
                        if Some(bound) != nodes.get(node_row, variable) {
                            continue;
                        }
                    }
                    let equal = input_exprs.iter().zip(&node_exprs).all(|(input, node)| {
                        self.evaluate_expression(input, in_res, input_row, params)
                            .compare(
                                &self.evaluate_expression(node, &nodes, node_row, params),
                                &CompareOp::Eq,
                            )
                    });
                    if equal {
                        out.push_merged_row(in_res, input_row, &nodes, node_row);
                        if limit.is_some_and(|limit| out.rows >= limit) {
                            return;
                        }
                    }
                }
            }
        }
    }
}
