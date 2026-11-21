//! Checks miglint's judgments against a real MySQL server, so that they stay right on every supported version.
//!
//! Runs only when `MIGLINT_TEST_MYSQL` is set to the command that runs the mysql client as a user that can
//! create databases, such as `mysql -h127.0.0.1 -P3306 -uroot` or `docker exec -i miglint-mysql mysql -uroot`.
//! CI runs it for each MySQL version (see .github/workflows/ci.yml).
//!
//! Each case applies one change to a table with a row, trying `ALGORITHM=INSTANT`, then
//! `ALGORITHM=INPLACE, LOCK=NONE`, then no algorithm. miglint, given the server's version, must then
//! report the case's rule:
//! - as an error if MySQL rejects the change,
//! - as a warning if MySQL blocks writes (only the last attempt worked),
//! - not at all if it is INSTANT, or INPLACE without blocking writes (unless the case rebuilds the table
//!   in place, which miglint reports as a warning).

use std::io::Write;
use std::process::{Command, Stdio};

use miglint::diff::diff;
use miglint::models::IgnoredStatus;
use miglint::rules::{Severity, check};
use miglint::schema::parse_with;
use miglint::version::Version;

/// The table before each change, as a Schemafile and as SQL.
const BASE_SCHEMAFILE: &str = r#"create_table "p" do |t|
end

create_table "t" do |t|
  t.integer "a"
  t.integer "b", null: false, default: 0
  t.string "s", limit: 50
  t.column "e", "enum('x','y')"
  t.boolean "f"
  t.text "body"
  t.bigint "p_id"
end
"#;

const BASE_SQL: &str = "CREATE TABLE p (id bigint NOT NULL AUTO_INCREMENT PRIMARY KEY);
INSERT INTO p (id) VALUES (1);
CREATE TABLE t (
  id bigint NOT NULL AUTO_INCREMENT PRIMARY KEY,
  a int, b int NOT NULL DEFAULT 0, s varchar(50), e enum('x','y'), f tinyint(1), body text, p_id bigint
) DEFAULT CHARSET=utf8mb4;
INSERT INTO t (a, b, s, e, f, body, p_id) VALUES (1, 1, 's', 'x', 1, 'text', 1);
";

struct Case {
    name: &'static str,
    /// The change to the Schemafile: `from` is replaced with `to`.
    from: &'static str,
    to: &'static str,
    /// The same change in SQL, as Ridgepole runs it (it adds every column with `AFTER`).
    alter: &'static str,
    rule: &'static str,
    /// Whether INPLACE rebuilds the table (which miglint reports), rather than only changing metadata.
    inplace_rebuilds: bool,
}

const LAST: &str = "  t.bigint \"p_id\"\n";

const CASES: &[Case] = &[
    Case {
        name: "add a column at the end",
        from: LAST,
        to: "  t.bigint \"p_id\"\n  t.integer \"c\"\n",
        alter: "ADD COLUMN c int AFTER p_id",
        rule: "add-column-rebuild",
        inplace_rebuilds: true,
    },
    Case {
        name: "add a column in the middle",
        from: "  t.integer \"a\"\n",
        to: "  t.integer \"a\"\n  t.integer \"c\"\n",
        alter: "ADD COLUMN c int AFTER a",
        rule: "add-column-rebuild",
        inplace_rebuilds: true,
    },
    Case {
        name: "add a virtual generated column",
        from: LAST,
        to: "  t.bigint \"p_id\"\n  t.virtual \"v\", type: :integer, as: \"a + 1\"\n",
        alter: "ADD COLUMN v int AS (a + 1) VIRTUAL AFTER p_id",
        rule: "add-column-rebuild",
        inplace_rebuilds: false,
    },
    Case {
        name: "add a stored generated column",
        from: LAST,
        to: "  t.bigint \"p_id\"\n  t.virtual \"v\", type: :integer, as: \"a + 1\", stored: true\n",
        alter: "ADD COLUMN v int AS (a + 1) STORED AFTER p_id",
        rule: "add-stored-generated-column",
        inplace_rebuilds: true,
    },
    Case {
        name: "add a column with an expression default",
        from: LAST,
        to: "  t.bigint \"p_id\"\n  t.integer \"c\", default: -> { \"(1 + 1)\" }\n",
        alter: "ADD COLUMN c int DEFAULT (1 + 1) AFTER p_id",
        rule: "add-expression-default-column",
        inplace_rebuilds: true,
    },
    Case {
        name: "set an expression default",
        from: "  t.integer \"a\"\n",
        to: "  t.integer \"a\", default: -> { \"(1 + 1)\" }\n",
        alter: "ALTER COLUMN a SET DEFAULT (1 + 1)",
        rule: "add-expression-default-column",
        inplace_rebuilds: false,
    },
    Case {
        name: "add a check constraint",
        from: LAST,
        to: "  t.bigint \"p_id\"\n  t.check_constraint \"a >= 0\", name: \"chk_a\"\n",
        alter: "ADD CONSTRAINT chk_a CHECK (a >= 0)",
        rule: "add-check-constraint",
        inplace_rebuilds: false,
    },
    Case {
        name: "add a foreign key",
        from: LAST,
        to: "  t.bigint \"p_id\"\n  t.foreign_key \"p\", column: \"p_id\"\n",
        alter: "ADD CONSTRAINT fk_t_p FOREIGN KEY (p_id) REFERENCES p (id)",
        rule: "add-foreign-key",
        inplace_rebuilds: true,
    },
    Case {
        name: "change a default",
        from: "  t.integer \"a\"\n",
        to: "  t.integer \"a\", default: 5\n",
        alter: "ALTER COLUMN a SET DEFAULT 5",
        rule: "change-column",
        inplace_rebuilds: false,
    },
    Case {
        name: "change a comment",
        from: "  t.integer \"a\"\n",
        to: "  t.integer \"a\", comment: \"x\"\n",
        alter: "MODIFY a int NULL COMMENT 'x'",
        rule: "change-column",
        inplace_rebuilds: false,
    },
    Case {
        name: "drop NOT NULL",
        from: "  t.integer \"b\", null: false, default: 0\n",
        to: "  t.integer \"b\", default: 0\n",
        alter: "MODIFY b int NULL DEFAULT 0",
        rule: "change-column",
        inplace_rebuilds: false,
    },
    Case {
        name: "widen a varchar under 255 bytes",
        from: "  t.string \"s\", limit: 50\n",
        to: "  t.string \"s\", limit: 63\n",
        alter: "MODIFY s varchar(63)",
        rule: "change-column-type",
        inplace_rebuilds: false,
    },
    Case {
        name: "widen a varchar past 255 bytes",
        from: "  t.string \"s\", limit: 50\n",
        to: "  t.string \"s\", limit: 64\n",
        alter: "MODIFY s varchar(64)",
        rule: "change-column-type",
        inplace_rebuilds: false,
    },
    Case {
        name: "change a column's charset",
        from: "  t.string \"s\", limit: 50\n",
        to: "  t.string \"s\", limit: 50, charset: \"latin1\"\n",
        alter: "MODIFY s varchar(50) CHARACTER SET latin1",
        rule: "change-column",
        inplace_rebuilds: false,
    },
    Case {
        name: "append an enum member",
        from: "  t.column \"e\", \"enum('x','y')\"\n",
        to: "  t.column \"e\", \"enum('x','y','z')\"\n",
        alter: "MODIFY e enum('x','y','z')",
        rule: "change-column-type",
        inplace_rebuilds: false,
    },
    Case {
        name: "insert an enum member",
        from: "  t.column \"e\", \"enum('x','y')\"\n",
        to: "  t.column \"e\", \"enum('x','w','y')\"\n",
        alter: "MODIFY e enum('x','w','y')",
        rule: "change-column-type",
        inplace_rebuilds: false,
    },
    Case {
        name: "boolean to tinyint",
        from: "  t.boolean \"f\"\n",
        to: "  t.integer \"f\", limit: 1\n",
        alter: "MODIFY f tinyint",
        rule: "change-column-type",
        inplace_rebuilds: false,
    },
    Case {
        name: "int to bigint",
        from: "  t.integer \"a\"\n",
        to: "  t.bigint \"a\"\n",
        alter: "MODIFY a bigint",
        rule: "change-column-type",
        inplace_rebuilds: false,
    },
    Case {
        name: "make a column unsigned",
        from: "  t.integer \"a\"\n",
        to: "  t.integer \"a\", unsigned: true\n",
        alter: "MODIFY a int unsigned",
        rule: "change-column",
        inplace_rebuilds: false,
    },
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Level {
    Instant,
    Inplace,
    /// Worked only without an algorithm: COPY, or a lock that blocks writes.
    Blocking,
    Rejected,
}

struct Server {
    command: Vec<String>,
}

impl Server {
    /// Runs SQL in the test database. Returns whether it succeeded, and stdout or stderr.
    fn run(&self, sql: &str) -> (bool, String) {
        let mut child = Command::new(&self.command[0])
            .args(&self.command[1..])
            .args(["-N", "-B"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("cannot run the mysql client");
        child
            .stdin
            .take()
            .unwrap()
            .write_all(sql.as_bytes())
            .unwrap();
        let output = child.wait_with_output().unwrap();
        let text = if output.status.success() {
            output.stdout
        } else {
            output.stderr
        };
        (
            output.status.success(),
            String::from_utf8_lossy(&text).trim().to_string(),
        )
    }

    fn reset(&self) {
        let (ok, error) = self.run(&format!(
            "DROP DATABASE IF EXISTS miglint_test; CREATE DATABASE miglint_test; USE miglint_test;\n{BASE_SQL}"
        ));
        assert!(ok, "cannot create the test tables: {error}");
    }

    fn alter(&self, alter: &str, algorithm: &str) -> bool {
        self.run(&format!(
            "USE miglint_test; ALTER TABLE t {alter}{algorithm};"
        ))
        .0
    }

    fn level(&self, alter: &str) -> Level {
        self.reset();
        if self.alter(alter, ", ALGORITHM=INSTANT") {
            Level::Instant
        } else if self.alter(alter, ", ALGORITHM=INPLACE, LOCK=NONE") {
            Level::Inplace
        } else if self.alter(alter, "") {
            Level::Blocking
        } else {
            Level::Rejected
        }
    }

    fn version(&self) -> Version {
        let (ok, text) = self.run("SELECT VERSION();");
        assert!(ok, "cannot read the server version: {text}");
        // Like "8.0.46" or "8.0.46-log"
        let number: String = text
            .chars()
            .take_while(|c| c.is_ascii_digit() || *c == '.')
            .collect();
        Version::parse(&number).unwrap()
    }
}

#[test]
fn judgments_match_a_real_mysql_server() {
    let Ok(command) = std::env::var("MIGLINT_TEST_MYSQL") else {
        eprintln!("MIGLINT_TEST_MYSQL is not set; skipping the checks against a real MySQL server");
        return;
    };
    let server = Server {
        command: command.split_whitespace().map(String::from).collect(),
    };
    let version = server.version();

    let mut mismatches = Vec::new();
    for case in CASES {
        assert!(
            BASE_SCHEMAFILE.contains(case.from),
            "{}: the base has no {:?}",
            case.name,
            case.from
        );
        let level = server.level(case.alter);
        let after = BASE_SCHEMAFILE.replacen(case.from, case.to, 1);
        let parse = |source: &str| parse_with(source, &|_| Ok(None), Version::NEWEST).unwrap();
        let findings = check(
            &diff(&parse(BASE_SCHEMAFILE), &parse(&after)),
            version,
            |_, _| IgnoredStatus::NotChecked,
        );
        let reported = findings
            .iter()
            .find(|finding| finding.rule == case.rule)
            .map(|finding| finding.severity);
        let expected = match level {
            Level::Rejected => Some(Severity::Error),
            Level::Blocking => Some(Severity::Warning),
            Level::Inplace if case.inplace_rebuilds => Some(Severity::Warning),
            Level::Instant | Level::Inplace => None,
        };
        eprintln!(
            "MySQL {version}: {:<36} {level:<9?} {}: {reported:?}",
            case.name, case.rule
        );
        if reported != expected {
            mismatches.push(format!(
                "{}: MySQL {version} does it as {level:?}, so {} should be {expected:?}, but miglint reports {reported:?}",
                case.name, case.rule
            ));
        }
    }
    assert!(mismatches.is_empty(), "\n{}", mismatches.join("\n"));
}
