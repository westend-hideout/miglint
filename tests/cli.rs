//! Checks the output and exit code when run as a CLI.

use std::path::Path;
use std::process::Command;

const BEFORE: &str = "tests/fixtures/before.Schemafile";
const AFTER: &str = "tests/fixtures/after.Schemafile";

struct Output {
    stdout: String,
    stderr: String,
    code: Option<i32>,
}

fn miglint_in(dir: &Path, args: &[&str]) -> Output {
    let output = Command::new(env!("CARGO_BIN_EXE_miglint"))
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    Output {
        stdout: String::from_utf8(output.stdout).unwrap(),
        stderr: String::from_utf8(output.stderr).unwrap(),
        code: output.status.code(),
    }
}

fn miglint(args: &[&str]) -> Output {
    miglint_in(Path::new(env!("CARGO_MANIFEST_DIR")), args)
}

// ---- --old: compare two files ----

#[test]
fn reports_dangerous_changes_and_exits_with_1() {
    let out = miglint(&["--old", BEFORE, AFTER]);

    assert_eq!(out.code, Some(1), "{}", out.stdout);
    assert!(
        out.stdout
            .contains("error[remove-column]: removing column users.nickname"),
        "{}",
        out.stdout
    );
    assert!(
        out.stdout.contains(&format!("  --> {BEFORE}:3")),
        "{}",
        out.stdout
    );
    assert!(
        out.stdout.contains(
            "warning[change-column-type]: changing the type of orders.amount from int to bigint"
        ),
        "{}",
        out.stdout
    );
    assert!(
        out.stdout
            .contains("warning[add-index]: adding a unique index on users (email)"),
        "{}",
        out.stdout
    );
    assert!(
        out.stdout.ends_with("1 error, 2 warnings, 0 undecidable\n"),
        "{}",
        out.stdout
    );
}

#[test]
fn exits_with_0_when_nothing_is_dangerous() {
    let out = miglint(&["--old", BEFORE, BEFORE]);

    assert_eq!(out.code, Some(0));
    assert_eq!(out.stdout, "0 errors, 0 warnings, 0 undecidable\n");
}

#[test]
fn exits_with_2_when_a_file_cannot_be_read() {
    let out = miglint(&["--old", BEFORE, "tests/fixtures/missing.Schemafile"]);

    assert_eq!(out.code, Some(2));
    assert!(
        out.stderr
            .contains("cannot read tests/fixtures/missing.Schemafile"),
        "{}",
        out.stderr
    );
}

// ---- read the old file from git ----

/// Creates a git repository in a temporary directory.
struct TempRepo {
    dir: tempfile::TempDir,
}

impl TempRepo {
    fn new() -> Self {
        let repo = Self {
            dir: tempfile::tempdir().unwrap(),
        };
        repo.git(&["init", "--quiet", "--initial-branch=main"]);
        repo
    }

    fn path(&self) -> &Path {
        self.dir.path()
    }

    fn git(&self, args: &[&str]) {
        let status = Command::new("git")
            .args([
                "-c",
                "user.name=miglint-test",
                "-c",
                "user.email=test@example.com",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .current_dir(self.path())
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    }

    fn write(&self, path: &str, content: &str) {
        let path = self.path().join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    fn commit_all(&self, message: &str) {
        self.git(&["add", "-A"]);
        self.git(&["commit", "--quiet", "-m", message]);
    }
}

const USERS_WITH_NICKNAME: &str =
    "create_table \"users\" do |t|\n  t.string \"name\"\n  t.string \"nickname\"\nend\n";
const USERS_WITHOUT_NICKNAME: &str = "create_table \"users\" do |t|\n  t.string \"name\"\nend\n";

#[test]
fn compares_with_the_default_branch_by_default() {
    let repo = TempRepo::new();
    repo.write("db/Schemafile", USERS_WITH_NICKNAME);
    repo.commit_all("init");
    repo.git(&["switch", "--quiet", "-c", "feature"]);
    // Uncommitted changes in the working tree are checked too
    repo.write("db/Schemafile", USERS_WITHOUT_NICKNAME);

    let out = miglint_in(repo.path(), &[]);

    assert_eq!(out.code, Some(1), "{}{}", out.stdout, out.stderr);
    assert!(
        out.stdout
            .contains("error[remove-column]: removing column users.nickname"),
        "{}",
        out.stdout
    );
    assert!(
        out.stdout.contains("  --> main:db/Schemafile:3"),
        "{}",
        out.stdout
    );
}

#[test]
fn ignores_changes_made_on_the_base_after_branching() {
    let repo = TempRepo::new();
    repo.write("db/Schemafile", USERS_WITH_NICKNAME);
    repo.commit_all("init");
    repo.git(&["switch", "--quiet", "-c", "feature"]);
    // Removing nickname on main after branching off is not a change made by feature
    repo.git(&["switch", "--quiet", "main"]);
    repo.write("db/Schemafile", USERS_WITHOUT_NICKNAME);
    repo.commit_all("remove nickname on main");
    repo.git(&["switch", "--quiet", "feature"]);

    let out = miglint_in(repo.path(), &["--base", "main"]);

    assert_eq!(out.code, Some(0), "{}{}", out.stdout, out.stderr);
}

#[test]
fn treats_a_new_schema_file_as_created_from_empty() {
    let repo = TempRepo::new();
    repo.write("README.md", "test\n");
    repo.commit_all("init");
    repo.git(&["switch", "--quiet", "-c", "feature"]);
    repo.write("Schemafile", USERS_WITH_NICKNAME);

    let out = miglint_in(repo.path(), &["--base", "main"]);

    assert_eq!(out.code, Some(0), "{}{}", out.stdout, out.stderr);
}

#[test]
fn explains_how_to_continue_outside_git() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("Schemafile"), USERS_WITH_NICKNAME).unwrap();

    let out = miglint_in(dir.path(), &[]);

    assert_eq!(out.code, Some(2));
    assert!(
        out.stderr.contains("pass the old file with --old"),
        "{}",
        out.stderr
    );
}

#[test]
fn explains_when_no_schema_file_is_found() {
    let repo = TempRepo::new();

    let out = miglint_in(repo.path(), &[]);

    assert_eq!(out.code, Some(2));
    assert!(
        out.stderr.contains("no schema file found"),
        "{}",
        out.stderr
    );
}

#[test]
fn rejects_an_unknown_base() {
    let repo = TempRepo::new();
    repo.write("Schemafile", USERS_WITH_NICKNAME);
    repo.commit_all("init");

    let out = miglint_in(repo.path(), &["--base", "no-such-branch"]);

    assert_eq!(out.code, Some(2));
    assert!(
        out.stderr.contains("git ref not found: no-such-branch"),
        "{}",
        out.stderr
    );
}

// ---- check that ignored_columns is deployed ----

const USER_MODEL: &str = "class User < ApplicationRecord\nend\n";
const USER_MODEL_IGNORING_NICKNAME: &str =
    "class User < ApplicationRecord\n  self.ignored_columns += [\"nickname\"]\nend\n";

/// Commits a schema and a model on main, then removes nickname on a feature branch.
fn repo_removing_nickname(model_on_main: &str, model_on_feature: &str) -> TempRepo {
    let repo = TempRepo::new();
    repo.write("db/Schemafile", USERS_WITH_NICKNAME);
    repo.write("app/models/user.rb", model_on_main);
    repo.commit_all("init");
    repo.git(&["switch", "--quiet", "-c", "feature"]);
    repo.write("db/Schemafile", USERS_WITHOUT_NICKNAME);
    repo.write("app/models/user.rb", model_on_feature);
    repo
}

#[test]
fn allows_removing_a_column_when_ignored_columns_is_deployed() {
    let repo = repo_removing_nickname(USER_MODEL_IGNORING_NICKNAME, USER_MODEL_IGNORING_NICKNAME);

    let out = miglint_in(repo.path(), &["--base", "main"]);

    assert_eq!(out.code, Some(0), "{}{}", out.stdout, out.stderr);
    assert_eq!(out.stdout, "0 errors, 0 warnings, 0 undecidable\n");
}

#[test]
fn rejects_adding_ignored_columns_in_the_same_change() {
    let repo = repo_removing_nickname(USER_MODEL, USER_MODEL_IGNORING_NICKNAME);

    let out = miglint_in(repo.path(), &["--base", "main"]);

    assert_eq!(out.code, Some(1), "{}{}", out.stdout, out.stderr);
    assert!(
        out.stdout.contains(
            "\"nickname\" is added to ignored_columns of User (app/models/user.rb:1), but that change is not deployed yet."
        ),
        "{}",
        out.stdout
    );
}

#[test]
fn rejects_removing_a_column_without_ignored_columns() {
    let repo = repo_removing_nickname(USER_MODEL, USER_MODEL);

    let out = miglint_in(repo.path(), &["--base", "main"]);

    assert_eq!(out.code, Some(1), "{}{}", out.stdout, out.stderr);
    assert!(
        out.stdout
            .contains("\"nickname\" is not in ignored_columns of User (app/models/user.rb:1) at the merge base"),
        "{}",
        out.stdout
    );
}

#[test]
fn explains_when_no_model_uses_the_table() {
    let repo = repo_removing_nickname(
        "class Post < ApplicationRecord\nend\n",
        "class Post < ApplicationRecord\nend\n",
    );

    let out = miglint_in(repo.path(), &["--base", "main"]);

    assert_eq!(out.code, Some(1), "{}{}", out.stdout, out.stderr);
    assert!(
        out.stdout.contains("No model using table users was found"),
        "{}",
        out.stdout
    );
}

// ---- ignore results in the config file ----

#[test]
fn suppresses_findings_listed_in_the_config() {
    let repo = repo_removing_nickname(USER_MODEL, USER_MODEL);
    repo.write(
        ".miglint.yml",
        "ignore:\n  - rule: remove-column\n    target: users.nickname\n    reason: only used in the admin panel\n",
    );

    let out = miglint_in(repo.path(), &["--base", "main"]);

    assert_eq!(out.code, Some(0), "{}{}", out.stdout, out.stderr);
    assert_eq!(
        out.stdout,
        "0 errors, 0 warnings, 0 undecidable (1 ignored by config)\n"
    );
}

#[test]
fn shows_the_target_to_write_in_the_config() {
    let repo = repo_removing_nickname(USER_MODEL, USER_MODEL);

    let out = miglint_in(repo.path(), &["--base", "main"]);

    assert!(
        out.stdout
            .contains("   = target to ignore: users.nickname\n"),
        "{}",
        out.stdout
    );
}

#[test]
fn rejects_a_broken_config() {
    let repo = repo_removing_nickname(USER_MODEL, USER_MODEL);
    repo.write(
        ".miglint.yml",
        "ignore:\n  - rule: remove-column\n    target: users.nickname\n",
    );

    let out = miglint_in(repo.path(), &["--base", "main"]);

    assert_eq!(out.code, Some(2));
    assert!(
        out.stderr.contains("/.miglint.yml: cannot parse config"),
        "{}",
        out.stderr
    );
}

// ---- --format github ----

#[test]
fn annotates_removed_columns_on_the_table_line_of_the_new_file() {
    let repo = repo_removing_nickname(USER_MODEL, USER_MODEL);

    // Annotation paths are relative to the repository root, even when run from a subdirectory
    let out = miglint_in(
        &repo.path().join("db"),
        &["Schemafile", "--base", "main", "--format", "github"],
    );

    assert_eq!(out.code, Some(1), "{}{}", out.stdout, out.stderr);
    assert!(
        out.stdout.starts_with(
            "::error file=db/Schemafile,line=1,title=miglint remove-column%3A removing column users.nickname::"
        ),
        "{}",
        out.stdout
    );
    assert!(
        out.stdout.ends_with("1 error, 0 warnings, 0 undecidable\n"),
        "{}",
        out.stdout
    );
}

// ---- models and files are taken from the merge base ----

#[test]
fn checks_models_that_were_deleted_on_the_branch() {
    let repo = TempRepo::new();
    repo.write("db/Schemafile", USERS_WITH_NICKNAME);
    repo.write("app/models/user.rb", USER_MODEL_IGNORING_NICKNAME);
    repo.write(
        "app/models/legacy_user.rb",
        "class LegacyUser < ApplicationRecord\n  self.table_name = \"users\"\nend\n",
    );
    repo.commit_all("init");
    repo.git(&["switch", "--quiet", "-c", "feature"]);
    repo.git(&["rm", "--quiet", "app/models/legacy_user.rb"]);
    repo.write("db/Schemafile", USERS_WITHOUT_NICKNAME);

    let out = miglint_in(repo.path(), &["--base", "main"]);

    // The deployed LegacyUser still caches nickname
    assert_eq!(out.code, Some(1), "{}{}", out.stdout, out.stderr);
    assert!(
        out.stdout.contains(
            "\"nickname\" is not in ignored_columns of LegacyUser (app/models/legacy_user.rb:1)"
        ),
        "{}",
        out.stdout
    );
}

#[test]
fn reads_models_next_to_a_schema_deeper_in_db() {
    let repo = TempRepo::new();
    repo.write("backend/db/schemata/Schemafile", USERS_WITH_NICKNAME);
    repo.write("backend/app/models/user.rb", USER_MODEL_IGNORING_NICKNAME);
    repo.commit_all("init");
    repo.git(&["switch", "--quiet", "-c", "feature"]);
    repo.write("backend/db/schemata/Schemafile", USERS_WITHOUT_NICKNAME);

    let out = miglint_in(
        repo.path(),
        &["backend/db/schemata/Schemafile", "--base", "main"],
    );

    assert_eq!(out.code, Some(0), "{}{}", out.stdout, out.stderr);
}

/// A repository whose app/models links to a file and to a directory in shared/, removing nickname on a branch.
#[cfg(unix)]
fn repo_with_linked_models(invoice: &str) -> TempRepo {
    let repo = TempRepo::new();
    repo.write("db/Schemafile", USERS_WITH_NICKNAME);
    repo.write("shared/user.rb", USER_MODEL_IGNORING_NICKNAME);
    repo.write("shared/billing/invoice.rb", invoice);
    std::fs::create_dir_all(repo.path().join("app/models")).unwrap();
    std::os::unix::fs::symlink(
        "../../shared/user.rb",
        repo.path().join("app/models/user.rb"),
    )
    .unwrap();
    // git stores a linked directory as a link, not as a tree
    std::os::unix::fs::symlink(
        "../../shared/billing",
        repo.path().join("app/models/billing"),
    )
    .unwrap();
    repo.commit_all("init");
    repo.git(&["switch", "--quiet", "-c", "feature"]);
    repo.write("db/Schemafile", USERS_WITHOUT_NICKNAME);
    repo
}

#[cfg(unix)]
#[test]
fn follows_symbolic_links_in_app_models() {
    let repo = repo_with_linked_models(
        "class Invoice < ApplicationRecord\n  self.table_name = \"users\"\n  self.ignored_columns = [\"nickname\"]\nend\n",
    );
    let out = miglint_in(repo.path(), &["--base", "main"]);
    assert_eq!(out.code, Some(0), "{}{}", out.stdout, out.stderr);

    // The model in the linked directory is read too, so a missing ignored_columns there is found
    let repo = repo_with_linked_models(
        "class Invoice < ApplicationRecord\n  self.table_name = \"users\"\nend\n",
    );
    let out = miglint_in(repo.path(), &["--base", "main"]);
    assert_eq!(out.code, Some(1), "{}{}", out.stdout, out.stderr);
    assert!(
        out.stdout.contains(
            "\"nickname\" is not in ignored_columns of Invoice (app/models/billing/invoice.rb:1)"
        ),
        "{}",
        out.stdout
    );
}

#[cfg(unix)]
#[test]
fn a_broken_symbolic_link_in_app_models_is_unreadable() {
    let repo = TempRepo::new();
    repo.write("db/Schemafile", USERS_WITH_NICKNAME);
    repo.write("app/models/user.rb", USER_MODEL_IGNORING_NICKNAME);
    std::os::unix::fs::symlink("../../missing.rb", repo.path().join("app/models/other.rb"))
        .unwrap();
    repo.commit_all("init");
    repo.git(&["switch", "--quiet", "-c", "feature"]);
    repo.write("db/Schemafile", USERS_WITHOUT_NICKNAME);

    let out = miglint_in(repo.path(), &["--base", "main"]);

    assert_eq!(out.code, Some(1), "{}{}", out.stdout, out.stderr);
    assert!(
        out.stdout.contains("Could not read app/models/other.rb"),
        "{}",
        out.stdout
    );
}

#[test]
fn reads_models_of_a_rails_app_in_a_subdirectory() {
    let repo = TempRepo::new();
    repo.write("backend/db/Schemafile", USERS_WITH_NICKNAME);
    repo.write("backend/app/models/user.rb", USER_MODEL_IGNORING_NICKNAME);
    repo.commit_all("init");
    repo.git(&["switch", "--quiet", "-c", "feature"]);
    repo.write("backend/db/Schemafile", USERS_WITHOUT_NICKNAME);

    let out = miglint_in(repo.path(), &["backend/db/Schemafile", "--base", "main"]);

    assert_eq!(out.code, Some(0), "{}{}", out.stdout, out.stderr);
}

#[test]
fn reports_a_schema_file_missing_at_the_merge_base() {
    let repo = TempRepo::new();
    repo.write("Schemafile", USERS_WITH_NICKNAME);
    repo.commit_all("init");
    repo.git(&["switch", "--quiet", "-c", "feature"]);
    // Moved, and nickname removed at the same time
    repo.git(&["rm", "--quiet", "Schemafile"]);
    repo.write("db/Schemafile", USERS_WITHOUT_NICKNAME);

    let out = miglint_in(repo.path(), &["db/Schemafile", "--base", "main"]);

    assert_eq!(out.code, Some(0), "{}{}", out.stdout, out.stderr);
    assert!(
        out.stdout
            .contains("unknown[unknown-change]: db/Schemafile doesn't exist at main"),
        "{}",
        out.stdout
    );
    assert!(
        out.stdout.contains("Schemafile exists at main"),
        "{}",
        out.stdout
    );
}

#[test]
fn reads_files_that_the_schemafile_requires() {
    let repo = TempRepo::new();
    repo.write("db/Schemafile", "require \"schemata/users\"\n");
    repo.write("db/schemata/users.rb", USERS_WITH_NICKNAME);
    repo.write("app/models/user.rb", USER_MODEL);
    repo.commit_all("init");
    repo.git(&["switch", "--quiet", "-c", "feature"]);
    repo.write("db/schemata/users.rb", USERS_WITHOUT_NICKNAME);

    let out = miglint_in(repo.path(), &["--base", "main"]);

    assert_eq!(out.code, Some(1), "{}{}", out.stdout, out.stderr);
    assert!(
        out.stdout
            .contains("error[remove-column]: removing column users.nickname"),
        "{}",
        out.stdout
    );
}

#[test]
fn finds_the_schema_from_a_subdirectory() {
    let repo = repo_removing_nickname(USER_MODEL_IGNORING_NICKNAME, USER_MODEL_IGNORING_NICKNAME);

    let out = miglint_in(&repo.path().join("app/models"), &["--base", "main"]);

    assert_eq!(out.code, Some(0), "{}{}", out.stdout, out.stderr);
}

#[test]
fn judges_with_the_mysql_version_in_the_config() {
    let dir = tempfile::tempdir().unwrap();
    let write = |name: &str, content: &str| std::fs::write(dir.path().join(name), content).unwrap();
    write(
        "old.Schemafile",
        "create_table \"users\" do |t|\n  t.string \"a\"\n  t.string \"b\"\nend\n",
    );
    write(
        "new.Schemafile",
        "create_table \"users\" do |t|\n  t.string \"a\"\n  t.string \"c\"\n  t.string \"b\"\nend\n",
    );
    let run = |config: &str| {
        write(".miglint.yml", config);
        miglint_in(dir.path(), &["--old", "old.Schemafile", "new.Schemafile"])
    };

    let out = run("mysql_version: \"8.0.28\"\n");
    assert_eq!(out.code, Some(0), "{}{}", out.stdout, out.stderr);
    assert!(
        out.stdout.contains(
            "warning[add-column-rebuild]: adding column users.c rebuilds the table on MySQL 8.0.28"
        ),
        "{}",
        out.stdout
    );
    let out = run("mysql_version: \"8.0.29\"\n");
    assert_eq!(out.stdout, "0 errors, 0 warnings, 0 undecidable\n");
    let out = run("mysql_version: \"5.7\"\n");
    assert_eq!(out.code, Some(2), "{}{}", out.stdout, out.stderr);
    assert!(
        out.stderr.contains("MySQL 5.7 is not supported"),
        "{}",
        out.stderr
    );
}

#[test]
fn a_missing_config_given_explicitly_is_an_error() {
    let out = miglint(&["--old", BEFORE, AFTER, "--config", "no/such/config.yml"]);

    assert_eq!(out.code, Some(2), "{}{}", out.stdout, out.stderr);
    assert!(
        out.stderr.contains("config file not found"),
        "{}",
        out.stderr
    );
}
