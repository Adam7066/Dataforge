//! Just enough SQL lexing to cut a script into statements and to tell what
//! a statement does, without parsing it.
//!
//! The lexer knows each dialect's strings, quoted identifiers, and comments
//! (Postgres dollar quotes and nested block comments, MySQL backticks, `#`
//! comments, and backslash escapes, SQLite `[bracketed]` names), so a `;`
//! inside any of them does not end
//! a statement. `BEGIN … END` blocks (MySQL routines and triggers, Postgres
//! `BEGIN ATOMIC`, SQLite triggers) are kept whole as well.
//!
//! MySQL scripts may also change the terminator with the mysql client's
//! `DELIMITER` command, as dumps of routines and triggers do. The command
//! itself is not sent; statements then end at the new terminator.

use std::ops::Range;

use dataforge_core::DbKind;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Word,
    Semicolon,
    /// The terminator set by `DELIMITER`; it ends a statement wherever it is.
    Delimiter,
    /// A `DELIMITER …` line, which is no statement of its own.
    DelimiterCommand,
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

/// The tokens of a script, where MySQL's `DELIMITER` commands apply.
/// Comments and plain whitespace produce none.
fn lex(sql: &str, kind: DbKind) -> Vec<Token> {
    lex_with(sql, kind, true)
}

/// The tokens of one statement already cut from its script. `DELIMITER`
/// means nothing here, so a statement cannot hide its own words from
/// [`risk`] and [`is_read_only`] by declaring one of them a terminator.
fn lex_statement(sql: &str, kind: DbKind) -> Vec<Token> {
    lex_with(sql, kind, false)
}

fn lex_with(sql: &str, kind: DbKind, commands: bool) -> Vec<Token> {
    let bytes = sql.as_bytes();
    let len = bytes.len();
    let mut tokens = Vec::new();
    let mut i = 0;
    let push = |tokens: &mut Vec<Token>, kind, range| tokens.push(Token { kind, range });
    // A terminator other than `;`, set by `DELIMITER`.
    let mut delimiter: Option<&str> = None;
    let ends_here =
        |delimiter: Option<&str>, i: usize| delimiter.is_some_and(|d| sql[i..].starts_with(d));

    while i < len {
        if ends_here(delimiter, i) {
            let end = i + delimiter.map_or(0, str::len);
            push(&mut tokens, Kind::Delimiter, i..end);
            i = end;
            continue;
        }
        if commands
            && kind.is_mysql_family()
            && let Some((end, value)) = delimiter_command(sql, i, &tokens)
        {
            delimiter = (value != ";").then_some(value);
            push(&mut tokens, Kind::DelimiterCommand, i..end);
            i = end;
            continue;
        }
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
                && (!kind.is_mysql_family()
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
                    DbKind::Sqlite => false,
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
            b'`' if kind != DbKind::Postgres => {
                i = skip_quoted(bytes, i, b'`', false);
                push(&mut tokens, Kind::Other, start..i);
            }
            b'[' if kind == DbKind::Sqlite => {
                i = sql[i..].find(']').map_or(len, |at| i + at + 1);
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
                // Under another terminator, `;` is part of the statement.
                let kind = if delimiter.is_some() {
                    Kind::Other
                } else {
                    Kind::Semicolon
                };
                push(&mut tokens, kind, start..i);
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
                // `END$$` is a word and then the terminator.
                while i < len && is_word_byte(bytes[i]) && !(i > start && ends_here(delimiter, i)) {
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

/// A `DELIMITER <terminator>` command starting at `i`: its end and the new
/// terminator. Like the mysql client, it is taken only as the first thing on
/// its line, and here only where a statement would start.
fn delimiter_command<'a>(sql: &'a str, i: usize, tokens: &[Token]) -> Option<(usize, &'a str)> {
    const COMMAND: &str = "DELIMITER";
    let bytes = sql.as_bytes();
    if !sql
        .get(i..i + COMMAND.len())
        .is_some_and(|word| word.eq_ignore_ascii_case(COMMAND))
    {
        return None;
    }
    let line_start = bytes[..i]
        .iter()
        .rev()
        .find(|b| !matches!(b, b' ' | b'\t'))
        .is_none_or(|b| *b == b'\n');
    let statement_start = tokens
        .iter()
        .rev()
        .find(|t| t.kind != Kind::BlankLine)
        .is_none_or(|t| {
            matches!(
                t.kind,
                Kind::Semicolon | Kind::Delimiter | Kind::DelimiterCommand
            )
        });
    if !line_start || !statement_start {
        return None;
    }
    let mut j = i + COMMAND.len();
    if !matches!(bytes.get(j), Some(b' ' | b'\t')) {
        return None;
    }
    while matches!(bytes.get(j), Some(b' ' | b'\t')) {
        j += 1;
    }
    let value_start = j;
    while j < bytes.len() && !bytes[j].is_ascii_whitespace() {
        j += 1;
    }
    (j > value_start).then(|| (j, &sql[value_start..j]))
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
            // The user chose where statements end; trust it over counting.
            Kind::Delimiter | Kind::DelimiterCommand => {
                close(&mut start, end, &mut out);
                parens = 0;
                blocks = 0;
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
            "DEFERRED",
            "IMMEDIATE",
            "EXCLUSIVE",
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

/// Words that start a statement. Anything before the first of them is
/// block control (`BEGIN NOT ATOMIC`, `IF … THEN`, a label) rather than
/// what the statement does.
const STATEMENT_VERBS: &[&str] = &[
    "SELECT",
    "WITH",
    "INSERT",
    "REPLACE",
    "UPDATE",
    "DELETE",
    "MERGE",
    "DROP",
    "ALTER",
    "TRUNCATE",
    "CREATE",
    "RENAME",
    "GRANT",
    "REVOKE",
    "CALL",
    "SET",
    "SHOW",
    "EXPLAIN",
    "DESCRIBE",
    "DESC",
    "USE",
    "VALUES",
    "TABLE",
    "LOCK",
    "UNLOCK",
    "COMMIT",
    "ROLLBACK",
    "START",
    "DECLARE",
    "LOAD",
    "COPY",
    "VACUUM",
    "ANALYZE",
    "REINDEX",
    "CLUSTER",
    "COMMENT",
    "PRAGMA",
    "ATTACH",
    "DETACH",
    "SAVEPOINT",
    "RELEASE",
];

/// What makes `sql` dangerous, if anything. A piece cut from a script can
/// still hold several statements (a `BEGIN … END` block, or text between
/// custom `DELIMITER`s), so each is looked at.
pub fn risk(sql: &str, kind: DbKind) -> Option<Risk> {
    lex_statement(sql, kind)
        .split(|token| token.kind == Kind::Semicolon)
        .find_map(|tokens| statement_risk(sql, tokens))
}

/// What makes the one statement in `tokens` dangerous, if anything.
fn statement_risk(sql: &str, tokens: &[Token]) -> Option<Risk> {
    let top = top_words(sql, tokens);
    let start = top
        .iter()
        .position(|word| STATEMENT_VERBS.contains(&word.as_str()))?;
    let top = &top[start..];
    match verb(top)? {
        "UPDATE" | "DELETE" if !top.iter().any(|w| w == "WHERE") => Some(Risk::NoWhere),
        "DROP" => Some(Risk::Drop),
        "ALTER" if top.iter().any(|w| w == "DROP") => Some(Risk::Drop),
        "TRUNCATE" => Some(Risk::Truncate),
        // A plan that is measured runs the statement it explains, so that
        // statement's risk is the plan's.
        "EXPLAIN" | "ANALYZE" if executes_explained(&all_words(sql, tokens)) => {
            let inner = top
                .iter()
                .skip(1)
                .position(|w| EXPLAINABLE.contains(&w.as_str()))?
                + 1;
            let words = &top[inner..];
            match verb(words)? {
                "UPDATE" | "DELETE" if !words.iter().any(|w| w == "WHERE") => Some(Risk::NoWhere),
                _ => None,
            }
        }
        _ => None,
    }
}

/// Verbs `EXPLAIN` and MariaDB's `ANALYZE` take a statement of.
const EXPLAINABLE: &[&str] = &[
    "SELECT", "WITH", "INSERT", "REPLACE", "UPDATE", "DELETE", "MERGE", "VALUES", "TABLE",
];

/// Whether the `EXPLAIN` or `ANALYZE` statement of `words` runs the
/// statement it explains: `EXPLAIN ANALYZE …`, Postgres' `EXPLAIN (ANALYZE)
/// …`, and MariaDB's `ANALYZE <statement>`. `ANALYZE` alone, which only
/// gathers statistics, explains nothing and never gets here with a statement
/// after it.
fn executes_explained(words: &[String]) -> bool {
    let Some(start) = words.iter().position(|w| w == "EXPLAIN" || w == "ANALYZE") else {
        return false;
    };
    if words[start] == "ANALYZE" {
        return true;
    }
    let options = words[start + 1..]
        .iter()
        .take_while(|w| !EXPLAINABLE.contains(&w.as_str()));
    let mut options = options.peekable();
    while let Some(word) = options.next() {
        if word == "ANALYZE" {
            return !options
                .peek()
                .is_some_and(|next| matches!(next.as_str(), "FALSE" | "OFF"));
        }
    }
    false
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
    let tokens = lex_statement(sql, kind);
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

/// What a query plan of the single statement `sql` should be of.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanTarget<'a> {
    /// `sql` itself: it is no `EXPLAIN`.
    Statement,
    /// `sql` already asks for a plan (`EXPLAIN …`, `DESCRIBE SELECT …`,
    /// MariaDB's `ANALYZE …`) of this statement, its options left out.
    Explains(&'a str),
    /// `sql` asks for a plan of no statement of its own, as `EXPLAIN FOR
    /// CONNECTION 5` does, or describes a table (`DESC users`).
    Nothing,
}

/// What the plan of the single statement `sql` should be of: typed
/// `EXPLAIN` words around a statement are the user asking for the same
/// thing, so they are set aside for the plan's own.
pub fn plan_target(sql: &str, kind: DbKind) -> PlanTarget<'_> {
    let tokens = lex_statement(sql, kind);
    let mut depth = 0usize;
    // Words outside parentheses: options such as `(ANALYZE, FORMAT JSON)`
    // are inside them.
    let mut top = Vec::new();
    for token in &tokens {
        match token.kind {
            Kind::Open => depth += 1,
            Kind::Close => depth = depth.saturating_sub(1),
            Kind::Word if depth == 0 => top.push(token),
            _ => {}
        }
    }
    let Some(first) = top.first() else {
        return PlanTarget::Statement;
    };
    if !word_is(sql, first, &["EXPLAIN", "DESCRIBE", "DESC", "ANALYZE"]) {
        return PlanTarget::Statement;
    }
    match top[1..]
        .iter()
        .find(|token| word_is(sql, token, EXPLAINABLE))
    {
        Some(inner) => PlanTarget::Explains(sql[inner.range.start..].trim_end()),
        None => PlanTarget::Nothing,
    }
}

/// Words that never name a table, column, or alias, and so need quoting
/// when they are used as one.
pub const RESERVED: &[&str] = &[
    "ADD",
    "ALL",
    "ALTER",
    "AND",
    "ANY",
    "AS",
    "ASC",
    "BETWEEN",
    "BY",
    "CASE",
    "CHECK",
    "COLUMN",
    "CONSTRAINT",
    "CREATE",
    "CROSS",
    "DEFAULT",
    "DELETE",
    "DESC",
    "DISTINCT",
    "DROP",
    "ELSE",
    "END",
    "EXCEPT",
    "EXISTS",
    "FALSE",
    "FETCH",
    "FOR",
    "FOREIGN",
    "FROM",
    "FULL",
    "GRANT",
    "GROUP",
    "HAVING",
    "IN",
    "INDEX",
    "INNER",
    "INSERT",
    "INTERSECT",
    "INTO",
    "IS",
    "JOIN",
    "KEY",
    "LATERAL",
    "LEFT",
    "LIKE",
    "ILIKE",
    "LIMIT",
    "NATURAL",
    "NOT",
    "NULL",
    "OFFSET",
    "ON",
    "OR",
    "ORDER",
    "OUTER",
    "PRIMARY",
    "REFERENCES",
    "RETURNING",
    "RIGHT",
    "SELECT",
    "SET",
    "STRAIGHT_JOIN",
    "TABLE",
    "THEN",
    "TO",
    "TRUE",
    "UNION",
    "UNIQUE",
    "UPDATE",
    "USING",
    "VALUES",
    "WHEN",
    "WHERE",
    "WINDOW",
    "WITH",
];

/// Whether `word` is one of [`RESERVED`].
pub fn is_reserved(word: &str) -> bool {
    RESERVED.iter().any(|r| r.eq_ignore_ascii_case(word))
}

/// What the text at a cursor asks to be completed with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletionSite {
    /// The part of a name already typed before the cursor; a choice
    /// replaces it.
    pub word: Range<usize>,
    /// The names before the dots in `a.b.<word>`, unquoted.
    pub qualifier: Vec<String>,
    /// What fits here when there is no qualifier.
    pub wants: Wants,
    /// The tables the statement names, so their columns and aliases are
    /// known.
    pub tables: Vec<TableMention>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wants {
    /// A table, e.g. after `FROM` or `JOIN`.
    Table,
    /// A keyword, e.g. after a name, where an alias or the next clause goes.
    Keyword,
    /// A column, a table, a keyword, or a function.
    Any,
}

/// A table named in a statement, e.g. `public.users u`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableMention {
    /// The names before the table's own, unquoted: its schema or database.
    pub qualifier: Vec<String>,
    pub name: String,
    pub alias: Option<String>,
}

/// Words after which a table name goes.
const BEFORE_TABLE: &[&str] = &["FROM", "JOIN", "UPDATE", "INTO", "TABLE", "DESCRIBE"];

/// Words that start a clause, to tell what a `,` continues.
const CLAUSES: &[&str] = &[
    "SELECT",
    "FROM",
    "WHERE",
    "JOIN",
    "ON",
    "SET",
    "BY",
    "HAVING",
    "LIMIT",
    "VALUES",
    "INTO",
    "UPDATE",
    "USING",
    "RETURNING",
];

/// Stands in for the word at the cursor, so lexing tells whether the cursor
/// is in code rather than in a string or a comment.
const PROBE: &str = "__dataforge_probe__";

/// What to complete at byte `cursor` of `sql`, or `None` inside a string,
/// a comment, or a number.
pub fn completion_site(sql: &str, kind: DbKind, cursor: usize) -> Option<CompletionSite> {
    let mut cursor = cursor.min(sql.len());
    while !sql.is_char_boundary(cursor) {
        cursor -= 1;
    }
    let bytes = sql.as_bytes();
    let mut start = cursor;
    while start > 0 && (bytes[start - 1].is_ascii_alphanumeric() || bytes[start - 1] == b'_')
        || start > 0 && bytes[start - 1] >= 0x80
    {
        start -= 1;
    }
    while !sql.is_char_boundary(start) {
        start += 1;
    }
    if bytes.get(start).is_some_and(u8::is_ascii_digit) {
        return None;
    }

    let probe = format!("{} {PROBE}", &sql[..start]);
    let tokens = lex(&probe, kind);
    let last = tokens.last()?;
    if last.kind != Kind::Word || &probe[last.range.clone()] != PROBE {
        return None;
    }
    let statement = statements(&probe, &tokens, true).pop()?;
    let before: Vec<&Token> = tokens[..tokens.len() - 1]
        .iter()
        .filter(|t| t.range.start >= statement.start && t.kind != Kind::BlankLine)
        .collect();

    // `a.b.` before the word.
    let mut qualifier = Vec::new();
    let mut rest = before.as_slice();
    while let [head @ .., name, dot] = rest
        && &probe[dot.range.clone()] == "."
    {
        qualifier.push(identifier(&probe, name)?);
        rest = head;
    }
    if let [.., dot] = rest
        && &probe[dot.range.clone()] == "."
    {
        return None;
    }
    qualifier.reverse();

    let wants = match rest {
        [.., prev] if word_is(&probe, prev, BEFORE_TABLE) => Wants::Table,
        [head @ .., prev] if &probe[prev.range.clone()] == "," => match last_clause(&probe, head) {
            Some("FROM") => Wants::Table,
            _ => Wants::Any,
        },
        [.., prev] if ends_a_term(&probe, prev) => Wants::Keyword,
        _ => Wants::Any,
    };

    // Offsets in `probe` match `sql` up to the word; a statement that starts
    // at the probe starts at the word in `sql`.
    let statement_start = statement.start.min(start);
    let full = statements(sql, &lex(sql, kind), true)
        .into_iter()
        .find(|range| range.start == statement_start)
        .map_or(cursor, |range| range.end.max(cursor));
    let text = &sql[statement_start..full];
    Some(CompletionSite {
        word: start..cursor,
        qualifier,
        wants,
        tables: mentions(text, &lex_statement(text, kind)),
    })
}

fn word_is(sql: &str, token: &Token, words: &[&str]) -> bool {
    word(sql, token).is_some_and(|w| words.iter().any(|k| k.eq_ignore_ascii_case(w)))
}

/// Whether `token` ends a value or a name, so what follows is a keyword
/// (`AS`, `FROM`, `WHERE`, …) or an operator rather than another name.
fn ends_a_term(sql: &str, token: &Token) -> bool {
    let text = &sql[token.range.clone()];
    match token.kind {
        Kind::Word => !is_reserved(text) && !CLAUSES.iter().any(|c| c.eq_ignore_ascii_case(text)),
        Kind::Close => true,
        Kind::Other => text.starts_with(['\'', '"', '`', '[']),
        _ => false,
    }
}

/// The last clause keyword outside parentheses in `tokens`.
fn last_clause(sql: &str, tokens: &[&Token]) -> Option<&'static str> {
    let mut depth = 0usize;
    for token in tokens.iter().rev() {
        match token.kind {
            Kind::Close => depth += 1,
            Kind::Open if depth == 0 => return None,
            Kind::Open => depth -= 1,
            Kind::Word if depth == 0 => {
                if let Some(clause) = CLAUSES
                    .iter()
                    .find(|c| c.eq_ignore_ascii_case(&sql[token.range.clone()]))
                {
                    return Some(clause);
                }
            }
            _ => {}
        }
    }
    None
}

/// `token` as a name, unquoted, if it is one.
fn identifier(sql: &str, token: &Token) -> Option<String> {
    let text = &sql[token.range.clone()];
    match token.kind {
        // A number, not a name.
        Kind::Word if text.starts_with(|c: char| c.is_ascii_digit()) => None,
        Kind::Word => Some(text.to_owned()),
        Kind::Other => {
            let (open, close) = match text.as_bytes().first()? {
                b'"' => ('"', '"'),
                b'`' => ('`', '`'),
                b'[' => ('[', ']'),
                _ => return None,
            };
            let inner = text.strip_prefix(open)?.strip_suffix(close)?;
            Some(if open == '[' {
                inner.to_owned()
            } else {
                inner.replace(&format!("{close}{close}"), &close.to_string())
            })
        }
        _ => None,
    }
}

/// The tables `tokens` name after `FROM`, `JOIN`, `UPDATE`, `INTO`, and
/// `TABLE`, with their aliases.
fn mentions(sql: &str, tokens: &[Token]) -> Vec<TableMention> {
    let tokens: Vec<&Token> = tokens
        .iter()
        .filter(|t| t.kind != Kind::BlankLine)
        .collect();
    let mut found = Vec::new();
    let mut i = 0;
    while i < tokens.len() {
        let token = tokens[i];
        i += 1;
        if !word_is(sql, token, BEFORE_TABLE) {
            continue;
        }
        let list = word_is(sql, token, &["FROM"]);
        loop {
            if let Some(mention) = table_at(sql, &tokens, &mut i) {
                found.push(mention);
            }
            if list && tokens.get(i).is_some_and(|t| &sql[t.range.clone()] == ",") {
                i += 1;
                continue;
            }
            break;
        }
    }
    found
}

/// The table named at `tokens[*i]`, moving `*i` past it and its alias.
fn table_at(sql: &str, tokens: &[&Token], i: &mut usize) -> Option<TableMention> {
    while tokens
        .get(*i)
        .is_some_and(|t| word_is(sql, t, &["ONLY", "LATERAL", "IGNORE"]))
    {
        *i += 1;
    }
    let mut parts = Vec::new();
    loop {
        let token = tokens.get(*i)?;
        if token.kind == Kind::Word && is_reserved(&sql[token.range.clone()]) {
            break;
        }
        parts.push(identifier(sql, token)?);
        *i += 1;
        match tokens.get(*i) {
            Some(dot) if &sql[dot.range.clone()] == "." => *i += 1,
            _ => break,
        }
    }
    let name = parts.pop()?;
    if tokens.get(*i).is_some_and(|t| word_is(sql, t, &["AS"])) {
        *i += 1;
    }
    let alias = tokens.get(*i).and_then(|t| {
        let reserved = t.kind == Kind::Word && is_reserved(&sql[t.range.clone()]);
        (!reserved).then(|| identifier(sql, t)).flatten()
    });
    if alias.is_some() {
        *i += 1;
    }
    Some(TableMention {
        qualifier: parts,
        name,
        alias,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn site(sql: &str, kind: DbKind) -> Option<CompletionSite> {
        let cursor = sql.find('|').expect("a cursor");
        let sql = sql.replacen('|', "", 1);
        completion_site(&sql, kind, cursor)
    }

    fn mention(qualifier: &[&str], name: &str, alias: Option<&str>) -> TableMention {
        TableMention {
            qualifier: qualifier.iter().map(|q| q.to_string()).collect(),
            name: name.into(),
            alias: alias.map(Into::into),
        }
    }

    #[test]
    fn completion_knows_what_goes_at_the_cursor() {
        let pg = DbKind::Postgres;
        let at = site("SELECT na| FROM users", pg).unwrap();
        assert_eq!((at.word, at.wants), (7..9, Wants::Any));
        assert_eq!(at.tables, [mention(&[], "users", None)]);

        assert_eq!(site("SELECT * FROM |", pg).unwrap().wants, Wants::Table);
        assert_eq!(site("SELECT * FROM a, b|", pg).unwrap().wants, Wants::Table);
        assert_eq!(site("SELECT a, b|", pg).unwrap().wants, Wants::Any);
        assert_eq!(
            site("SELECT * FROM t JOIN |", pg).unwrap().wants,
            Wants::Table
        );
        assert_eq!(
            site("SELECT * FROM users u|", pg).unwrap().wants,
            Wants::Keyword
        );
        assert_eq!(site("SELECT id |", pg).unwrap().wants, Wants::Keyword);
        assert_eq!(
            site("SELECT * FROM t WHERE |", pg).unwrap().wants,
            Wants::Any
        );
        assert_eq!(
            site("SELECT * FROM t WHERE x IN (SELECT a, |", pg)
                .unwrap()
                .wants,
            Wants::Any
        );

        // In a string, a comment, or a number there is nothing to complete.
        assert_eq!(site("SELECT 'abc|", pg), None);
        assert_eq!(site("SELECT 1 -- abc|", pg), None);
        assert_eq!(site("SELECT /* a|", pg), None);
        assert_eq!(site("SELECT 12|", pg), None);
        assert_eq!(site("SELECT 1.|", pg), None);
        assert!(site("SELECT 1 -- x\n, a|", pg).is_some());
    }

    #[test]
    fn completion_reads_qualifiers_and_aliases() {
        let pg = DbKind::Postgres;
        let sql =
            "SELECT u.em| FROM public.users AS u JOIN \"Order Items\" oi ON oi.user_id = u.id";
        let at = site(sql, pg).unwrap();
        assert_eq!(at.qualifier, ["u"]);
        assert_eq!(
            at.tables,
            [
                mention(&["public"], "users", Some("u")),
                mention(&[], "Order Items", Some("oi")),
            ]
        );
        assert_eq!(
            site("SELECT * FROM public.|", pg).unwrap().qualifier,
            ["public"]
        );
        let my = site("SELECT `my db`.t.| FROM `my db`.t", DbKind::MySql).unwrap();
        assert_eq!(my.qualifier, ["my db", "t"]);
        assert_eq!(my.word, 17..17);
        let lite = site("SELECT [a b].| FROM [a b]", DbKind::Sqlite).unwrap();
        assert_eq!(lite.qualifier, ["a b"]);
        assert_eq!(lite.tables, [mention(&[], "a b", None)]);
    }

    #[test]
    fn completion_looks_only_at_the_statement_under_the_cursor() {
        let pg = DbKind::Postgres;
        let sql = "SELECT * FROM a;\nSELECT | FROM b WHERE x;\nSELECT * FROM c";
        let at = site(sql, pg).unwrap();
        assert_eq!(at.tables, [mention(&[], "b", None)]);
        let updated = site("UPDATE users SET n| = 1", pg).unwrap();
        assert_eq!(updated.tables, [mention(&[], "users", None)]);
        let inserted = site("INSERT INTO t (a, |) VALUES (1, 2)", pg).unwrap();
        assert_eq!(inserted.tables, [mention(&[], "t", None)]);
        // A statement that starts with a word of several bytes.
        for sql in ["中|", "é|", "SELECT 1;\n中文|", "SELECT 1;\n中文| FROM t"] {
            let at = site(sql, pg).unwrap();
            assert_eq!(at.word.start, sql.find(|c: char| !c.is_ascii()).unwrap());
        }
        let new = site("SELECT 1;\n|", pg).unwrap();
        assert!(new.tables.is_empty());
        assert_eq!(new.wants, Wants::Any);
    }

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
    fn sqlite_names_strings_and_triggers() {
        let sql = "SELECT [a;b], `c;d`, 'e\\', 'f;g' FROM t--x;y\n;\n\
                   CREATE TRIGGER tr AFTER INSERT ON t BEGIN \
                   UPDATE n SET c = c + 1; DELETE FROM q; END;\n\
                   BEGIN IMMEDIATE; SELECT 1; END;";
        assert_eq!(
            texts(sql, DbKind::Sqlite),
            [
                "SELECT [a;b], `c;d`, 'e\\', 'f;g' FROM t",
                "CREATE TRIGGER tr AFTER INSERT ON t BEGIN \
                 UPDATE n SET c = c + 1; DELETE FROM q; END",
                "BEGIN IMMEDIATE",
                "SELECT 1",
                "END",
            ]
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
    fn mysql_delimiter_changes_the_terminator() {
        let sql = "DROP PROCEDURE IF EXISTS p;\n\
                   DELIMITER //\n\
                   CREATE PROCEDURE p()\nBEGIN\n  SELECT 1;\n  SELECT ';//';\nEND //\n\
                   delimiter $$\n\
                   CREATE TRIGGER t BEFORE INSERT ON x FOR EACH ROW SET NEW.a = 1; SELECT 2$$\n\
                   CREATE FUNCTION f() RETURNS INT RETURN 1$$\n\
                   DELIMITER ;\n\
                   CALL p(); SELECT 3";
        assert_eq!(
            texts(sql, DbKind::MySql),
            [
                "DROP PROCEDURE IF EXISTS p",
                "CREATE PROCEDURE p()\nBEGIN\n  SELECT 1;\n  SELECT ';//';\nEND",
                "CREATE TRIGGER t BEFORE INSERT ON x FOR EACH ROW SET NEW.a = 1; SELECT 2",
                "CREATE FUNCTION f() RETURNS INT RETURN 1",
                "CALL p()",
                "SELECT 3",
            ]
        );
        // The cursor inside the routine picks all of it.
        let body = sql.find("SELECT 1").unwrap();
        let at = statement_at(sql, DbKind::MySql, body).map(|r| &sql[r]);
        assert!(at.is_some_and(|s| s.starts_with("CREATE PROCEDURE") && s.ends_with("END")));
    }

    #[test]
    fn delimiter_is_a_command_only_where_a_statement_starts() {
        // A column named `delimiter` mid-statement, and Postgres, which has
        // no such command.
        let sql = "SELECT a,\ndelimiter FROM t; SELECT 2";
        assert_eq!(
            texts(sql, DbKind::MySql),
            ["SELECT a,\ndelimiter FROM t", "SELECT 2"]
        );
        assert_eq!(
            texts("DELIMITER //\nSELECT 1//", DbKind::Postgres),
            ["DELIMITER //\nSELECT 1//"]
        );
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
        assert_eq!(risk("SELECT * FROM t FOR UPDATE", pg), None);
        assert_eq!(
            risk(
                "INSERT INTO t VALUES (1) ON CONFLICT (id) DO UPDATE SET a = 1",
                pg
            ),
            None
        );
    }

    #[test]
    fn measured_plans_carry_the_risk_of_what_they_run() {
        let pg = DbKind::Postgres;
        let my = DbKind::MySql;
        let maria = DbKind::MariaDb;
        assert_eq!(
            risk("EXPLAIN ANALYZE DELETE FROM t", pg),
            Some(Risk::NoWhere)
        );
        assert_eq!(
            risk("explain (analyze, buffers) update t set a = 1", pg),
            Some(Risk::NoWhere)
        );
        assert_eq!(
            risk("EXPLAIN (FORMAT JSON, ANALYZE true) DELETE FROM t", pg),
            Some(Risk::NoWhere)
        );
        assert_eq!(
            risk("EXPLAIN ANALYZE WITH x AS (SELECT 1) DELETE FROM t", pg),
            Some(Risk::NoWhere)
        );
        assert_eq!(
            risk("EXPLAIN ANALYZE DELETE FROM t", my),
            Some(Risk::NoWhere)
        );
        assert_eq!(risk("ANALYZE DELETE FROM t", maria), Some(Risk::NoWhere));
        assert_eq!(
            risk("ANALYZE FORMAT=JSON UPDATE t SET a = 1", maria),
            Some(Risk::NoWhere)
        );

        // Not run, or run with a WHERE.
        assert_eq!(risk("EXPLAIN DELETE FROM t", pg), None);
        assert_eq!(risk("EXPLAIN (ANALYZE false) DELETE FROM t", pg), None);
        assert_eq!(risk("EXPLAIN (ANALYZE off) DELETE FROM t", pg), None);
        assert_eq!(risk("EXPLAIN ANALYZE DELETE FROM t WHERE id = 1", pg), None);
        assert_eq!(risk("EXPLAIN ANALYZE SELECT * FROM t", pg), None);
        assert_eq!(
            risk("EXPLAIN QUERY PLAN DELETE FROM t", DbKind::Sqlite),
            None
        );
        // Statistics, not a plan.
        assert_eq!(risk("ANALYZE t", pg), None);
        assert_eq!(risk("ANALYZE TABLE t", maria), None);
    }

    #[test]
    fn typed_explains_give_their_statement() {
        let pg = DbKind::Postgres;
        let my = DbKind::MySql;
        let target = |sql, kind| plan_target(sql, kind);
        assert_eq!(target("SELECT 1", pg), PlanTarget::Statement);
        assert_eq!(target("-- note\nSELECT 1", pg), PlanTarget::Statement);
        assert_eq!(target("ANALYZE users", pg), PlanTarget::Nothing);
        for (sql, kind) in [
            ("EXPLAIN SELECT * FROM t", pg),
            ("explain analyze verbose SELECT * FROM t", pg),
            (
                "EXPLAIN (ANALYZE, BUFFERS, FORMAT JSON) SELECT * FROM t",
                pg,
            ),
            ("/* why */ EXPLAIN\n  SELECT * FROM t", pg),
            ("EXPLAIN FORMAT=JSON SELECT * FROM t", my),
            ("EXPLAIN ANALYZE FORMAT = TREE SELECT * FROM t", my),
            ("DESCRIBE SELECT * FROM t", my),
            ("ANALYZE FORMAT=JSON SELECT * FROM t", DbKind::MariaDb),
            ("EXPLAIN QUERY PLAN SELECT * FROM t", DbKind::Sqlite),
        ] {
            assert_eq!(
                target(sql, kind),
                PlanTarget::Explains("SELECT * FROM t"),
                "{sql}"
            );
        }
        assert_eq!(
            target("EXPLAIN WITH x AS (SELECT 1) DELETE FROM t  ", pg),
            PlanTarget::Explains("WITH x AS (SELECT 1) DELETE FROM t")
        );
        assert_eq!(target("EXPLAIN FOR CONNECTION 5", my), PlanTarget::Nothing);
        assert_eq!(target("DESC users", my), PlanTarget::Nothing);
    }

    #[test]
    fn every_statement_in_a_piece_is_checked() {
        let my = DbKind::MySql;
        let maria = DbKind::MariaDb;
        // Text between custom delimiters is one piece.
        assert_eq!(risk("SELECT 1; DROP TABLE t", my), Some(Risk::Drop));
        // An anonymous block runs at once.
        assert_eq!(
            risk("BEGIN NOT ATOMIC SELECT 1; DELETE FROM t; END", maria),
            Some(Risk::NoWhere)
        );
        assert_eq!(
            risk("lbl: BEGIN IF done THEN TRUNCATE t; END IF; END", maria),
            Some(Risk::Truncate)
        );
        assert_eq!(
            risk(
                "BEGIN NOT ATOMIC DECLARE n INT; DELETE FROM t WHERE id = n; END",
                maria
            ),
            None
        );
        assert_eq!(
            risk(
                "INSERT INTO t VALUES (1) ON DUPLICATE KEY UPDATE a = 1; SELECT 1",
                my
            ),
            None
        );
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
        assert!(!is_read_only("PRAGMA user_version = 1", DbKind::Sqlite));
    }

    #[test]
    fn a_statement_cannot_declare_its_own_delimiter() {
        // A `DELIMITER` inside one statement would turn its words into
        // terminators; the checks read them as words.
        let sql = "SELECT 1;\nDELIMITER DROP\nDROP TABLE t";
        assert!(!is_read_only(sql, DbKind::MySql));
        assert_eq!(risk(sql, DbKind::MySql), Some(Risk::Drop));
    }
}
