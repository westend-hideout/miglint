//! Prism の構文木を扱う小さな道具。スキーマのファイルとモデルの両方で使う。

use std::collections::BTreeMap;

use ruby_prism::{CallNode, Node};

pub(crate) fn method_name(call: &CallNode<'_>) -> String {
    String::from_utf8_lossy(call.name().as_slice()).into_owned()
}

/// 呼び出しの引数を、位置引数とキーワード引数に分ける。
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
                if let Some(assoc) = element.as_assoc_node()
                    && let Some(key) = string_value(&assoc.key())
                {
                    keywords.insert(key, assoc.value());
                }
            }
        } else {
            positional.push(argument);
        }
    }
    (positional, keywords)
}

/// `{ to_table: "x", on_delete: :cascade }` のようなハッシュの中身。ハッシュでなければ `None`。
pub(crate) fn hash_entries<'pr>(node: &Node<'pr>) -> Option<BTreeMap<String, Node<'pr>>> {
    let hash = node.as_hash_node()?;
    let mut entries = BTreeMap::new();
    for element in hash.elements().iter() {
        let assoc = element.as_assoc_node()?;
        entries.insert(string_value(&assoc.key())?, assoc.value());
    }
    Some(entries)
}

/// `-> { "CURRENT_TIMESTAMP" }` のように、文字列 1 つだけを返すラムダの、その文字列。
pub(crate) fn lambda_string(node: &Node<'_>) -> Option<String> {
    let body = node.as_lambda_node()?.body()?;
    let statements: Vec<_> = body.as_statements_node()?.body().iter().collect();
    match statements.as_slice() {
        [statement] => string_value(statement),
        _ => None,
    }
}

/// `do ... end` の中の文。ブロックがなければ `None`、中身が空なら空の `Vec`。
pub(crate) fn block_statements<'pr>(call: &CallNode<'pr>) -> Option<Vec<Node<'pr>>> {
    let block = call.block()?.as_block_node()?;
    let Some(body) = block.body() else {
        return Some(Vec::new());
    };
    Some(body.as_statements_node()?.body().iter().collect())
}

/// `"users"` や `:users` の中身。
pub(crate) fn string_value(node: &Node<'_>) -> Option<String> {
    if let Some(string) = node.as_string_node() {
        return Some(String::from_utf8_lossy(string.unescaped()).into_owned());
    }
    if let Some(symbol) = node.as_symbol_node() {
        return Some(String::from_utf8_lossy(symbol.unescaped()).into_owned());
    }
    None
}

/// `["a", "b"]` か `"a"` を、文字列の並びにする。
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
