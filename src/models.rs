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

use ruby_prism::{
    CallAndWriteNode, CallNode, CallOperatorWriteNode, CallOrWriteNode, ClassNode,
    ConstantPathWriteNode, ConstantWriteNode, DefNode, ModuleNode, Node, StringNode, SymbolNode,
    Visit,
};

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
    pub table_name: TableName,
    /// How the class body changes `ignored_columns`, in order (including concerns it includes).
    pub ignored_columns: Vec<Step>,
    pub only_columns: Vec<Step>,
    /// `self.pluralize_table_names = ...`, a class attribute that subclasses inherit.
    pub pluralize_table_names: Flag,
    pub is_abstract: bool,
    pub line: usize,
}

/// One change to `ignored_columns` or `only_columns` in a class body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// Set in the class body itself.
    Own(Setting),
    /// `include SoftDeletable`: runs the `included do ... end` block of that concern, if it is in app/models.
    Include {
        name: String,
        /// The lexical scopes the `include` is written in, outermost first (for resolving the constant).
        scope: Vec<String>,
    },
}

/// A boolean class attribute.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Flag {
    /// Not set, so the superclass's value applies.
    Inherit,
    Value(bool),
    /// Set in a way that can't be read statically.
    Unreadable,
}

/// A module with an `included do ... end` block (an `ActiveSupport::Concern`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Concern {
    /// The fully qualified module name.
    pub name: String,
    /// The concerns it includes (included into the class first), then its `included` block.
    pub ignored_columns: Vec<Step>,
    pub only_columns: Vec<Step>,
}

/// Which of the two settings to read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Field {
    IgnoredColumns,
    OnlyColumns,
}

impl Field {
    fn of_model(self, model: &Model) -> &[Step] {
        match self {
            Self::IgnoredColumns => &model.ignored_columns,
            Self::OnlyColumns => &model.only_columns,
        }
    }

    fn of_concern(self, concern: &Concern) -> &[Step] {
        match self {
            Self::IgnoredColumns => &concern.ignored_columns,
            Self::OnlyColumns => &concern.only_columns,
        }
    }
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
    pub concerns: Vec<Concern>,
    /// Model files that can't be read, with the reason (such as not being valid Ruby).
    /// Their classes can't be known.
    pub unreadable_files: Vec<(String, String)>,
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
    /// Adds the classes of one model file. A class defined again (in this or an earlier file) is merged
    /// into the earlier definition, as Ruby reopens the class.
    pub fn add_file(&mut self, path: &str, source: &[u8]) {
        let result = ruby_prism::parse(source);
        if result.errors().next().is_some() {
            self.add_unreadable(path, "it isn't valid Ruby");
            return;
        }
        let root = result.node();
        let mut found = Vec::new();
        let mut concerns = Vec::new();
        if let Some(program) = root.as_program_node() {
            let mut reader = FileReader {
                path,
                models: &mut found,
                concerns: &mut concerns,
            };
            for statement in program.statements().body().iter() {
                reader.collect(&statement, &[]);
            }
        }
        // Ruby raises an error for a second `included` block, so the first one is kept
        for concern in concerns {
            if !self.concerns.iter().any(|c| c.name == concern.name) {
                self.concerns.push(concern);
            }
        }
        for model in found {
            match self
                .models
                .iter_mut()
                .find(|m| m.class_name == model.class_name)
            {
                Some(existing) => reopen(existing, model),
                None => self.models.push(model),
            }
        }
    }

    /// A model file that can't be read, such as a symbolic link to a missing file.
    pub fn add_unreadable(&mut self, path: &str, reason: &str) {
        self.unreadable_files
            .push((path.to_string(), reason.to_string()));
    }

    fn by_name(&self, class_name: &str) -> Option<&Model> {
        self.models.iter().find(|m| m.class_name == class_name)
    }

    /// Resolves a constant as Ruby would from inside `namespace`: from the innermost scope outward.
    /// `exclude` is the class being defined, which doesn't exist yet when its superclass is evaluated.
    fn find(&self, name: &str, namespace: &[String], exclude: &str) -> Option<&Model> {
        resolve_constant(name, namespace, |candidate| {
            if candidate == exclude {
                None
            } else {
                self.by_name(candidate)
            }
        })
    }

    fn find_concern(&self, name: &str, scope: &[String]) -> Option<&Concern> {
        resolve_constant(name, scope, |candidate| {
            self.concerns.iter().find(|c| c.name == candidate)
        })
    }

    fn superclass_of(&self, model: &Model) -> Option<&Model> {
        let superclass = model.superclass.as_deref()?;
        self.find(superclass, &model.namespace, &model.class_name)
    }

    /// Whether the class descends from ActiveRecord::Base (directly, through ApplicationRecord,
    /// or through classes in app/models). Other classes in app/models aren't models.
    pub fn is_record(&self, model: &Model) -> bool {
        let mut current = model;
        for _ in 0..32 {
            if current.is_abstract {
                return true;
            }
            match self.superclass_of(current) {
                Some(parent) => current = parent,
                None => {
                    return matches!(
                        current
                            .superclass
                            .as_deref()
                            .map(|s| s.trim_start_matches("::")),
                        Some("ActiveRecord::Base" | "ApplicationRecord")
                    );
                }
            }
        }
        false
    }

    /// The table a model uses, following ActiveRecord's `reset_table_name`. `None` for an abstract class
    /// without a table name. `Err` if a table name on the way can't be read statically.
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
        match &model.table_name {
            TableName::Explicit(name) => return Ok(Some(name.clone())),
            TableName::Unreadable => return Err(UnreadableTableName),
            TableName::Inferred => {}
        }
        let parent = self.superclass_of(model);
        if model.is_abstract {
            // An abstract class has its superclass's table name (none for ActiveRecord::Base)
            return match parent {
                Some(parent) => self.table_of_depth(parent, depth + 1),
                None => Ok(None),
            };
        }
        match parent {
            // Below an abstract class: its table name if it has one, otherwise computed
            Some(parent) if parent.is_abstract => match self.table_of_depth(parent, depth + 1)? {
                Some(name) => Ok(Some(name)),
                None => self.compute_table_name(model, depth),
            },
            // STI subclasses always use their superclass's table
            Some(parent) => self.table_of_depth(parent, depth + 1),
            None => self.compute_table_name(model, depth),
        }
    }

    /// `compute_table_name` for a base class. A class whose module parent (from its name, as
    /// `module_parent` in Rails) is a non-abstract model gets that model's table name as a prefix,
    /// singularized if that model pluralizes table names.
    fn compute_table_name(
        &self,
        model: &Model,
        depth: usize,
    ) -> Result<Option<String>, UnreadableTableName> {
        let mut own = underscore(demodulize(&model.class_name));
        if self.pluralizes(model, 0)? {
            own = pluralize(&own);
        }
        let parent = model
            .class_name
            .rsplit_once("::")
            .and_then(|(parent, _)| self.by_name(parent))
            .filter(|parent| !parent.is_abstract && self.is_record(parent));
        match parent {
            Some(parent) => match self.table_of_depth(parent, depth + 1)? {
                Some(table) if self.pluralizes(parent, 0)? => {
                    Ok(Some(format!("{}_{own}", singularize(&table))))
                }
                Some(table) => Ok(Some(format!("{table}_{own}"))),
                None => Ok(Some(own)),
            },
            None => Ok(Some(own)),
        }
    }

    /// `pluralize_table_names`, inherited from the superclass (true for ActiveRecord::Base).
    fn pluralizes(&self, model: &Model, depth: usize) -> Result<bool, UnreadableTableName> {
        if depth > 32 {
            return Err(UnreadableTableName);
        }
        match model.pluralize_table_names {
            Flag::Value(value) => Ok(value),
            Flag::Unreadable => Err(UnreadableTableName),
            Flag::Inherit => match self.superclass_of(model) {
                Some(parent) => self.pluralizes(parent, depth + 1),
                None => Ok(true),
            },
        }
    }

    /// The effective ignored_columns and only_columns of a model, including what it inherits.
    pub fn ignored_of(&self, model: &Model) -> Ignored {
        let ignored = self.setting_of(model, Field::IgnoredColumns, 0);
        let only = self.setting_of(model, Field::OnlyColumns, 0);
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
        field: Field,
        depth: usize,
    ) -> Option<Option<BTreeSet<String>>> {
        if depth > 32 {
            return None;
        }
        let inherited = || match self.superclass_of(model) {
            Some(parent) => self.setting_of(parent, field, depth + 1),
            None => Some(None),
        };
        let mut included = self.ancestor_concerns(model);
        match self.apply_steps(field.of_model(model), field, &mut included, 0) {
            Setting::Inherit => inherited(),
            Setting::Set(columns) => Some(Some(columns)),
            Setting::Add(columns) => {
                let mut all = inherited()?.unwrap_or_default();
                all.extend(columns);
                Some(Some(all))
            }
            Setting::Unreadable => None,
        }
    }

    /// The setting after the steps of a class body, with included concerns expanded.
    /// A module that isn't a concern in app/models (e.g. from a gem) changes nothing, and neither does
    /// a concern in `included` (already included by this class or a superclass), as Ruby skips it.
    fn apply_steps(
        &self,
        steps: &[Step],
        field: Field,
        included: &mut BTreeSet<String>,
        depth: usize,
    ) -> Setting {
        let mut current = Setting::Inherit;
        for step in steps {
            let next = match step {
                Step::Own(setting) => setting.clone(),
                Step::Include { name, scope } => match self.find_concern(name, scope) {
                    Some(_) if depth > 16 => Setting::Unreadable,
                    Some(concern) if included.insert(concern.name.clone()) => {
                        self.apply_steps(field.of_concern(concern), field, included, depth + 1)
                    }
                    Some(_) | None => Setting::Inherit,
                },
            };
            current = combine(current, next);
        }
        current
    }

    /// The concerns that the superclasses include, directly or through other concerns.
    fn ancestor_concerns(&self, model: &Model) -> BTreeSet<String> {
        let mut names = BTreeSet::new();
        let mut current = self.superclass_of(model);
        for _ in 0..32 {
            let Some(parent) = current else {
                break;
            };
            self.collect_concerns(&parent.ignored_columns, &mut names, 0);
            self.collect_concerns(&parent.only_columns, &mut names, 0);
            current = self.superclass_of(parent);
        }
        names
    }

    fn collect_concerns(&self, steps: &[Step], names: &mut BTreeSet<String>, depth: usize) {
        for step in steps {
            if let Step::Include { name, scope } = step
                && let Some(concern) = self.find_concern(name, scope)
                && depth <= 16
                && names.insert(concern.name.clone())
            {
                self.collect_concerns(&concern.ignored_columns, names, depth + 1);
                self.collect_concerns(&concern.only_columns, names, depth + 1);
            }
        }
    }
}

/// Resolves a constant as Ruby would from inside `scope`: from the innermost scope outward.
fn resolve_constant<'a, T>(
    name: &str,
    scope: &[String],
    lookup: impl Fn(&str) -> Option<&'a T>,
) -> Option<&'a T> {
    if let Some(absolute) = name.strip_prefix("::") {
        return lookup(absolute);
    }
    (0..=scope.len()).rev().find_map(|depth| {
        let mut candidate = scope[..depth].to_vec();
        candidate.push(name.to_string());
        lookup(&candidate.join("::"))
    })
}

/// Merges a reopened class into its earlier definition, applying the later settings on top.
fn reopen(existing: &mut Model, later: Model) {
    if existing.superclass.is_none() {
        existing.superclass = later.superclass;
    }
    if later.table_name != TableName::Inferred {
        existing.table_name = later.table_name;
    }
    if later.pluralize_table_names != Flag::Inherit {
        existing.pluralize_table_names = later.pluralize_table_names;
    }
    existing.is_abstract |= later.is_abstract;
    existing.ignored_columns.extend(later.ignored_columns);
    existing.only_columns.extend(later.only_columns);
}

/// The setting after `earlier` and then `later` are applied.
fn combine(earlier: Setting, later: Setting) -> Setting {
    match (earlier, later) {
        (earlier, Setting::Inherit) => earlier,
        (_, Setting::Set(columns)) => Setting::Set(columns),
        (Setting::Unreadable, _) | (_, Setting::Unreadable) => Setting::Unreadable,
        (Setting::Inherit, Setting::Add(added)) => Setting::Add(added),
        (Setting::Set(mut current), Setting::Add(added)) => {
            current.extend(added);
            Setting::Set(current)
        }
        (Setting::Add(mut current), Setting::Add(added)) => {
            current.extend(added);
            Setting::Add(current)
        }
    }
}

struct FileReader<'a> {
    path: &'a str,
    models: &'a mut Vec<Model>,
    concerns: &'a mut Vec<Concern>,
}

impl FileReader<'_> {
    fn collect(&mut self, node: &Node<'_>, namespace: &[String]) {
        if let Some(module) = node.as_module_node() {
            let mut inner = namespace.to_vec();
            inner.extend(
                constant_name(&module.constant_path())
                    .trim_start_matches("::")
                    .split("::")
                    .map(String::from),
            );
            let statements = body_statements(module.body().as_ref());
            if let Some(concern) = read_concern(&statements, &inner) {
                self.concerns.push(concern);
            }
            for statement in &statements {
                self.collect(statement, &inner);
            }
            return;
        }
        if let Some(class) = node.as_class_node() {
            let class_name = qualified_name(constant_name(&class.constant_path()), namespace);
            let superclass = class.superclass().as_ref().and_then(constant_reference);
            let body = class.body();
            self.read_class(
                class_name.clone(),
                superclass,
                body.as_ref(),
                namespace,
                node,
            );
            let inner: Vec<String> = class_name.split("::").map(String::from).collect();
            for statement in body_statements(body.as_ref()) {
                self.collect(&statement, &inner);
            }
            return;
        }
        // `Account = Class.new(ApplicationRecord) { ... }`, which Rails names after the constant
        let written = if let Some(write) = node.as_constant_write_node() {
            Some((
                String::from_utf8_lossy(write.name().as_slice()).into_owned(),
                write.value(),
            ))
        } else {
            node.as_constant_path_write_node()
                .map(|write| (constant_name(&write.target().as_node()), write.value()))
        };
        if let Some((written, value)) = written
            && let Some((superclass, body)) = class_new(&value)
        {
            let class_name = qualified_name(written, namespace);
            self.read_class(class_name, superclass, body.as_ref(), namespace, node);
            // Constants and classes in the block belong to the enclosing scope, not to the new class
            for statement in body_statements(body.as_ref()) {
                self.collect(&statement, namespace);
            }
        }
    }

    fn read_class(
        &mut self,
        class_name: String,
        superclass: Option<String>,
        body: Option<&Node<'_>>,
        namespace: &[String],
        node: &Node<'_>,
    ) {
        let scope: Vec<String> = class_name.split("::").map(String::from).collect();
        let mut model = Model {
            path: self.path.to_string(),
            class_name,
            superclass,
            namespace: namespace.to_vec(),
            table_name: TableName::Inferred,
            ignored_columns: Vec::new(),
            only_columns: Vec::new(),
            pluralize_table_names: Flag::Inherit,
            is_abstract: false,
            line: line_of(node),
        };
        let mut recognized = Uses::default();
        for statement in body_statements(body) {
            read_class_statement(&statement, &mut model, &mut recognized, &scope);
        }
        // A use that isn't one of the forms read above (inside a condition or a method, or built dynamically)
        let uses = Uses::of(body);
        if uses.settings > recognized.settings {
            model.ignored_columns = vec![Step::Own(Setting::Unreadable)];
        }
        if uses.table_names > recognized.table_names || uses.table_name_method {
            model.table_name = TableName::Unreadable;
        }
        if uses.pluralize > recognized.pluralize {
            model.pluralize_table_names = Flag::Unreadable;
        }
        // A class without a superclass may be a reopened model, so it is kept to be merged
        self.models.push(model);
    }
}

/// The class name for a constant written inside `namespace`.
fn qualified_name(written: String, namespace: &[String]) -> String {
    match written.strip_prefix("::") {
        Some(absolute) => absolute.to_string(),
        None => {
            let mut parts = namespace.to_vec();
            parts.push(written);
            parts.join("::")
        }
    }
}

/// A constant as written (`Foo`, `Admin::Foo`, `::Foo`), or `None` for anything else.
fn constant_reference(node: &Node<'_>) -> Option<String> {
    (node.as_constant_read_node().is_some() || node.as_constant_path_node().is_some())
        .then(|| constant_name(node))
}

/// `Class.new(Superclass) { ... }`: the superclass (if it is a constant) and the block's body.
fn class_new<'pr>(node: &Node<'pr>) -> Option<(Option<String>, Option<Node<'pr>>)> {
    let call = node.as_call_node()?;
    let receiver = call.receiver()?;
    if call.name().as_slice() != b"new"
        || constant_reference(&receiver)?.trim_start_matches("::") != "Class"
    {
        return None;
    }
    let (arguments, _) = split_arguments(&call);
    let superclass = arguments.first().and_then(constant_reference);
    let body = call
        .block()
        .and_then(|block| block.as_block_node())
        .and_then(|block| block.body());
    Some((superclass, body))
}

/// A module with an `included do ... end` block. The concerns it includes are included into the class
/// before the block runs (`ActiveSupport::Concern#append_features`).
fn read_concern(statements: &[Node<'_>], scope: &[String]) -> Option<Concern> {
    let included = statements.iter().find_map(|statement| {
        let call = statement.as_call_node()?;
        (call.name().as_slice() == b"included"
            && call.receiver().is_none()
            && call.arguments().is_none())
        .then(|| call.block()?.as_block_node())
        .flatten()
    })?;
    // Only ignored_columns and only_columns are read from the block
    let mut model = Model {
        path: String::new(),
        class_name: String::new(),
        superclass: None,
        namespace: Vec::new(),
        table_name: TableName::Inferred,
        ignored_columns: Vec::new(),
        only_columns: Vec::new(),
        pluralize_table_names: Flag::Inherit,
        is_abstract: false,
        line: 0,
    };
    let mut recognized = Uses::default();
    for statement in statements {
        if let Some(steps) = include_steps(statement, scope) {
            model.ignored_columns.extend(steps.clone());
            model.only_columns.extend(steps);
        }
    }
    let body = included.body();
    for statement in body_statements(body.as_ref()) {
        read_class_statement(&statement, &mut model, &mut recognized, scope);
    }
    if Uses::of(body.as_ref()).settings > recognized.settings {
        model.ignored_columns = vec![Step::Own(Setting::Unreadable)];
    }
    Some(Concern {
        name: scope.join("::"),
        ignored_columns: model.ignored_columns,
        only_columns: model.only_columns,
    })
}

/// `include A, B`: Ruby includes the last one first.
fn include_steps(statement: &Node<'_>, scope: &[String]) -> Option<Vec<Step>> {
    let call = statement.as_call_node()?;
    if call.name().as_slice() != b"include"
        || call
            .receiver()
            .is_some_and(|receiver| receiver.as_self_node().is_none())
    {
        return None;
    }
    let (arguments, _) = split_arguments(&call);
    Some(
        arguments
            .iter()
            .rev()
            .filter_map(constant_reference)
            .map(|name| Step::Include {
                name,
                scope: scope.to_vec(),
            })
            .collect(),
    )
}

/// Counts the uses of `ignored_columns` / `only_columns`, `table_name=` and `pluralize_table_names=` in a
/// class body, outside nested classes and modules. Mentions in strings and comments don't count, and
/// neither does reading a setting inside a method, which runs later and can't change it at load time.
#[derive(Default)]
struct Uses {
    /// Writes of ignored_columns or only_columns anywhere, plus reads outside methods
    /// (`ignored_columns << "a"` changes the list in place).
    settings: usize,
    table_names: usize,
    /// A method named `table_name` (`def self.table_name`, or one in `class << self`).
    table_name_method: bool,
    pluralize: usize,
    /// How deep inside `def`s the visitor is.
    in_def: usize,
}

impl Uses {
    fn of(body: Option<&Node<'_>>) -> Self {
        let mut uses = Self::default();
        if let Some(body) = body {
            uses.visit(body);
        }
        uses
    }

    /// A call to a setter or reader by name (including a name sent as a symbol or string).
    fn count(&mut self, name: &[u8]) {
        match name {
            b"ignored_columns=" | b"only_columns=" => self.settings += 1,
            b"ignored_columns" | b"only_columns" if self.in_def == 0 => self.settings += 1,
            b"table_name=" => self.table_names += 1,
            b"pluralize_table_names=" => self.pluralize += 1,
            _ => {}
        }
    }

    /// `x op= value`, which writes `x`.
    fn count_write(&mut self, read_name: &[u8]) {
        let mut name = read_name.to_vec();
        name.push(b'=');
        self.count(&name);
    }
}

impl<'pr> Visit<'pr> for Uses {
    // Nested classes and modules are read on their own
    fn visit_class_node(&mut self, _node: &ClassNode<'pr>) {}

    fn visit_module_node(&mut self, _node: &ModuleNode<'pr>) {}

    fn visit_constant_write_node(&mut self, node: &ConstantWriteNode<'pr>) {
        if class_new(&node.value()).is_none() {
            ruby_prism::visit_constant_write_node(self, node);
        }
    }

    fn visit_constant_path_write_node(&mut self, node: &ConstantPathWriteNode<'pr>) {
        if class_new(&node.value()).is_none() {
            ruby_prism::visit_constant_path_write_node(self, node);
        }
    }

    fn visit_def_node(&mut self, node: &DefNode<'pr>) {
        if node.name().as_slice() == b"table_name" {
            self.table_name_method = true;
        }
        self.in_def += 1;
        ruby_prism::visit_def_node(self, node);
        self.in_def -= 1;
    }

    fn visit_call_node(&mut self, node: &CallNode<'pr>) {
        self.count(node.name().as_slice());
        ruby_prism::visit_call_node(self, node);
    }

    fn visit_call_operator_write_node(&mut self, node: &CallOperatorWriteNode<'pr>) {
        self.count_write(node.read_name().as_slice());
        ruby_prism::visit_call_operator_write_node(self, node);
    }

    fn visit_call_or_write_node(&mut self, node: &CallOrWriteNode<'pr>) {
        self.count_write(node.read_name().as_slice());
        ruby_prism::visit_call_or_write_node(self, node);
    }

    fn visit_call_and_write_node(&mut self, node: &CallAndWriteNode<'pr>) {
        self.count_write(node.read_name().as_slice());
        ruby_prism::visit_call_and_write_node(self, node);
    }

    // `send(:ignored_columns=, ...)`. Other strings don't count
    fn visit_symbol_node(&mut self, node: &SymbolNode<'pr>) {
        if node.unescaped().ends_with(b"=") {
            self.count(node.unescaped());
        }
    }

    fn visit_string_node(&mut self, node: &StringNode<'pr>) {
        if node.unescaped().ends_with(b"=") {
            self.count(node.unescaped());
        }
    }
}

/// Reads `self.table_name = ...`, `self.abstract_class = true`, `primary_abstract_class`,
/// `self.pluralize_table_names = true / false`, `include SomeConcern`,
/// `self.ignored_columns = / += [...]` and `self.only_columns = / += [...]`.
/// Counts what it reads in `recognized`, to compare with all the uses in the class body.
fn read_class_statement(
    statement: &Node<'_>,
    model: &mut Model,
    recognized: &mut Uses,
    scope: &[String],
) {
    if let Some(call) = statement.as_call_node()
        && call.name().as_slice() == b"primary_abstract_class"
        && call
            .receiver()
            .is_none_or(|receiver| receiver.as_self_node().is_some())
    {
        model.is_abstract = true;
        return;
    }
    if let Some(steps) = include_steps(statement, scope) {
        model.ignored_columns.extend(steps.clone());
        model.only_columns.extend(steps);
        return;
    }
    if let Some(call) = statement.as_call_node()
        && call
            .receiver()
            .is_some_and(|receiver| receiver.as_self_node().is_some())
    {
        let (arguments, _) = split_arguments(&call);
        let value = arguments.first();
        match call.name().as_slice() {
            b"table_name=" => {
                recognized.table_names += 1;
                model.table_name = match value.and_then(string_literal) {
                    Some(name) => TableName::Explicit(name),
                    None => TableName::Unreadable,
                };
            }
            b"abstract_class=" => {
                model.is_abstract = value.map(source_text).as_deref() == Some("true");
            }
            b"pluralize_table_names=" => {
                recognized.pluralize += 1;
                model.pluralize_table_names = match value.map(source_text).as_deref() {
                    Some("true") => Flag::Value(true),
                    Some("false") => Flag::Value(false),
                    _ => Flag::Unreadable,
                };
            }
            b"ignored_columns=" | b"only_columns=" => {
                recognized.settings += 1;
                let setting = match value.and_then(columns_of) {
                    Some(columns) => Setting::Set(columns),
                    None => Setting::Unreadable,
                };
                if call.name().as_slice() == b"ignored_columns=" {
                    model.ignored_columns.push(Step::Own(setting));
                } else {
                    model.only_columns.push(Step::Own(setting));
                }
            }
            _ => {}
        }
        return;
    }
    // self.ignored_columns += [...]
    if let Some(write) = statement.as_call_operator_write_node()
        && write
            .receiver()
            .is_some_and(|receiver| receiver.as_self_node().is_some())
        && write.binary_operator().as_slice() == b"+"
    {
        let steps = match write.read_name().as_slice() {
            b"ignored_columns" => &mut model.ignored_columns,
            b"only_columns" => &mut model.only_columns,
            _ => return,
        };
        recognized.settings += 1;
        let added = match columns_of(&write.value()) {
            Some(columns) => Setting::Add(columns),
            None => Setting::Unreadable,
        };
        steps.push(Step::Own(added));
    }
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

fn body_statements<'pr>(body: Option<&Node<'pr>>) -> Vec<Node<'pr>> {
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

    for (path, reason) in &base.unreadable_files {
        consider(IgnoredStatus::Unreadable {
            model: format!("{path} ({reason})"),
        });
    }
    for model in base
        .models
        .iter()
        .filter(|m| !m.is_abstract && base.is_record(m))
    {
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
            .filter(|m| models.is_record(m))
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

    /// Checked against ActiveRecord 8.1.4.1 (`reset_table_name`, `compute_table_name`, `base_class`).
    #[test]
    fn follows_rails_for_abstract_classes_reopening_and_namespaces() {
        let table = |source: &str, class_name: &str| {
            let models = models(&[("app/models/x.rb", source)]);
            let model = models
                .models
                .iter()
                .find(|m| m.class_name == class_name)
                .unwrap();
            models.table_of(model)
        };
        // The Rails 7+ default ApplicationRecord
        let primary = "class ApplicationRecord < ActiveRecord::Base\n  primary_abstract_class\nend\nclass User < ApplicationRecord; end\n";
        assert_eq!(table(primary, "User"), Ok(Some("users".into())));
        // table_name is inherited through several abstract classes
        let chain = "class Legacy < ApplicationRecord\n  self.abstract_class = true\n  self.table_name = \"accounts\"\nend\nclass LegacyBase < Legacy\n  self.abstract_class = true\nend\nclass Account2 < LegacyBase; end\n";
        assert_eq!(table(chain, "Account2"), Ok(Some("accounts".into())));
        // ...and an unreadable one stays unreadable
        let dynamic = "class Legacy < ApplicationRecord\n  self.abstract_class = true\n  self.table_name = \"#{PREFIX}accounts\"\nend\nclass Foo < Legacy; end\n";
        assert_eq!(table(dynamic, "Foo"), Err(UnreadableTableName));
        // A reopened class without a superclass is merged
        let reopened = "class User < ApplicationRecord\nend\nclass User\n  self.table_name = \"accounts\"\nend\n";
        assert_eq!(table(reopened, "User"), Ok(Some("accounts".into())));
        // The compact form gets the same prefix as lexical nesting
        let compact =
            "class User < ApplicationRecord; end\nclass User::Profile < ApplicationRecord; end\n";
        assert_eq!(
            table(compact, "User::Profile"),
            Ok(Some("user_profiles".into()))
        );
        // ...but only when the parent is a model
        let service =
            "class Importer < BaseService\n  class Profile < ApplicationRecord; end\nend\n";
        assert_eq!(
            table(service, "Importer::Profile"),
            Ok(Some("profiles".into()))
        );
        // `class User < User` inside a module refers to ::User
        let admin = "class User < ApplicationRecord\n  self.table_name = \"accounts\"\nend\nmodule Admin\n  class User < User; end\nend\n";
        assert_eq!(table(admin, "Admin::User"), Ok(Some("accounts".into())));
        // Table names set in ways that can't be read
        for source in [
            "class Foo < ApplicationRecord\n  self.table_name = \"accounts\" if production?\nend\n",
            "class Foo < ApplicationRecord\n  class << self\n    def table_name = \"accounts\"\n  end\nend\n",
        ] {
            assert_eq!(table(source, "Foo"), Err(UnreadableTableName), "{source}");
        }
    }

    #[test]
    fn reads_models_created_with_class_new() {
        let source = r#"
Account = Class.new(ApplicationRecord) { self.table_name = "accounts" }
module Admin
  Member = Class.new(::ApplicationRecord) do
    self.ignored_columns = ["nickname"]
  end
end
Plain = Class.new
"#;
        assert_eq!(
            tables(source),
            [
                ("Account".to_string(), Some("accounts".to_string())),
                ("Admin::Member".to_string(), Some("members".to_string())),
            ]
        );
        assert_eq!(ignored(source, "Admin::Member"), columns(&["nickname"]));
        // A table name set inside the block belongs to that class, not to the class it is written in
        let nested = "class User < ApplicationRecord\n  Note = Class.new(ApplicationRecord) { self.table_name = \"notes\" }\nend\n";
        assert_eq!(
            tables(nested),
            [
                ("User".to_string(), Some("users".to_string())),
                ("User::Note".to_string(), Some("notes".to_string())),
            ]
        );
        // Constants assigned inside the block belong to the enclosing scope
        let inside = "Outer = Class.new(ApplicationRecord) do\n  Inner = Class.new(ApplicationRecord)\nend\n";
        assert_eq!(
            tables(inside),
            [
                ("Outer".to_string(), Some("outers".to_string())),
                ("Inner".to_string(), Some("inners".to_string())),
            ]
        );
    }

    /// Checked against ActiveRecord 8.1.4.1 (`undecorated_table_name`, `compute_table_name`).
    #[test]
    fn follows_pluralize_table_names() {
        let source = r#"
class ApplicationRecord < ActiveRecord::Base
  primary_abstract_class
  self.pluralize_table_names = false
end
class Person < ApplicationRecord
  class Address < ApplicationRecord; end
end
class Order < ApplicationRecord
  self.pluralize_table_names = true
  class Item < ApplicationRecord; end
end
"#;
        let found = tables(source);
        let expected = [
            ("ApplicationRecord", None),
            ("Person", Some("person")),
            // The parent's table name is singularized only when the parent pluralizes
            ("Person::Address", Some("person_address")),
            ("Order", Some("orders")),
            ("Order::Item", Some("order_item")),
        ];
        let expected: Vec<(String, Option<String>)> = expected
            .iter()
            .map(|(c, t)| ((*c).to_string(), t.map(String::from)))
            .collect();
        assert_eq!(found, expected);
        let dynamic =
            "class Foo < ApplicationRecord\n  self.pluralize_table_names = ENV[\"X\"]\nend\n";
        let loaded = models(&[("app/models/x.rb", dynamic)]);
        assert_eq!(loaded.table_of(&loaded.models[0]), Err(UnreadableTableName));
    }

    #[test]
    fn mentions_that_dont_change_ignored_columns_are_fine() {
        let source = r#"
class User < ApplicationRecord
  self.ignored_columns = ["nickname"]
  NOTE = "ignored_columns is set above"
  def self.report
    self.class.ignored_columns.join(", ")
  end
  def legacy?(column) = ignored_columns.include?(column)
end
"#;
        assert_eq!(ignored(source, "User"), columns(&["nickname"]));
        // Changes in other forms still can't be read
        for source in [
            "class User < ApplicationRecord\n  ignored_columns << \"a\"\nend\n",
            "class User < ApplicationRecord\n  def self.setup = self.ignored_columns = [\"a\"]\nend\n",
            "class User < ApplicationRecord\n  send(:ignored_columns=, [\"a\"])\nend\n",
            "class User < ApplicationRecord\n  self.ignored_columns ||= [\"a\"]\nend\n",
        ] {
            assert_eq!(ignored(source, "User"), Ignored::Unreadable, "{source}");
        }
    }

    #[test]
    fn reads_ignored_columns_set_in_a_concern() {
        let concern = r#"
module SoftDeletable
  extend ActiveSupport::Concern
  included do
    self.ignored_columns += ["deleted_at"]
  end
end
"#;
        let read = |model: &str, class_name: &str| {
            let models = models(&[
                ("app/models/concerns/soft_deletable.rb", concern),
                ("app/models/user.rb", model),
            ]);
            let model = models
                .models
                .iter()
                .find(|m| m.class_name == class_name)
                .unwrap();
            models.ignored_of(model)
        };
        assert_eq!(
            read(
                "class User < ApplicationRecord\n  include SoftDeletable\n  self.ignored_columns += [\"nickname\"]\nend\n",
                "User"
            ),
            columns(&["deleted_at", "nickname"])
        );
        // `=` after the include replaces what the concern added
        assert_eq!(
            read(
                "class User < ApplicationRecord\n  include SoftDeletable\n  self.ignored_columns = [\"nickname\"]\nend\n",
                "User"
            ),
            columns(&["nickname"])
        );
        // Inherited by subclasses, and a concern that includes another one
        let chain = models(&[
            ("app/models/concerns/soft_deletable.rb", concern),
            (
                "app/models/concerns/archivable.rb",
                "module Archivable\n  extend ActiveSupport::Concern\n  include SoftDeletable\n  included do\n    self.ignored_columns += [\"archived_at\"]\n  end\nend\n",
            ),
            (
                "app/models/user.rb",
                "class User < ApplicationRecord\n  include Archivable\nend\nclass Admin < User; end\n",
            ),
        ]);
        let admin = chain
            .models
            .iter()
            .find(|m| m.class_name == "Admin")
            .unwrap();
        assert_eq!(
            chain.ignored_of(admin),
            columns(&["archived_at", "deleted_at"])
        );
        // Including a concern that a superclass already includes doesn't run its block again
        // (ActiveSupport 8.1.4.1, `append_features`), so the `=` in it doesn't drop "nickname"
        let resetting = "module Legacy\n  extend ActiveSupport::Concern\n  included do\n    self.ignored_columns = [\"legacy\"]\n  end\nend\n";
        let twice = models(&[
            ("app/models/concerns/legacy.rb", resetting),
            (
                "app/models/user.rb",
                "class User < ApplicationRecord\n  include Legacy\n  self.ignored_columns += [\"nickname\"]\nend\nclass Admin < User\n  include Legacy\nend\n",
            ),
        ]);
        let admin = twice
            .models
            .iter()
            .find(|m| m.class_name == "Admin")
            .unwrap();
        assert_eq!(twice.ignored_of(admin), columns(&["legacy", "nickname"]));
        // A module that isn't in app/models (e.g. from a gem) changes nothing
        assert_eq!(
            read(
                "class User < ApplicationRecord\n  include Discard::Model\n  self.ignored_columns += [\"nickname\"]\nend\n",
                "User"
            ),
            columns(&["nickname"])
        );
        let dynamic = "module SoftDeletable\n  extend ActiveSupport::Concern\n  included do\n    self.ignored_columns += COLUMNS\n  end\nend\n";
        let loaded = models(&[
            ("app/models/concerns/soft_deletable.rb", dynamic),
            (
                "app/models/user.rb",
                "class User < ApplicationRecord\n  include SoftDeletable\nend\n",
            ),
        ]);
        assert_eq!(loaded.ignored_of(&loaded.models[0]), Ignored::Unreadable);
    }

    #[test]
    fn reopened_classes_merge_ignored_columns() {
        let source = "class User < ApplicationRecord\nend\nclass User\n  self.ignored_columns = [\"nickname\"]\nend\n";
        assert_eq!(ignored(source, "User"), columns(&["nickname"]));
        assert_eq!(
            status(&[("app/models/user.rb", source)], &[]),
            IgnoredStatus::Deployed
        );
    }
}
