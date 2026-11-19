//! Reads Rails models (app/models) and extracts ignored_columns per table.
//!
//! Used to check, before a column is removed, that it was added to ignored_columns and deployed.
//! "Deployed" means it is present in the models at the git merge base: that is the code that is running,
//! so the models are taken from the merge base, and the working tree's models are only used to tell
//! whether the change is merely not deployed yet.
//!
//! Table names and inheritance follow ActiveRecord 8.1 (`reset_table_name`, `compute_table_name`,
//! `ignored_columns`, `only_columns` in `model_schema.rb`).

use std::collections::BTreeSet;
use std::sync::LazyLock;

use regex::Regex;
use ruby_prism::Node;

use crate::inflector::{demodulize, pluralize, singularize, underscore};
use crate::ruby::{line_of, source_text, split_arguments, string_list, string_value};

/// One class in a model file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Model {
    /// The path relative to the repository root.
    pub path: String,
    /// The fully qualified class name, such as `Admin::User`.
    pub class_name: String,
    /// The superclass as written (without a leading `::`). `None` if there is none or it isn't a constant.
    pub superclass: Option<String>,
    /// The modules and classes the class is defined in, outermost first (for resolving constants).
    pub namespace: Vec<String>,
    /// The enclosing class, if the class is nested in a class (Rails prefixes its table name).
    pub enclosing_class: Option<String>,
    pub table_name: TableName,
    pub ignored_columns: Setting,
    pub only_columns: Setting,
    pub is_abstract: bool,
    pub line: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TableName {
    /// Inferred from the class name (or the superclass, for STI).
    Inferred,
    /// `self.table_name = "..."`.
    Explicit(String),
    /// Set in a way that can't be read statically.
    Unreadable,
}

/// How a class sets `ignored_columns` or `only_columns`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Setting {
    /// Not set, so the superclass's value applies.
    Inherit,
    /// `self.x = [...]`, which replaces the superclass's value.
    Set(BTreeSet<String>),
    /// `self.x += [...]`, which adds to the superclass's value.
    Add(BTreeSet<String>),
    /// Can't be read statically, e.g. because it is built with variables or methods.
    Unreadable,
}

/// A table name set in a way that can't be read statically.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnreadableTableName;

/// The models of one point in time (the merge base or the working tree).
#[derive(Debug, Default, Clone)]
pub struct Models {
    pub models: Vec<Model>,
    /// Model files that aren't valid Ruby. Their classes can't be known.
    pub unparsable_files: Vec<String>,
}

/// The effective list of ignored columns of a model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ignored {
    Columns {
        ignored: BTreeSet<String>,
        /// `only_columns`: columns not in it are ignored too.
        only: Option<BTreeSet<String>>,
    },
    Unreadable,
}

impl Ignored {
    fn ignores(&self, column: &str) -> Option<bool> {
        match self {
            Self::Columns { ignored, only } => Some(
                ignored.contains(column)
                    || only.as_ref().is_some_and(|only| !only.contains(column)),
            ),
            Self::Unreadable => None,
        }
    }
}

impl Models {
    /// Adds the classes of one model file.
    pub fn add_file(&mut self, path: &str, source: &[u8]) {
        let result = ruby_prism::parse(source);
        if result.errors().next().is_some() {
            self.unparsable_files.push(path.to_string());
            return;
        }
        // Comments are blanked out so that the word ignored_columns in a comment doesn't count
        let mut text = source.to_vec();
        for comment in result.comments() {
            let location = comment.location();
            for byte in &mut text[location.start() as usize..location.end() as usize] {
                *byte = b' ';
            }
        }
        let root = result.node();
        if let Some(program) = root.as_program_node() {
            let mut reader = FileReader {
                path,
                text: &text,
                models: &mut self.models,
            };
            for statement in program.statements().body().iter() {
                reader.collect(&statement, &[], None);
            }
        }
    }

    fn find(&self, name: &str, namespace: &[String]) -> Option<&Model> {
        // `::User` is absolute; otherwise look in the enclosing namespaces from the innermost
        if let Some(absolute) = name.strip_prefix("::") {
            return self.models.iter().find(|m| m.class_name == absolute);
        }
        (0..=namespace.len()).rev().find_map(|depth| {
            let mut candidate = namespace[..depth].to_vec();
            candidate.push(name.to_string());
            let candidate = candidate.join("::");
            self.models.iter().find(|m| m.class_name == candidate)
        })
    }

    fn superclass_of(&self, model: &Model) -> Option<&Model> {
        let superclass = model.superclass.as_deref()?;
        self.find(superclass, &model.namespace)
            .filter(|found| found.class_name != model.class_name)
    }

    /// The table a model uses, following `reset_table_name`. `None` for abstract classes, and for classes
    /// whose table name can't be read (`Err`).
    pub fn table_of(&self, model: &Model) -> Result<Option<String>, UnreadableTableName> {
        self.table_of_depth(model, 0)
    }

    fn table_of_depth(
        &self,
        model: &Model,
        depth: usize,
    ) -> Result<Option<String>, UnreadableTableName> {
        if depth > 32 {
            return Err(UnreadableTableName);
        }
        if model.is_abstract {
            return Ok(None);
        }
        match &model.table_name {
            TableName::Explicit(name) => return Ok(Some(name.clone())),
            TableName::Unreadable => return Err(UnreadableTableName),
            TableName::Inferred => {}
        }
        match self.superclass_of(model) {
            // STI subclasses always use their superclass's table
            Some(parent) if !parent.is_abstract => self.table_of_depth(parent, depth + 1),
            // An abstract superclass with an explicit table_name gives it to its subclasses
            Some(parent) => match &parent.table_name {
                TableName::Explicit(name) => Ok(Some(name.clone())),
                _ => self.compute_table_name(model, depth),
            },
            None => self.compute_table_name(model, depth),
        }
    }

    /// `compute_table_name` for a base class: a class nested in a (non-abstract) model gets that model's
    /// singular table name as a prefix.
    fn compute_table_name(
        &self,
        model: &Model,
        depth: usize,
    ) -> Result<Option<String>, UnreadableTableName> {
        let own = pluralize(&underscore(demodulize(&model.class_name)));
        let enclosing = model
            .enclosing_class
            .as_deref()
            .and_then(|name| self.models.iter().find(|m| m.class_name == name))
            .filter(|parent| !parent.is_abstract && parent.superclass.is_some());
        match enclosing {
            Some(parent) => match self.table_of_depth(parent, depth + 1)? {
                Some(table) => Ok(Some(format!("{}_{own}", singularize(&table)))),
                None => Ok(Some(own)),
            },
            None => Ok(Some(own)),
        }
    }

    /// The effective ignored_columns and only_columns of a model, including what it inherits.
    pub fn ignored_of(&self, model: &Model) -> Ignored {
        let ignored = self.setting_of(model, |m| &m.ignored_columns, 0);
        let only = self.setting_of(model, |m| &m.only_columns, 0);
        match (ignored, only) {
            (Some(ignored), Some(only)) => Ignored::Columns {
                ignored: ignored.unwrap_or_default(),
                only,
            },
            _ => Ignored::Unreadable,
        }
    }

    /// `Some(None)` if never set, `Some(Some(columns))` if set, `None` if unreadable.
    fn setting_of(
        &self,
        model: &Model,
        field: fn(&Model) -> &Setting,
        depth: usize,
    ) -> Option<Option<BTreeSet<String>>> {
        if depth > 32 {
            return None;
        }
        let inherited = || match self.superclass_of(model) {
            Some(parent) => self.setting_of(parent, field, depth + 1),
            None => Some(None),
        };
        match field(model) {
            Setting::Inherit => inherited(),
            Setting::Set(columns) => Some(Some(columns.clone())),
            Setting::Add(columns) => {
                let mut all = inherited()?.unwrap_or_default();
                all.extend(columns.iter().cloned());
                Some(Some(all))
            }
            Setting::Unreadable => None,
        }
    }
}

/// `ignored_columns` or `only_columns` as a whole word, so that `ignored_columns_report` doesn't count.
static SETTING_WORD: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b(ignored_columns|only_columns)\b").expect("valid regex"));
static TABLE_NAME_METHOD: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\bdef\s+self\.table_name\b").expect("valid regex"));

struct FileReader<'a> {
    path: &'a str,
    /// The source with comments blanked out.
    text: &'a [u8],
    models: &'a mut Vec<Model>,
}

impl FileReader<'_> {
    fn collect(&mut self, node: &Node<'_>, namespace: &[String], enclosing_class: Option<&str>) {
        if let Some(module) = node.as_module_node() {
            let mut inner = namespace.to_vec();
            inner.push(constant_name(&module.constant_path()));
            for statement in body_statements(module.body()) {
                self.collect(&statement, &inner, None);
            }
            return;
        }
        let Some(class) = node.as_class_node() else {
            return;
        };
        let written = constant_name(&class.constant_path());
        let class_name = match written.strip_prefix("::") {
            Some(absolute) => absolute.to_string(),
            None => {
                let mut parts = namespace.to_vec();
                parts.push(written);
                parts.join("::")
            }
        };
        let superclass = class.superclass().and_then(|node| {
            (node.as_constant_read_node().is_some() || node.as_constant_path_node().is_some())
                .then(|| constant_name(&node))
        });
        let statements = body_statements(class.body());

        let mut model = Model {
            path: self.path.to_string(),
            class_name: class_name.clone(),
            superclass,
            namespace: namespace.to_vec(),
            enclosing_class: enclosing_class.map(String::from),
            table_name: TableName::Inferred,
            ignored_columns: Setting::Inherit,
            only_columns: Setting::Inherit,
            is_abstract: false,
            line: line_of(node),
        };
        let mut recognized = 0;
        for statement in &statements {
            recognized += read_class_statement(statement, &mut model);
        }

        // Text of the class body outside nested classes and modules
        let mut body = Vec::new();
        if let Some(node) = class.body() {
            let location = node.location();
            let (start, end) = (location.start() as usize, location.end() as usize);
            let nested: Vec<(usize, usize)> = statements
                .iter()
                .filter(|s| s.as_class_node().is_some() || s.as_module_node().is_some())
                .map(|s| (s.location().start() as usize, s.location().end() as usize))
                .collect();
            for (i, byte) in self.text[start..end].iter().enumerate() {
                let offset = start + i;
                let in_nested = nested.iter().any(|(s, e)| (*s..*e).contains(&offset));
                body.push(if in_nested { b' ' } else { *byte });
            }
        }
        let body = String::from_utf8_lossy(&body);
        // A use of ignored_columns / only_columns that isn't one of the forms read above
        if SETTING_WORD.find_iter(&body).count() > recognized {
            model.ignored_columns = Setting::Unreadable;
        }
        if TABLE_NAME_METHOD.is_match(&body) {
            model.table_name = TableName::Unreadable;
        }

        // Only classes with a superclass can be models
        if model.superclass.is_some() || model.is_abstract {
            self.models.push(model);
        }
        let inner: Vec<String> = class_name.split("::").map(String::from).collect();
        for statement in &statements {
            self.collect(statement, &inner, Some(&class_name));
        }
    }
}

/// Reads `self.table_name = ...`, `self.abstract_class = true`, `self.ignored_columns = / += [...]`
/// and `self.only_columns = / += [...]`. Returns how many uses of ignored_columns / only_columns it read.
fn read_class_statement(statement: &Node<'_>, model: &mut Model) -> usize {
    if let Some(call) = statement.as_call_node()
        && call
            .receiver()
            .is_some_and(|receiver| receiver.as_self_node().is_some())
    {
        let (arguments, _) = split_arguments(&call);
        let value = arguments.first();
        match call.name().as_slice() {
            b"table_name=" => {
                model.table_name = match value.and_then(string_literal) {
                    Some(name) => TableName::Explicit(name),
                    None => TableName::Unreadable,
                };
            }
            b"abstract_class=" => {
                model.is_abstract = value.map(source_text).as_deref() == Some("true");
            }
            b"ignored_columns=" | b"only_columns=" => {
                let setting = match value.and_then(columns_of) {
                    Some(columns) => Setting::Set(columns),
                    None => Setting::Unreadable,
                };
                if call.name().as_slice() == b"ignored_columns=" {
                    model.ignored_columns = setting;
                } else {
                    model.only_columns = setting;
                }
                return 1;
            }
            _ => {}
        }
    }
    // self.ignored_columns += [...]
    if let Some(write) = statement.as_call_operator_write_node()
        && write
            .receiver()
            .is_some_and(|receiver| receiver.as_self_node().is_some())
        && write.binary_operator().as_slice() == b"+"
    {
        let field = match write.read_name().as_slice() {
            b"ignored_columns" => &mut model.ignored_columns,
            b"only_columns" => &mut model.only_columns,
            _ => return 0,
        };
        *field = match (
            std::mem::replace(field, Setting::Inherit),
            columns_of(&write.value()),
        ) {
            (Setting::Inherit, Some(added)) => Setting::Add(added),
            (Setting::Set(mut current), Some(added)) => {
                current.extend(added);
                Setting::Set(current)
            }
            (Setting::Add(mut current), Some(added)) => {
                current.extend(added);
                Setting::Add(current)
            }
            _ => Setting::Unreadable,
        };
        return 1;
    }
    0
}

/// `x` for `(x)`, as in `self.ignored_columns=(["a"])`.
fn inside_parentheses<'pr>(node: &Node<'pr>) -> Option<Node<'pr>> {
    let body = node.as_parentheses_node()?.body()?;
    let mut statements = body.as_statements_node()?.body().iter();
    let single = statements.next()?;
    statements.next().is_none().then_some(single)
}

/// A string or symbol, optionally with `.freeze`.
fn string_literal(node: &Node<'_>) -> Option<String> {
    if let Some(inner) = inside_parentheses(node) {
        return string_literal(&inner);
    }
    if let Some(call) = node.as_call_node()
        && call.name().as_slice() == b"freeze"
    {
        return string_literal(&call.receiver()?);
    }
    string_value(node)
}

/// `["a", "b"]`, `%w[a b]`, `%i[a b]`, optionally with `.freeze`.
fn columns_of(node: &Node<'_>) -> Option<BTreeSet<String>> {
    if let Some(inner) = inside_parentheses(node) {
        return columns_of(&inner);
    }
    if let Some(call) = node.as_call_node()
        && call.name().as_slice() == b"freeze"
    {
        return columns_of(&call.receiver()?);
    }
    string_list(node).map(|list| list.into_iter().collect())
}

fn constant_name(node: &Node<'_>) -> String {
    source_text(node).split_whitespace().collect()
}

fn body_statements<'pr>(body: Option<Node<'pr>>) -> Vec<Node<'pr>> {
    body.and_then(|body| body.as_statements_node())
        .map(|statements| statements.body().iter().collect())
        .unwrap_or_default()
}

// ---- deciding whether it is deployed ----

/// Whether ignored_columns is deployed for a column removal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IgnoredStatus {
    /// Not checked (e.g. when comparing files with `--old`).
    NotChecked,
    /// No model at the merge base uses the table.
    NoModel { models_dir: String },
    /// In ignored_columns at the merge base in every model that uses the table. Safe.
    Deployed,
    /// Added to ignored_columns in this change, but not deployed yet.
    AddedInThisChange { model: String },
    /// Not in ignored_columns at the merge base.
    Missing { model: String },
    /// A model's table name or ignored_columns can't be read statically, or a model file isn't valid Ruby.
    Unreadable { model: String },
}

/// Decides whether `table.column` can be removed.
///
/// Every model that uses the table at the merge base (`base`) must already ignore the column, because that is
/// the code that is running. `head` (the working tree) only tells apart "added but not deployed yet".
pub fn ignored_status(
    table: &str,
    column: &str,
    base: &Models,
    head: &Models,
    models_dir: &str,
) -> IgnoredStatus {
    let mut worst: Option<IgnoredStatus> = None;
    let mut consider = |status: IgnoredStatus| {
        if worst.as_ref().is_none_or(|w| rank(&status) > rank(w)) {
            worst = Some(status);
        }
    };

    for path in &base.unparsable_files {
        consider(IgnoredStatus::Unreadable {
            model: format!("{path} (it isn't valid Ruby)"),
        });
    }
    for model in &base.models {
        let label = format!("{} ({}:{})", model.class_name, model.path, model.line);
        match base.table_of(model) {
            Err(UnreadableTableName) => consider(IgnoredStatus::Unreadable {
                model: format!("the table_name of {label}"),
            }),
            Ok(Some(name)) if name == table => {
                let status = match base.ignored_of(model).ignores(column) {
                    Some(true) => IgnoredStatus::Deployed,
                    None => IgnoredStatus::Unreadable {
                        model: format!("the ignored_columns of {label}"),
                    },
                    Some(false) => {
                        let added_on_head = head
                            .models
                            .iter()
                            .find(|m| m.class_name == model.class_name)
                            .is_some_and(|m| head.ignored_of(m).ignores(column) == Some(true));
                        if added_on_head {
                            IgnoredStatus::AddedInThisChange { model: label }
                        } else {
                            IgnoredStatus::Missing { model: label }
                        }
                    }
                };
                consider(status);
            }
            Ok(_) => {}
        }
    }
    worst.unwrap_or(IgnoredStatus::NoModel {
        models_dir: models_dir.to_string(),
    })
}

/// Priority for choosing which model to report when there are several (higher is more severe).
fn rank(status: &IgnoredStatus) -> u8 {
    match status {
        IgnoredStatus::Deployed => 0,
        IgnoredStatus::AddedInThisChange { .. } => 1,
        IgnoredStatus::Unreadable { .. } => 2,
        IgnoredStatus::NotChecked
        | IgnoredStatus::NoModel { .. }
        | IgnoredStatus::Missing { .. } => 3,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn models(files: &[(&str, &str)]) -> Models {
        let mut models = Models::default();
        for (path, source) in files {
            models.add_file(path, source.as_bytes());
        }
        models
    }

    fn tables(source: &str) -> Vec<(String, Option<String>)> {
        let models = models(&[("app/models/x.rb", source)]);
        models
            .models
            .iter()
            .map(|m| (m.class_name.clone(), models.table_of(m).ok().flatten()))
            .collect()
    }

    #[test]
    fn infers_table_names_like_rails() {
        let source = r#"
class ApplicationRecord < ActiveRecord::Base
  self.abstract_class = true
end
class OrderItem < ApplicationRecord; end
class Person < ApplicationRecord; end
class Medium < ApplicationRecord; end
class Admin < Person; end
module Billing
  class Invoice < ApplicationRecord; end
end
class User < ApplicationRecord
  class Profile < ApplicationRecord; end
end
class Legacy < ApplicationRecord
  self.table_name = "old_legacies".freeze
end
class Plain; end
"#;
        let found = tables(source);
        let expected = [
            ("ApplicationRecord", None),
            ("OrderItem", Some("order_items")),
            ("Person", Some("people")),
            ("Medium", Some("media")),
            // STI uses the superclass's table
            ("Admin", Some("people")),
            ("Billing::Invoice", Some("invoices")),
            ("User", Some("users")),
            // Nested in a model: prefixed with its singular table name
            ("User::Profile", Some("user_profiles")),
            ("Legacy", Some("old_legacies")),
        ];
        let expected: Vec<(String, Option<String>)> = expected
            .iter()
            .map(|(c, t)| ((*c).to_string(), t.map(String::from)))
            .collect();
        assert_eq!(found, expected);
    }

    fn ignored(source: &str, class_name: &str) -> Ignored {
        let models = models(&[("app/models/x.rb", source)]);
        let model = models
            .models
            .iter()
            .find(|m| m.class_name == class_name)
            .unwrap();
        models.ignored_of(model)
    }

    fn columns(names: &[&str]) -> Ignored {
        Ignored::Columns {
            ignored: names.iter().map(|s| (*s).to_string()).collect(),
            only: None,
        }
    }

    #[test]
    fn reads_ignored_columns_in_common_forms() {
        assert_eq!(
            ignored(
                "class User < ApplicationRecord\n  self.ignored_columns = [\"nickname\"]\nend\n",
                "User"
            ),
            columns(&["nickname"])
        );
        assert_eq!(
            ignored(
                "class User < ApplicationRecord\n  self.ignored_columns += %w[a b]\n  self.ignored_columns += %i[c]\nend\n",
                "User"
            ),
            columns(&["a", "b", "c"])
        );
        assert_eq!(
            ignored(
                "class User < ApplicationRecord\n  self.ignored_columns = %w[a].freeze\nend\n",
                "User"
            ),
            columns(&["a"])
        );
        assert_eq!(
            ignored(
                "class User < ApplicationRecord\n  self.ignored_columns=([\"a\"])\nend\n",
                "User"
            ),
            columns(&["a"])
        );
        // Not confused by comments, other identifiers, or nested classes
        assert_eq!(
            ignored(
                "class User < ApplicationRecord\n  # ignored_columns is empty\n  def self.ignored_columns_report; end\n  class Note < ApplicationRecord\n    self.ignored_columns = OTHER\n  end\nend\n",
                "User"
            ),
            columns(&[])
        );
    }

    #[test]
    fn inherits_ignored_columns_like_rails() {
        let source = r#"
class User < ApplicationRecord
  self.ignored_columns = ["nickname"]
end
class Admin < User; end
class Guest < User
  self.ignored_columns = ["legacy"]
end
class Member < User
  self.ignored_columns += ["legacy"]
end
"#;
        assert_eq!(ignored(source, "Admin"), columns(&["nickname"]));
        // `=` replaces the superclass's list
        assert_eq!(ignored(source, "Guest"), columns(&["legacy"]));
        assert_eq!(ignored(source, "Member"), columns(&["legacy", "nickname"]));
    }

    #[test]
    fn only_columns_ignores_the_rest() {
        let found = ignored(
            "class User < ApplicationRecord\n  self.only_columns = [\"id\", \"name\"]\nend\n",
            "User",
        );
        assert_eq!(found.ignores("nickname"), Some(true));
        assert_eq!(found.ignores("name"), Some(false));
    }

    #[test]
    fn marks_dynamic_settings_as_unreadable() {
        assert_eq!(
            ignored(
                "class User < ApplicationRecord\n  self.ignored_columns = OLD_COLUMNS\nend\n",
                "User"
            ),
            Ignored::Unreadable
        );
        assert_eq!(
            ignored(
                "class User < ApplicationRecord\n  ignored_columns << \"a\"\nend\n",
                "User"
            ),
            Ignored::Unreadable
        );
        let models = models(&[(
            "app/models/x.rb",
            "class User < ApplicationRecord\n  self.table_name = \"#{PREFIX}users\"\nend\n",
        )]);
        assert_eq!(models.table_of(&models.models[0]), Err(UnreadableTableName));
    }

    fn status(base: &[(&str, &str)], head: &[(&str, &str)]) -> IgnoredStatus {
        ignored_status(
            "users",
            "nickname",
            &models(base),
            &models(head),
            "app/models",
        )
    }

    const USER: &str = "class User < ApplicationRecord\nend\n";
    const USER_IGNORING: &str =
        "class User < ApplicationRecord\n  self.ignored_columns = [\"nickname\"]\nend\n";

    #[test]
    fn judges_whether_ignored_columns_is_deployed() {
        let label = "User (app/models/user.rb:1)".to_string();
        assert_eq!(
            status(
                &[("app/models/user.rb", USER_IGNORING)],
                &[("app/models/user.rb", USER)]
            ),
            IgnoredStatus::Deployed
        );
        assert_eq!(
            status(
                &[("app/models/user.rb", USER)],
                &[("app/models/user.rb", USER_IGNORING)]
            ),
            IgnoredStatus::AddedInThisChange {
                model: label.clone()
            }
        );
        assert_eq!(
            status(&[("app/models/user.rb", USER)], &[]),
            IgnoredStatus::Missing { model: label }
        );
        assert_eq!(
            status(&[], &[("app/models/user.rb", USER_IGNORING)]),
            IgnoredStatus::NoModel {
                models_dir: "app/models".into()
            }
        );
        // A file moved on the branch doesn't matter: the deployed class is what counts
        assert_eq!(
            status(
                &[("app/models/user.rb", USER_IGNORING)],
                &[("app/models/member.rb", USER)]
            ),
            IgnoredStatus::Deployed
        );
    }

    #[test]
    fn checks_every_model_that_uses_the_table_at_the_merge_base() {
        let legacy = "class LegacyUser < ApplicationRecord\n  self.table_name = \"users\"\nend\n";
        // LegacyUser is deleted on the branch, but it is still deployed
        assert_eq!(
            status(
                &[
                    ("app/models/user.rb", USER_IGNORING),
                    ("app/models/legacy_user.rb", legacy)
                ],
                &[("app/models/user.rb", USER_IGNORING)]
            ),
            IgnoredStatus::Missing {
                model: "LegacyUser (app/models/legacy_user.rb:1)".into()
            }
        );
        // An STI subclass that replaces ignored_columns
        let admin = "class Admin < User\n  self.ignored_columns = [\"legacy\"]\nend\n";
        assert!(matches!(
            status(
                &[("app/models/user.rb", USER_IGNORING), ("app/models/admin.rb", admin)],
                &[]
            ),
            IgnoredStatus::Missing { model } if model.starts_with("Admin ")
        ));
        // A model that only exists on the branch isn't running yet
        let new_model = "class AdminUser < ApplicationRecord\n  self.table_name = \"users\"\nend\n";
        assert_eq!(
            status(
                &[("app/models/user.rb", USER_IGNORING)],
                &[
                    ("app/models/user.rb", USER_IGNORING),
                    ("app/models/admin_user.rb", new_model)
                ]
            ),
            IgnoredStatus::Deployed
        );
        // Classes with the same short name in different modules are told apart
        let two = "module A\n  class User < ApplicationRecord\n    self.ignored_columns = [\"nickname\"]\n  end\nend\nmodule B\n  class User < ApplicationRecord\n    self.table_name = \"users\"\n  end\nend\n";
        assert!(matches!(
            status(&[("app/models/x.rb", two)], &[]),
            IgnoredStatus::Missing { model } if model.starts_with("B::User ")
        ));
        // A model file that isn't valid Ruby could use any table
        assert!(matches!(
            status(
                &[
                    ("app/models/user.rb", USER_IGNORING),
                    ("app/models/broken.rb", "class X <\n")
                ],
                &[]
            ),
            IgnoredStatus::Unreadable { .. }
        ));
    }
}
