use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use tree_sitter::{Node, Parser};
use vecsearch_dsl::DslError;

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Definition,
    Call,
}

impl Kind {
    fn target(self, node: Node<'_>) -> Option<Node<'_>> {
        match (self, node.kind()) {
            (Self::Definition, "function_definition") => node.child_by_field_name("name"),
            (Self::Call, "call") => {
                let mut callee = node.child_by_field_name("function")?;
                while callee.kind() == "parenthesized_expression" {
                    callee = callee.named_child(0)?;
                }
                match callee.kind() {
                    "identifier" => Some(callee),
                    "attribute" => callee.child_by_field_name("attribute"),
                    _ => None,
                }
            }
            _ => None,
        }
    }
}

pub struct Sites<'a> {
    pub lines: BTreeMap<&'a str, BTreeMap<usize, usize>>,
    pub unparsed: usize,
}

impl<'a> Sites<'a> {
    pub fn collect(
        kind: Kind,
        name: &str,
        files: impl Iterator<Item = (&'a str, &'a str)>,
    ) -> Result<Self, DslError> {
        let mut parser = Parser::new();
        parser
            .set_language(&tree_sitter_python::LANGUAGE.into())
            .map_err(|e| DslError::Storage {
                reason: e.to_string(),
            })?;
        let mut lines = BTreeMap::new();
        let mut unparsed = 0;
        for (path, body) in files.filter(|(p, _)| p.ends_with(".py")) {
            let mut counts = BTreeMap::new();
            // A file without the name has no site to miss, even if it is broken.
            if !body.contains(name) {
                lines.insert(path, counts);
                continue;
            }
            let Some(tree) = parser
                .parse(body, None)
                .filter(|tree| !tree.root_node().has_error())
            else {
                unparsed += 1;
                continue;
            };
            let mut cursor = tree.walk();
            'walk: loop {
                if let Some(id) = kind.target(cursor.node())
                    && &body[id.byte_range()] == name
                {
                    *counts.entry(id.start_position().row + 1).or_default() += 1;
                }
                if cursor.goto_first_child() {
                    continue;
                }
                while !cursor.goto_next_sibling() {
                    if !cursor.goto_parent() {
                        break 'walk;
                    }
                }
            }
            lines.insert(path, counts);
        }
        if lines.is_empty() && unparsed == 0 {
            return Err(DslError::invalid(
                "no indexed Python files",
                "index .py files or omit the kind filter",
            ));
        }
        Ok(Self { lines, unparsed })
    }
}
