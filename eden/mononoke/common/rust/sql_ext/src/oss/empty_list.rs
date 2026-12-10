/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! Empty `>list` parameters on a stock MySQL server.
//!
//! A list parameter is rendered as `(v1, v2, ...)`, so an empty one becomes
//! `x IN ()`. SQLite evaluates that to false; MySQL rejects the statement.
//! `mononoke_queries!` therefore does not send a statement to a stock MySQL
//! server when it can tell from the text that an empty list leaves it with no
//! rows to return or change, and answers with that directly.
//!
//! The test is deliberately narrow. Anything it does not recognise is sent
//! as it is, and the caller has to keep empty lists away from it.
//! `tools/mysql_schema/check_queries.py` applies the same rules to every
//! query in the tree and fails for one that is neither recognised nor
//! recorded as reviewed; keep the two in step.

use sql::Connection as SqlConnection;
use sql::Transaction as SqlTransaction;

use crate::Connection;
use crate::Transaction;

/// Aggregates return a row for an empty input unless there is a `GROUP BY`.
const AGGREGATES: &[&str] = &[
    "ANY_VALUE",
    "AVG",
    "BIT_AND",
    "BIT_OR",
    "BIT_XOR",
    "COUNT",
    "GROUP_CONCAT",
    "JSON_ARRAYAGG",
    "JSON_OBJECTAGG",
    "MAX",
    "MIN",
    "STD",
    "STDDEV",
    "SUM",
    "VARIANCE",
];

/// With any of these a false `IN ()` need not make the whole condition false.
const NOT_A_PLAIN_CONJUNCTION: &[&str] = &[
    "CASE",
    "COALESCE",
    "EXCEPT",
    "EXISTS",
    "IF",
    "IFNULL",
    "INTERSECT",
    "LEFT",
    "OR",
    "OUTER",
    "RIGHT",
    "UNION",
    "WITH",
    "XOR",
];

/// Words (upper case), `{placeholders}` and punctuation, without comments
/// and with every quoted string or name collapsed to `''`.
fn tokens(sql: &str) -> Vec<String> {
    let chars: Vec<char> = sql.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let next = chars.get(i + 1).copied();
        if c.is_whitespace() {
            i += 1;
        } else if c == '-' && next == Some('-') {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
        } else if c == '/' && next == Some('*') {
            i += 2;
            while i < chars.len() && !(chars[i] == '*' && chars.get(i + 1) == Some(&'/')) {
                i += 1;
            }
            i += 2;
        } else if c == '\'' || c == '"' || c == '`' {
            i += 1;
            while i < chars.len() {
                if chars[i] == '\\' {
                    i += 2;
                } else if chars[i] == c {
                    i += 1;
                    if chars.get(i) != Some(&c) {
                        break;
                    }
                    i += 1;
                } else {
                    i += 1;
                }
            }
            out.push("''".to_string());
        } else if c == '{' {
            let start = i;
            while i < chars.len() && chars[i] != '}' {
                i += 1;
            }
            i += 1;
            out.push(chars[start..i.min(chars.len())].iter().collect());
        } else if c.is_alphanumeric() || c == '_' {
            let start = i;
            while i < chars.len() && (chars[i].is_alphanumeric() || chars[i] == '_') {
                i += 1;
            }
            let word: String = chars[start..i].iter().collect();
            out.push(word.to_uppercase());
        } else {
            out.push(c.to_string());
            i += 1;
        }
    }
    out
}

/// Whether `sql` returns and changes no rows when the lists named in `empty`
/// have no elements. Empty names in `empty` are ignored. `false` means "not
/// known", not "it does".
pub fn empty_lists_mean_no_rows(sql: &str, empty: &[&str]) -> bool {
    let placeholders: Vec<String> = empty
        .iter()
        .filter(|name| !name.is_empty())
        .map(|name| format!("{{{name}}}"))
        .collect();
    if placeholders.is_empty() {
        return false;
    }
    let toks = tokens(sql);
    let count = |word: &str| toks.iter().filter(|tok| *tok == word).count();
    let is_select = match toks.first().map(String::as_str) {
        Some("SELECT") => true,
        Some("UPDATE" | "DELETE") => false,
        _ => return false,
    };
    // One statement level: no subqueries, so a single WHERE that applies to
    // every row the statement could touch.
    if count("SELECT") != usize::from(is_select) || count("WHERE") != 1 {
        return false;
    }
    if toks
        .iter()
        .any(|tok| NOT_A_PLAIN_CONJUNCTION.contains(&tok.as_str()))
    {
        return false;
    }
    for (i, tok) in toks.iter().enumerate() {
        if tok != "NOT" {
            continue;
        }
        let next = toks.get(i + 1).map(String::as_str);
        // A negated group, or `NOT IN ()`, which is true.
        if next == Some("(")
            || (next == Some("IN") && toks.get(i + 2).is_some_and(|tok| placeholders.contains(tok)))
        {
            return false;
        }
    }
    if is_select && count("GROUP") == 0 {
        let aggregate_call = toks.windows(2).any(|pair| {
            AGGREGATES.contains(&pair[0].as_str()) && pair[1] == "("
        });
        if aggregate_call {
            return false;
        }
    }
    // The condition is a conjunction, so one `x IN ()` in it settles it.
    let where_at = toks.iter().position(|tok| tok == "WHERE").unwrap_or(0);
    toks.iter()
        .enumerate()
        .any(|(i, tok)| i > where_at && placeholders.contains(tok) && toks[i - 1] == "IN")
}

impl Connection {
    /// Whether this is a connection to a stock MySQL server.
    pub fn is_stock_mysql(&self) -> bool {
        matches!(self.inner, SqlConnection::OssMysql(_))
    }
}

impl Transaction {
    /// Whether this is a transaction on a stock MySQL server.
    pub fn is_stock_mysql(&self) -> bool {
        matches!(self.inner, SqlTransaction::OssMysql(_))
    }
}

#[cfg(test)]
mod tests {
    use mononoke_macros::mononoke;

    use super::*;

    #[mononoke::test]
    fn plain_conjunctions_are_recognised() {
        for sql in [
            "SELECT a FROM t WHERE repo_id = {repo_id} AND a IN {ids}",
            "select a, b from t force index (i) where a in {ids} and b in {kinds} order by a limit {n}",
            "SELECT a FROM t JOIN u ON t.x = u.x WHERE t.a IN {ids} AND u.b IS NOT NULL",
            "SELECT status, COUNT(*) FROM t WHERE repo_id IN {ids} AND kind NOT IN ('a', 'b') GROUP BY status",
            "SELECT a FROM t WHERE a IN {ids} AND b NOT IN {others}",
            "UPDATE t SET b = {b} WHERE a IN {ids} -- or not",
            "DELETE FROM t WHERE repo_id = {repo_id} AND name IN {ids} AND note <> 'x OR y'",
        ] {
            assert!(empty_lists_mean_no_rows(sql, &["ids"]), "{sql}");
        }
        // Lists that are not empty do not matter.
        assert!(empty_lists_mean_no_rows(
            "SELECT a FROM t WHERE a IN {ids} AND b IN {kinds}",
            &["", "kinds"]
        ));
    }

    #[mononoke::test]
    fn anything_else_is_left_alone() {
        for sql in [
            "SELECT a FROM t WHERE a IN {ids} OR b = 1",
            "SELECT a FROM t WHERE a NOT IN {ids}",
            "SELECT a FROM t WHERE NOT (a IN {ids} AND b = 1)",
            "SELECT COUNT(*) FROM t WHERE a IN {ids}",
            "SELECT MAX(a) FROM t WHERE a IN {ids}",
            "SELECT a FROM t WHERE a IN {ids} UNION SELECT a FROM u WHERE b = 1",
            "SELECT a FROM t WHERE b IN (SELECT b FROM u WHERE a IN {ids})",
            "SELECT a FROM t LEFT JOIN u ON u.a = t.a WHERE t.a IN {ids}",
            "SELECT a, b IN {ids} FROM t WHERE c = 1",
            "SELECT a FROM t WHERE CASE WHEN a IN {ids} THEN 0 ELSE 1 END = 1",
            "WITH c AS (SELECT a FROM t WHERE a IN {ids}) SELECT a FROM c",
            "INSERT INTO t (a) SELECT a FROM u WHERE a IN {ids}",
            "UPDATE t SET b = (SELECT 1) WHERE a IN {ids}",
            "SELECT a FROM t WHERE a IN {other}",
        ] {
            assert!(!empty_lists_mean_no_rows(sql, &["ids"]), "{sql}");
        }
        assert!(!empty_lists_mean_no_rows(
            "SELECT a FROM t WHERE a IN {ids}",
            &[]
        ));
        assert!(!empty_lists_mean_no_rows(
            "SELECT a FROM t WHERE a IN {ids}",
            &[""]
        ));
    }

    #[mononoke::test]
    fn quoted_text_and_comments_are_not_keywords() {
        assert_eq!(
            tokens("SELECT `or` /* OR */ FROM t WHERE a = 'it''s OR' -- UNION\n AND b IN {b}"),
            ["SELECT", "''", "FROM", "T", "WHERE", "A", "=", "''", "AND", "B", "IN", "{b}"]
        );
    }
}
