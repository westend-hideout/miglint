//! CLI として動かしたときの出力と終了コードを確かめる。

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

// ---- --old でファイル同士を比べる ----

#[test]
fn reports_dangerous_changes_and_exits_with_1() {
    let out = miglint(&["--old", BEFORE, AFTER]);

    assert_eq!(out.code, Some(1), "{}", out.stdout);
    assert!(
        out.stdout
            .contains("error[remove-column]: users.nickname を削除しています"),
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
            "warning[change-column-type]: orders.amount の型を integer から bigint に変えています"
        ),
        "{}",
        out.stdout
    );
    assert!(
        out.stdout
            .contains("warning[add-index]: users にインデックス(email)を足しています"),
        "{}",
        out.stdout
    );
    assert!(
        out.stdout
            .ends_with("エラー 1 件、警告 2 件、判定できない 0 件\n"),
        "{}",
        out.stdout
    );
}

#[test]
fn exits_with_0_when_nothing_is_dangerous() {
    let out = miglint(&["--old", BEFORE, BEFORE]);

    assert_eq!(out.code, Some(0));
    assert_eq!(out.stdout, "エラー 0 件、警告 0 件、判定できない 0 件\n");
}

#[test]
fn exits_with_2_when_a_file_cannot_be_read() {
    let out = miglint(&["--old", BEFORE, "tests/fixtures/missing.Schemafile"]);

    assert_eq!(out.code, Some(2));
    assert!(
        out.stderr
            .contains("tests/fixtures/missing.Schemafile を読めません"),
        "{}",
        out.stderr
    );
}

// ---- git から変更前のファイルを取る ----

/// 一時ディレクトリに git のリポジトリを作る。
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
    // commit していない作業中の変更も検査する
    repo.write("db/Schemafile", USERS_WITHOUT_NICKNAME);

    let out = miglint_in(repo.path(), &[]);

    assert_eq!(out.code, Some(1), "{}{}", out.stdout, out.stderr);
    assert!(
        out.stdout
            .contains("error[remove-column]: users.nickname を削除しています"),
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
    // ブランチを切った後に main で nickname を消しても、feature の変更ではない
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
        out.stderr
            .contains("--old で変更前のファイルを渡してください"),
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
        out.stderr.contains("スキーマのファイルが見つかりません"),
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
        out.stderr
            .contains("no-such-branch という git の ref が見つかりません"),
        "{}",
        out.stderr
    );
}
