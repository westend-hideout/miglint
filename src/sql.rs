//! Compares MySQL expressions in check constraints and generated columns.
//!
//! Expressions are compared as written, ignoring only whitespace outside string literals and
//! quoted identifiers. Anything else that differs is reported as a change, even when MySQL would
//! treat both the same: telling them apart reliably would need MySQL's full grammar, and a wrong
//! guess could hide a real change. As a result, a schema re-exported from MySQL (which rewrites
//! expressions) can show expression changes; check them by eye or ignore them in the config.

/// A form of the expression that is equal only if the two are written the same, apart from whitespace.
pub fn canonical(expression: &str) -> String {
    let mut out = String::new();
    let mut quote: Option<char> = None;
    let mut pending_space = false;
    let mut chars = expression.chars();
    while let Some(c) = chars.next() {
        if let Some(q) = quote {
            out.push(c);
            if c == '\\' && q != '`' {
                if let Some(next) = chars.next() {
                    out.push(next);
                }
            } else if c == q {
                quote = None;
            }
            continue;
        }
        if c.is_whitespace() {
            pending_space = true;
            continue;
        }
        // A space is kept only between two characters that would otherwise join into one token
        if pending_space && is_word(out.chars().last()) && is_word(Some(c)) {
            out.push(' ');
        }
        pending_space = false;
        if matches!(c, '\'' | '"' | '`') {
            quote = Some(c);
        }
        out.push(c);
    }
    out
}

fn is_word(c: Option<char>) -> bool {
    c.is_some_and(|c| c.is_alphanumeric() || matches!(c, '_' | '$' | '.' | '\'' | '"' | '`'))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn same(a: &str, b: &str) -> bool {
        canonical(a) == canonical(b)
    }

    #[test]
    fn ignores_only_whitespace() {
        assert!(same("age >= 0 AND age < 200", "age>=0  AND\n age<200"));
        assert!(same("char_length(name) > 0", "char_length( name ) >0"));
        // Inside strings, whitespace matters
        assert!(!same("name = 'a b'", "name = 'ab'"));
        // Words stay separate
        assert!(!same("a OR b", "aORb"));
    }

    #[test]
    fn reports_every_other_difference() {
        assert!(!same(
            "a > 0 OR b > 0 AND b < 10",
            "(a > 0 OR b > 0) AND b < 10"
        ));
        assert!(!same("age >= 0", "age >= 1"));
        assert!(!same("name IN ('a')", "name IN ('A')"));
        assert!(!same("\"it''s\"", "'it''s'"));
        assert!(!same("!!a", "NOT NOT a"));
        // Even rewrites that MySQL considers equal are reported (see the module comment)
        assert!(!same("age >= 0", "(`age` >= 0)"));
    }
}
