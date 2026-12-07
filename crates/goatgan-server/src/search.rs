//! The search language of `GET /api/search` (docs/architecture.md 5.2):
//! comparisons joined by `and`, `or`, `not` and
//! parentheses, e.g. `group == com.acme and version ~= 1.* and type != snapshot`.
//!
//! ```text
//! query   := or
//! or      := and ("or" and)*
//! and     := not (["and"] not)*      two comparisons side by side = and
//! not     := "not" not | primary
//! primary := "(" or ")" | FIELD OP VALUE
//! OP      := == | != | ~= (glob) | !~ | > | >= | < | <=
//! ```
//!
//! Values are quoted (`'…'`, `"…"`, backslash escapes) or bare words. Globs
//! take `*` (any run) and `?` (one character). Text compares without case.
//! `>`… apply to `created` and `updated` only, whose values are dates
//! (`2026-01-31`, `2026-01-31T12:00:00Z`) or Unix seconds; a date alone is
//! midnight UTC.
//!
//! A query has at most [`MAX_TOKENS`] tokens and nests `(` and `not` at most
//! [`MAX_DEPTH`] deep, which bounds the recursion of the parser and of the
//! walks over the tree it builds. It compares `file` at most
//! [`MAX_FILE_TERMS`] times: each is a subquery over every file of every
//! listed version.
//!
//! The parser builds SQL over `project_versions v JOIN projects p JOIN
//! repositories r` with every value bound as a parameter.

use std::fmt;

use goatgan_formats::project::ReleaseType;
use serde::Serialize;

use crate::db::sql::{like_escape, Arg, Dialect};

/// Tokens (words, values, operators, parentheses) in one query.
pub const MAX_TOKENS: usize = 512;

/// Levels of `(` and `not` inside one another.
pub const MAX_DEPTH: usize = 64;

/// Comparisons of the `file` field in one query.
pub const MAX_FILE_TERMS: usize = 8;

/// A query the parser refused, with the character span at fault.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ParseError {
    pub error: String,
    pub start: usize,
    pub end: usize,
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} at {}..{}", self.error, self.start, self.end)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Field {
    Repository,
    Format,
    Project,
    Scope,
    Name,
    Description,
    License,
    Version,
    ReleaseType,
    Created,
    Updated,
    File,
}

/// Names and aliases, as `GET /api/search/fields` lists them.
pub const FIELDS: &[(Field, &[&str])] = &[
    (Field::Repository, &["repository", "repo"]),
    (Field::Format, &["format"]),
    (Field::Project, &["project", "key", "project_key"]),
    (Field::Scope, &["scope", "group", "groupid"]),
    (Field::Name, &["name", "artifact", "artifactid"]),
    (Field::Description, &["description"]),
    (Field::License, &["license"]),
    (Field::Version, &["version"]),
    (Field::ReleaseType, &["type", "release_type", "releasetype"]),
    (Field::Created, &["created", "created_at"]),
    (Field::Updated, &["updated", "updated_at"]),
    (Field::File, &["file", "path"]),
];

impl Field {
    fn parse(s: &str) -> Option<Self> {
        let s = s.to_ascii_lowercase();
        FIELDS
            .iter()
            .find(|(_, names)| names.contains(&s.as_str()))
            .map(|(f, _)| *f)
    }

    pub fn name(self) -> &'static str {
        FIELDS.iter().find(|(f, _)| *f == self).unwrap().1[0]
    }

    pub fn orderable(self) -> bool {
        matches!(self, Field::Created | Field::Updated)
    }

    fn column(self) -> &'static str {
        match self {
            Field::Repository => "r.name",
            Field::Format => "r.format",
            Field::Project => "p.project_key",
            Field::Scope => "p.scope",
            Field::Name => "p.name",
            Field::Description => "p.description",
            Field::License => "p.license",
            Field::Version => "v.version",
            Field::ReleaseType => "v.release_type",
            Field::Created => "v.created_at",
            Field::Updated => "v.updated_at",
            Field::File => "a.path",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    Eq,
    Ne,
    Glob,
    NotGlob,
    Gt,
    Ge,
    Lt,
    Le,
}

impl Op {
    fn ordered(self) -> bool {
        matches!(self, Op::Gt | Op::Ge | Op::Lt | Op::Le)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Expr {
    And(Box<Expr>, Box<Expr>),
    Or(Box<Expr>, Box<Expr>),
    Not(Box<Expr>),
    Cmp(Field, Op, Value),
    /// Free text: in the key, name or description (`text=`).
    Text(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Value {
    Text(String),
    Time(i64),
}

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    Word(String),
    Quoted(String),
    Op(Op),
    Open,
    Close,
}

struct Lexed {
    tok: Tok,
    start: usize,
    end: usize,
}

fn err(error: impl Into<String>, start: usize, end: usize) -> ParseError {
    ParseError {
        error: error.into(),
        start,
        end,
    }
}

fn bare(c: char) -> bool {
    c.is_alphanumeric() || "_-.*?/:@+~".contains(c)
}

fn lex(s: &str) -> Result<Vec<Lexed>, ParseError> {
    let cs: Vec<char> = s.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < cs.len() {
        let c = cs[i];
        let start = i;
        if c.is_whitespace() {
            i += 1;
            continue;
        }
        if out.len() == MAX_TOKENS {
            return Err(err(
                format!("query is longer than {MAX_TOKENS} tokens"),
                start,
                cs.len(),
            ));
        }
        let two: String = cs[i..(i + 2).min(cs.len())].iter().collect();
        let op = match two.as_str() {
            "==" => Some((Op::Eq, 2)),
            "!=" => Some((Op::Ne, 2)),
            "~=" => Some((Op::Glob, 2)),
            "!~" => Some((Op::NotGlob, 2)),
            ">=" => Some((Op::Ge, 2)),
            "<=" => Some((Op::Le, 2)),
            _ => match c {
                '>' => Some((Op::Gt, 1)),
                '<' => Some((Op::Lt, 1)),
                _ => None,
            },
        };
        if let Some((op, n)) = op {
            i += n;
            out.push(Lexed {
                tok: Tok::Op(op),
                start,
                end: i,
            });
            continue;
        }
        match c {
            '(' | ')' => {
                i += 1;
                out.push(Lexed {
                    tok: if c == '(' { Tok::Open } else { Tok::Close },
                    start,
                    end: i,
                });
            }
            '\'' | '"' => {
                let mut v = String::new();
                i += 1;
                loop {
                    match cs.get(i) {
                        None => return Err(err("unterminated quote", start, cs.len())),
                        Some('\\') => {
                            let Some(&n) = cs.get(i + 1) else {
                                return Err(err("unterminated quote", start, cs.len()));
                            };
                            v.push(n);
                            i += 2;
                        }
                        Some(&q) if q == c => {
                            i += 1;
                            break;
                        }
                        Some(&o) => {
                            v.push(o);
                            i += 1;
                        }
                    }
                }
                out.push(Lexed {
                    tok: Tok::Quoted(v),
                    start,
                    end: i,
                });
            }
            c if bare(c) => {
                while i < cs.len() && bare(cs[i]) {
                    i += 1;
                }
                out.push(Lexed {
                    tok: Tok::Word(cs[start..i].iter().collect()),
                    start,
                    end: i,
                });
            }
            _ => return Err(err(format!("unexpected character {c:?}"), start, start + 1)),
        }
    }
    Ok(out)
}

struct Parser {
    toks: Vec<Lexed>,
    pos: usize,
    len: usize,
    /// `(` and `not` open around the current token.
    depth: usize,
    /// `file` comparisons so far.
    files: usize,
}

impl Parser {
    fn peek(&self) -> Option<&Lexed> {
        self.toks.get(self.pos)
    }

    /// Takes the current `(` or `not`, one level deeper, refusing past
    /// `MAX_DEPTH`.
    fn descend(&mut self) -> Result<(), ParseError> {
        let t = &self.toks[self.pos];
        if self.depth == MAX_DEPTH {
            return Err(err(
                format!("query nests deeper than {MAX_DEPTH} levels"),
                t.start,
                t.end,
            ));
        }
        self.depth += 1;
        self.pos += 1;
        Ok(())
    }

    fn keyword(&self, k: &str) -> bool {
        matches!(self.peek(), Some(Lexed { tok: Tok::Word(w), .. }) if w.eq_ignore_ascii_case(k))
    }

    fn end_span(&self) -> (usize, usize) {
        (self.len, self.len)
    }

    fn or(&mut self) -> Result<Expr, ParseError> {
        let mut e = self.and()?;
        while self.keyword("or") {
            self.pos += 1;
            e = Expr::Or(Box::new(e), Box::new(self.and()?));
        }
        Ok(e)
    }

    fn and(&mut self) -> Result<Expr, ParseError> {
        let mut e = self.not()?;
        loop {
            if self.keyword("and") {
                self.pos += 1;
            } else if self.peek().is_none()
                || self.keyword("or")
                || matches!(
                    self.peek(),
                    Some(Lexed {
                        tok: Tok::Close,
                        ..
                    })
                )
            {
                return Ok(e);
            }
            e = Expr::And(Box::new(e), Box::new(self.not()?));
        }
    }

    fn not(&mut self) -> Result<Expr, ParseError> {
        if self.keyword("not") {
            self.descend()?;
            let e = self.not()?;
            self.depth -= 1;
            return Ok(Expr::Not(Box::new(e)));
        }
        self.primary()
    }

    fn primary(&mut self) -> Result<Expr, ParseError> {
        let Some(t) = self.toks.get(self.pos) else {
            let (s, e) = self.end_span();
            return Err(err("expected a comparison", s, e));
        };
        let (start, end) = (t.start, t.end);
        match &t.tok {
            Tok::Open => {
                self.descend()?;
                let e = self.or()?;
                self.depth -= 1;
                match self.peek() {
                    Some(Lexed {
                        tok: Tok::Close, ..
                    }) => {
                        self.pos += 1;
                        Ok(e)
                    }
                    Some(l) => Err(err("expected )", l.start, l.end)),
                    None => Err(err("missing )", start, end)),
                }
            }
            Tok::Word(w) => {
                let field = Field::parse(w)
                    .ok_or_else(|| err(format!("unknown field {w:?}"), start, end))?;
                if field == Field::File {
                    if self.files == MAX_FILE_TERMS {
                        return Err(err(
                            format!("query compares file more than {MAX_FILE_TERMS} times"),
                            start,
                            end,
                        ));
                    }
                    self.files += 1;
                }
                self.pos += 1;
                let op = match self.peek() {
                    Some(Lexed {
                        tok: Tok::Op(op), ..
                    }) => *op,
                    Some(l) => return Err(err("expected an operator", l.start, l.end)),
                    None => {
                        let (s, e) = self.end_span();
                        return Err(err("expected an operator", s, e));
                    }
                };
                let op_span = (self.toks[self.pos].start, self.toks[self.pos].end);
                self.pos += 1;
                let (raw, vs, ve) = match self.toks.get(self.pos) {
                    Some(Lexed {
                        tok: Tok::Word(v) | Tok::Quoted(v),
                        start,
                        end,
                    }) => (v.clone(), *start, *end),
                    Some(l) => return Err(err("expected a value", l.start, l.end)),
                    None => {
                        let (s, e) = self.end_span();
                        return Err(err("expected a value", s, e));
                    }
                };
                self.pos += 1;
                if field.orderable() {
                    if matches!(op, Op::Glob | Op::NotGlob) {
                        return Err(err(
                            format!("{} takes == != > >= < <=, not globs", field.name()),
                            op_span.0,
                            op_span.1,
                        ));
                    }
                    let t = parse_time(&raw)
                        .ok_or_else(|| err(format!("{raw:?} is not a date"), vs, ve))?;
                    return Ok(Expr::Cmp(field, op, Value::Time(t)));
                }
                if op.ordered() {
                    return Err(err(
                        format!("only created and updated take {}", op_text(op)),
                        op_span.0,
                        op_span.1,
                    ));
                }
                if field == Field::ReleaseType && matches!(op, Op::Eq | Op::Ne) {
                    let ok = ReleaseType::parse(&raw).ok_or_else(|| {
                        let all: Vec<_> = ReleaseType::ALL.iter().map(|t| t.as_str()).collect();
                        err(format!("type is one of {}", all.join(", ")), vs, ve)
                    })?;
                    return Ok(Expr::Cmp(field, op, Value::Text(ok.as_str().into())));
                }
                Ok(Expr::Cmp(field, op, Value::Text(raw)))
            }
            _ => Err(err("expected a field name", start, end)),
        }
    }
}

fn op_text(op: Op) -> &'static str {
    match op {
        Op::Eq => "==",
        Op::Ne => "!=",
        Op::Glob => "~=",
        Op::NotGlob => "!~",
        Op::Gt => ">",
        Op::Ge => ">=",
        Op::Lt => "<",
        Op::Le => "<=",
    }
}

/// `2026-01-31`, `2026-01-31T12:00:00Z` (any RFC 3339) or Unix seconds.
fn parse_time(s: &str) -> Option<i64> {
    if let Ok(n) = s.parse::<i64>() {
        return Some(n);
    }
    if let Ok(t) = chrono::DateTime::parse_from_rfc3339(s) {
        return Some(t.timestamp());
    }
    chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d")
        .ok()
        .and_then(|d| d.and_hms_opt(0, 0, 0))
        .map(|t| t.and_utc().timestamp())
}

/// Parses a query. An empty one matches everything (`Ok(None)`).
pub fn parse(q: &str) -> Result<Option<Expr>, ParseError> {
    let toks = lex(q)?;
    if toks.is_empty() {
        return Ok(None);
    }
    let mut p = Parser {
        toks,
        pos: 0,
        len: q.chars().count(),
        depth: 0,
        files: 0,
    };
    let e = p.or()?;
    if let Some(l) = p.peek() {
        return Err(err("unexpected input", l.start, l.end));
    }
    Ok(Some(e))
}

/// `*`/`?` to `%`/`_`, escaping the LIKE characters with `!`.
fn like_pattern(glob: &str) -> String {
    let mut out = String::with_capacity(glob.len());
    for c in glob.chars() {
        match c {
            '*' => out.push('%'),
            '?' => out.push('_'),
            '%' | '_' | '!' => {
                out.push('!');
                out.push(c);
            }
            c => out.push(c),
        }
    }
    out
}

/// The SQL condition for `e` in dialect `d`, appending its parameters to
/// `binds`. Text comparisons ignore ASCII case.
pub fn to_sql(e: &Expr, d: Dialect, binds: &mut Vec<Arg>) -> String {
    match e {
        Expr::And(a, b) => format!("({} AND {})", to_sql(a, d, binds), to_sql(b, d, binds)),
        Expr::Or(a, b) => format!("({} OR {})", to_sql(a, d, binds), to_sql(b, d, binds)),
        Expr::Not(a) => format!("(NOT {})", to_sql(a, d, binds)),
        Expr::Text(t) => {
            let p = format!("%{}%", like_escape(t));
            for _ in 0..3 {
                binds.push(Arg::Str(p.clone()));
            }
            format!(
                "({} OR {} OR {})",
                d.ilike("p.project_key"),
                d.ilike("p.name"),
                d.ilike("p.description")
            )
        }
        Expr::Cmp(field, op, value) => {
            let col = field.column();
            let cond = match value {
                Value::Time(t) => {
                    binds.push(Arg::I64(*t));
                    format!("{col} {} ?", op_text(*op).replace("==", "="))
                }
                Value::Text(t) => match op {
                    Op::Eq | Op::Ne => {
                        binds.push(Arg::Str(t.clone()));
                        d.ci_eq(col)
                    }
                    _ => {
                        binds.push(Arg::Str(like_pattern(t)));
                        d.ilike(col)
                    }
                },
            };
            let negated = matches!(op, Op::Ne | Op::NotGlob) && matches!(value, Value::Text(_));
            let cond = if *field == Field::File {
                // Any file of the version.
                format!(
                    "EXISTS (SELECT 1 FROM project_assets pa JOIN assets a ON a.id=pa.asset_id \
                     WHERE pa.version_id=v.id AND {cond})"
                )
            } else {
                cond
            };
            if negated {
                format!("(NOT {cond})")
            } else {
                cond
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sql(q: &str) -> (String, Vec<Arg>) {
        let e = parse(q).unwrap().unwrap();
        let mut b = Vec::new();
        (to_sql(&e, Dialect::Sqlite, &mut b), b)
    }

    #[test]
    fn precedence_and_juxtaposition() {
        let e = parse("name == a or name == b group == c").unwrap().unwrap();
        let cmp = |f, v: &str| Expr::Cmp(f, Op::Eq, Value::Text(v.into()));
        assert_eq!(
            e,
            Expr::Or(
                Box::new(cmp(Field::Name, "a")),
                Box::new(Expr::And(
                    Box::new(cmp(Field::Name, "b")),
                    Box::new(cmp(Field::Scope, "c"))
                ))
            )
        );
        let e = parse("not (name == a OR version ~= 1.*)").unwrap().unwrap();
        assert!(matches!(e, Expr::Not(_)));
    }

    #[test]
    fn values_and_binds() {
        let (s, b) = sql(r#"version ~= '1.0_*' and description == "a \"b\"""#);
        assert_eq!(
            s,
            "(v.version LIKE ? ESCAPE '!' AND p.description = ? COLLATE NOCASE)"
        );
        assert_eq!(
            b,
            vec![Arg::Str("1.0!_%".into()), Arg::Str("a \"b\"".into())]
        );
        let (s, b) = sql("created >= 2026-01-02 updated < 100");
        assert_eq!(s, "(v.created_at >= ? AND v.updated_at < ?)");
        assert_eq!(b, vec![Arg::I64(1767312000), Arg::I64(100)]);
        let (s, _) = sql("file !~ *.jar");
        assert!(s.starts_with("(NOT EXISTS"), "{s}");
        let (_, b) = sql("type == RC");
        assert_eq!(b, vec![Arg::Str("rc".into())]);
        let (_, b) = sql("group == @acme/x:y+z");
        assert_eq!(b, vec![Arg::Str("@acme/x:y+z".into())]);
    }

    #[test]
    fn errors_point_at_the_problem() {
        let e = parse("version > 1").unwrap_err();
        assert_eq!((e.start, e.end), (8, 9));
        let e = parse("colour == red").unwrap_err();
        assert_eq!((e.start, e.end), (0, 6));
        let e = parse("created >= yesterday").unwrap_err();
        assert_eq!((e.start, e.end), (11, 20));
        assert!(parse("type == gamma").is_err());
        assert!(parse("name ==").is_err());
        assert!(parse("(name == a").is_err());
        assert!(parse("name == 'a").is_err());
        assert!(parse("name == a )").is_err());
        assert!(parse("created ~= 2026*").is_err());
        assert_eq!(parse("  ").unwrap(), None);
    }

    #[test]
    fn depth_and_length_are_bounded() {
        let nested = |n: usize| format!("{}name == a{}", "(".repeat(n), ")".repeat(n));
        assert!(parse(&nested(MAX_DEPTH)).unwrap().is_some());
        let e = parse(&nested(MAX_DEPTH + 1)).unwrap_err();
        assert_eq!((e.start, e.end), (MAX_DEPTH, MAX_DEPTH + 1));

        let nots = |n: usize| format!("{}name == a", "not ".repeat(n));
        assert!(parse(&nots(MAX_DEPTH)).unwrap().is_some());
        let e = parse(&nots(MAX_DEPTH + 1)).unwrap_err();
        assert_eq!((e.start, e.end), (4 * MAX_DEPTH, 4 * MAX_DEPTH + 3));
        assert!(parse(&format!("{}name == a", "not (".repeat(MAX_DEPTH / 2 + 1))).is_err());

        // Siblings do not add up.
        let wide = vec![nested(MAX_DEPTH); 2].join(" or ");
        assert!(parse(&wide).unwrap().is_some());

        let chain = |n: usize| vec!["name == a"; n].join(" ");
        assert!(parse(&chain(MAX_TOKENS / 3)).unwrap().is_some());
        let long = chain(MAX_TOKENS / 3 + 1);
        let e = parse(&long).unwrap_err();
        assert!(e.error.contains("tokens"), "{e}");
        assert_eq!(e.end, long.len());
        assert!(parse(&"(".repeat(20_000)).is_err());
        assert!(parse(&"not ".repeat(20_000)).is_err());

        let files = |n: usize| vec!["file ~= *a*"; n].join(" or ");
        assert!(parse(&files(MAX_FILE_TERMS)).unwrap().is_some());
        let long = files(MAX_FILE_TERMS + 1);
        let e = parse(&long).unwrap_err();
        assert!(e.error.contains("file"), "{e}");
        assert_eq!(&long[e.start..e.end], "file");
        assert_eq!(e.start, long.rfind("file").unwrap());

        // The longest flat chain makes the deepest tree; to_sql and drop walk it.
        let (q, binds) = sql(&chain(MAX_TOKENS / 3));
        assert_eq!(binds.len(), MAX_TOKENS / 3);
        assert_eq!(q.matches(" AND ").count(), MAX_TOKENS / 3 - 1);
    }

    #[test]
    fn text_is_literal() {
        let mut b = Vec::new();
        to_sql(&Expr::Text("50%_off".into()), Dialect::Sqlite, &mut b);
        assert_eq!(b[0], Arg::Str("%50!%!_off%".into()));
    }
}
