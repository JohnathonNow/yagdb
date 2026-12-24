use super::{Graph, GraphElement};

impl Graph {
    /// Walk compact path segments in query order, including intermediate nodes.
    pub(super) fn visit_path(
        &self,
        path: Option<&GraphElement>,
        mut visit: impl FnMut(GraphElement),
    ) -> Option<()> {
        let elements = match path {
            Some(GraphElement::Path(elements)) => elements,
            _ => return None,
        };
        let mut current = match elements.first() {
            Some(GraphElement::Node(node)) => *node,
            _ => return None,
        };
        if elements.len() % 2 != 1 {
            return None;
        }
        visit(GraphElement::Node(current));
        for segment in elements[1..].chunks_exact(2) {
            let ids: &[usize] = match &segment[0] {
                GraphElement::Edge(id) => std::slice::from_ref(id),
                GraphElement::EdgeArray(ids) => ids,
                _ => return None,
            };
            for &id in ids {
                current = self
                    .edges
                    .with_item(id, |edge| {
                        crate::parser::RelDirection::Undirected
                            .target(edge.start, edge.end, current)
                    })
                    .flatten()?;
                visit(GraphElement::Edge(id));
                visit(GraphElement::Node(current));
            }
            if segment[1] != GraphElement::Node(current) {
                return None;
            }
        }
        Some(())
    }

    pub(super) fn path_nodes(&self, path: Option<&GraphElement>) -> GraphElement {
        let mut nodes = Vec::new();
        match self.visit_path(path, |element| {
            if matches!(element, GraphElement::Node(_)) {
                nodes.push(element);
            }
        }) {
            Some(()) => GraphElement::List(nodes),
            None => GraphElement::Null,
        }
    }
}
