//! Metadata filter DSL compiled to a SQL fragment.
//!
//! Grammar (all operators are case-insensitive; `&&` binds tighter than `||`):
//!
//! ```text
//! expr   := term ( '||' term )*
//! term   := atom ( '&&' atom )*
//! atom   := '(' expr ')' | condition
//! cond   := field op value | 'has:' field | field 'between' v1 '..' v2
//! op     := '==' | '!=' | '>' | '>=' | '<' | '<=' | 'contains' | 'startswith'
//! ```
//!
//! The compiled fragment is applied identically to both retrieval arms (FTS and
//! vector KNN), which is the whole point: a filter that only narrows one arm
//! silently changes the meaning of the fusion.

use anyhow::{anyhow, bail, Result};
use rusqlite::types::Value;

/// Column-backed fields on `chunks`. `title` lives on `docs` and is resolved
/// through a correlated subquery; everything else is frontmatter.
const COLUMN_FIELDS: &[&str] = &["path", "heading", "text"];

/// Frontmatter keys stored as top-level `meta_json` members. Every other key is
/// kept in `meta_json.extra` as `[key, value]` pairs (multi-valued keys repeat).
const TOP_LEVEL_META: &[&str] = &[
    "status", "confidence", "source_type", "date", "updated", "valid_from", "valid_until",
];

#[derive(Debug, Clone)]
pub struct CompiledFilter {
    /// SQL with placeholders numbered from `?1`. Never splice this directly
    /// into a statement that binds its own parameters first; use [`Self::sql_at`].
    pub sql: String,
    pub args: Vec<Value>,
    doc_level: bool,
}

impl CompiledFilter {
    /// Match the entire canonical predicate. Even argument-free conditions
    /// like `has:tags` change the emitted SQL when joined with a path.
    pub(crate) fn exact_path(&self) -> Option<&str> {
        match (self.sql.as_str(), self.args.as_slice()) {
            ("c.path = ?1", [Value::Text(path)]) => Some(path),
            _ => None,
        }
    }

    /// Whether every chunk of a document has the same filter result.
    pub fn is_doc_level(&self) -> bool {
        self.doc_level
    }

    /// The fragment with every `?N` shifted by `offset`, for a statement whose
    /// own parameters occupy `?1..=?offset`.
    ///
    /// The fragment used to be spliced in unchanged after a `MATCH ?1`, so the
    /// filter's first argument was silently read from the MATCH expression:
    /// `path startswith 'x'` compared the path with the FTS query and returned
    /// nothing, and `status == 'x'` failed with "bad JSON path". Placeholders
    /// only ever appear as `?N` here (values are bound, never inlined), so the
    /// rewrite is exact.
    pub fn sql_at(&self, offset: usize) -> String {
        static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
        let re = RE.get_or_init(|| regex::Regex::new(r"\?(\d+)").expect("constant regex"));
        re.replace_all(&self.sql, |c: &regex::Captures<'_>| {
            let n: usize = c[1].parse().unwrap_or(0);
            format!("?{}", n + offset)
        })
        .into_owned()
    }
}

pub fn compile(input: &str, alias: &str) -> Result<Option<CompiledFilter>> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.len() > 2048 {
        bail!("filter too long (max 2048 bytes)");
    }
    // Retain caller byte offsets while keeping surrounding Unicode whitespace
    // outside the filter grammar.
    let start = input.len() - input.trim_start().len();
    let mut p = Parser {
        src: input.as_bytes(),
        pos: start,
        significant_end: start + trimmed.len(),
        alias: alias.to_string(),
        args: Vec::new(),
        doc_level: true,
        depth: 0,
    };
    let sql = p.parse_expr()?;
    p.skip_ws();
    if p.pos < p.src.len() {
        bail!("unexpected trailing input at byte {}", p.pos);
    }
    Ok(Some(CompiledFilter {
        sql,
        args: p.args,
        doc_level: p.doc_level,
    }))
}

/// Deepest parenthesis nesting a filter may use. Each level recurses through
/// `parse_expr` → `parse_term` → `parse_atom`, so this bounds both the parser's
/// stack use and the size of the SQL fragment it can build.
const MAX_FILTER_DEPTH: usize = 64;

struct Parser<'a> {
    src: &'a [u8],
    pos: usize,
    significant_end: usize,
    alias: String,
    args: Vec<Value>,
    doc_level: bool,
    depth: usize,
}

impl<'a> Parser<'a> {
    fn skip_ws(&mut self) {
        while self.pos < self.significant_end && self.src[self.pos].is_ascii_whitespace() {
            self.pos += 1;
        }
        if self.pos == self.significant_end {
            self.pos = self.src.len();
        }
    }

    fn peek(&self) -> Option<char> {
        self.src.get(self.pos).map(|b| *b as char)
    }

    fn eat(&mut self, lit: &str) -> bool {
        self.skip_ws();
        if self.src.get(self.pos..).is_some_and(|rest| rest.starts_with(lit.as_bytes())) {
            self.pos += lit.len();
            true
        } else {
            false
        }
    }

    fn parse_expr(&mut self) -> Result<String> {
        let mut parts = vec![self.parse_term()?];
        while self.eat("||") {
            parts.push(self.parse_term()?);
        }
        Ok(if parts.len() == 1 {
            parts.pop().unwrap()
        } else {
            format!("({})", parts.join(" OR "))
        })
    }

    fn parse_term(&mut self) -> Result<String> {
        let mut parts = vec![self.parse_atom()?];
        while self.eat("&&") {
            parts.push(self.parse_atom()?);
        }
        Ok(if parts.len() == 1 {
            parts.pop().unwrap()
        } else {
            format!("({})", parts.join(" AND "))
        })
    }

    fn parse_atom(&mut self) -> Result<String> {
        self.skip_ws();
        if self.eat("(") {
            self.depth += 1;
            if self.depth > MAX_FILTER_DEPTH {
                bail!("filter nesting deeper than {MAX_FILTER_DEPTH} parentheses");
            }
            let inner = self.parse_expr()?;
            if !self.eat(")") {
                bail!("unclosed parenthesis");
            }
            self.depth -= 1;
            return Ok(inner);
        }
        self.parse_condition()
    }

    fn parse_condition(&mut self) -> Result<String> {
        let raw_field = self.read_ident()?;
        if raw_field.is_empty() {
            bail!("expected a field name at byte {}", self.pos);
        }
        // `has:<field>` is sugar for "key exists", and it is the *only* prefix
        // this grammar accepts. Anything else used to fall through to the same
        // existence check, so `not_has:status` and `tag:rust` silently answered
        // a question nobody asked instead of failing.
        if self.eat(":") {
            if !raw_field.eq_ignore_ascii_case("has") {
                bail!(
                    "unknown filter prefix `{raw_field}:`; use `has:<field>` for existence or `{raw_field} == '<value>'` to compare"
                );
            }
            let target = self.read_ident()?;
            if target.is_empty() {
                bail!("expected a field name after `has:`");
            }
            return Ok(self.exists_expr(&target));
        }

        self.skip_ws();
        // `field between A..B` covers date ranges.
        let rest = String::from_utf8_lossy(&self.src[self.pos..]).to_ascii_lowercase();
        if rest.starts_with("between")
            && rest
                .chars()
                .nth("between".len())
                .map(|c| c.is_whitespace() || c == '(')
                .unwrap_or(false)
        {
            self.pos += "between".len();
            let lo = self.read_value()?;
            if !self.eat("..") {
                bail!("expected `..` in between range");
            }
            let hi = self.read_value()?;
            return Ok(self.range_expr(&raw_field, &lo, &hi));
        }

        let op = self.read_op()?;
        let value = self.read_value()?;
        self.condition_expr(&raw_field, op, &value)
    }

    fn read_op(&mut self) -> Result<&'static str> {
        self.skip_ws();
        for op in ["==", "!=", ">=", "<=", ">", "<"] {
            if self.eat(op) {
                return Ok(match op {
                    "==" => "=",
                    "!=" => "!=",
                    ">=" => ">=",
                    "<=" => "<=",
                    ">" => ">",
                    "<" => "<",
                    _ => unreachable!(),
                });
            }
        }
        let word = self.read_ident()?.to_ascii_lowercase();
        if word.is_empty() {
            let start = self.pos;
            let rest = std::str::from_utf8(&self.src[start..])?;
            if rest.is_empty() {
                bail!("expected an operator at byte {start}");
            }
            let len = rest.char_indices().skip(1)
                .find(|&(_, c)| c.is_whitespace() || c.is_alphanumeric() || matches!(c, '\'' | '"'))
                .map_or(rest.len(), |(i, _)| i);
            self.pos += len;
            bail!("unknown operator `{}`", &rest[..len]);
        }
        match word.as_str() {
            "contains" => Ok("LIKE_CONTAINS"),
            "startswith" => Ok("LIKE_PREFIX"),
            "endswith" => Ok("LIKE_SUFFIX"),
            other => Err(anyhow!("unknown operator `{other}`")),
        }
    }

    fn read_ident(&mut self) -> Result<String> {
        self.skip_ws();
        // Decode characters, not bytes: a byte-wise scan stops in the middle of
        // a multi-byte UTF-8 key (`作者`) and mangles it.
        let rest = std::str::from_utf8(self.src.get(self.pos..).unwrap_or_default())
            .map_err(|_| anyhow!("filter is not valid UTF-8 at byte {}", self.pos))?;
        let len: usize = rest
            .chars()
            .take_while(|c| c.is_alphanumeric() || *c == '_' || *c == '-' || *c == '.')
            .map(char::len_utf8)
            .sum();
        self.pos += len;
        Ok(rest[..len].to_string())
    }

    fn read_value(&mut self) -> Result<String> {
        self.skip_ws();
        if let Some(q) = self.peek().filter(|c| *c == '\'' || *c == '"') {
            self.pos += 1;
            let start = self.pos;
            while self.pos < self.src.len() && self.src[self.pos] as char != q {
                self.pos += 1;
            }
            if self.pos >= self.src.len() {
                // Stepping past the end here used to panic (and, with
                // `panic = "abort"`, take the MCP server down with it).
                bail!("unterminated quote starting at byte {}", start - 1);
            }
            let v = String::from_utf8_lossy(&self.src[start..self.pos]).to_string();
            self.pos += 1;
            return Ok(v);
        }
        let start = self.pos;
        while self.pos < self.significant_end {
            let c = self.src[self.pos] as char;
            if c.is_ascii_whitespace() || c == '&' || c == '|' || c == ')' {
                break;
            }
            self.pos += 1;
        }
        let v = String::from_utf8_lossy(&self.src[start..self.pos]).to_string();
        if v.is_empty() {
            bail!("expected a value at byte {}", self.pos);
        }
        Ok(v)
    }

    /// Where a field's value lives.
    fn target(&mut self, raw: &str) -> Target {
        let field = raw.to_ascii_lowercase();
        if COLUMN_FIELDS.contains(&field.as_str()) {
            self.doc_level &= field == "path";
            return Target::Expr(format!("{}.{}", self.alias, field));
        }
        if field == "title" {
            // `chunks` has no title column; the title is per document.
            return Target::Expr(format!(
                "(SELECT d.title FROM docs d WHERE d.path = {}.path)",
                self.alias
            ));
        }
        if TOP_LEVEL_META.contains(&field.as_str()) {
            self.args.push(Value::Text(format!("$.\"{field}\"")));
            return Target::Expr(format!("json_extract({}.meta_json, ?{})", self.alias, self.args.len()));
        }
        // Any other frontmatter key (`type`, `created`, `started_at`, ...) is
        // stored in `extra`. `keen_metadata` reports these keys, so a filter on
        // them must look there too; `json_extract(meta_json, '$.type')` is
        // always NULL and used to match nothing, silently.
        self.args.push(Value::Text(raw.to_string()));
        Target::Extra(self.args.len())
    }

    /// Wrap a predicate over the field's value expression.
    fn predicate(&self, t: Target, pred: impl FnOnce(&str) -> String) -> String {
        match t {
            Target::Expr(e) => pred(&e),
            Target::Extra(k) => format!(
                "EXISTS (SELECT 1 FROM json_each({a}.meta_json, '$.extra') e \
                 WHERE json_extract(e.value, '$[0]') = ?{k} AND {p})",
                a = self.alias,
                p = pred("json_extract(e.value, '$[1]')")
            ),
        }
    }

    fn exists_expr(&mut self, raw: &str) -> String {
        if raw.eq_ignore_ascii_case("tags") || raw.eq_ignore_ascii_case("tag") {
            return format!("json_array_length({}.meta_json, '$.tags') > 0", self.alias);
        }
        let t = self.target(raw);
        self.predicate(t, |v| format!("{v} IS NOT NULL"))
    }

    fn condition_expr(&mut self, raw: &str, op: &str, value: &str) -> Result<String> {
        let field = raw.to_ascii_lowercase();
        if field == "tags" || field == "tag" {
            let raw = match op {
                "LIKE_CONTAINS" => format!("%{}%", escape_like(value)),
                _ => value.to_string(),
            };
            self.args.push(Value::Text(raw));
            let needle = self.args.len();
            return Ok(match op {
                "=" => format!(
                    "(?{n} IN (SELECT value FROM json_each({a}.meta_json, '$.tags')))",
                    n = needle,
                    a = self.alias
                ),
                "!=" => format!(
                    "NOT EXISTS (SELECT 1 FROM json_each({a}.meta_json, '$.tags') WHERE value = ?{n})",
                    a = self.alias,
                    n = needle
                ),
                "LIKE_CONTAINS" => format!(
                    "EXISTS (SELECT 1 FROM json_each({a}.meta_json, '$.tags') WHERE value LIKE ?{n} ESCAPE '\\')",
                    a = self.alias,
                    n = needle
                ),
                other => bail!("operator `{other}` is not supported on tags"),
            });
        }

        // Numeric/date comparison against json_extract results needs SQLite's
        // dynamic typing; for the column-backed string fields we compare as text.
        let t = self.target(raw);
        let (sql_op, bound) = match op {
            "LIKE_CONTAINS" => ("LIKE", format!("%{}%", escape_like(value))),
            "LIKE_PREFIX" => ("LIKE", format!("{}%", escape_like(value))),
            "LIKE_SUFFIX" => ("LIKE", format!("%{}", escape_like(value))),
            other => (other, value.to_string()),
        };
        self.args.push(Value::Text(bound));
        let n = self.args.len();
        if let ("!=", Target::Extra(key)) = (sql_op, &t) {
            // Another unequal value cannot hide a match in this multi-valued
            // field. Still require a comparable value, like scalar inequality.
            let unequal = self.predicate(Target::Extra(*key), |v| format!("{v} != ?{n}"));
            let equal = self.predicate(Target::Extra(*key), |v| format!("{v} = ?{n}"));
            return Ok(format!("({unequal} AND NOT {equal})"));
        }
        let escape = if sql_op == "LIKE" { " ESCAPE '\\'" } else { "" };
        Ok(self.predicate(t, |v| format!("{v} {sql_op} ?{n}{escape}")))
    }

    fn range_expr(&mut self, raw: &str, lo: &str, hi: &str) -> String {
        let t = self.target(raw);
        self.args.push(Value::Text(lo.to_string()));
        let a = self.args.len();
        self.args.push(Value::Text(hi.to_string()));
        let b = self.args.len();
        self.predicate(t, |v| format!("{v} BETWEEN ?{a} AND ?{b}"))
    }
}

enum Target {
    /// A scalar SQL expression (column, subquery or `json_extract`).
    Expr(String),
    /// A key in `meta_json.extra`; the payload is the placeholder of the key.
    Extra(usize),
}

fn escape_like(s: &str) -> String {
    s.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sql_of(f: &str) -> String {
        compile(f, "c").unwrap().unwrap().sql
    }

    #[test]
    fn equality_on_column_field() {
        let s = sql_of("status == 'stable'");
        assert!(s.contains("json_extract"), "{s}");
    }

    #[test]
    fn path_uses_real_column() {
        let s = sql_of("path startswith 'wiki/'");
        assert_eq!(s, "c.path LIKE ?1 ESCAPE '\\'");
    }

    #[test]
    fn and_binds_tighter_than_or() {
        let s = sql_of("a == 1 && b == 2 || c == 3");
        assert!(s.starts_with("("), "{s}");
        assert!(s.contains(" AND "), "{s}");
        assert!(s.contains(" OR "), "{s}");
    }

    #[test]
    fn parentheses_override_precedence() {
        let s = sql_of("a == 1 && (b == 2 || c == 3)");
        assert!(s.contains(" AND "), "{s}");
    }

    #[test]
    fn date_between_compiles_to_range() {
        let c = compile("date between '2026-01-01'..'2026-12-31'", "c").unwrap().unwrap();
        assert!(c.sql.contains("BETWEEN"), "{}", c.sql);
        assert_eq!(c.args.len(), 3, "json path + 2 bounds");
    }

    #[test]
    fn tag_equality_uses_json_each() {
        let s = sql_of("tag == 'rust'");
        assert!(s.contains("json_each"), "{s}");
    }

    #[test]
    fn rejects_unclosed_paren() {
        assert!(compile("(a == 1", "c").is_err());
    }

    #[test]
    fn rejects_trailing_garbage() {
        assert!(compile("a == 1 )", "c").is_err());
    }

    #[test]
    fn empty_filter_is_none() {
        assert!(compile("   ", "c").unwrap().is_none());
    }

    /// The cap is on bytes, not characters: a CJK filter is three bytes per
    /// character, so "under 2048 characters" can still be over the real limit,
    /// and the message must say which unit it means.
    #[test]
    fn an_over_long_filter_is_refused_in_bytes_not_characters() {
        let expression = format!("作者 == '{}'", "中".repeat(700));
        assert!(
            expression.chars().count() < 2048,
            "the fixture must stay under 2048 characters"
        );
        assert!(expression.len() > 2048, "but over 2048 UTF-8 bytes");
        let err = format!("{:#}", compile(&expression, "c").unwrap_err());
        assert!(err.contains("max 2048 bytes"), "{err}");
        assert!(!err.contains("chars"), "{err}");
    }

    #[test]
    fn an_unknown_colon_prefix_is_an_error_not_an_exists_check() {
        for bad in ["not_has:status", "tag:rust"] {
            let err = compile(bad, "c").unwrap_err();
            assert!(format!("{err:#}").contains("unknown filter prefix"), "{bad}: {err:#}");
        }
        // `has:` still means existence, in any case.
        assert!(compile("has:status", "c").unwrap().is_some());
        assert!(compile("HAS:status", "c").unwrap().is_some());
    }

    #[test]
    fn deeply_nested_parentheses_are_refused() {
        let deep = format!(
            "{}a == 1{}",
            "(".repeat(MAX_FILTER_DEPTH + 1),
            ")".repeat(MAX_FILTER_DEPTH + 1)
        );
        let err = compile(&deep, "c").unwrap_err();
        assert!(format!("{err:#}").contains("nesting deeper than"), "{err:#}");
        // At the cap it still compiles.
        let ok = format!(
            "{}a == 1{}",
            "(".repeat(MAX_FILTER_DEPTH),
            ")".repeat(MAX_FILTER_DEPTH)
        );
        assert!(compile(&ok, "c").unwrap().is_some());
    }

    #[test]
    fn placeholders_shift_past_the_callers_own_parameters() {
        let c = compile("path startswith 'concepts/' && status == 'stable'", "c").unwrap().unwrap();
        let at1 = c.sql_at(1);
        assert!(!at1.contains("?1 ") && !at1.contains("?1)"), "{at1}");
        assert!(at1.contains("?2") && at1.contains("?3") && at1.contains("?4"), "{at1}");
        assert_eq!(c.sql_at(0), c.sql);
    }

    #[test]
    fn an_unterminated_quote_is_an_error_not_a_panic() {
        for f in ["status == 'x", "status == \"x", "a == '", "(a == 'b"] {
            assert!(compile(f, "c").is_err(), "{f}");
        }
    }

    #[test]
    fn non_typed_frontmatter_keys_are_read_from_extra() {
        let s = sql_of("type == 'concept'");
        assert!(s.contains("'$.extra'"), "{s}");
        let c = compile("started_at startswith '2026-11'", "c").unwrap().unwrap();
        assert!(c.args.iter().any(|a| matches!(a, Value::Text(t) if t == "started_at")));
    }

    #[test]
    fn extra_field_inequality_requires_a_value_and_rejects_any_equal_value() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        let f = compile("aliases != 'Nordlicht'", "c").unwrap().unwrap();
        let sql = format!("SELECT {} FROM (SELECT ?1 AS meta_json) c", f.sql_at(1));
        let mut stmt = conn.prepare(&sql).unwrap();
        for (extra, expected) in [
            (r#"[["aliases", "Nordlicht"], ["aliases", "Lights"]]"#, false),
            (r#"[["aliases", "Lights"], ["aliases", "Aurora"]]"#, true),
            (r#"[["aliases", "Nordlicht"]]"#, false),
            (r#"[["other", "Lights"]]"#, false),
            (r#"[["aliases", null]]"#, false),
            (r#"[["aliases", null], ["aliases", "Lights"]]"#, true),
        ] {
            let mut args = vec![Value::Text(format!(r#"{{"extra": {extra}}}"#))];
            args.extend_from_slice(&f.args);
            let actual: bool = stmt
                .query_row(rusqlite::params_from_iter(&args), |r| r.get(0))
                .unwrap();
            assert_eq!(actual, expected, "{extra}");
        }
    }

    #[test]
    fn title_comes_from_docs_not_a_missing_chunks_column() {
        let s = sql_of("title contains '现金'");
        assert!(s.contains("FROM docs d"), "{s}");
        assert!(!s.contains("c.title"), "{s}");
    }

    #[test]
    fn multibyte_field_names_survive() {
        let c = compile("作者 == '张三'", "c").unwrap().unwrap();
        assert!(c.args.iter().any(|a| matches!(a, Value::Text(t) if t == "作者")), "{:?}", c.args);
    }

    #[test]
    fn malformed_operators_name_the_symbol_or_missing_position() {
        for (expression, expected) in [
            ("status ~ 'active'", "unknown operator `~`"),
            ("status='active'", "unknown operator `=`"),
            ("status =~active", "unknown operator `=~`"),
            ("作者 ≈ 张三", "unknown operator `≈`"),
            ("status  ", "expected an operator at byte 8"),
            ("\u{3000}status  ", "expected an operator at byte 11"),
        ] {
            let err = compile(expression, "c").unwrap_err();
            assert!(err.to_string().contains(expected), "{expression:?}: {err:#}");
        }
    }

    #[test]
    fn surrounding_unicode_whitespace_stays_outside_filter_values() {
        let bare = compile("status == stable", "c").unwrap().unwrap();
        let padded = compile("\u{3000}status == stable\u{3000}", "c").unwrap().unwrap();
        assert_eq!(padded.sql, bare.sql);
        assert_eq!(padded.args, bare.args);
        assert!(compile("\u{3000}", "c").unwrap().is_none());
    }

    /// End to end against a real collection: every field family must narrow
    /// the lexical arm instead of emptying it.
    #[test]
    fn filters_narrow_real_queries() {
        use crate::chunk::ChunkOptions;
        use crate::scan::ScanOptions;
        use crate::writer::{index_collection, IndexMode, IndexPlan};
        let root = std::env::temp_dir().join(format!("keen-filter-e2e-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let vault = root.join("v");
        std::fs::create_dir_all(vault.join("concepts")).unwrap();
        std::fs::create_dir_all(vault.join("sources")).unwrap();
        std::fs::write(
            vault.join("concepts/a.md"),
            "---\ntype: concept\nstatus: stable\nstarted_at: \"2026-11-02T10:00:00Z\"\n---\n# 现金流\n\n现金流是资金流入与流出的时间序列。\n",
        )
        .unwrap();
        std::fs::write(
            vault.join("sources/b.md"),
            "---\ntype: source\nstatus: draft\n---\n# 摘录\n\n现金流摘录来自书本。\n",
        )
        .unwrap();
        let db = root.join("c.sqlite");
        index_collection(&IndexPlan {
            vault_root: &vault,
            db_path: &db,
            collection: "c",
            scan: ScanOptions::default(),
            chunk: ChunkOptions::default(),
            dims: 8,
            quant: "int8",
            provider_id: "none",
            model_id: "",
            embed: None,
        }, IndexMode::Manual)
        .unwrap();
        let conn = crate::schema::open_ro(&db).unwrap();
        let paths = |f: &str| -> Vec<String> {
            let c = compile(f, "c").unwrap();
            let (hits, _) = crate::lexical::search(&conn, "现金流", c.as_ref(), 10).unwrap();
            let mut p: Vec<String> = hits.into_iter().map(|h| h.path).collect();
            p.sort();
            p.dedup();
            p
        };
        assert_eq!(paths(""), vec!["concepts/a.md", "sources/b.md"]);
        assert_eq!(paths("path startswith 'concepts/'"), vec!["concepts/a.md"]);
        assert_eq!(paths("status == 'draft'"), vec!["sources/b.md"]);
        assert_eq!(paths("type == 'concept'"), vec!["concepts/a.md"]);
        assert_eq!(paths("started_at startswith '2026-11'"), vec!["concepts/a.md"]);
        assert_eq!(paths("has:started_at"), vec!["concepts/a.md"]);
        assert_eq!(paths("title contains '摘录'"), vec!["sources/b.md"]);
        assert!(paths("type == 'nothing'").is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }
}
