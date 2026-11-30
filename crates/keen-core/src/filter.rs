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

/// Column-backed fields. Everything else resolves through `meta_json`.
const COLUMN_FIELDS: &[&str] = &["path", "title", "heading", "text"];

#[derive(Debug, Clone)]
pub struct CompiledFilter {
    pub sql: String,
    pub args: Vec<Value>,
}

pub fn compile(input: &str, alias: &str) -> Result<Option<CompiledFilter>> {
    let input = input.trim();
    if input.is_empty() {
        return Ok(None);
    }
    if input.len() > 2048 {
        bail!("filter too long (max 2048 chars)");
    }
    let mut p = Parser {
        src: input.as_bytes(),
        pos: 0,
        alias: alias.to_string(),
        args: Vec::new(),
    };
    let sql = p.parse_expr()?;
    p.skip_ws();
    if p.pos < p.src.len() {
        bail!("unexpected trailing input at byte {}", p.pos);
    }
    Ok(Some(CompiledFilter { sql, args: p.args }))
}

struct Parser<'a> {
    src: &'a [u8],
    pos: usize,
    alias: String,
    args: Vec<Value>,
}

impl<'a> Parser<'a> {
    fn skip_ws(&mut self) {
        while self.pos < self.src.len() && self.src[self.pos].is_ascii_whitespace() {
            self.pos += 1;
        }
    }

    fn peek(&self) -> Option<char> {
        self.src.get(self.pos).map(|b| *b as char)
    }

    fn eat(&mut self, lit: &str) -> bool {
        self.skip_ws();
        if self.src[self.pos..].starts_with(lit.as_bytes()) {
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
            let inner = self.parse_expr()?;
            if !self.eat(")") {
                bail!("unclosed parenthesis");
            }
            return Ok(inner);
        }
        self.parse_condition()
    }

    fn parse_condition(&mut self) -> Result<String> {
        let field = self.read_ident()?;
        if field.is_empty() {
            bail!("expected a field name at byte {}", self.pos);
        }
        let field = field.to_ascii_lowercase();

        // `has:<field>` is sugar for "key exists".
        if self.eat(":") {
            let target = self.read_ident()?;
            return Ok(self.exists_expr(&target.to_ascii_lowercase()));
        }
        if field == "has" && self.eat(":") {
            let target = self.read_ident()?;
            return Ok(self.exists_expr(&target.to_ascii_lowercase()));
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
            return Ok(self.range_expr(&field, &lo, &hi));
        }

        let op = self.read_op()?;
        let value = self.read_value()?;
        self.condition_expr(&field, op, &value)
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
        match word.as_str() {
            "contains" => Ok("LIKE_CONTAINS"),
            "startswith" => Ok("LIKE_PREFIX"),
            "endswith" => Ok("LIKE_SUFFIX"),
            other => Err(anyhow!("unknown operator `{other}`")),
        }
    }

    fn read_ident(&mut self) -> Result<String> {
        self.skip_ws();
        let start = self.pos;
        while self.pos < self.src.len() {
            let c = self.src[self.pos] as char;
            if c.is_alphanumeric() || c == '_' || c == '-' || c == '.' {
                self.pos += 1;
            } else {
                break;
            }
        }
        Ok(String::from_utf8_lossy(&self.src[start..self.pos]).to_string())
    }

    fn read_value(&mut self) -> Result<String> {
        self.skip_ws();
        if let Some(q) = self.peek().filter(|c| *c == '\'' || *c == '"') {
            self.pos += 1;
            let start = self.pos;
            while self.pos < self.src.len() && self.src[self.pos] as char != q {
                self.pos += 1;
            }
            let v = String::from_utf8_lossy(&self.src[start..self.pos]).to_string();
            self.pos += 1;
            return Ok(v);
        }
        let start = self.pos;
        while self.pos < self.src.len() {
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

    fn exists_expr(&mut self, field: &str) -> String {
        if COLUMN_FIELDS.contains(&field) {
            return format!("{}.{} IS NOT NULL", self.alias, field);
        }
        if field == "tags" {
            return format!("json_array_length({}.meta_json, '$.tags') > 0", self.alias);
        }
        self.args.push(Value::Text(format!("$.{field}")));
        format!("json_extract({}.meta_json, ?{}) IS NOT NULL", self.alias, self.args.len())
    }

    fn col_expr(&mut self, field: &str) -> String {
        if COLUMN_FIELDS.contains(&field) {
            format!("{}.{}", self.alias, field)
        } else if field == "tags" || field == "tag" {
            format!("{}.meta_json", self.alias)
        } else {
            self.args.push(Value::Text(format!("$.{field}")));
            format!("json_extract({}.meta_json, ?{})", self.alias, self.args.len())
        }
    }

    fn condition_expr(&mut self, field: &str, op: &str, value: &str) -> Result<String> {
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
        let col = self.col_expr(field);
        match op {
            "LIKE_CONTAINS" => {
                self.args.push(Value::Text(format!("%{}%", escape_like(value))));
                Ok(format!("{col} LIKE ?{} ESCAPE '\\'", self.args.len()))
            }
            "LIKE_PREFIX" => {
                self.args.push(Value::Text(format!("{}%", escape_like(value))));
                Ok(format!("{col} LIKE ?{} ESCAPE '\\'", self.args.len()))
            }
            "LIKE_SUFFIX" => {
                self.args.push(Value::Text(format!("%{}", escape_like(value))));
                Ok(format!("{col} LIKE ?{} ESCAPE '\\'", self.args.len()))
            }
            other => {
                self.args.push(Value::Text(value.to_string()));
                Ok(format!("{col} {other} ?{}", self.args.len()))
            }
        }
    }

    fn range_expr(&mut self, field: &str, lo: &str, hi: &str) -> String {
        let col = self.col_expr(field);
        self.args.push(Value::Text(lo.to_string()));
        let a = self.args.len();
        self.args.push(Value::Text(hi.to_string()));
        let b = self.args.len();
        format!("{col} BETWEEN ?{a} AND ?{b}")
    }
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
}
