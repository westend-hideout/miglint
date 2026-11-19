//! Small helpers for Prism syntax trees, used for both schema files and models.

use std::collections::BTreeMap;

use ruby_prism::{CallNode, Node};

pub(crate) fn method_name(call: &CallNode<'_>) -> String {
    String::from_utf8_lossy(call.name().as_slice()).into_owned()
}

/// The key under which `split_arguments` records a `**splat` or a keyword whose key isn't a literal.
pub(crate) const UNREADABLE_KEYWORD: &str = "**";

/// Splits a call's arguments into positional and keyword arguments.
/// A `**splat` or a non-literal key is recorded under `UNREADABLE_KEYWORD`.
pub(crate) fn split_arguments<'pr>(
    call: &CallNode<'pr>,
) -> (Vec<Node<'pr>>, BTreeMap<String, Node<'pr>>) {
    let mut positional = Vec::new();
    let mut keywords = BTreeMap::new();
    let Some(arguments) = call.arguments() else {
        return (positional, keywords);
    };
    for argument in arguments.arguments().iter() {
        if let Some(hash) = argument.as_keyword_hash_node() {
            for element in hash.elements().iter() {
                match element.as_assoc_node() {
                    Some(assoc) => match string_value(&assoc.key()) {
                        Some(key) => {
                            keywords.insert(key, assoc.value());
                        }
                        None => {
                            keywords.insert(UNREADABLE_KEYWORD.to_string(), assoc.value());
                        }
                    },
                    // `**options`: its keys can't be known
                    None => {
                        keywords.insert(UNREADABLE_KEYWORD.to_string(), element);
                    }
                }
            }
        } else {
            positional.push(argument);
        }
    }
    (positional, keywords)
}

/// The entries of a hash like `{ to_table: "x", on_delete: :cascade }`. `None` if it isn't a hash.
pub(crate) fn hash_entries<'pr>(node: &Node<'pr>) -> Option<BTreeMap<String, Node<'pr>>> {
    let hash = node.as_hash_node()?;
    let mut entries = BTreeMap::new();
    for element in hash.elements().iter() {
        let assoc = element.as_assoc_node()?;
        entries.insert(string_value(&assoc.key())?, assoc.value());
    }
    Some(entries)
}

/// The string returned by a lambda whose body is a single string, like `-> { "CURRENT_TIMESTAMP" }`.
pub(crate) fn lambda_string(node: &Node<'_>) -> Option<String> {
    let body = node.as_lambda_node()?.body()?;
    let statements: Vec<_> = body.as_statements_node()?.body().iter().collect();
    match statements.as_slice() {
        [statement] => string_value(statement),
        _ => None,
    }
}

/// The statements inside `do ... end`. `None` if there is no block, an empty `Vec` if the block is empty.
pub(crate) fn block_statements<'pr>(call: &CallNode<'pr>) -> Option<Vec<Node<'pr>>> {
    let block = call.block()?.as_block_node()?;
    let Some(body) = block.body() else {
        return Some(Vec::new());
    };
    Some(body.as_statements_node()?.body().iter().collect())
}

/// The value of `"users"` or `:users`.
pub(crate) fn string_value(node: &Node<'_>) -> Option<String> {
    if let Some(string) = node.as_string_node() {
        return Some(String::from_utf8_lossy(string.unescaped()).into_owned());
    }
    if let Some(symbol) = node.as_symbol_node() {
        return Some(String::from_utf8_lossy(symbol.unescaped()).into_owned());
    }
    None
}

/// Turns `["a", "b"]` or `"a"` into a list of strings.
pub(crate) fn string_list(node: &Node<'_>) -> Option<Vec<String>> {
    if let Some(array) = node.as_array_node() {
        return array
            .elements()
            .iter()
            .map(|element| string_value(&element))
            .collect();
    }
    string_value(node).map(|value| vec![value])
}

pub(crate) fn source_text(node: &Node<'_>) -> String {
    String::from_utf8_lossy(node.location().as_slice()).into_owned()
}

pub(crate) fn line_of(node: &Node<'_>) -> usize {
    usize::try_from(node.location().start_line()).unwrap_or(0)
}
