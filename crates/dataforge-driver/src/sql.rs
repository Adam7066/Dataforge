//! Just enough SQL lexing to cut a script into statements and to tell what
//! a statement does, without parsing it.
//!
//! The lexer knows each dialect's strings, quoted identifiers, and comments
//! (Postgres dollar quotes and nested block comments, MySQL backticks, `#`
//! comments, and backslash escapes), so a `;` inside any of them does not end
//! a statement. `BEGIN … END` blocks (MySQL routines and triggers, Postgres
//! `BEGIN ATOMIC`) are kept whole as well.

use std::ops::Range;

use dataforge_core::DbKind;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Word,
    Semicolon,
    Open,
    Close,
    /// Whitespace holding at least one empty line.
    BlankLine,
    /// Strings, quoted identifiers, operators, and other punctuation.
    Other,
}

#[derive(Debug, Clone)]
struct Token {
    kind: Kind,
    range: Range<usize>,
}

fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$' || b >= 0x80
}

/// The tokens of `sql`. Comments and plain whitespace produce none.
fn lex(sql: &str, kind: DbKind) -> Vec<Token> {
    let bytes = sql.as_bytes();
    let len = bytes.len();
    let mut tokens = Vec::new();
    let mut i = 0;
    let push = |tokens: &mut Vec<Token>, kind, range| tokens.push(Token { kind, range });

    while i < len {
        let b = bytes[i];
        let next = bytes.get(i + 1).copied();
        let start = i;
        match b {
            b' ' | b'\t' | b'\r' | b'\n' | 0x0c => {
                let mut newlines = 0;
                while i < len && matches!(bytes[i], b' ' | b'\t' | b'\r' | b'\n' | 0x0c) {
                    newlines += usize::from(bytes[i] == b'\n');
                    i += 1;
                }
                if newlines >= 2 {
                    push(&mut tokens, Kind::BlankLine, start..i);
                }
            }
            b'-' if next == Some(b'-')
                && (kind == DbKind::Postgres
                    || bytes.get(i + 2).is_none_or(|c| c.is_ascii_whitespace())) =>
            {
                i = skip_line(bytes, i);
            }
            b'#' if kind.is_mysql_family() => i = skip_line(bytes, i),
            b'/' if next == Some(b'*') => {
                i += 2;
                let mut depth = 1;
                while i < len && depth > 0 {
                    if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                        depth -= 1;
                        i += 2;
                    } else if kind == DbKind::Postgres
                        && bytes[i] == b'/'
                        && bytes.get(i + 1) == Some(&b'*')
                    {
                        depth += 1;
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
            }
            b'\'' => {
                // Postgres reads backslashes only in E'' strings.
                let escapes = match kind {
                    DbKind::MySql | DbKind::MariaDb => true,
                    DbKind::Postgres => {
                        i > 0
                            && matches!(bytes[i - 1], b'e' | b'E')
                            && (i < 2 || !is_word_byte(bytes[i - 2]))
                    }
                };
                i = skip_quoted(bytes, i, b'\'', escapes);
                push(&mut tokens, Kind::Other, start..i);
            }
            b'"' => {
                i = skip_quoted(bytes, i, b'"', kind.is_mysql_family());
                push(&mut tokens, Kind::Other, start..i);
            }
            b'`' if kind.is_mysql_family() => {
                i = skip_quoted(bytes, i, b'`', false);
                push(&mut tokens, Kind::Other, start..i);
            }
            b'$' if kind == DbKind::Postgres && (i == 0 || !is_word_byte(bytes[i - 1])) => {
                match dollar_tag(bytes, i) {
                    Some(tag_end) => {
                        let tag = &sql[i..tag_end];
                        i = match sql[tag_end..].find(tag) {
                            Some(at) => tag_end + at + tag.len(),
                            None => len,
                        };
                        push(&mut tokens, Kind::Other, start..i);
                    }
                    None => {
                        // A parameter such as `$1`.
                        i += 1;
                        while i < len && is_word_byte(bytes[i]) {
                            i += 1;
                        }
                        push(&mut tokens, Kind::Other, start..i);
                    }
                }
            }
            b';' => {
                i += 1;
                push(&mut tokens, Kind::Semicolon, start..i);
            }
            b'(' => {
                i += 1;
                push(&mut tokens, Kind::Open, start..i);
            }
            b')' => {
                i += 1;
                push(&mut tokens, Kind::Close, start..i);
            }
            b if is_word_byte(b) => {
                while i < len && is_word_byte(bytes[i]) {
                    i += 1;
                }
                push(&mut tokens, Kind::Word, start..i);
            }
            _ => {
                // Step over one whole character, so ranges stay on UTF-8
                // boundaries.
                i += 1;
                while i < len && !sql.is_char_boundary(i) {
                    i += 1;
                }
                push(&mut tokens, Kind::Other, start..i);
            }
        }
    }
    tokens
}

fn skip_line(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() && bytes[i] != b'\n' {
        i += 1;
    }
    i
}

/// The end of the quoted text starting at `i`, where a doubled quote stands
/// for itself. An unterminated quote runs to the end.
fn skip_quoted(bytes: &[u8], mut i: usize, quote: u8, backslash: bool) -> usize {
    i += 1;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' if backslash => i += 2,
            b if b == quote => {
                if bytes.get(i + 1) == Some(&quote) {
                    i += 2;
                } else {
                    return i + 1;
                }
            }
            _ => i += 1,
        }
    }
    bytes.len()
}

/// The end of a `$tag$` opening at `i`, if that is what starts there.
fn dollar_tag(bytes: &[u8], i: usize) -> Option<usize> {
    let mut j = i + 1;
    if bytes.get(j).is_some_and(|b| b.is_ascii_digit()) {
        return None;
    }
    while j < bytes.len()
        && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_' || bytes[j] >= 0x80)
    {
        j += 1;
    }
    (bytes.get(j) == Some(&b'$')).then_some(j + 1)
}

fn word<'a>(sql: &'a str, token: &Token) -> Option<&'a str> {
    (token.kind == Kind::Word).then(|| &sql[token.range.clone()])
}

/// Statements of `tokens`, as ranges of `sql` from their first token to
/// their last, leaving out the `;`. With `blank_lines`, an empty line outside
/// any parentheses or block also ends a statement.
fn statements(sql: &str, tokens: &[Token], blank_lines: bool) -> Vec<Range<usize>> {
    let mut out = Vec::new();
    let mut start: Option<usize> = None;
    let mut end = 0;
    let mut parens = 0usize;
    let mut blocks = 0usize;
    let close = |start: &mut Option<usize>, end: usize, out: &mut Vec<Range<usize>>| {
        if let Some(s) = start.take() {
            out.push(s..end);
        }
    };
    for (ix, token) in tokens.iter().enumerate() {
        match token.kind {
            Kind::Semicolon if parens == 0 && blocks == 0 => {
                close(&mut start, end, &mut out);
                continue;
            }
            Kind::BlankLine => {
                if blank_lines && parens == 0 && blocks == 0 {
                    close(&mut start, end, &mut out);
                }
                continue;
            }
            Kind::Open => parens += 1,
            Kind::Close => parens = parens.saturating_sub(1),
            Kind::Word => {
                let following = tokens[ix + 1..].iter().find(|t| t.kind != Kind::BlankLine);
                let next = following.and_then(|t| word(sql, t));
                let this = &sql[token.range.clone()];
                if (this.eq_ignore_ascii_case("BEGIN") && opens_block(next))
                    || this.eq_ignore_ascii_case("CASE")
                {
                    blocks += 1;
                } else if this.eq_ignore_ascii_case("END")
                    && !next.is_some_and(|n| {
                        ["IF", "LOOP", "WHILE", "REPEAT"]
                            .iter()
                            .any(|k| n.eq_ignore_ascii_case(k))
                    })
                {
                    blocks = blocks.saturating_sub(1);
                }
            }
            _ => {}
        }
        start.get_or_insert(token.range.start);
        end = token.range.end;
    }
    close(&mut start, end, &mut out);
    out
}

/// Whether the word after `BEGIN` makes it a block rather than the start of
/// a transaction.
fn opens_block(next: Option<&str>) -> bool {
    match next {
        None => false,
        Some(next) => ![
            "TRANSACTION",
            "WORK",
            "ISOLATION",
            "READ",
            "DEFERRABLE",
            "NOT",
        ]
        .iter()
        .any(|k| next.eq_ignore_ascii_case(k)),
    }
}

/// The statements of a script, separated by `;`, as byte ranges of `sql`.
/// Comment-only pieces are dropped.
pub fn split(sql: &str, kind: DbKind) -> Vec<Range<usize>> {
    statements(sql, &lex(sql, kind), false)
}

/// The statement the cursor at byte `cursor` is in or just after. Here an
/// empty line separates statements as well as `;`, so a scratch file of
/// queries needs no semicolons.
pub fn statement_at(sql: &str, kind: DbKind, cursor: usize) -> Option<Range<usize>> {
    let all = statements(sql, &lex(sql, kind), true);
    all.iter()
        .rev()
        .find(|range| range.start <= cursor)
        .or(all.first())
        .cloned()
}

/// Why a statement deserves a second look before it runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Risk {
    /// `UPDATE` or `DELETE` that touches every row.
    NoWhere,
    /// `DROP …`, or `ALTER … DROP …`.
    Drop,
    Truncate,
}

/// Uppercased words outside parentheses, in order.
fn top_words(sql: &str, tokens: &[Token]) -> Vec<String> {
    let mut depth = 0usize;
    let mut words = Vec::new();
    for token in tokens {
        match token.kind {
            Kind::Open => depth += 1,
            Kind::Close => depth = depth.saturating_sub(1),
            Kind::Word if depth == 0 => words.push(sql[token.range.clone()].to_ascii_uppercase()),
            _ => {}
        }
    }
    words
}

fn all_words(sql: &str, tokens: &[Token]) -> Vec<String> {
    tokens
        .iter()
        .filter_map(|t| word(sql, t))
        .map(str::to_ascii_uppercase)
        .collect()
}

/// The verb of one statement: its first word, or for `WITH …` the first
/// data verb after the common table expressions.
fn verb(top: &[String]) -> Option<&str> {
    let first = top.first()?;
    if first == "WITH" {
        return top
            .iter()
            .find(|w| {
                matches!(
                    w.as_str(),
                    "SELECT" | "INSERT" | "UPDATE" | "DELETE" | "MERGE"
                )
            })
            .map(String::as_str);
    }
    Some(first)
}

/// What makes the single statement `sql` dangerous, if anything.
pub fn risk(sql: &str, kind: DbKind) -> Option<Risk> {
    let tokens = lex(sql, kind);
    let top = top_words(sql, &tokens);
    match verb(&top)? {
        "UPDATE" | "DELETE" if !top.iter().any(|w| w == "WHERE") => Some(Risk::NoWhere),
        "DROP" => Some(Risk::Drop),
        "ALTER" if top.iter().any(|w| w == "DROP") => Some(Risk::Drop),
        "TRUNCATE" => Some(Risk::Truncate),
        _ => None,
    }
}

/// Whether the single statement `sql` only reads. This is what a read-only
/// connection lets through; the server is also told to refuse writes, so a
/// statement this misjudges still cannot change anything.
pub fn is_read_only(sql: &str, kind: DbKind) -> bool {
    const READS: &[&str] = &[
        "SELECT", "WITH", "SHOW", "EXPLAIN", "DESCRIBE", "DESC", "VALUES", "TABLE", "SET", "USE",
    ];
    // Words that make an otherwise reading statement write, or that would
    // turn the server's own read-only guard off.
    const WRITES: &[&str] = &[
        "INSERT",
        "UPDATE",
        "DELETE",
        "MERGE",
        "INTO",
        "CREATE",
        "DROP",
        "ALTER",
        "TRUNCATE",
        "GRANT",
        "REVOKE",
        "TRANSACTION",
        "WRITE",
    ];
    let tokens = lex(sql, kind);
    let words = all_words(sql, &tokens);
    let Some(first) = words.first() else {
        return true;
    };
    if !READS.contains(&first.as_str()) || words.iter().any(|w| WRITES.contains(&w.as_str())) {
        return false;
    }
    // `SET default_transaction_read_only = off` and its relatives.
    !(first == "SET" && words.iter().any(|w| w.contains("READ_ONLY")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(sql: &str, kind: DbKind) -> Vec<&str> {
        split(sql, kind).into_iter().map(|r| &sql[r]).collect()
    }

    #[test]
    fn splits_on_semicolons_outside_quotes_and_comments() {
        let sql = "SELECT ';' AS a; -- one; two\nSELECT \"x;y\" FROM t /* ; */;\n\nSELECT 3";
        assert_eq!(
            texts(sql, DbKind::Postgres),
            ["SELECT ';' AS a", "SELECT \"x;y\" FROM t", "SELECT 3"]
        );
    }

    #[test]
    fn comment_only_pieces_are_dropped() {
        assert!(split("-- nothing\n/* here */ ;;", DbKind::Postgres).is_empty());
    }

    #[test]
    fn postgres_dollar_quotes_and_nested_comments() {
        let sql = "CREATE FUNCTION f() RETURNS int AS $body$ SELECT 1; $body$ LANGUAGE sql;\n\
                   /* outer /* inner; */ still; */ SELECT $1, a$b FROM t";
        assert_eq!(
            texts(sql, DbKind::Postgres),
            [
                "CREATE FUNCTION f() RETURNS int AS $body$ SELECT 1; $body$ LANGUAGE sql",
                "SELECT $1, a$b FROM t"
            ]
        );
    }

    #[test]
    fn backslashes_escape_only_where_the_dialect_says() {
        // Postgres: a backslash is plain in '' and escapes in E''.
        let pg = r"SELECT 'a\'; SELECT E'b\';c'";
        assert_eq!(
            texts(pg, DbKind::Postgres),
            [r"SELECT 'a\'", r"SELECT E'b\';c'"]
        );
        // MySQL: always an escape; `#` and backticks quote or comment.
        let my = "SELECT 'a\\';b' # x;y\n; SELECT `c;d`";
        assert_eq!(
            texts(my, DbKind::MySql),
            ["SELECT 'a\\';b'", "SELECT `c;d`"]
        );
    }

    #[test]
    fn mysql_double_dash_needs_a_space() {
        assert_eq!(
            texts("SELECT 1--1; SELECT 2", DbKind::MySql),
            ["SELECT 1--1", "SELECT 2"]
        );
    }

    #[test]
    fn begin_end_blocks_stay_whole() {
        let sql = "CREATE TRIGGER t BEFORE INSERT ON x FOR EACH ROW BEGIN\n\
                   IF NEW.a < 0 THEN SET NEW.a = 0; END IF;\n\
                   SET NEW.b = CASE WHEN NEW.a = 0 THEN 1 ELSE 2 END;\nEND;\n\
                   BEGIN; UPDATE x SET a = 1; COMMIT;";
        let parts = texts(sql, DbKind::MySql);
        assert_eq!(parts.len(), 4, "{parts:#?}");
        assert!(parts[0].ends_with("END"));
        assert_eq!(&parts[1..], ["BEGIN", "UPDATE x SET a = 1", "COMMIT"]);
    }

    #[test]
    fn the_cursor_picks_the_statement_around_it() {
        let sql = "SELECT 1;\nSELECT 2\nFROM t;\n\nSELECT 3\n\nSELECT\n  (1\n\n)";
        let at = |offset| statement_at(sql, DbKind::Postgres, offset).map(|r| &sql[r]);
        assert_eq!(at(0), Some("SELECT 1"));
        assert_eq!(at(9), Some("SELECT 1"), "right after the semicolon");
        assert_eq!(at(sql.find("FROM").unwrap()), Some("SELECT 2\nFROM t"));
        assert_eq!(at(sql.find("SELECT 3").unwrap() + 3), Some("SELECT 3"));
        assert_eq!(
            at(sql.len()),
            Some("SELECT\n  (1\n\n)"),
            "blank line in parentheses"
        );
        assert_eq!(statement_at("  ", DbKind::Postgres, 0), None);
    }

    #[test]
    fn risky_statements() {
        let pg = DbKind::Postgres;
        assert_eq!(risk("DELETE FROM t", pg), Some(Risk::NoWhere));
        assert_eq!(
            risk("update t set a = (select 1 where true)", pg),
            Some(Risk::NoWhere)
        );
        assert_eq!(risk("DELETE FROM t WHERE id = 1", pg), None);
        assert_eq!(
            risk("WITH x AS (SELECT 1 WHERE true) DELETE FROM t", pg),
            Some(Risk::NoWhere)
        );
        assert_eq!(risk("drop table t", pg), Some(Risk::Drop));
        assert_eq!(risk("ALTER TABLE t DROP COLUMN c", pg), Some(Risk::Drop));
        assert_eq!(risk("ALTER TABLE t ADD COLUMN c int", pg), None);
        assert_eq!(risk("TRUNCATE t", pg), Some(Risk::Truncate));
        assert_eq!(risk("SELECT * FROM t", pg), None);
    }

    #[test]
    fn read_only_statements() {
        let pg = DbKind::Postgres;
        for sql in [
            "SELECT * FROM t",
            "with x as (select 1) select * from x",
            "SHOW search_path",
            "EXPLAIN SELECT 1",
            "SET search_path TO app",
            "-- just a comment",
            "SELECT 'DELETE'",
        ] {
            assert!(is_read_only(sql, pg), "{sql}");
        }
        for sql in [
            "INSERT INTO t VALUES (1)",
            "WITH d AS (DELETE FROM t RETURNING *) SELECT * FROM d",
            "EXPLAIN ANALYZE DELETE FROM t",
            "SELECT * INTO copy FROM t",
            "SELECT * FROM t FOR UPDATE",
            "SET default_transaction_read_only = off",
            "SET SESSION CHARACTERISTICS AS TRANSACTION READ WRITE",
            "BEGIN",
            "CALL p()",
        ] {
            assert!(!is_read_only(sql, pg), "{sql}");
        }
        assert!(!is_read_only(
            "SET SESSION transaction_read_only = 0",
            DbKind::MySql
        ));
        assert!(is_read_only("USE shop", DbKind::MySql));
    }
}
