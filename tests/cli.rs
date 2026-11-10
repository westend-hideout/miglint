//! CLI として動かしたときの出力と終了コードを確かめる。

use std::process::Command;

const BEFORE: &str = "tests/fixtures/before.Schemafile";
const AFTER: &str = "tests/fixtures/after.Schemafile";

fn miglint(args: &[&str]) -> (String, String, Option<i32>) {
    let output = Command::new(env!("CARGO_BIN_EXE_miglint"))
        .args(args)
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .unwrap();
    (
        String::from_utf8(output.stdout).unwrap(),
        String::from_utf8(output.stderr).unwrap(),
        output.status.code(),
    )
}

#[test]
fn reports_dangerous_changes_and_exits_with_1() {
    let (stdout, _, code) = miglint(&[BEFORE, AFTER]);

    assert_eq!(code, Some(1), "{stdout}");
    assert!(
        stdout.contains("error[remove-column]: users.nickname を削除しています"),
        "{stdout}"
    );
    assert!(stdout.contains(&format!("  --> {BEFORE}:3")), "{stdout}");
    assert!(
        stdout.contains(
            "warning[change-column-type]: orders.amount の型を integer から bigint に変えています"
        ),
        "{stdout}"
    );
    assert!(
        stdout.contains("warning[add-index]: users にインデックス(email)を足しています"),
        "{stdout}"
    );
    assert!(
        stdout.ends_with("エラー 1 件、警告 2 件、判定できない 0 件\n"),
        "{stdout}"
    );
}

#[test]
fn exits_with_0_when_nothing_is_dangerous() {
    let (stdout, _, code) = miglint(&[BEFORE, BEFORE]);

    assert_eq!(code, Some(0));
    assert_eq!(stdout, "エラー 0 件、警告 0 件、判定できない 0 件\n");
}

#[test]
fn exits_with_2_when_a_file_cannot_be_read() {
    let (_, stderr, code) = miglint(&[BEFORE, "tests/fixtures/missing.Schemafile"]);

    assert_eq!(code, Some(2));
    assert!(
        stderr.contains("tests/fixtures/missing.Schemafile を読めません"),
        "{stderr}"
    );
}
