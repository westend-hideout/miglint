//! Reads Rails models (app/models) and extracts ignored_columns per table.
//!
//! Used to check, before a column is removed, that it was added to ignored_columns and deployed.
//! "Deployed" means it is present in the model at the git merge base.

use std::collections::BTreeSet;

use ruby_prism::Node;

use crate::ruby::{line_of, source_text, split_arguments, string_list};

/// One model class.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Model {
    /// The path relative to the repository root.
    pub path: String,
    /// The class name as written in the source, such as `Admin::User`.
    pub class_name: String,
    /// `self.table_name` if present, otherwise the table name inferred from the class name.
    pub table: String,
    pub ignored: Ignored,
    pub line: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ignored {
    Columns(BTreeSet<String>),
    /// Can't be read statically, e.g. because it is built with variables or methods.
    Unreadable,
}

impl Ignored {
    fn contains(&self, column: &str) -> bool {
        matches!(self, Self::Columns(columns) if columns.contains(column))
    }
}

/// Parses a model file and extracts its classes. Empty if it isn't valid Ruby.
pub fn parse_models(path: &str, source: &str) -> Vec<Model> {
    let result = ruby_prism::parse(source.as_bytes());
    if result.errors().next().is_some() {
        return Vec::new();
    }
    let mut models = Vec::new();
    let root = result.node();
    if let Some(program) = root.as_program_node() {
        for statement in program.statements().body().iter() {
            collect_classes(path, &statement, &mut models);
        }
    }
    models
}

fn collect_classes(path: &str, node: &Node<'_>, models: &mut Vec<Model>) {
    if let Some(module) = node.as_module_node() {
        for statement in body_statements(module.body()) {
            collect_classes(path, &statement, models);
        }
        return;
    }
    let Some(class) = node.as_class_node() else {
        return;
    };

    let statements = body_statements(class.body());
    let body_text = class
        .body()
        .map(|body| source_text(&body))
        .unwrap_or_default();
    let mut model = Model {
        path: path.to_string(),
        class_name: source_text(&class.constant_path()),
        table: table_name_for(&String::from_utf8_lossy(class.name().as_slice())),
        ignored: Ignored::Columns(BTreeSet::new()),
        line: line_of(node),
    };
    let mut is_abstract = false;
    let mut recognized = 0;

    for statement in &statements {
        if let Some(call) = statement.as_call_node()
            && call
                .receiver()
                .is_some_and(|receiver| receiver.as_self_node().is_some())
        {
            let (arguments, _) = split_arguments(&call);
            match call.name().as_slice() {
                b"table_name=" => {
                    if let Some(name) = arguments
                        .first()
                        .and_then(|a| string_list(a))
                        .and_then(|l| l.into_iter().next())
                    {
                        model.table = name;
                    }
                }
                b"abstract_class=" => {
                    is_abstract = arguments.first().map(source_text).as_deref() == Some("true");
                }
                b"ignored_columns=" => {
                    recognized += 1;
                    model.ignored = match arguments.first().and_then(columns_of) {
                        Some(columns) => Ignored::Columns(columns),
                        None => Ignored::Unreadable,
                    };
                }
                _ => {}
            }
        }
        // self.ignored_columns += [...]
        if let Some(write) = statement.as_call_operator_write_node()
            && write.read_name().as_slice() == b"ignored_columns"
            && write.binary_operator().as_slice() == b"+"
            && write
                .receiver()
                .is_some_and(|receiver| receiver.as_self_node().is_some())
        {
            recognized += 1;
            model.ignored = match (&model.ignored, columns_of(&write.value())) {
                (Ignored::Columns(current), Some(added)) => {
                    Ignored::Columns(current.union(&added).cloned().collect())
                }
                _ => Ignored::Unreadable,
            };
        }
    }

    // If ignored_columns appears more often than the forms we could read, some unreadable form is mixed in
    if body_text.matches("ignored_columns").count() > recognized {
        model.ignored = Ignored::Unreadable;
    }

    if !is_abstract {
        models.push(model);
    }
    for statement in &statements {
        collect_classes(path, statement, models);
    }
}

/// `["a", "b"]`, `%w[a b]`, `%i[a b]`, optionally with `.freeze`.
fn columns_of(node: &Node<'_>) -> Option<BTreeSet<String>> {
    if let Some(call) = node.as_call_node()
        && call.name().as_slice() == b"freeze"
    {
        return columns_of(&call.receiver()?);
    }
    string_list(node).map(|list| list.into_iter().collect())
}

fn body_statements<'pr>(body: Option<Node<'pr>>) -> Vec<Node<'pr>> {
    body.and_then(|body| body.as_statements_node())
        .map(|statements| statements.body().iter().collect())
        .unwrap_or_default()
}

// ---- infer table names from class names ----

/// `OrderItem` -> `order_items`. Mimics only the commonly used parts of Rails' default rules.
/// If the guess is wrong, adding `self.table_name` to the model makes it reliable.
pub fn table_name_for(class_name: &str) -> String {
    let underscored = underscore(class_name);
    match underscored.rsplit_once('_') {
        Some((prefix, last)) => format!("{prefix}_{}", pluralize(last)),
        None => pluralize(&underscored),
    }
}

fn underscore(name: &str) -> String {
    let chars: Vec<char> = name.chars().collect();
    let mut out = String::new();
    for (i, &c) in chars.iter().enumerate() {
        if c.is_ascii_uppercase() && i > 0 {
            let previous = chars[i - 1];
            let next_is_lower = chars.get(i + 1).is_some_and(char::is_ascii_lowercase);
            if previous.is_ascii_lowercase()
                || previous.is_ascii_digit()
                || (previous.is_ascii_uppercase() && next_is_lower)
            {
                out.push('_');
            }
        }
        out.push(c.to_ascii_lowercase());
    }
    out
}

pub(crate) fn pluralize(word: &str) -> String {
    const UNCOUNTABLE: [&str; 10] = [
        "equipment",
        "information",
        "rice",
        "money",
        "species",
        "series",
        "fish",
        "sheep",
        "jeans",
        "police",
    ];
    const IRREGULAR: [(&str, &str); 6] = [
        ("person", "people"),
        ("man", "men"),
        ("child", "children"),
        ("sex", "sexes"),
        ("move", "moves"),
        ("zombie", "zombies"),
    ];

    if UNCOUNTABLE.contains(&word) {
        return word.to_string();
    }
    if let Some((_, plural)) = IRREGULAR.iter().find(|(singular, _)| *singular == word) {
        return (*plural).to_string();
    }
    let stem = |n: usize| &word[..word.len() - n];
    let ends = |suffix: &str| word.ends_with(suffix);

    if ["matrix", "vertex", "index"].iter().any(|s| ends(s)) {
        return format!("{}ices", stem(2));
    }
    if ends("quiz") {
        return format!("{word}zes");
    }
    if ends("sis") {
        return format!("{}ses", stem(3));
    }
    if ends("octopus") || ends("virus") {
        return format!("{}i", stem(2));
    }
    if ends("alias")
        || ends("status")
        || ends("bus")
        || ends("x")
        || ends("ch")
        || ends("ss")
        || ends("sh")
    {
        return format!("{word}es");
    }
    if ends("y") && !word.ends_with(['a', 'e', 'i', 'o', 'u']) && !ends("quy") {
        let before_y = word.chars().rev().nth(1);
        if before_y.is_some_and(|c| !"aeiou".contains(c)) {
            return format!("{}ies", stem(1));
        }
    }
    if ends("fe") && !ends("ffe") {
        return format!("{}ves", stem(2));
    }
    if ends("lf") || ends("rf") {
        return format!("{}ves", stem(1));
    }
    if ends("s") {
        return word.to_string();
    }
    format!("{word}s")
}

// ---- deciding whether it is deployed ----

/// Whether ignored_columns is deployed for a column removal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IgnoredStatus {
    /// Not checked (e.g. when comparing files with `--old`).
    NotChecked,
    /// No model uses the table.
    NoModel,
    /// In ignored_columns at the merge base in every model that uses the table. Safe.
    Deployed,
    /// Added to ignored_columns in this change, but not deployed yet.
    AddedInThisChange { model: String },
    /// Not in ignored_columns.
    Missing { model: String },
    /// ignored_columns can't be read statically.
    Unreadable { model: String },
}

/// Decides whether `table.column` can be removed.
///
/// `new_models` are the working tree's models. `base_models_of` takes a path and returns that file's models at the merge base.
pub fn ignored_status(
    table: &str,
    column: &str,
    new_models: &[Model],
    base_models_of: impl Fn(&str) -> Vec<Model>,
) -> IgnoredStatus {
    let matching: Vec<_> = new_models
        .iter()
        .filter(|model| model.table == table)
        .collect();
    if matching.is_empty() {
        return IgnoredStatus::NoModel;
    }

    let mut worst = IgnoredStatus::Deployed;
    for model in matching {
        let base = base_models_of(&model.path);
        let base_model = base
            .iter()
            .find(|m| m.class_name == model.class_name && m.table == table);
        let label = format!("{} ({}:{})", model.class_name, model.path, model.line);

        let status = match base_model.map(|m| &m.ignored) {
            Some(ignored) if ignored.contains(column) => IgnoredStatus::Deployed,
            Some(Ignored::Unreadable) => IgnoredStatus::Unreadable { model: label },
            _ => match &model.ignored {
                Ignored::Unreadable => IgnoredStatus::Unreadable { model: label },
                ignored if ignored.contains(column) => {
                    IgnoredStatus::AddedInThisChange { model: label }
                }
                _ => IgnoredStatus::Missing { model: label },
            },
        };
        if rank(&status) > rank(&worst) {
            worst = status;
        }
    }
    worst
}

/// Priority for choosing which model to report when there are several (higher is more severe).
fn rank(status: &IgnoredStatus) -> u8 {
    match status {
        IgnoredStatus::Deployed => 0,
        IgnoredStatus::AddedInThisChange { .. } => 1,
        IgnoredStatus::Unreadable { .. } => 2,
        IgnoredStatus::NotChecked | IgnoredStatus::NoModel | IgnoredStatus::Missing { .. } => 3,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn infers_table_names_like_rails() {
        let cases = [
            ("User", "users"),
            ("OrderItem", "order_items"),
            ("Person", "people"),
            ("SalesPerson", "sales_people"),
            ("Category", "categories"),
            ("Day", "days"),
            ("Address", "addresses"),
            ("Status", "statuses"),
            ("Box", "boxes"),
            ("Branch", "branches"),
            ("Analysis", "analyses"),
            ("Knife", "knives"),
            ("Shelf", "shelves"),
            ("Equipment", "equipment"),
            ("HTMLPage", "html_pages"),
            ("Oauth2Token", "oauth2_tokens"),
        ];
        for (class_name, table) in cases {
            assert_eq!(table_name_for(class_name), table, "{class_name}");
        }
    }

    fn ignored_of(source: &str) -> Vec<(String, String, Ignored)> {
        parse_models("app/models/x.rb", source)
            .into_iter()
            .map(|m| (m.class_name, m.table, m.ignored))
            .collect()
    }

    fn columns(names: &[&str]) -> Ignored {
        Ignored::Columns(names.iter().map(|s| (*s).to_string()).collect())
    }

    #[test]
    fn reads_ignored_columns_in_common_forms() {
        assert_eq!(
            ignored_of(
                "class User < ApplicationRecord\n  self.ignored_columns = [\"nickname\"]\nend\n"
            ),
            [("User".into(), "users".into(), columns(&["nickname"]))]
        );
        assert_eq!(
            ignored_of(
                "class User < ApplicationRecord\n  self.ignored_columns += %w[a b]\n  self.ignored_columns += %i[c]\nend\n"
            ),
            [("User".into(), "users".into(), columns(&["a", "b", "c"]))]
        );
        assert_eq!(
            ignored_of(
                "class User < ApplicationRecord\n  self.ignored_columns = %w[a].freeze\nend\n"
            ),
            [("User".into(), "users".into(), columns(&["a"]))]
        );
    }

    #[test]
    fn marks_dynamic_ignored_columns_as_unreadable() {
        assert_eq!(
            ignored_of(
                "class User < ApplicationRecord\n  self.ignored_columns = OLD_COLUMNS\nend\n"
            ),
            [("User".into(), "users".into(), Ignored::Unreadable)]
        );
        assert_eq!(
            ignored_of("class User < ApplicationRecord\n  ignored_columns << \"a\"\nend\n"),
            [("User".into(), "users".into(), Ignored::Unreadable)]
        );
    }

    #[test]
    fn uses_table_name_and_skips_abstract_classes() {
        let source = r#"
class ApplicationRecord < ActiveRecord::Base
  self.abstract_class = true
end

module Admin
  class Account < ApplicationRecord
    self.table_name = "admin_users"
  end
end
"#;
        assert_eq!(
            ignored_of(source),
            [("Account".into(), "admin_users".into(), columns(&[]))]
        );
    }

    fn model(table: &str, ignored: &[&str]) -> Model {
        Model {
            path: "app/models/user.rb".into(),
            class_name: "User".into(),
            table: table.into(),
            ignored: columns(ignored),
            line: 1,
        }
    }

    #[test]
    fn judges_whether_ignored_columns_is_deployed() {
        let label = "User (app/models/user.rb:1)".to_string();
        let status = |base: Vec<Model>, new: Vec<Model>| {
            ignored_status("users", "nickname", &new, |_| base.clone())
        };

        assert_eq!(
            status(
                vec![model("users", &["nickname"])],
                vec![model("users", &[])]
            ),
            IgnoredStatus::Deployed
        );
        assert_eq!(
            status(
                vec![model("users", &[])],
                vec![model("users", &["nickname"])]
            ),
            IgnoredStatus::AddedInThisChange {
                model: label.clone()
            }
        );
        assert_eq!(
            status(vec![], vec![model("users", &[])]),
            IgnoredStatus::Missing { model: label }
        );
        assert_eq!(
            status(vec![], vec![model("posts", &[])]),
            IgnoredStatus::NoModel
        );
    }
}
