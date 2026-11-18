//! A canonical form of MySQL expressions, used to compare check constraints and generated columns.
//!
//! MySQL rewrites expressions when it stores them: `age >= 0 AND name IN ('a')` is dumped as
//! ``(`age` >= 0) and (`name` in (_utf8mb4'a'))``. To compare such expressions without missing real
//! changes, they are parsed with MySQL's operator precedence and printed as a tree, so that only
//! redundant parentheses, quoting of identifiers, letter case of keywords, whitespace and charset
//! introducers are ignored. A change in grouping such as `(a OR b) AND c` vs `a OR (b AND c)` is kept.
//!
//! An expression that can't be parsed is compared token by token, keeping its parentheses.
//! That can only cause a false positive, never hide a change.

#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
    Ident(String),
    Number(String),
    Str(String),
    Op(String),
    LParen,
    RParen,
    Comma,
    Dot,
}

/// Returns a string that is equal for two expressions only if MySQL treats them the same way
/// (as far as miglint can tell).
pub fn canonical(expression: &str) -> String {
    let Some(tokens) = tokenize(expression) else {
        return format!(
            "raw:{}",
            expression.split_whitespace().collect::<Vec<_>>().join(" ")
        );
    };
    let mut parser = Parser {
        tokens: &tokens,
        position: 0,
    };
    match parser.expression(0) {
        Some(tree) if parser.position == tokens.len() => format!("tree:{tree}"),
        _ => format!(
            "tokens:{}",
            tokens.iter().map(token_text).collect::<Vec<_>>().join(" ")
        ),
    }
}

fn token_text(token: &Token) -> String {
    match token {
        Token::Ident(s) | Token::Number(s) | Token::Op(s) => s.clone(),
        Token::Str(s) => format!("'{s}'"),
        Token::LParen => "(".into(),
        Token::RParen => ")".into(),
        Token::Comma => ",".into(),
        Token::Dot => ".".into(),
    }
}

fn tokenize(source: &str) -> Option<Vec<Token>> {
    let chars: Vec<char> = source.chars().collect();
    let mut tokens = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c.is_whitespace() {
            i += 1;
        } else if c == '`' {
            let (text, next) = quoted(&chars, i, '`')?;
            tokens.push(Token::Ident(text.to_lowercase()));
            i = next;
        } else if c == '\'' || c == '"' {
            let (text, next) = quoted(&chars, i, c)?;
            tokens.push(Token::Str(text));
            i = next;
        } else if c.is_ascii_digit() {
            let start = i;
            while i < chars.len() && (chars[i].is_ascii_alphanumeric() || chars[i] == '.') {
                i += 1;
            }
            tokens.push(Token::Number(
                chars[start..i].iter().collect::<String>().to_lowercase(),
            ));
        } else if c.is_alphabetic() || c == '_' || c == '$' {
            let start = i;
            while i < chars.len()
                && (chars[i].is_alphanumeric() || chars[i] == '_' || chars[i] == '$')
            {
                i += 1;
            }
            let word: String = chars[start..i].iter().collect::<String>().to_lowercase();
            // A charset introducer such as `_utf8mb4'a'`. `_binary` changes the comparison, so it is kept
            if word.starts_with('_') && chars.get(i) == Some(&'\'') && word != "_binary" {
                continue;
            }
            tokens.push(Token::Ident(word));
        } else if c == '(' {
            tokens.push(Token::LParen);
            i += 1;
        } else if c == ')' {
            tokens.push(Token::RParen);
            i += 1;
        } else if c == ',' {
            tokens.push(Token::Comma);
            i += 1;
        } else if c == '.' {
            tokens.push(Token::Dot);
            i += 1;
        } else {
            let rest: String = chars[i..chars.len().min(i + 3)].iter().collect();
            let operator = ["<=>", "<=", ">=", "<>", "!=", "<<", ">>", "&&", "||", ":="]
                .iter()
                .find(|op| rest.starts_with(**op))
                .map(|op| (*op).to_string())
                .or_else(|| "=<>+-*/%^&|~!".contains(c).then(|| c.to_string()))?;
            i += operator.chars().count();
            tokens.push(Token::Op(operator));
        }
    }
    Some(tokens)
}

/// The contents of a quoted string or identifier starting at `start`, and the index after it.
fn quoted(chars: &[char], start: usize, quote: char) -> Option<(String, usize)> {
    let mut text = String::new();
    let mut i = start + 1;
    while i < chars.len() {
        let c = chars[i];
        if c == '\\' && quote != '`' {
            text.push(c);
            text.push(*chars.get(i + 1)?);
            i += 2;
        } else if c == quote {
            // A doubled quote is an escaped quote
            if chars.get(i + 1) == Some(&quote) {
                text.push(c);
                text.push(c);
                i += 2;
            } else {
                return Some((text, i + 1));
            }
        } else {
            text.push(c);
            i += 1;
        }
    }
    None
}

struct Parser<'a> {
    tokens: &'a [Token],
    position: usize,
}

/// Binding power of NOT as a prefix operator: lower than comparisons, higher than AND.
const NOT_POWER: u8 = 5;
/// Operands of BETWEEN bind tighter than AND, so that `a BETWEEN 1 AND 2 AND b` works.
const BETWEEN_OPERAND_POWER: u8 = 9;

impl Parser<'_> {
    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.position)
    }

    fn peek_word(&self) -> Option<&str> {
        match self.peek() {
            Some(Token::Ident(word)) => Some(word),
            _ => None,
        }
    }

    fn next(&mut self) -> Option<Token> {
        let token = self.tokens.get(self.position).cloned();
        self.position += 1;
        token
    }

    fn expect(&mut self, token: &Token) -> Option<()> {
        (self.next()? == *token).then_some(())
    }

    fn expression(&mut self, min_power: u8) -> Option<String> {
        let mut left = self.prefix()?;
        while let Some((operator, power)) = self.infix_operator() {
            if power < min_power {
                break;
            }
            left = self.infix(left, &operator, power)?;
        }
        Some(left)
    }

    fn prefix(&mut self) -> Option<String> {
        match self.next()? {
            Token::Number(number) => Some(number),
            Token::Str(text) => Some(format!("'{text}'")),
            Token::Op(op) if op == "-" => Some(format!("(neg {})", self.expression(21)?)),
            Token::Op(op) if op == "+" => self.expression(21),
            Token::Op(op) if op == "~" => Some(format!("(bitnot {})", self.expression(21)?)),
            Token::Op(op) if op == "!" => Some(format!("(not {})", self.expression(21)?)),
            Token::LParen => {
                let first = self.expression(0)?;
                if self.peek() == Some(&Token::Comma) {
                    let mut items = vec![first];
                    while self.peek() == Some(&Token::Comma) {
                        self.next();
                        items.push(self.expression(0)?);
                    }
                    self.expect(&Token::RParen)?;
                    return Some(format!("(row {})", items.join(" ")));
                }
                self.expect(&Token::RParen)?;
                Some(first)
            }
            Token::Ident(word) => match word.as_str() {
                "not" => Some(format!("(not {})", self.expression(NOT_POWER)?)),
                "null" | "true" | "false" => Some(word),
                "binary" | "case" | "exists" | "select" | "interval" | "collate" => None,
                "_binary" => match self.next()? {
                    Token::Str(text) => Some(format!("_binary'{text}'")),
                    _ => None,
                },
                _ if self.peek() == Some(&Token::LParen) => self.call(word),
                _ => {
                    let mut name = word;
                    while self.peek() == Some(&Token::Dot) {
                        self.next();
                        match self.next()? {
                            Token::Ident(part) => name = format!("{name}.{part}"),
                            _ => return None,
                        }
                    }
                    Some(name)
                }
            },
            _ => None,
        }
    }

    fn call(&mut self, name: String) -> Option<String> {
        self.expect(&Token::LParen)?;
        let mut arguments = Vec::new();
        if self.peek() == Some(&Token::RParen) {
            self.next();
            return Some(format!("{name}()"));
        }
        if self.peek() == Some(&Token::Op("*".into())) {
            self.next();
            self.expect(&Token::RParen)?;
            return Some(format!("{name}(*)"));
        }
        loop {
            arguments.push(self.expression(0)?);
            match self.next()? {
                Token::Comma => {}
                Token::RParen => break,
                _ => return None,
            }
        }
        Some(format!("{name}({})", arguments.join(", ")))
    }

    /// The operator at the current position and its binding power, without consuming it.
    fn infix_operator(&self) -> Option<(String, u8)> {
        let operator = match self.peek()? {
            Token::Op(op) => op.clone(),
            Token::Ident(word) => word.clone(),
            _ => return None,
        };
        let power = match operator.as_str() {
            "or" | "||" => 1,
            "xor" => 2,
            "and" | "&&" => 3,
            "not" => 7, // NOT IN, NOT LIKE, NOT BETWEEN, NOT REGEXP
            "between" => 7,
            "=" | "<=>" | ">=" | ">" | "<=" | "<" | "<>" | "!=" | "is" | "like" | "regexp"
            | "rlike" | "in" => 7,
            "|" => 11,
            "&" => 13,
            "<<" | ">>" => 15,
            "+" | "-" => 17,
            "*" | "/" | "%" | "div" | "mod" => 19,
            "^" => 20,
            _ => return None,
        };
        Some((operator, power))
    }

    fn infix(&mut self, left: String, operator: &str, power: u8) -> Option<String> {
        self.next();
        let name = match operator {
            "||" => "or",
            "&&" => "and",
            "!=" => "<>",
            "mod" => "%",
            "rlike" => "regexp",
            other => other,
        };
        match name {
            "is" => {
                let negated = self.peek_word() == Some("not");
                if negated {
                    self.next();
                }
                let value = match self.next()? {
                    Token::Ident(word)
                        if ["null", "true", "false", "unknown"].contains(&word.as_str()) =>
                    {
                        word
                    }
                    _ => return None,
                };
                let op = if negated { "isnot" } else { "is" };
                Some(format!("({op} {left} {value})"))
            }
            "not" => {
                let inner = self.peek_word()?.to_string();
                let rest = self.infix(left, &inner, power)?;
                Some(format!("(not {rest})"))
            }
            "between" => {
                let low = self.expression(BETWEEN_OPERAND_POWER)?;
                if self.peek_word() != Some("and") {
                    return None;
                }
                self.next();
                let high = self.expression(BETWEEN_OPERAND_POWER)?;
                Some(format!("(between {left} {low} {high})"))
            }
            "in" => {
                self.expect(&Token::LParen)?;
                let mut items = Vec::new();
                loop {
                    items.push(self.expression(0)?);
                    match self.next()? {
                        Token::Comma => {}
                        Token::RParen => break,
                        _ => return None,
                    }
                }
                Some(format!("(in {left} ({}))", items.join(" ")))
            }
            "like" => {
                let right = self.expression(power + 1)?;
                if self.peek_word() == Some("escape") {
                    return None;
                }
                Some(format!("(like {left} {right})"))
            }
            _ => {
                let right = self.expression(power + 1)?;
                Some(format!("({name} {left} {right})"))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn same(a: &str, b: &str) -> bool {
        canonical(a) == canonical(b)
    }

    /// The right-hand sides are what MySQL 8.0.46 stored in information_schema.CHECK_CONSTRAINTS
    /// (and Ridgepole exported) for the left-hand sides.
    #[test]
    fn ignores_how_mysql_rewrites_expressions() {
        assert!(same(
            "age >= 0 AND age < 200",
            "(`age` >= 0) and (`age` < 200)"
        ));
        assert!(same(
            "name IN ('a', 'b')",
            "`name` in (_utf8mb4'a',_utf8mb4'b')"
        ));
        assert!(same(
            "(age > 0) OR (age IS NULL)",
            "(`age` > 0) or (`age` is null)"
        ));
        assert!(same("char_length(name) > 0", "char_length(`name`) > 0"));
        assert!(same("age <> 1", "`age` <> 1"));
        assert!(same("age != 1", "`age` <> 1"));
        assert!(same("age + 1", "(`age` + 1)"));
        assert!(same("a > -1", "(`a` > -(1))"));
        assert!(same(
            "a BETWEEN 1 AND 10 AND b",
            "((`a` between 1 and 10) and `b`)"
        ));
        assert!(same("NOT a = 1", "(not((`a` = 1)))"));
        assert!(same("a NOT IN (1, 2)", "(`a` not in (1,2))"));
    }

    #[test]
    fn keeps_real_changes() {
        // Grouping
        assert!(!same(
            "a > 0 OR b > 0 AND b < 10",
            "(a > 0 OR b > 0) AND b < 10"
        ));
        assert!(!same("a - (b - c)", "a - b - c"));
        // Values, operators, and string contents
        assert!(!same("age >= 0", "age >= 1"));
        assert!(!same("age >= 0", "age > 0"));
        assert!(!same("name IN ('a')", "name IN ('A')"));
        assert!(!same("name = 'abc'", "name = _binary'abc'"));
        assert!(!same("a IS NULL", "a IS NOT NULL"));
    }

    #[test]
    fn falls_back_to_tokens_keeping_parentheses() {
        // CASE isn't parsed, so parentheses are compared too
        let a = "CASE WHEN a THEN 1 END = 1";
        assert!(canonical(a).starts_with("tokens:"));
        assert!(!same(a, "(CASE WHEN a THEN 1 END) = 1"));
        assert!(same(a, "case when `a` then 1 end = 1"));
    }
}
