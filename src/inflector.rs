//! English inflections, ported from ActiveSupport 8.1 (`active_support/inflections.rb`).
//!
//! Rails infers table names (`pluralize`) and foreign key columns (`singularize`) with these rules,
//! so they are copied as is instead of being approximated. Rules are tried from the last defined,
//! and the first one that matches wins, as in `ActiveSupport::Inflector.apply_inflections`.

use std::sync::LazyLock;

use regex::Regex;

struct Rules {
    plurals: Vec<(Regex, &'static str)>,
    singulars: Vec<(Regex, &'static str)>,
    uncountable: Regex,
}

const PLURALS: &[(&str, &str)] = &[
    (r"$", "s"),
    (r"(?i)s$", "s"),
    (r"(?i)^(ax|test)is$", "${1}es"),
    (r"(?i)(octop|vir)us$", "${1}i"),
    (r"(?i)(octop|vir)i$", "${1}i"),
    (r"(?i)(alias|status)$", "${1}es"),
    (r"(?i)(bu)s$", "${1}ses"),
    (r"(?i)(buffal|tomat)o$", "${1}oes"),
    (r"(?i)([ti])um$", "${1}a"),
    (r"(?i)([ti])a$", "${1}a"),
    (r"(?i)sis$", "ses"),
    (r"(?i)(?:([^f])fe|([lr])f)$", "${1}${2}ves"),
    (r"(?i)(hive)$", "${1}s"),
    (r"(?i)([^aeiouy]|qu)y$", "${1}ies"),
    (r"(?i)(x|ch|ss|sh)$", "${1}es"),
    (r"(?i)(matr|vert|ind)(?:ix|ex)$", "${1}ices"),
    (r"(?i)^(m|l)ouse$", "${1}ice"),
    (r"(?i)^(m|l)ice$", "${1}ice"),
    (r"(?i)^(ox)$", "${1}en"),
    (r"(?i)^(oxen)$", "${1}"),
    (r"(?i)(quiz)$", "${1}zes"),
];

const SINGULARS: &[(&str, &str)] = &[
    (r"(?i)s$", ""),
    (r"(?i)(ss)$", "${1}"),
    (r"(?i)(n)ews$", "${1}ews"),
    (r"(?i)([ti])a$", "${1}um"),
    (
        r"(?i)((a)naly|(b)a|(d)iagno|(p)arenthe|(p)rogno|(s)ynop|(t)he)(sis|ses)$",
        "${1}sis",
    ),
    (r"(?i)(^analy)(sis|ses)$", "${1}sis"),
    (r"(?i)([^f])ves$", "${1}fe"),
    (r"(?i)(hive)s$", "${1}"),
    (r"(?i)(tive)s$", "${1}"),
    (r"(?i)([lr])ves$", "${1}f"),
    (r"(?i)([^aeiouy]|qu)ies$", "${1}y"),
    (r"(?i)(s)eries$", "${1}eries"),
    (r"(?i)(m)ovies$", "${1}ovie"),
    (r"(?i)(x|ch|ss|sh)es$", "${1}"),
    (r"(?i)^(m|l)ice$", "${1}ouse"),
    (r"(?i)(bus)(es)?$", "${1}"),
    (r"(?i)(o)es$", "${1}"),
    (r"(?i)(shoe)s$", "${1}"),
    (r"(?i)(cris|test)(is|es)$", "${1}is"),
    (r"(?i)^(a)x[ie]s$", "${1}xis"),
    (r"(?i)(octop|vir)(us|i)$", "${1}us"),
    (r"(?i)(alias|status)(es)?$", "${1}"),
    (r"(?i)^(ox)en", "${1}"),
    (r"(?i)(vert|ind)ices$", "${1}ex"),
    (r"(?i)(matr)ices$", "${1}ix"),
    (r"(?i)(quiz)zes$", "${1}"),
    (r"(?i)(database)s$", "${1}"),
];

/// `inflect.irregular(singular, plural)`. All of them share the first letter of both forms.
const IRREGULARS: &[(&str, &str)] = &[
    ("person", "people"),
    ("man", "men"),
    ("child", "children"),
    ("sex", "sexes"),
    ("move", "moves"),
    ("zombie", "zombies"),
];

const UNCOUNTABLES: &[&str] = &[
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

static RULES: LazyLock<Rules> = LazyLock::new(|| {
    let compile = |pattern: &str| Regex::new(pattern).expect("inflection rules are valid regexes");
    let mut plurals: Vec<(Regex, &'static str)> = PLURALS
        .iter()
        .map(|(pattern, replacement)| (compile(pattern), *replacement))
        .collect();
    let mut singulars: Vec<(Regex, &'static str)> = SINGULARS
        .iter()
        .map(|(pattern, replacement)| (compile(pattern), *replacement))
        .collect();
    // Same as `Inflections#irregular` when both forms start with the same letter
    for (singular, plural) in IRREGULARS {
        let (s0, srest) = singular.split_at(1);
        let (p0, prest) = plural.split_at(1);
        let plural_replacement: &'static str = Box::leak(format!("${{1}}{prest}").into_boxed_str());
        let singular_replacement: &'static str =
            Box::leak(format!("${{1}}{srest}").into_boxed_str());
        plurals.push((compile(&format!("(?i)({s0}){srest}$")), plural_replacement));
        plurals.push((compile(&format!("(?i)({p0}){prest}$")), plural_replacement));
        singulars.push((
            compile(&format!("(?i)({s0}){srest}$")),
            singular_replacement,
        ));
        singulars.push((
            compile(&format!("(?i)({p0}){prest}$")),
            singular_replacement,
        ));
    }
    // Rules defined later take precedence
    plurals.reverse();
    singulars.reverse();
    let uncountable = compile(&format!(r"(?i)\b(?:{})$", UNCOUNTABLES.join("|")));
    Rules {
        plurals,
        singulars,
        uncountable,
    }
});

/// `"user".pluralize` -> `"users"`.
pub fn pluralize(word: &str) -> String {
    apply(word, &RULES.plurals)
}

/// `"users".singularize` -> `"user"`.
pub fn singularize(word: &str) -> String {
    apply(word, &RULES.singulars)
}

fn apply(word: &str, rules: &[(Regex, &str)]) -> String {
    if word.is_empty() || RULES.uncountable.is_match(word) {
        return word.to_string();
    }
    for (rule, replacement) in rules {
        if rule.is_match(word) {
            return rule.replace(word, *replacement).into_owned();
        }
    }
    word.to_string()
}

/// `"Admin::OrderItem".underscore` -> `"admin/order_item"` (without acronym support).
pub fn underscore(name: &str) -> String {
    let chars: Vec<char> = name.replace("::", "/").chars().collect();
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
        out.push(if c == '-' {
            '_'
        } else {
            c.to_ascii_lowercase()
        });
    }
    out
}

/// `"Admin::User".demodulize` -> `"User"`.
pub fn demodulize(name: &str) -> &str {
    name.rsplit_once("::").map_or(name, |(_, last)| last)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Expected values were produced by ActiveSupport 8.1.4.1 (`"x".pluralize` / `.singularize`).
    #[test]
    fn matches_active_support() {
        let cases = [
            ("user", "users"),
            ("person", "people"),
            ("sales_person", "sales_people"),
            ("salesperson", "salespeople"),
            ("woman", "women"),
            ("human", "humen"),
            ("child", "children"),
            ("grandchild", "grandchildren"),
            ("category", "categories"),
            ("day", "days"),
            ("soliloquy", "soliloquies"),
            ("address", "addresses"),
            ("status", "statuses"),
            ("box", "boxes"),
            ("analysis", "analyses"),
            ("axis", "axes"),
            ("knife", "knives"),
            ("shelf", "shelves"),
            ("medium", "media"),
            ("media", "media"),
            ("datum", "data"),
            ("data", "data"),
            ("metadata", "metadata"),
            ("criteria", "criteria"),
            ("quota", "quota"),
            ("mouse", "mice"),
            ("ox", "oxen"),
            ("tomato", "tomatoes"),
            ("equipment", "equipment"),
            ("company_information", "company_informations"),
            ("bus", "buses"),
            ("quiz", "quizzes"),
            ("matrix", "matrices"),
            ("users", "users"),
        ];
        for (singular, plural) in cases {
            assert_eq!(pluralize(singular), plural, "pluralize {singular}");
        }
        let singulars = [
            ("users", "user"),
            ("people", "person"),
            ("teams", "team"),
            ("categories", "category"),
            ("media", "medium"),
            ("statuses", "status"),
            ("addresses", "address"),
            ("mice", "mouse"),
            ("oxen", "ox"),
            ("analyses", "analysis"),
            ("news", "news"),
            ("databases", "database"),
            ("user", "user"),
            ("series", "series"),
        ];
        for (plural, singular) in singulars {
            assert_eq!(singularize(plural), singular, "singularize {plural}");
        }
    }

    #[test]
    fn underscores_and_demodulizes() {
        assert_eq!(underscore("Admin::OrderItem"), "admin/order_item");
        assert_eq!(underscore("HTMLPage"), "html_page");
        assert_eq!(underscore("Oauth2Token"), "oauth2_token");
        assert_eq!(demodulize("Admin::User"), "User");
        assert_eq!(demodulize("User"), "User");
    }
}
