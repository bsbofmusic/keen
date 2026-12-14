//! Markdown parsing: frontmatter, title, and body.
//!
//! The frontmatter header is YAML 1.2, read with `serde-saphyr`. The vault mixes
//! hand-written notes, generated sidecars and transcripts, so a header that does
//! not parse must never make the document disappear: it is indexed with empty
//! frontmatter, the body untouched, and `Doc::frontmatter_warning` says why.
//!
//! Mapping into [`Frontmatter`]: the typed keys (`tags`, `status`, ...) fill their
//! fields; every other key goes to `extra`. Nested values are flattened into
//! dotted keys (`generated: {by: x}` -> `generated.by`) and a list repeats its
//! key once per item, so structured headers stay filterable with the flat
//! `key = value` DSL. Null values are skipped.

use crate::model::{Doc, Frontmatter};
use serde::de::{Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_saphyr::{DuplicateKeyPolicy, NonFiniteFloatPolicy, Options};
use sha2::{Digest, Sha256};
use std::fmt;

pub fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// Strip a UTF-8 BOM if present.
fn strip_bom(s: &str) -> &str {
    s.strip_prefix('\u{feff}').unwrap_or(s)
}

/// Content hash of a raw Markdown document (after stripping any UTF-8 BOM),
/// matching [`Doc::doc_hash`].
pub fn doc_hash_of(raw: &str) -> String {
    sha256_hex(strip_bom(raw).as_bytes())
}

/// Parse a markdown document into just its body.
///
/// Strips a UTF-8 BOM and runs the frontmatter split, then returns the body
/// slice. The YAML is never parsed: callers that only need the text after the
/// closing fence (or the whole document when there is none) pay for nothing
/// more.
pub(crate) fn body_of_raw(raw: &str) -> &str {
    let (_, body, _) = split_frontmatter(strip_bom(raw));
    body
}

/// Parse a markdown document.
///
/// `path` must be the vault-relative path using forward slashes.
pub fn parse_document(path: &str, raw: &str, mtime: i64, size: i64) -> Doc {
    let doc_hash = doc_hash_of(raw);
    let raw = strip_bom(raw);

    let (front, body, body_first_line) = split_frontmatter(raw);
    let (frontmatter, frontmatter_warning) = parse_frontmatter(front);
    let title = first_heading(body).or_else(|| {
        frontmatter
            .get("title")
            .map(|s| s.trim().trim_matches('"').to_string())
            .filter(|s| !s.is_empty())
    });

    Doc {
        path: path.to_string(),
        title,
        body: body.to_string(),
        body_first_line,
        frontmatter,
        frontmatter_warning,
        mtime,
        size,
        doc_hash,
    }
}

/// Split a leading frontmatter block from the body.
///
/// Returns `(frontmatter, body, body_first_line)`.
///
/// `body_first_line` is the 1-based line number of the first body line in the
/// **original file**, so a chunk's `line_start` can be reported as a line a
/// human can open. Chunk offsets are computed against `body`, which starts after
/// the closing fence; without this offset every reported line number is short by
/// the height of the frontmatter, and "open the file at line 1" lands in YAML
/// instead of on the paragraph that matched.
///
/// Returns `("", whole, 1)` when the document does not start with a fence.
fn split_frontmatter(raw: &str) -> (&str, &str, usize) {
    // Opening fence: `---` plus a line separator. Anything else is not
    // frontmatter, and must stay part of the body verbatim.
    if !raw.starts_with("---") {
        return ("", raw, 1);
    }
    let after_open = match raw.as_bytes().get(3) {
        Some(b'\n') => 4,
        Some(b'\r') if raw.as_bytes().get(4) == Some(&b'\n') => 5,
        // `---` followed by anything else (including `----`) is a horizontal
        // rule inside the document, not an opening fence.
        _ => return ("", raw, 1),
    };
    let rest = &raw[after_open..];

    let Some((fence, after_fence)) = find_fence(rest) else {
        return ("", raw, 1);
    };
    let front = &rest[..fence];
    // `after_fence` is the byte offset in `rest` immediately past the closing
    // fence line and its line ending (`\r\n` or `\n`, or EOF).
    let body_start = after_open + after_fence;
    (front, &raw[body_start..], count_lines(raw, body_start))
}

/// 1-based line number of a byte offset in `raw`.
fn count_lines(raw: &str, byte: usize) -> usize {
    raw.as_bytes()[..byte.min(raw.len())]
        .iter()
        .filter(|b| **b == b'\n')
        .count()
        + 1
}

/// Find the closing fence: the first line of `rest` that is exactly `---` after
/// its terminator (`\r\n` or `\n`) and any trailing horizontal whitespace
/// (`' '`/`'\t'`) are stripped.
///
/// Returns `(line_start, next_line_start)` as byte offsets in `rest`
/// (`next_line_start == rest.len()` when the fence is at EOF without a newline).
/// Line separators are handled per line, so `\n` and `\r\n` may be mixed freely.
/// A line such as `--- stuff`, `----` or `--- # note` is never a closing fence.
fn find_fence(rest: &str) -> Option<(usize, usize)> {
    let bytes = rest.as_bytes();
    let mut start = 0usize;
    while start < bytes.len() {
        let (end, next) = match bytes[start..].iter().position(|&b| b == b'\n') {
            Some(rel) => {
                let nl = start + rel;
                let end = if nl > start && bytes[nl - 1] == b'\r' { nl - 1 } else { nl };
                (end, nl + 1)
            }
            None => (bytes.len(), bytes.len()),
        };
        let line = &rest[start..end];
        let trimmed = line.trim_end_matches([' ', '\t']);
        if trimmed == "---" {
            return Some((start, next));
        }
        start = next;
    }
    None
}

fn first_heading(body: &str) -> Option<String> {
    crate::chunk::first_heading(body)
}

/// Parse the text between the fences. Never fails: a header that is not valid
/// YAML, or not a mapping, yields empty frontmatter and a warning.
fn parse_frontmatter(front: &str) -> (Frontmatter, Option<String>) {
    match serde_saphyr::from_str_with_options::<Node>(front, yaml_options()) {
        Ok(Node::Map(entries)) => (to_frontmatter(entries), None),
        // An empty header, or one holding only comments.
        Ok(Node::Null) => (Frontmatter::default(), None),
        Ok(_) => (
            Frontmatter::default(),
            Some("frontmatter is not a mapping".to_string()),
        ),
        Err(e) => (Frontmatter::default(), Some(format!("invalid YAML frontmatter: {e}"))),
    }
}

/// YAML 1.2 core schema, so `no`/`yes`/`on`/`off` stay text, and every spelling
/// serde-saphyr 3.0 can preserve as text is kept verbatim (`007` via
/// `leading_zero_numbers_as_strings`, `1_000` via `allow_numeric_underscores = false`).
/// Repeated keys are forwarded rather than rejected: both reach `extra`, and
/// for a typed key the last one wins, as it always did.
fn yaml_options() -> Options {
    let mut o = Options::default();
    o.strict_booleans = true;
    o.leading_zero_numbers_as_strings = true;
    o.allow_numeric_underscores = false;
    o.duplicate_keys = DuplicateKeyPolicy::PassThrough;
    o.non_finite_float_policy = NonFiniteFloatPolicy::AsString;
    o.with_snippet = false;
    o
}

/// A YAML value reduced to what keen indexes: scalars as text, sequences and
/// mappings. Aliases and merge keys are already expanded by the parser.
///
/// serde-saphyr hands numbers (up to 128-bit integers) and booleans to a
/// visitor already converted, so those are rendered back from their value:
/// decimal integers (including `i128`/`u128`) and `true`/`false` come out as
/// written, but `0.80` becomes `0.8`, `0x1F` becomes `31` and `True` becomes
/// `true`. Strings, dates and `007`/`1_000` (kept by `yaml_options()` above)
/// are verbatim. None of the 19,500 notes in the vault is affected.
#[derive(Debug)]
enum Node {
    Null,
    Scalar(String),
    Seq(Vec<Node>),
    /// Entries in source order, duplicates included.
    Map(Vec<(String, Node)>),
}

impl<'de> Deserialize<'de> for Node {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        d.deserialize_any(NodeVisitor)
    }
}

struct NodeVisitor;

impl<'de> Visitor<'de> for NodeVisitor {
    type Value = Node;

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a YAML value")
    }

    fn visit_unit<E>(self) -> Result<Node, E> {
        Ok(Node::Null)
    }

    fn visit_none<E>(self) -> Result<Node, E> {
        Ok(Node::Null)
    }

    fn visit_some<D: Deserializer<'de>>(self, d: D) -> Result<Node, D::Error> {
        Node::deserialize(d)
    }

    fn visit_bool<E>(self, v: bool) -> Result<Node, E> {
        Ok(Node::Scalar(v.to_string()))
    }

    fn visit_i64<E>(self, v: i64) -> Result<Node, E> {
        Ok(Node::Scalar(v.to_string()))
    }

    fn visit_i128<E>(self, v: i128) -> Result<Node, E> {
        Ok(Node::Scalar(v.to_string()))
    }

    fn visit_u64<E>(self, v: u64) -> Result<Node, E> {
        Ok(Node::Scalar(v.to_string()))
    }

    fn visit_u128<E>(self, v: u128) -> Result<Node, E> {
        Ok(Node::Scalar(v.to_string()))
    }

    fn visit_f64<E>(self, v: f64) -> Result<Node, E> {
        Ok(Node::Scalar(v.to_string()))
    }

    fn visit_str<E>(self, v: &str) -> Result<Node, E> {
        Ok(Node::Scalar(v.to_string()))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Node, A::Error> {
        let mut items = Vec::new();
        while let Some(item) = seq.next_element::<Node>()? {
            items.push(item);
        }
        Ok(Node::Seq(items))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Node, A::Error> {
        let mut entries = Vec::new();
        while let Some((key, value)) = map.next_entry::<Node, Node>()? {
            // `1: x` and `true: x` are legal YAML; the key's text is its name.
            // A null, sequence or mapping key has no name to filter on.
            if let Node::Scalar(key) = key {
                entries.push((key, value));
            }
        }
        Ok(Node::Map(entries))
    }
}

fn to_frontmatter(entries: Vec<(String, Node)>) -> Frontmatter {
    let mut fm = Frontmatter::default();
    for (key, node) in entries {
        match node {
            Node::Null => {}
            Node::Scalar(s) if key == "tags" => fm.tags = split_commas(&s),
            Node::Seq(items) if key == "tags" => {
                fm.tags.clear();
                for item in items {
                    match item {
                        Node::Scalar(s) => fm.tags.extend(non_empty(s)),
                        other => flatten("tags", other, &mut fm.extra),
                    }
                }
            }
            Node::Scalar(s) => match typed_slot(&mut fm, &key) {
                Some(slot) => *slot = non_empty(s),
                None => fm.extra.push((key, s)),
            },
            // A list or mapping, including one under a typed key that no
            // top-level field can hold.
            other => flatten(&key, other, &mut fm.extra),
        }
    }
    fm
}

/// The `Option<String>` field behind a typed scalar key.
fn typed_slot<'a>(fm: &'a mut Frontmatter, key: &str) -> Option<&'a mut Option<String>> {
    Some(match key {
        "status" => &mut fm.status,
        "confidence" => &mut fm.confidence,
        "source_type" => &mut fm.source_type,
        "date" => &mut fm.date,
        "updated" => &mut fm.updated,
        "valid_from" => &mut fm.valid_from,
        "valid_until" => &mut fm.valid_until,
        _ => return None,
    })
}

/// Append `node` to `out` under `key`: a scalar is one pair, a sequence repeats
/// the key per item, a mapping extends the key with `.child`. Nulls are skipped.
fn flatten(key: &str, node: Node, out: &mut Vec<(String, String)>) {
    match node {
        Node::Null => {}
        Node::Scalar(s) => out.push((key.to_string(), s)),
        Node::Seq(items) => {
            for item in items {
                flatten(key, item, out);
            }
        }
        Node::Map(entries) => {
            for (child, value) in entries {
                flatten(&format!("{key}.{child}"), value, out);
            }
        }
    }
}

/// `None` for text that carries no value: blank, `null` or `~`.
fn non_empty(s: String) -> Option<String> {
    let t = s.trim();
    if t.is_empty() || t == "null" || t == "~" {
        None
    } else {
        Some(t.to_string())
    }
}

/// `a, b, c` as tags. Whitespace alone does not separate tags.
fn split_commas(value: &str) -> Vec<String> {
    value.split(',').filter_map(|p| non_empty(p.to_string())).collect()
}

#[cfg(test)]
mod tests {

    /// A `# comment` line in a fenced block or a `#tag` line is not a title.
    #[test]
    fn the_title_is_a_real_heading_not_a_hash_line_in_code() {
        let raw = "---\ntype: note\n---\n```sh\n# install the thing\nmake\n```\n\n#tag\n\n## 现金流\n\n正文\n";
        let d = parse_document("a.md", raw, 0, raw.len() as i64);
        assert_eq!(d.title.as_deref(), Some("现金流"));
        let setext = "Plan\n====\n\ntext\n";
        assert_eq!(parse_document("b.md", setext, 0, 1).title.as_deref(), Some("Plan"));
        assert_eq!(parse_document("c.md", "no heading here\n", 0, 1).title, None);
    }
    use super::*;

    #[test]
    fn reads_flat_frontmatter() {
        let raw = "---\ntype: note\nstatus: stable\nconfidence: high\ntags: [a, b]\n---\n# Title\nbody\n";
        let d = parse_document("x.md", raw, 0, 0);
        assert_eq!(d.title.as_deref(), Some("Title"));
        assert_eq!(d.frontmatter.status.as_deref(), Some("stable"));
        assert_eq!(d.frontmatter.confidence.as_deref(), Some("high"));
        assert_eq!(d.frontmatter.tags, vec!["a", "b"]);
        assert!(d.body.contains("body"));
    }

    #[test]
    fn the_body_is_not_prefixed_with_the_closing_fence() {
        // The closing fence is `---`, not `--`: consuming two bytes instead of
        // three leaves `--\n` at the head of every body. It is invisible when
        // the note is rendered, so it survived as the first token of every
        // document's first chunk.
        let raw = "---\ntype: note\n---\n# Title\nbody text\n";
        let d = parse_document("x.md", raw, 0, 0);
        assert!(!d.body.starts_with("--"), "body began with {:?}", &d.body[..d.body.len().min(8)]);
        assert!(d.body.starts_with("# Title"), "body was {:?}", d.body);
        assert_eq!(d.body_first_line, 4, "body starts on the 4th line of the file");
    }

    #[test]
    fn body_first_line_counts_the_frontmatter_block() {
        let raw = "---\na: 1\nb: 2\nc: 3\nd: 4\ne: 5\n---\n# Title\n";
        let d = parse_document("x.md", raw, 0, 0);
        assert_eq!(d.body_first_line, 8);
    }

    #[test]
    fn crlf_frontmatter_also_lands_the_body_on_the_right_line() {
        let raw = "---\r\ntype: note\r\n---\r\n# Title\r\nbody\r\n";
        let d = parse_document("x.md", raw, 0, 0);
        assert!(!d.body.starts_with('-'), "body was {:?}", d.body);
        assert_eq!(d.body_first_line, 4);
    }

    #[test]
    fn a_document_without_frontmatter_keeps_line_one() {
        let d = parse_document("x.md", "# Title\nbody\n", 0, 0);
        assert_eq!(d.body_first_line, 1);
        assert!(d.body.starts_with("# Title"));
        assert!(d.frontmatter.tags.is_empty());
    }

    #[test]
    fn a_horizontal_rule_is_not_an_opening_fence() {
        // `----` must not be read as frontmatter; doing so would swallow the
        // first section of the note as YAML.
        let d = parse_document("x.md", "----\ntext\n", 0, 0);
        assert_eq!(d.body_first_line, 1);
        assert!(d.body.starts_with("----"));
    }

    #[test]
    fn reads_block_list_tags() {
        let raw = "---\ntags:\n  - alpha\n  - beta\nstatus: active\n---\nx\n";
        let d = parse_document("x.md", raw, 0, 0);
        assert_eq!(d.frontmatter.tags, vec!["alpha", "beta"]);
        assert_eq!(d.frontmatter.status.as_deref(), Some("active"));
    }

    #[test]
    fn tolerates_missing_frontmatter() {
        let d = parse_document("x.md", "# H\nbody", 0, 0);
        assert_eq!(d.title.as_deref(), Some("H"));
        assert!(d.frontmatter.tags.is_empty());
        assert!(d.body.starts_with("# H"));
    }

    #[test]
    fn keeps_unknown_keys_for_filtering() {
        let raw = "---\ntype: session\nagent: codex\n---\nb\n";
        let d = parse_document("x.md", raw, 0, 0);
        assert_eq!(d.frontmatter.get("agent"), Some("codex"));
    }

    #[test]
    fn crlf_frontmatter_is_supported() {
        let raw = "---\r\nstatus: stale\r\n---\r\n# T\r\n";
        let d = parse_document("x.md", raw, 0, 0);
        assert_eq!(d.frontmatter.status.as_deref(), Some("stale"));
    }

    #[test]
    fn hash_is_stable_and_content_addressed() {
        let a = parse_document("x.md", "same", 1, 1);
        let b = parse_document("y.md", "same", 2, 2);
        assert_eq!(a.doc_hash, b.doc_hash);
    }

    fn extra(d: &Doc) -> Vec<(&str, &str)> {
        d.frontmatter.extra.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect()
    }

    fn fm(front: &str) -> Doc {
        parse_document("x.md", &format!("---\n{front}\n---\nbody\n"), 0, 0)
    }

    #[test]
    fn reads_an_okf_header_with_nested_fields() {
        let d = fm(concat!(
            "type: wechat-chat\n",
            "title: \"群聊: 周报\"\n",
            "date: 2026-11-30\n",
            "sources:\n",
            "  - resource: wxid_abc\n",
            "    kind: msg\n",
            "  - resource: wxid_def\n",
            "generated:\n",
            "  by: wxclean/v6\n",
            "  at: 2026-11-30T10:00:00+08:00\n",
            "scene: group\n",
            "chat_id: 12345@chatroom\n",
            "msg_count: 128\n",
            "tags: [wechat, 周报]\n",
            "status: active\n",
        ));
        assert_eq!(d.frontmatter_warning, None);
        assert_eq!(d.frontmatter.date.as_deref(), Some("2026-11-30"));
        assert_eq!(d.frontmatter.status.as_deref(), Some("active"));
        assert_eq!(d.frontmatter.tags, ["wechat", "周报"]);
        assert_eq!(
            extra(&d),
            [
                ("type", "wechat-chat"),
                ("title", "群聊: 周报"),
                ("sources.resource", "wxid_abc"),
                ("sources.kind", "msg"),
                ("sources.resource", "wxid_def"),
                ("generated.by", "wxclean/v6"),
                ("generated.at", "2026-11-30T10:00:00+08:00"),
                ("scene", "group"),
                ("chat_id", "12345@chatroom"),
                ("msg_count", "128"),
            ]
        );
        assert_eq!(d.frontmatter.get("generated.by"), Some("wxclean/v6"));
        assert_eq!(d.title.as_deref(), Some("群聊: 周报"), "no heading in the body");
    }

    #[test]
    fn nested_values_flatten_lists_maps_and_skip_nulls() {
        let d = fm("a:\n  b:\n    c: deep\n  d: [x, y]\n  e: ~\nf: [[1, 2], [3]]\ng: {h: [p, q]}\nempty:\nl: []\nm: {}\n");
        assert_eq!(
            extra(&d),
            [
                ("a.b.c", "deep"),
                ("a.d", "x"),
                ("a.d", "y"),
                ("f", "1"),
                ("f", "2"),
                ("f", "3"),
                ("g.h", "p"),
                ("g.h", "q"),
            ]
        );
    }

    #[test]
    fn quoted_scalars_are_unescaped() {
        let d = fm("a: \"say \\\"hi\\\"\\tnow\"\nb: 'it''s'\nc: \"\"\nd: plain # comment\ne: \"#notcomment\"\n");
        assert_eq!(
            extra(&d),
            [
                ("a", "say \"hi\"\tnow"),
                ("b", "it's"),
                ("c", ""),
                ("d", "plain"),
                ("e", "#notcomment"),
            ]
        );
    }

    #[test]
    fn multi_line_scalars_are_assembled() {
        let d = fm("summary: >\n  line one\n  line two\nlit: |\n  a\n  b\nplain: first\n  second\nafter: ok\n");
        assert_eq!(
            extra(&d),
            [
                ("summary", "line one line two\n"),
                ("lit", "a\nb\n"),
                ("plain", "first second"),
                ("after", "ok"),
            ]
        );
    }

    #[test]
    fn flow_sequences_and_mappings() {
        let d = fm("aliases: [a, \"b c\", 3]\nmeta: {k: v, n: 1}\ntags: [one, 'two words', 3]\n");
        assert_eq!(
            extra(&d),
            [("aliases", "a"), ("aliases", "b c"), ("aliases", "3"), ("meta.k", "v"), ("meta.n", "1")]
        );
        assert_eq!(d.frontmatter.tags, ["one", "two words", "3"]);
    }

    #[test]
    fn anchors_aliases_and_merge_keys_expand() {
        let d = fm("base: &b\n  x: 1\n  y: two\ncopy: *b\nlist: &l [p, q]\nagain: *l\nmerged:\n  <<: *b\n  y: override\n");
        assert_eq!(
            extra(&d),
            [
                ("base.x", "1"),
                ("base.y", "two"),
                ("copy.x", "1"),
                ("copy.y", "two"),
                ("list", "p"),
                ("list", "q"),
                ("again", "p"),
                ("again", "q"),
                // The parser emits a mapping's own keys before the merged ones.
                ("merged.y", "override"),
                ("merged.x", "1"),
            ]
        );
    }

    #[test]
    fn scalars_follow_yaml_1_2() {
        let d = fm("a: no\nb: yes\nc: on\nd: null\ne: ~\nf: true\ng: True\nh: 42\ni: -7\nj: 007\nk: 1_000\nl: 2026-11-30\nm: 12:30\nn: 1.2.3\no: \"null\"\nstatus: no\nconfidence: 0.85\n");
        assert_eq!(
            extra(&d),
            [
                ("a", "no"),
                ("b", "yes"),
                ("c", "on"),
                ("f", "true"),
                ("g", "true"),
                ("h", "42"),
                ("i", "-7"),
                ("j", "007"),
                ("k", "1_000"),
                ("l", "2026-11-30"),
                ("m", "12:30"),
                ("n", "1.2.3"),
                ("o", "null"),
            ]
        );
        assert_eq!(d.frontmatter.status.as_deref(), Some("no"));
        assert_eq!(d.frontmatter.confidence.as_deref(), Some("0.85"));
    }

    #[test]
    fn numbers_are_rendered_from_their_value() {
        let d = fm("a: 0.80\nb: 1.0\nc: 12\nd: \"0.80\"\ne: .inf\nf: 0x1F");
        assert_eq!(
            extra(&d),
            [("a", "0.8"), ("b", "1"), ("c", "12"), ("d", "0.80"), ("e", ".inf"), ("f", "31")]
        );
    }

    #[test]
    fn serde_saphyr_3_keeps_underscored_leading_zero_and_128_bit_integers() {
        let d = fm(concat!(
            "underscored: 1_000\n",
            "leading_zero: 007\n",
            "big_u128: 18446744073709551616\n",
            "big_i128: -170141183460469231731687303715884105727\n",
        ));
        assert_eq!(d.frontmatter_warning, None);
        assert_eq!(
            extra(&d),
            [
                ("underscored", "1_000"),
                ("leading_zero", "007"),
                ("big_u128", "18446744073709551616"),
                ("big_i128", "-170141183460469231731687303715884105727"),
            ]
        );
    }

    #[test]
    fn typed_keys_treat_null_and_blank_as_absent() {
        let d = fm("status: null\nconfidence: ~\nsource_type:\ndate: \"\"\nupdated: '  '\nvalid_from: \"null\"\nvalid_until: 2027-01-01\n");
        let f = &d.frontmatter;
        assert!(f.status.is_none() && f.confidence.is_none() && f.source_type.is_none());
        assert!(f.date.is_none() && f.updated.is_none() && f.valid_from.is_none());
        assert_eq!(f.valid_until.as_deref(), Some("2027-01-01"));
        assert!(f.extra.is_empty());
    }

    #[test]
    fn tags_accept_lists_and_comma_separated_text() {
        assert_eq!(fm("tags: a, b ,c").frontmatter.tags, ["a", "b", "c"]);
        assert_eq!(fm("tags: single").frontmatter.tags, ["single"]);
        assert_eq!(fm("tags:\n  - x\n  - \"y z\"\n  - 4").frontmatter.tags, ["x", "y z", "4"]);
        // Whitespace alone never separated tags and still does not.
        assert_eq!(fm("tags: a b").frontmatter.tags, ["a b"]);
        assert!(fm("tags:").frontmatter.tags.is_empty());
        assert!(fm("tags: []").frontmatter.tags.is_empty());
    }

    #[test]
    fn a_typed_key_holding_a_list_or_mapping_lands_in_extra() {
        let d = fm("date: [2026-01-01, 2026-02-01]\nstatus:\n  now: open\ntags:\n  - a\n  - k: v\n");
        assert!(d.frontmatter.date.is_none() && d.frontmatter.status.is_none());
        assert_eq!(d.frontmatter.tags, ["a"]);
        assert_eq!(
            extra(&d),
            [("date", "2026-01-01"), ("date", "2026-02-01"), ("status.now", "open"), ("tags.k", "v")]
        );
    }

    #[test]
    fn unicode_and_non_string_keys() {
        let d = fm("标题: 你好\n日期: 2026年\n1: one\ntrue: yes\n? [a, b]\n: complex\n");
        assert_eq!(extra(&d), [("标题", "你好"), ("日期", "2026年"), ("1", "one"), ("true", "yes")]);
    }

    #[test]
    fn repeated_keys_are_kept_and_the_last_typed_value_wins() {
        let d = fm("status: first\nstatus: second\nowner: a\nowner: b\n");
        assert_eq!(d.frontmatter_warning, None);
        assert_eq!(d.frontmatter.status.as_deref(), Some("second"));
        assert_eq!(extra(&d), [("owner", "a"), ("owner", "b")]);
    }

    #[test]
    fn a_title_in_the_frontmatter_is_used_when_the_body_has_no_heading() {
        let d = parse_document("x.md", "---\ntitle: \"From YAML\"\n---\nplain text\n", 0, 0);
        assert_eq!(d.title.as_deref(), Some("From YAML"));
        // A heading in the body still wins: that is what the code always did.
        let d = parse_document("x.md", "---\ntitle: From YAML\n---\n# From body\n", 0, 0);
        assert_eq!(d.title.as_deref(), Some("From body"));
    }

    #[test]
    fn a_bom_and_crlf_are_tolerated() {
        let raw = "\u{feff}---\r\ntype: note\r\ntags: [a]\r\nsummary: >\r\n  one\r\n  two\r\n---\r\n# T\r\nbody\r\n";
        let d = parse_document("x.md", raw, 0, 0);
        assert_eq!(d.frontmatter_warning, None);
        assert_eq!(d.frontmatter.tags, ["a"]);
        assert_eq!(extra(&d), [("type", "note"), ("summary", "one two\n")]);
        assert_eq!(d.title.as_deref(), Some("T"));
        assert_eq!(d.body_first_line, 8);
    }

    #[test]
    fn an_unterminated_header_is_all_body() {
        let raw = "---\ntype: note\n# not closed\nbody\n";
        let d = parse_document("x.md", raw, 0, 0);
        assert_eq!(d.body, raw);
        assert_eq!(d.body_first_line, 1);
        assert!(d.frontmatter.extra.is_empty());
        assert_eq!(d.frontmatter_warning, None);
    }

    #[test]
    fn a_fence_later_in_the_body_is_body() {
        let raw = "---\ntype: note\n---\nintro\n\n---\nnot: frontmatter\n---\nend\n";
        let d = parse_document("x.md", raw, 0, 0);
        assert_eq!(extra(&d), [("type", "note")]);
        assert!(d.body.starts_with("intro"));
        assert!(d.body.contains("---\nnot: frontmatter\n---\nend"));
    }

    #[test]
    fn an_empty_frontmatter_block_still_splits() {
        // `---\n---\nbody`: the closing fence sits on the very next line.
        let raw = "---\n---\nbody\n";
        let d = parse_document("x.md", raw, 0, 0);
        assert_eq!(d.body, "body\n");
        assert_eq!(d.body_first_line, 3);
        assert_eq!(d.frontmatter_warning, None);
        assert!(d.frontmatter.tags.is_empty() && d.frontmatter.extra.is_empty());
    }

    #[test]
    fn a_tab_after_the_closing_fence_still_closes() {
        // Trailing horizontal whitespace on the closing line is allowed.
        let raw = "---\ntype: note\n---\t\n# Title\nbody\n";
        let d = parse_document("x.md", raw, 0, 0);
        assert_eq!(extra(&d), [("type", "note")]);
        assert_eq!(d.body, "# Title\nbody\n");
        assert_eq!(d.body_first_line, 4);
    }

    #[test]
    fn mixed_crlf_and_lf_between_the_fences() {
        // A `\r\n` opening fence with an `\n` closing fence.
        let raw = "---\r\ntype: note\n---\n# Title\nbody\n";
        let d = parse_document("x.md", raw, 0, 0);
        assert_eq!(extra(&d), [("type", "note")]);
        assert_eq!(d.body, "# Title\nbody\n");
        assert_eq!(d.body_first_line, 4);
        // An `\n` opening fence with a `\r\n` closing fence.
        let raw = "---\ntype: note\r\n---\r\n# Title\r\nbody\r\n";
        let d = parse_document("x.md", raw, 0, 0);
        assert_eq!(extra(&d), [("type", "note")]);
        assert_eq!(d.body, "# Title\r\nbody\r\n");
        assert_eq!(d.body_first_line, 4);
    }

    #[test]
    fn a_fence_with_trailing_text_does_not_close_the_block() {
        // `--- stuff` is not a closing fence; only a bare `---` ends the block.
        let raw = "---\n--- stuff\n---\nbody\n";
        let d = parse_document("x.md", raw, 0, 0);
        assert_eq!(d.body, "body\n", "`--- stuff` must not close the frontmatter");
        assert_eq!(d.body_first_line, 4);
        // `----` and `--- # note` are equally rejected as closing lines.
        let raw = "---\n----\n--- # note\n---\nbody\n";
        let d = parse_document("x.md", raw, 0, 0);
        assert_eq!(d.body, "body\n");
        assert_eq!(d.body_first_line, 5);
    }

    #[test]
    fn body_of_raw_strips_bom_and_frontmatter_without_touching_yaml() {
        // BOM + frontmatter.
        assert_eq!(body_of_raw("\u{feff}---\ntype: note\n---\n# T\nbody\n"), "# T\nbody\n");
        // No frontmatter at all: the whole document, unchanged.
        assert_eq!(body_of_raw("# T\nbody\n"), "# T\nbody\n");
        // An unterminated header is all body, BOM still stripped.
        assert_eq!(body_of_raw("\u{feff}---\nnot closed\n"), "---\nnot closed\n");
        // `--- stuff` does not close the block.
        assert_eq!(body_of_raw("---\nkey: v\n--- stuff\n---\nbody\n"), "body\n");
    }

    #[test]
    fn invalid_yaml_keeps_the_document_with_a_warning() {
        for front in ["a: [unclosed\nb: 2", "a: b: c", "\"unterminated", "a: *missing", "- x\n- y: ["] {
            let raw = format!("---\n{front}\n---\n# Title\nbody text\n");
            let d = parse_document("x.md", &raw, 0, 0);
            let w = d.frontmatter_warning.as_deref().unwrap_or_else(|| panic!("no warning for {front:?}"));
            assert!(w.starts_with("invalid YAML frontmatter: "), "{w}");
            assert!(d.frontmatter.extra.is_empty() && d.frontmatter.tags.is_empty());
            assert_eq!(d.body, "# Title\nbody text\n", "{front:?}");
            assert_eq!(d.title.as_deref(), Some("Title"));
        }
    }

    #[test]
    fn a_header_that_is_not_a_mapping_warns() {
        for front in ["just some text", "- a\n- b", "42"] {
            let d = parse_document("x.md", &format!("---\n{front}\n---\nbody\n"), 0, 0);
            assert_eq!(d.frontmatter_warning.as_deref(), Some("frontmatter is not a mapping"), "{front:?}");
            assert_eq!(d.body, "body\n");
        }
    }

    #[test]
    fn empty_and_comment_only_headers_are_not_warnings() {
        for front in ["", "   ", "# nothing here\n# at all"] {
            let d = parse_document("x.md", &format!("---\n{front}\n---\nbody\n"), 0, 0);
            assert_eq!(d.frontmatter_warning, None, "{front:?}");
            assert_eq!(d.body, "body\n", "{front:?}");
            assert!(d.frontmatter.extra.is_empty());
        }
    }

    #[test]
    fn an_alias_bomb_is_refused_not_expanded() {
        let mut front = String::from("a0: &a0 [x, x, x, x, x, x, x, x, x, x]\n");
        for i in 1..12 {
            let prev = format!("*a{}", i - 1);
            front.push_str(&format!("a{i}: &a{i} [{p}, {p}, {p}, {p}, {p}, {p}, {p}, {p}, {p}, {p}]\n", p = prev));
        }
        let d = fm(&front);
        assert!(d.frontmatter_warning.is_some(), "10^12 items must hit a limit");
        assert_eq!(d.body, "body\n");
    }

    #[test]
    fn a_one_mebibyte_header_parses_in_linear_time() {
        fn timed(bytes: usize) -> (usize, std::time::Duration) {
            let mut front = String::new();
            let mut n = 0;
            while front.len() < bytes {
                front.push_str(&format!("key{n}: value {n}\n"));
                n += 1;
            }
            let start = std::time::Instant::now();
            let d = fm(&front);
            let took = start.elapsed();
            assert_eq!(d.frontmatter_warning, None);
            assert_eq!(d.frontmatter.extra.len(), n);
            (n, took)
        }
        // 4x the input should cost about 4x the time; quadratic work would
        // cost 16x. The bound is loose because the host is shared.
        let (_, small) = timed(256 << 10);
        let (entries, big) = timed(1 << 20);
        assert!(entries > 40_000);
        assert!(big < small * 10, "256 KiB took {small:?}, 1 MiB took {big:?}");
    }

    #[test]
    fn meta_json_keeps_its_shape() {
        let d = parse_document(
            "x.md",
            "---\ntags: [a, b]\nstatus: active\nconfidence: high\nsource_type: note\ndate: 2026-01-02\nupdated: 2026-02-03\nvalid_from: 2026-01-01\nvalid_until: 2027-01-01\nagent: codex\ngenerated:\n  by: tool\n---\nx\n",
            0,
            0,
        );
        let f = &d.frontmatter;
        // Same construction as the writer's `meta_json`.
        let meta = serde_json::json!({
            "tags": f.tags, "status": f.status, "confidence": f.confidence,
            "source_type": f.source_type, "date": f.date, "updated": f.updated,
            "valid_from": f.valid_from, "valid_until": f.valid_until, "extra": f.extra,
        });
        assert_eq!(
            meta,
            serde_json::json!({
                "tags": ["a", "b"], "status": "active", "confidence": "high",
                "source_type": "note", "date": "2026-01-02", "updated": "2026-02-03",
                "valid_from": "2026-01-01", "valid_until": "2027-01-01",
                "extra": [["agent", "codex"], ["generated.by", "tool"]],
            })
        );
        let bare = parse_document("x.md", "no header", 0, 0);
        let f = &bare.frontmatter;
        assert_eq!(
            serde_json::json!({"tags": f.tags, "status": f.status, "extra": f.extra}),
            serde_json::json!({"tags": [], "status": null, "extra": []})
        );
    }

    /// The hand-rolled reader this module used before `serde-saphyr`, verbatim.
    /// Only the corpus parity test uses it.
    mod reference {
        use crate::model::Frontmatter;

    pub fn parse_frontmatter(front: &str) -> Frontmatter {
        let mut fm = Frontmatter::default();
        let mut current_list: Option<String> = None;

        for line in front.lines() {
            let line = line.trim_end();
            if line.trim().is_empty() || line.trim_start().starts_with('#') {
                continue;
            }
            // `- item` continues the previous key as a list.
            if let Some(item) = line.trim_start().strip_prefix("- ") {
                if let Some(key) = &current_list {
                    let val = unquote(item.trim());
                    match key.as_str() {
                        "tags" => fm.tags.push(val),
                        other => fm.extra.push((other.to_string(), val)),
                    }
                }
                continue;
            }
            let Some((key, value)) = line.split_once(':') else {
                continue;
            };
            let key = key.trim().to_string();
            if key.is_empty() {
                continue;
            }
            let value = value.trim();
            current_list = None;

            match key.as_str() {
                "tags" => {
                    fm.tags = parse_list_or_scalar(value);
                    if fm.tags.is_empty() && value.is_empty() {
                        current_list = Some(key);
                    }
                }
                "status" => fm.status = non_empty(unquote(value)),
                "confidence" => fm.confidence = non_empty(unquote(value)),
                "source_type" => fm.source_type = non_empty(unquote(value)),
                "date" => fm.date = non_empty(unquote(value)),
                "updated" => fm.updated = non_empty(unquote(value)),
                "valid_from" => fm.valid_from = non_empty(unquote(value)),
                "valid_until" => fm.valid_until = non_empty(unquote(value)),
                "type" | "title" | "created" | "stage" | "scope" | "summary" => {
                    fm.extra.push((key, unquote(value)));
                }
                other => {
                    if value.is_empty() {
                        current_list = Some(other.to_string());
                    } else {
                        fm.extra.push((other.to_string(), unquote(value)));
                    }
                }
            }
        }
        fm
    }

    fn non_empty(s: String) -> Option<String> {
        let t = s.trim().to_string();
        if t.is_empty() || t == "null" || t == "~" {
            None
        } else {
            Some(t)
        }
    }

    fn unquote(s: &str) -> String {
        let t = s.trim();
        let t = t
            .strip_prefix('"')
            .and_then(|x| x.strip_suffix('"'))
            .or_else(|| t.strip_prefix('\'').and_then(|x| x.strip_suffix('\'')))
            .unwrap_or(t);
        t.to_string()
    }

    /// `[a, b, c]`, `a, b`, or a single scalar.
    fn parse_list_or_scalar(value: &str) -> Vec<String> {
        let v = value.trim();
        if v.is_empty() {
            return Vec::new();
        }
        let inner = v
            .strip_prefix('[')
            .and_then(|x| x.strip_suffix(']'))
            .unwrap_or(v);
        inner
            .split(',')
            .map(|p| unquote(p.trim()))
            .filter(|p| !p.is_empty())
            .collect()
    }
    }

    /// Parity of the new reader against the old one on the real vault.
    ///
    /// Read-only. Run with
    /// `cargo test -p keen-core --lib -- --ignored --nocapture real_vault_frontmatter_parity`.
    /// Prints counts, a classified tally of every difference, and a few examples
    /// of each class (frontmatter keys and values only).
    #[test]
    #[ignore = "reads the real vault"]
    fn real_vault_frontmatter_parity() {
        use crate::scan::{scan, ScanOptions};
        use std::collections::BTreeMap;

        type Pairs = Vec<(String, String)>;
        let typed = |f: &Frontmatter| -> Pairs {
            let mut v: Pairs = vec![("@tags".into(), f.tags.join("\u{1f}"))];
            for (k, x) in [
                ("@status", &f.status),
                ("@confidence", &f.confidence),
                ("@source_type", &f.source_type),
                ("@date", &f.date),
                ("@updated", &f.updated),
                ("@valid_from", &f.valid_from),
                ("@valid_until", &f.valid_until),
            ] {
                v.push((k.into(), x.clone().unwrap_or_default()));
            }
            v
        };
        // Remove one occurrence of each pair of `b` from `a`.
        let minus = |a: &Pairs, b: &Pairs| -> Pairs {
            let mut rest = b.clone();
            let mut out = Vec::new();
            for p in a {
                match rest.iter().position(|q| q == p) {
                    Some(i) => {
                        rest.swap_remove(i);
                    }
                    None => out.push(p.clone()),
                }
            }
            out
        };
        let take = |v: &mut Pairs, pred: &dyn Fn(&(String, String)) -> bool| -> Option<(String, String)> {
            v.iter().position(pred).map(|i| v.remove(i))
        };

        let mut classes: BTreeMap<&str, (usize, Vec<String>)> = BTreeMap::new();
        let mut note = |class: &'static str, file: &str, detail: String| {
            let e = classes.entry(class).or_default();
            e.0 += 1;
            if e.1.len() < 8 {
                let d: String = detail.chars().take(150).collect();
                e.1.push(format!("{file}: {d}"));
            }
        };

        let (mut parsed, mut differing, mut warned) = (0usize, 0usize, 0usize);
        let mut warning_kinds: BTreeMap<String, usize> = BTreeMap::new();
        let mut residual_old: BTreeMap<String, usize> = BTreeMap::new();
        let mut residual_new: BTreeMap<String, usize> = BTreeMap::new();
        let vault = std::env::var_os("KEEN_VAULT").map(std::path::PathBuf::from).expect("set KEEN_VAULT to run this ignored benchmark");
        let bench_dirs: Vec<String> = match std::env::var("KEEN_BENCH_DIRS") {
            Ok(v) if !v.trim().is_empty() => v
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)
                .collect(),
            _ => vec!["notes".into(), "docs".into(), "archive".into()],
        };
        for dir in &bench_dirs {
            let root = vault.join(dir);
            let opts = ScanOptions { latest_release_only: false, ..ScanOptions::default() };
            let (mut n, mut nd, mut nw) = (0usize, 0usize, 0usize);
            for f in scan(&root, &opts) {
                let Ok(bytes) = std::fs::read(&f.abs) else { continue };
                let raw = String::from_utf8_lossy(&bytes);
                let doc = parse_document(&f.rel, &raw, 0, 0);
                let (front, _, _) = split_frontmatter(strip_bom(&raw));
                let old = reference::parse_frontmatter(front);
                let new = &doc.frontmatter;
                n += 1;
                if let Some(w) = &doc.frontmatter_warning {
                    nw += 1;
                    let kind: String = w.lines().next().unwrap_or("").chars().take(60).collect();
                    *warning_kinds.entry(kind).or_default() += 1;
                    note("warning", &format!("{dir}/{}", f.rel), w.replace('\n', " | "));
                }
                let mut old_only = minus(&typed(&old), &typed(new));
                let mut new_only = minus(&typed(new), &typed(&old));
                old_only.extend(minus(&old.extra, &new.extra));
                new_only.extend(minus(&new.extra, &old.extra));
                if old_only.is_empty() && new_only.is_empty() {
                    continue;
                }
                nd += 1;
                let file = format!("{dir}/{}", f.rel);
                // Pair up the differences into known classes; whatever is left
                // is reported as unclassified.
                while let Some((k, v)) = take(&mut old_only, &|_| true) {
                    // old read the child key of a nested mapping bare: `by`
                    // where the new reader says `generated.by`.
                    if let Some((k2, _)) = take(&mut new_only, &|(k2, v2)| {
                        k2.rsplit_once('.').is_some_and(|(_, tail)| tail == k) && *v2 == v
                    }) {
                        note("nested-key", &file, format!("{k}={v} -> {k2}"));
                        continue;
                    }
                    // old kept a flow list as one string; new repeats the key.
                    if v.starts_with('[') && v.ends_with(']') && !k.starts_with('@') {
                        let items: Vec<&str> = v[1..v.len() - 1].split(',').map(str::trim).collect();
                        let mut hit = false;
                        for it in items {
                            let it = it.trim_matches(|c| c == '"' || c == '\'');
                            if take(&mut new_only, &|(k2, v2)| *k2 == k && v2 == it).is_some() {
                                hit = true;
                            }
                        }
                        if hit {
                            note("flow-list-split", &file, format!("{k}={v}"));
                            continue;
                        }
                    }
                    // old kept `value # comment`.
                    if let Some((_, v2)) = take(&mut new_only, &|(k2, v2)| *k2 == k && v.starts_with(v2.as_str()) && v[v2.len()..].trim_start().starts_with('#')) {
                        note("inline-comment", &file, format!("{k}={v} -> {v2}"));
                        continue;
                    }
                    // old stored a list item's raw text (`resource: x`) under the parent key.
                    if let Some((child, val)) = v.split_once(": ") {
                        let val = val.trim();
                        let bare = val.trim_matches(|c| c == '"' || c == '\'');
                        let want = format!("{k}.{child}");
                        if take(&mut new_only, &|(k2, v2)| *k2 == want && (v2 == val || v2 == bare)).is_some() {
                            note("list-of-maps", &file, format!("{k}={v}"));
                            continue;
                        }
                    }
                    // old stored an empty flow collection as the text `[]` / `{}`.
                    if v == "[]" || v == "{}" {
                        note("empty-collection", &file, format!("{k}={v}"));
                        continue;
                    }
                    // old stored the block-scalar indicator (`>`, `|-`) as the value
                    // and dropped the text.
                    if v.starts_with(['>', '|']) && v.len() <= 2 {
                        if let Some((_, v2)) = take(&mut new_only, &|(k2, _)| *k2 == k) {
                            note("block-scalar", &file, format!("{k}: {v} -> {v2:?}"));
                            continue;
                        }
                    }
                    // Same key, value differs.
                    if let Some((_, v2)) = take(&mut new_only, &|(k2, _)| *k2 == k) {
                        let class = if v.contains('\\') && !v2.contains("\\\\") {
                            "escape-sequences"
                        } else if v.parse::<f64>().is_ok() && v2.parse::<f64>().is_ok() {
                            "number-spelling"
                        } else {
                            "same-key-value-differs"
                        };
                        note(class, &file, format!("{k}: old={v:?} new={v2:?}"));
                        continue;
                    }
                    *residual_old.entry(k.clone()).or_default() += 1;
                    note("old-only", &file, format!("{k}={v}"));
                }
                for (k, v) in new_only {
                    *residual_new.entry(k.clone()).or_default() += 1;
                    note("new-only", &file, format!("{k}={v}"));
                }
            }
            println!("frontmatter-parity {dir}: files={n} differing={nd} warnings={nw}");
            parsed += n;
            differing += nd;
            warned += nw;
        }
        println!("frontmatter-parity TOTAL: files={parsed} differing={differing} warnings={warned}");
        for (kind, n) in &warning_kinds {
            println!("  warning kind x{n}: {kind}");
        }
        for (label, hist) in [("old-only", &residual_old), ("new-only", &residual_new)] {
            let mut top: Vec<_> = hist.iter().collect();
            top.sort_by_key(|(_, n)| std::cmp::Reverse(**n));
            let top: Vec<String> = top.iter().take(25).map(|(k, n)| format!("{k} x{n}")).collect();
            println!("residual {label} keys: {}", top.join(", "));
        }
        for (class, (n, examples)) in &classes {
            println!("class {class}: {n}");
            for e in examples {
                println!("    {e}");
            }
        }
    }
}
