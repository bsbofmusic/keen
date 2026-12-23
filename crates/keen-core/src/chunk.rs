//! Break-point chunking with structural breadcrumbs.
//!
//! Parameters follow the intersection of what qmd (`store.ts:178-185`) and ir
//! (`chunker.rs:17-23`) converged on, rescaled for a Chinese-heavy corpus where
//! one character is roughly one token:
//!
//!   512 token target  -> ceil(512 * 0.66) ~= 340 CJK chars per chunk
//!   15% overlap       ->  51 chars
//!   100 token minimum ->  66 chars
//!
//! Break points are scored (`h1` strongest, blank line weakest) and decayed by
//! squared distance from the window edge, so a heading near the ideal cut still
//! wins over a newline right at the boundary.
//!
//! The writer prefixes the FTS body with a deterministic breadcrumb. Embeddings
//! and content hashes use the plain chunk text.

use crate::config::Collection;
use crate::model::Chunk;
use crate::parse::sha256_hex;
use pulldown_cmark::{Event, LinkType, Options, Parser, Tag, TagEnd};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::collections::VecDeque;
use text_splitter::{ChunkConfig, MarkdownSplitter};

/// Characters per chunk. CJK is ~1 token per char; ASCII is ~4 chars/token.
pub const TARGET_CHARS: usize = 340;
/// Overlap between consecutive chunks, in characters (15% of target).
pub const OVERLAP_CHARS: usize = 51;
/// Never emit a chunk shorter than this (100 tokens ~= 66 CJK chars).
pub const MIN_CHARS: usize = 66;

/// How a body is cut into chunks.
///
/// Chunk text is the identity of a stored embedding (vectors are keyed by its
/// hash), so switching strategy on an indexed collection re-embeds every chunk
/// whose text changes. `Window` is the default because every existing index was
/// built with it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Strategy {
    /// Character windows cut at scored break points (the historical chunker).
    #[default]
    Window,
    /// Cut along Markdown structure with `text-splitter`: headings, rules,
    /// blocks (paragraphs, code blocks, list items, table rows), then lines,
    /// words and characters. A heading stays with the block below it, and a
    /// block that fits in a chunk is never cut. Tables and lists are
    /// containers of blocks: one that does not fit in what is left of a chunk
    /// continues in the next, split between rows or items (the table header is
    /// not repeated).
    ///
    /// `min_chars` still applies, backwards only: the splitter has no minimum
    /// size and leaves many short chunks (a heading and one line, mostly: on
    /// the real vaults 5% to 16% of its chunks are under the default 66
    /// characters, against under 0.5% for `Window`). A chunk shorter than
    /// `min_chars` is folded into the one before it when both, and whatever
    /// lies between them, still fit in the target; otherwise it stays.
    Markdown,
}

impl Strategy {
    /// The name the strategy is stored and compared under (config, `meta`).
    pub fn as_str(self) -> &'static str {
        match self {
            Strategy::Window => "window",
            Strategy::Markdown => "markdown",
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct ChunkOptions {
    pub target_chars: usize,
    pub overlap_chars: usize,
    pub min_chars: usize,
    pub strategy: Strategy,
}

impl Default for ChunkOptions {
    fn default() -> Self {
        Self {
            target_chars: TARGET_CHARS,
            overlap_chars: OVERLAP_CHARS,
            min_chars: MIN_CHARS,
            strategy: Strategy::Window,
        }
    }
}

impl ChunkOptions {
    /// The options a collection is indexed with: the shared defaults plus the
    /// collection's own chunking strategy.
    pub fn for_collection(c: &Collection) -> Self {
        Self { strategy: c.chunking, ..Self::default() }
    }
}

/// A candidate split position inside the body.
struct Break {
    byte: usize,
    score: f32,
}

fn line_break_score(line: &str) -> f32 {
    let t = line.trim_start();
    if let Some(rest) = t.strip_prefix('#') {
        let level = 1 + rest.chars().take_while(|c| *c == '#').count();
        return match level {
            1 => 100.0,
            2 => 90.0,
            3 => 80.0,
            4 => 70.0,
            5 => 60.0,
            _ => 50.0,
        };
    }
    if t.starts_with("```") || t.starts_with("~~~") {
        return 80.0;
    }
    if t == "---" || t == "***" || t == "___" {
        return 60.0;
    }
    if t.is_empty() {
        return 20.0;
    }
    if t.starts_with("- ") || t.starts_with("* ") || t.starts_with("+ ") {
        return 5.0;
    }
    if t.len() < 3 {
        return 1.0;
    }
    2.0
}

/// Collect candidate split offsets (byte positions *after* the line end).
fn collect_breaks(body: &str) -> Vec<Break> {
    let mut breaks = Vec::new();
    let mut in_fence = false;
    let mut offset = 0usize;
    for line in body.split_inclusive('\n') {
        offset += line.len();
        let t = line.trim_start();
        let is_fence = t.starts_with("```") || t.starts_with("~~~");
        let score = if in_fence { 1.0 } else { line_break_score(line) };
        if is_fence {
            in_fence = !in_fence;
        }
        breaks.push(Break { byte: offset, score });
    }
    breaks
}

/// One heading that changes the heading stack.
///
/// The stack is stored as a parent-pointer tree instead of a string snapshot
/// per heading: a snapshot repeats every ancestor's text, which turns a long
/// top-level heading followed by many subheadings into quadratic memory.
struct HeadingNode<'a> {
    /// Byte offset of the start of the line the heading begins on.
    line_start: usize,
    level: usize,
    text: Cow<'a, str>,
    /// Index (into `BodyIndex::headings`) of the stack entry below this one.
    parent: Option<usize>,
}

/// Lookup tables built once per body, so that every chunk's line numbers and
/// heading path cost O(log n) instead of a rescan from byte 0. Rescanning made
/// indexing quadratic in document size (4 MiB took ~50 s).
struct BodyIndex<'a> {
    len: usize,
    /// Byte offset of every '\n', ascending.
    newlines: Vec<usize>,
    /// Every heading the stack walk pushes, in body order (`line_start` is
    /// non-decreasing; two headings share a line only across a lone '\r').
    headings: Vec<HeadingNode<'a>>,
}

impl<'a> BodyIndex<'a> {
    #[cfg(test)]
    fn new(body: &'a str) -> Self {
        Self::with_links(body).0
    }

    /// The index and, from the same parse, the document's `[[wikilink]]`
    /// targets (normalized, in body order, deduplicated).
    fn with_links(body: &'a str) -> (Self, Vec<String>) {
        let newlines: Vec<usize> = body
            .bytes()
            .enumerate()
            .filter(|(_, b)| *b == b'\n')
            .map(|(i, _)| i)
            .collect();
        let (headings, links) = collect_headings_and_links(body, &newlines);
        (Self { len: body.len(), newlines, headings }, links)
    }

    /// The heading path ("A > B > C") in effect at byte `pos`.
    ///
    /// A chunk starting exactly at a heading must inherit that heading, so the
    /// boundary is inclusive: every line whose start offset is `<= pos` counts.
    fn heading_at(&self, pos: usize) -> Option<String> {
        let n = self.headings.partition_point(|h| h.line_start <= pos);
        let mut cur = n.checked_sub(1)?;
        // Levels strictly increase up the stack and are capped at 6.
        let mut parts: Vec<&str> = Vec::with_capacity(6);
        loop {
            let h = &self.headings[cur];
            parts.push(&h.text);
            match h.parent {
                Some(p) => cur = p,
                None => break,
            }
        }
        parts.reverse();
        Some(parts.join(" > "))
    }

    /// 1-based line number of byte `byte`: the number of '\n' bytes in
    /// `body[..min(byte, len)]`, plus one.
    fn line_of(&self, byte: usize) -> usize {
        let end = byte.min(self.len);
        self.newlines.partition_point(|&p| p < end) + 1
    }
}

/// The headings of a Markdown body, as a parent-pointer stack.
///
/// A heading is whatever CommonMark says it is, so `# comment` lines inside a
/// fenced or indented code block, `#tag` lines, HTML blocks and indented `#`
/// are not headings, while setext headings (`Title` over `=====`) and headings
/// nested in block quotes and lists are. The one extension enabled is
/// `ENABLE_WIKILINKS`, which moves no heading (see below).
///
/// The label is the heading's inline source text, trimmed, so inline markup is
/// kept as written (`## **Plan**` is `**Plan**`); an ATX closing sequence
/// (`## Plan ##`) is not part of it. A multi-line setext heading is joined with
/// single spaces. A heading with no text does not touch the stack, and `line_start`
/// is the start of the line the heading begins on, so a chunk starting anywhere
/// on that line inherits it.
///
/// The same pass collects the document's `[[wikilink]]` targets, so the body is
/// parsed once instead of once per consumer. Only `ENABLE_WIKILINKS` is on: it
/// changes no heading, it makes pulldown-cmark emit `[[foo]]` as a link whose
/// destination is the target. Destinations run through
/// [`crate::backlink::normalize_target`], which drops external URLs and blank
/// targets, and the result keeps body order with duplicates removed. A
/// wikilink-shaped string in a code fence, an indented code block or inline
/// code is code, so it is never collected.
fn collect_headings_and_links<'a>(
    body: &'a str,
    newlines: &[usize],
) -> (Vec<HeadingNode<'a>>, Vec<String>) {
    struct Open {
        start: usize,
        level: usize,
        /// Source span covered by the heading's inline events.
        text: Option<(usize, usize)>,
    }

    let mut headings: Vec<HeadingNode<'a>> = Vec::new();
    let mut links: Vec<String> = Vec::new();
    let mut top: Option<usize> = None;
    let mut open: Option<Open> = None;
    for (event, range) in
        Parser::new_ext(body, Options::ENABLE_WIKILINKS).into_offset_iter()
    {
        match event {
            Event::Start(Tag::Heading { level, .. }) => {
                open = Some(Open { start: range.start, level: level as usize, text: None });
            }
            Event::End(TagEnd::Heading(_)) => {
                let Some(Open { start, level, text: Some((from, to)) }) = open.take() else {
                    continue;
                };
                let label = heading_label(&body[from..to]);
                if label.is_empty() {
                    continue;
                }
                while let Some(i) = top {
                    if headings[i].level >= level {
                        top = headings[i].parent;
                    } else {
                        break;
                    }
                }
                let line_start = match newlines.partition_point(|&p| p < start) {
                    0 => 0,
                    i => newlines[i - 1] + 1,
                };
                headings.push(HeadingNode { line_start, level, text: label, parent: top });
                top = Some(headings.len() - 1);
            }
            _ => {
                if let Event::Start(Tag::Link { link_type: LinkType::WikiLink { .. }, dest_url, .. })
                    | Event::Start(Tag::Image { link_type: LinkType::WikiLink { .. }, dest_url, .. }) = event
                {
                    if let Some(t) = crate::backlink::normalize_target(&dest_url) {
                        if !links.contains(&t) {
                            links.push(t);
                        }
                    }
                }
                // A wikilink in a heading contributes its full inline source.
                if let Some(h) = open.as_mut() {
                    let (from, to) = h.text.unwrap_or((range.start, range.end));
                    h.text = Some((from.min(range.start), to.max(range.end)));
                }
            }
        }
    }
    (headings, links)
}

/// The first heading of `body` takes precedence over the frontmatter title.
/// CommonMark decides what a heading is (see [`collect_headings_and_links`]),
/// so a `# comment` line in a fenced block or a `#tag`
/// is never the title. Stops at the first heading instead of parsing the rest.
pub fn first_heading(body: &str) -> Option<String> {
    let mut open: Option<(usize, usize)> = None;
    let mut in_heading = false;
    // The same options as the heading collect, so a `[[wikilink]]` in a title
    // is the same inline span in both places.
    for (event, range) in Parser::new_ext(body, Options::ENABLE_WIKILINKS).into_offset_iter() {
        match event {
            Event::Start(Tag::Heading { .. }) => {
                in_heading = true;
                open = None;
            }
            Event::End(TagEnd::Heading(_)) => {
                if let Some((from, to)) = open.take() {
                    let label = heading_label(&body[from..to]);
                    if !label.is_empty() {
                        return Some(label.into_owned());
                    }
                }
                in_heading = false;
            }
            _ if in_heading => {
                let (from, to) = open.unwrap_or((range.start, range.end));
                open = Some((from.min(range.start), to.max(range.end)));
            }
            _ => {}
        }
    }
    None
}

/// A heading's inline source with the surrounding whitespace removed, and line
/// breaks (setext headings only) folded to single spaces.
fn heading_label(src: &str) -> Cow<'_, str> {
    let src = src.trim();
    if src.contains(['\n', '\r']) {
        let lines: Vec<&str> =
            src.split(['\n', '\r']).map(str::trim).filter(|l| !l.is_empty()).collect();
        Cow::Owned(lines.join(" "))
    } else {
        Cow::Borrowed(src)
    }
}

/// Split a document body into chunks.
///
/// All arithmetic is in **characters**, not bytes. A Chinese corpus is
/// multi-byte UTF-8; slicing on a byte budget would either panic on a char
/// boundary or silently produce invalid UTF-8.
pub fn chunk_body(body: &str, opts: ChunkOptions) -> Vec<Chunk> {
    chunk_body_for("", body, opts)
}

/// Same as [`chunk_body`] but scopes chunk ids to a document path.
pub fn chunk_body_for(path: &str, body: &str, opts: ChunkOptions) -> Vec<Chunk> {
    chunk_body_with_links(path, body, opts).0
}

/// Chunks, `[[wikilink]]` targets and the first heading from a single parse.
///
/// Heading collection and link extraction both need the CommonMark parse, so
/// they share it: [`BodyIndex`] is built once from `ENABLE_WIKILINKS` events and
/// hands back both. Inline base64 image payloads are folded before the parse
/// (they are the bulk of a pasted screenshot's note, and the payload is not
/// text), but only the payload is replaced: no `[[wikilink]]` is touched, and
/// every line keeps its number.
pub(crate) fn chunk_body_with_links(
    path: &str,
    original: &str,
    opts: ChunkOptions,
) -> (Vec<Chunk>, Vec<String>, Option<String>) {
    let folded = fold_inline_base64_images(original);
    let body = folded.as_ref();
    let (index, links) = BodyIndex::with_links(body);
    let chunks = match opts.strategy {
        Strategy::Window => window_chunks(path, body, &index, opts),
        Strategy::Markdown => markdown_chunks(path, body, &index, opts),
    };
    // Only folded documents need a separate title lookup on the original text.
    let title = match folded {
        Cow::Borrowed(_) => index.headings.into_iter().next().map(|h| h.text.into_owned()),
        Cow::Owned(_) => first_heading(original),
    };
    (chunks, links, title)
}

/// Replace single-line image payloads before building the chunk index. Every
/// newline and every byte outside the payload keeps its original line number.
pub(crate) fn fold_inline_base64_images(body: &str) -> Cow<'_, str> {
    const PREFIX: &[u8] = b"data:image/";
    const BASE64: &[u8] = b";base64";
    let bytes = body.as_bytes();
    let mut folded = None;
    let mut copied = 0;
    for (start, _) in body.match_indices(['d', 'D']) {
        if start < copied || (start > 0 && (bytes[start - 1].is_ascii_alphanumeric()
            || matches!(bytes[start - 1], b'_' | b'+' | b'-' | b'.')))
        {
            continue;
        }
        let rest = &bytes[start..];
        if !rest.get(..PREFIX.len()).is_some_and(|p| p.eq_ignore_ascii_case(PREFIX)) {
            continue;
        }
        let rest = &rest[PREFIX.len()..];
        // A colon ends the header scan too, so repeated malformed `data:`
        // prefixes cannot cause a rescan of the rest of the line for each one.
        let Some(comma) = rest.iter().position(|&b| {
            !b.is_ascii_graphic() || matches!(b, b',' | b':' | b'(' | b')' | b'<' | b'>' | b'"' | b'\'')
        }) else { continue };
        if rest[comma] != b',' || !rest[..comma].last_chunk::<7>().is_some_and(|s| s.eq_ignore_ascii_case(BASE64)) {
            continue;
        }
        let mime = rest[..comma].split(|&b| b == b';').next().unwrap_or_default();
        if mime.is_empty() || !mime.iter().all(|b| b.is_ascii_alphanumeric() || b"!#$&^_.+-%".contains(b)) {
            continue;
        }
        let payload_len = rest[comma + 1..].iter().take_while(|&&b| {
            b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=' | b'_' | b'%' | b'-')
        }).count();
        if payload_len < 64 {
            continue;
        }
        let payload = start + PREFIX.len() + comma + 1;
        let out = folded.get_or_insert_with(String::new);
        out.push_str(&body[copied..payload]);
        out.push_str("[omitted]");
        copied = payload + payload_len;
    }
    match folded {
        Some(mut out) => {
            out.push_str(&body[copied..]);
            Cow::Owned(out)
        }
        None => Cow::Borrowed(body),
    }
}

/// [`Strategy::Markdown`]: let `text-splitter` choose the cuts, then emit them
/// like windows so line numbers, headings, ids and hashes are computed alike.
fn markdown_chunks(path: &str, body: &str, index: &BodyIndex<'_>, opts: ChunkOptions) -> Vec<Chunk> {
    let mut chunks = Vec::new();
    for (start, end) in markdown_ranges(body, opts) {
        emit(body, index, path, start, end, chunks.len(), &mut chunks);
    }
    chunks
}

/// Byte ranges of the chunks `text-splitter` cuts, trimmed of surrounding
/// whitespace.
///
/// The sizer counts characters. The window path's clamps apply: the target is
/// at least 64 and the overlap at most half of it, which also keeps
/// `with_overlap` (it only rejects an overlap that reaches the target) from
/// failing.
fn markdown_ranges(body: &str, opts: ChunkOptions) -> Vec<(usize, usize)> {
    let target = opts.target_chars.max(64);
    let overlap = opts.overlap_chars.min(target / 2);
    let config = ChunkConfig::new(target)
        .with_overlap(overlap)
        .expect("overlap is clamped below the target")
        .with_trim(true);
    let ranges = MarkdownSplitter::new(config)
        .chunk_indices(body)
        .map(|(start, piece)| (start, start + piece.len()))
        .collect();
    merge_short(body, ranges, opts.min_chars, target)
}

/// Fold every range shorter than `min_chars` characters into the one before it
/// when the union, including whatever lies between them, is at most `target`
/// characters. Ranges are in order, so the result still is.
fn merge_short(
    body: &str,
    ranges: Vec<(usize, usize)>,
    min_chars: usize,
    target: usize,
) -> Vec<(usize, usize)> {
    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(ranges.len());
    for (start, end) in ranges {
        let short = body[start..end].chars().count() < min_chars;
        match merged.last_mut() {
            Some(prev) if short && body[prev.0..end].chars().count() <= target => prev.1 = end,
            _ => merged.push((start, end)),
        }
    }
    merged
}

/// Fill the rolling offset window up to `need` entries, or to the end of the
/// body, appending `body_len` as a sentinel so "reached EOF" is one comparison.
fn fill_offsets(
    offsets: &mut VecDeque<usize>,
    chars: &mut std::str::CharIndices<'_>,
    eof_pushed: &mut bool,
    body_len: usize,
    need: usize,
) {
    while offsets.len() < need {
        match chars.next() {
            Some((byte, _)) => offsets.push_back(byte),
            None => {
                if *eof_pushed {
                    break;
                }
                *eof_pushed = true;
                offsets.push_back(body_len);
            }
        }
    }
}

/// [`Strategy::Window`]: the historical chunker.
///
/// The character-to-byte table is a rolling window, not a table of the whole
/// body: it used to hold one `usize` per character, so a 64 MiB ASCII file
/// allocated 512 MiB before the first chunk was emitted. The window only has to
/// reach as far as the current cut and its `min_chars` lookahead, so it holds at
/// most `target + min_chars + 1` offsets — about 3 KiB at the defaults — however
/// long the document is. Cuts are unchanged: same scoring, same tie-breaking,
/// same tail fold.
fn window_chunks(path: &str, body: &str, index: &BodyIndex<'_>, opts: ChunkOptions) -> Vec<Chunk> {
    let target = opts.target_chars.max(64);
    let overlap = opts.overlap_chars.min(target / 2);
    let min_chars = opts.min_chars.min(target);

    let mut chars = body.char_indices();
    let mut eof_pushed = false;
    let mut offsets: VecDeque<usize> = VecDeque::with_capacity(target + min_chars + 1);

    let breaks = collect_breaks(body);

    let mut chunks = Vec::new();
    let mut seq = 0usize;

    loop {
        fill_offsets(&mut offsets, &mut chars, &mut eof_pushed, body.len(), target + 1);
        if offsets.len() <= 1 {
            // The body is empty: there is nothing left to cut.
            break;
        }
        // The whole remainder fits in one window. `eof_pushed` is what makes
        // this exact: filling `target + 1` entries without reaching the end
        // only proves that at least that many characters remain.
        if eof_pushed && offsets.len() - 1 <= target {
            emit(body, index, path, offsets[0], body.len(), seq, &mut chunks);
            break;
        }
        let window_byte = offsets[target];
        // Best break at least min_chars ahead, decayed by squared distance from
        // the window edge, measured in characters. `breaks` is strictly
        // ascending by byte (every line is non-empty), so the window is a
        // contiguous slice; iteration order is unchanged, so ties resolve the
        // same.
        let first_break = offsets[min_chars.max(1)];
        let lo = breaks.partition_point(|b| b.byte < first_break);
        let hi = breaks.partition_point(|b| b.byte <= window_byte);
        let mut best: Option<(usize, f32)> = None;
        for b in &breaks[lo..hi] {
            let break_rel = match offsets.binary_search(&b.byte) {
                Ok(i) => i,
                Err(_) => continue, // not on a char boundary: cannot happen for a line end
            };
            let dist = (target - break_rel) as f32;
            let norm = dist / target as f32;
            let adjusted = b.score * (1.0 - norm * norm * 0.7);
            if best.map(|(_, s)| adjusted > s).unwrap_or(true) {
                best = Some((break_rel, adjusted));
            }
        }
        let cut_rel = best.map_or(target, |(pos, _)| pos);

        // Fold a short *tail* into this chunk. The guard must look at the
        // remainder, not at the cut itself: a cut that lands early because the
        // next break point is close is normal, and treating it as a runt would
        // swallow the entire rest of the document into one chunk.
        fill_offsets(
            &mut offsets,
            &mut chars,
            &mut eof_pushed,
            body.len(),
            cut_rel + min_chars + 1,
        );
        // Below the end of the body the window holds every remaining character
        // plus the sentinel, so this is the true remainder. Otherwise the fill
        // went at least `min_chars` past the cut and the answer is "no".
        let remaining = (offsets.len() - 1).saturating_sub(cut_rel);
        if remaining > 0 && remaining < min_chars {
            emit(body, index, path, offsets[0], body.len(), seq, &mut chunks);
            break;
        }
        emit(body, index, path, offsets[0], offsets[cut_rel], seq, &mut chunks);
        seq += 1;

        // Advance, keeping the overlap; drop the offsets the next window can no
        // longer reach so the window stays window-sized.
        let step = cut_rel.saturating_sub(overlap).max(1);
        offsets.drain(..step).for_each(drop);
    }

    chunks
}

fn emit(
    body: &str,
    index: &BodyIndex<'_>,
    path: &str,
    start: usize,
    end: usize,
    seq: usize,
    out: &mut Vec<Chunk>,
) {
    let slice = &body[start..end];
    let text = slice.trim();
    if text.is_empty() {
        return;
    }
    let heading = index.heading_at(start);
    let text_hash = {
        let mut h = Sha256::new();
        h.update(text.as_bytes());
        hex::encode(h.finalize())
    };
    out.push(Chunk {
        // Identity is (path, seq, text). Omitting `path` makes two files with
        // the same body collide on `chunks.chunk_id UNIQUE`; the second file
        // then loses every chunk to a constraint error while the first keeps
        // them, which looks like "the document was not indexed" for no visible
        // reason. Vectors remain keyed on content only, so identical paragraphs
        // are still embedded once.
        chunk_id: format!(
            "ck_{}",
            &sha256_hex(format!("{path}\u{0}{seq}\u{0}{text_hash}").as_bytes())[..24]
        ),
        seq,
        line_start: index.line_of(start),
        line_end: index.line_of(start + slice.trim_end_matches(['\r', '\n']).len() - 1),
        heading,
        text: text.to_string(),
        text_hash,
    });
}

/// The breadcrumb header prepended to a chunk **for the FTS index only**.
///
/// The writer prepends it to the `body` column it indexes, so BM25F can match a
/// chunk through its path, heading, date or source metadata. It is deliberately
/// **not** part of the chunk's embedding input, and never part of `Chunk.text`:
/// embedding input stays the plain text, so moving a note or retitling it
/// re-indexes the FTS row without invalidating a single vector, and a snippet
/// built from `Chunk.text` always shows the reader real prose rather than
/// synthetic headers. Keeping it out of `Chunk.text` also keeps `text_hash`
/// purely content-addressed.
pub fn breadcrumb(path: &str, heading: Option<&str>, date: Option<&str>, meta: &str) -> String {
    let mut s = String::with_capacity(128);
    s.push_str("[path] ");
    s.push_str(path);
    s.push('\n');
    if let Some(h) = heading {
        s.push_str("[heading] ");
        s.push_str(h);
        s.push('\n');
    }
    if let Some(d) = date {
        if !d.is_empty() {
            s.push_str("[date] ");
            s.push_str(d);
            s.push('\n');
        }
    }
    if !meta.is_empty() {
        s.push_str("[src] ");
        s.push_str(meta);
        s.push('\n');
    }
    s.push_str("────────────────────────\n");
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_on_headings_and_tracks_breadcrumb() {
        let body = "# Alpha\n\
                    some intro text that is long enough to fill a window on its own\n\
                    ## Beta\n\
                    more text here that is also long enough to be its own chunk\n";
        let chunks = chunk_body(
            body,
            ChunkOptions { target_chars: 80, overlap_chars: 0, min_chars: 5, ..ChunkOptions::default() },
        );
        assert!(chunks.len() >= 2, "got {} chunks", chunks.len());
        assert!(chunks.iter().any(|c| c.heading.as_deref() == Some("Alpha > Beta")));
        assert!(chunks.iter().any(|c| c.heading.as_deref() == Some("Alpha")));
    }

    #[test]
    fn does_not_split_inside_code_fence() {
        let body = "# A\nbefore\n```rust\nfn main() { println!(\"hi\"); }\n```\nafter\n";
        let chunks = chunk_body(body, ChunkOptions { target_chars: 40, overlap_chars: 0, min_chars: 5, ..ChunkOptions::default() });
        for c in &chunks {
            if c.text.contains("fn main()") {
                assert!(c.text.contains("```rust"), "code block must stay intact: {:?}", c.text);
            }
        }
    }

    #[test]
    fn overlap_repeats_context() {
        let body = "line one carries enough context\nline two carries enough context\nline three carries enough context\n";
        let chunks = chunk_body(body, ChunkOptions { target_chars: 60, overlap_chars: 20, min_chars: 5, ..ChunkOptions::default() });
        assert!(chunks.len() >= 2);
        assert!(chunks[0].line_end >= chunks[1].line_start);
    }

    #[test]
    fn text_hash_is_content_addressed() {
        let a = chunk_body("same body text here\n", ChunkOptions::default());
        let b = chunk_body("same body text here\n", ChunkOptions::default());
        let c = chunk_body("different body text here\n", ChunkOptions::default());
        assert_eq!(a[0].text_hash, b[0].text_hash);
        assert_ne!(a[0].text_hash, c[0].text_hash);
    }

    #[test]
    fn breadcrumb_is_deterministic() {
        let a = breadcrumb("p/x.md", Some("H > S"), Some("2026-01-01"), "type=note");
        let b = breadcrumb("p/x.md", Some("H > S"), Some("2026-01-01"), "type=note");
        assert_eq!(a, b);
        assert!(a.starts_with("[path] p/x.md\n[heading] H > S"));
    }
}

#[cfg(test)]
mod cjk_boundary_tests {
    use super::*;

    #[test]
    fn never_slices_a_multibyte_char() {
        // 3-byte chars, target not aligned to any boundary.
        let body = "现金流".repeat(400);
        for target in [67usize, 100, 133, 200, 333] {
            let chunks = chunk_body(
                &body,
                ChunkOptions { target_chars: target, overlap_chars: 17, min_chars: 10, ..ChunkOptions::default() },
            );
            assert!(!chunks.is_empty(), "target={target}");
            for c in &chunks {
                // Slicing panics on a non-boundary byte, so reaching here at
                // all proves the cut was legal; re-encoding is the cheap check
                // that the text is still valid UTF-8 after trimming.
                assert!(!c.text.is_empty());
                assert_eq!(c.text, c.text.clone());
            }
            let total: usize = chunks.iter().map(|c| c.text.chars().count()).sum();
            assert!(total >= body.chars().count(), "no text may be lost: {total}");
        }
    }

    #[test]
    fn emoji_does_not_split() {
        let body = "😀🌏🎯".repeat(100);
        let chunks = chunk_body(
            &body,
            ChunkOptions { target_chars: 50, overlap_chars: 5, min_chars: 5, ..ChunkOptions::default() },
        );
        for c in &chunks {
            assert!(c.text.chars().all(|ch| ch != '\u{fffd}'));
        }
    }
}

#[cfg(test)]
mod oversized_regression {
    use super::*;

    #[test]
    fn windows_cover_short_prefixes_and_long_lines_without_gaps() {
        let body = format!("# 标题\nbefore\n{}\nafter", "长行😀".repeat(300));
        let compact = |s: &str| s.chars().filter(|c| !c.is_whitespace()).collect::<String>();
        for min_chars in [0, MIN_CHARS, 1000] {
            let opts = ChunkOptions { target_chars: 80, overlap_chars: 0, min_chars, ..ChunkOptions::default() };
            let chunks = chunk_body(&body, opts);
            assert!(chunks.len() > 10, "min_chars={min_chars}, got {} chunks", chunks.len());
            let reconstructed: String = chunks.iter().map(|c| compact(&c.text)).collect();
            assert!(reconstructed == compact(&body), "text coverage differs at min_chars={min_chars}");
        }
    }

    #[test]
    fn trailing_newlines_do_not_extend_the_chunk_line_range() {
        for strategy in [Strategy::Window, Strategy::Markdown] {
            let opts = ChunkOptions { strategy, ..ChunkOptions::default() };
            let body = "first\n末行";
            let original = chunk_body(body, opts);
            for suffix in ["\n", "\r\n\r\n", "\n\n"] {
                let chunks = chunk_body(&format!("{body}{suffix}"), opts);
                assert_eq!(chunks.len(), 1);
                assert_eq!(chunks[0].line_end, 2);
                assert_eq!(chunks[0].text, body);
                assert_eq!(chunks[0].text_hash, original[0].text_hash);
                assert_eq!(chunks[0].chunk_id, original[0].chunk_id);
            }
        }
    }

    #[test]
    fn inline_images_omit_only_the_long_payload_for_both_strategies() {
        let payload = "Ab0+/=_%-".repeat(8);
        let body = format!(
            "# 标题\r\n图 ![示意](DaTa:ImAgE/svG+xml;charset=utf-8;BaSe64,{payload}) 后\r\n<img src=\"data:image/png;base64,{payload}\">\r\n结尾"
        );
        let expected = "# 标题\r\n图 ![示意](DaTa:ImAgE/svG+xml;charset=utf-8;BaSe64,[omitted]) 后\r\n<img src=\"data:image/png;base64,[omitted]\">\r\n结尾";
        for strategy in [Strategy::Window, Strategy::Markdown] {
            let opts = ChunkOptions { strategy, ..ChunkOptions::default() };
            let chunks = chunk_body(&body, opts);
            assert_eq!(chunks.len(), 1, "{strategy:?}");
            assert_eq!(chunks[0].text, expected, "{strategy:?}");
            assert_eq!((chunks[0].line_start, chunks[0].line_end), (1, 4));
        }
    }

    #[test]
    fn non_image_and_incomplete_data_uris_stay_verbatim() {
        let payload = "A".repeat(64);
        let body = format!(
            "data:text/plain;base64,{payload}\nmetadata:image/png;base64,{payload}\n\
             data:image/;base64,{payload}\ndata:image/png;notbase64,{payload}\n\
             data:image/png;\nbase64,{payload}\ndata:image/png;base64,{}\r\n{payload}",
            "A".repeat(63)
        );
        let chunks = chunk_body(&body, ChunkOptions { target_chars: 1024, ..ChunkOptions::default() });
        assert_eq!(chunks[0].text, body);
    }

    #[test]
    fn a_document_without_blank_lines_still_splits() {
        // A single enormous "line" (e.g. a generated log with no newlines) must
        // still be cut; otherwise one chunk swallows the whole file and trips
        // provider input limits.
        let body = "现金流测试".repeat(20000);
        let chunks = chunk_body(&body, ChunkOptions::default());
        assert!(chunks.len() > 50, "got {} chunks", chunks.len());
        for c in &chunks {
            assert!(
                c.text.chars().count() <= 1200,
                "chunk too large: {} chars",
                c.text.chars().count()
            );
        }
    }

    #[test]
    fn ordinary_long_document_splits_near_target() {
        let mut body = String::new();
        for i in 0..200 {
            body.push_str(&format!("这是第 {i} 行内容，用来填充足够长的正文以触发分块逻辑。\n"));
        }
        let chunks = chunk_body(&body, ChunkOptions::default());
        assert!(chunks.len() >= 5, "got {}", chunks.len());
        for c in &chunks {
            assert!(c.text.chars().count() <= 700, "chunk {} chars", c.text.chars().count());
        }
    }
}

#[cfg(test)]
mod long_document_regression {
    use super::*;

    /// A 100k-character document must produce hundreds of chunks, not two.
    ///
    /// This used to assert against `wiki/log.md`, but that file is edited by a
    /// concurrent process and its size moved under the test. A synthetic body
    /// of the same magnitude tests the same code path without coupling the
    /// test suite to a live corpus.
    #[test]
    fn a_hundred_thousand_chars_yields_many_chunks() {
        // ~36 chars per line * 3000 lines ~= 108k chars, the magnitude the
        // original live file had.
        let body: String = (0..3000)
            .map(|i| format!("这是第 {i} 行日志条目，用来填充足够长的正文以触发分块逻辑。\n"))
            .collect();
        assert!(body.chars().count() > 90_000, "synthetic corpus is {} chars", body.chars().count());
        let chunks = chunk_body_for("log.md", &body, ChunkOptions::default());
        let biggest = chunks.iter().map(|c| c.text.chars().count()).max().unwrap_or(0);
        assert!(
            chunks.len() > 200,
            "produced only {} chunks, biggest {} chars",
            chunks.len(),
            biggest
        );
        assert!(biggest <= 1200, "biggest chunk is {biggest} chars");
    }
}

#[cfg(test)]
mod chunk_id_uniqueness {
    use super::*;

    #[test]
    fn identical_text_in_two_files_gets_distinct_ids() {
        let body = "# 同文\n\n这一段正文在两个文件里完全一样。\n";
        let a = chunk_body_for("a.md", body, ChunkOptions::default());
        let b = chunk_body_for("b.md", body, ChunkOptions::default());
        assert_eq!(a[0].text_hash, b[0].text_hash, "content hash must stay content-only");
        assert_ne!(a[0].chunk_id, b[0].chunk_id, "chunk ids must be path-scoped");
    }

    #[test]
    fn same_file_twice_is_stable() {
        let body = "# T\n\n正文\n";
        let a = chunk_body_for("x.md", body, ChunkOptions::default());
        let b = chunk_body_for("x.md", body, ChunkOptions::default());
        assert_eq!(a[0].chunk_id, b[0].chunk_id);
    }
}

#[cfg(test)]
mod linear_index_oracle {
    //! The window chunker is checked against a reference that scans every
    //! break and rescans the body for line numbers. It takes the heading
    //! lookup as a parameter.
    //!
    //! Both window implementations reject cuts below the minimum. Boundaries,
    //! text, ids, hashes and line numbers must agree. CommonMark headings are
    //! compared to the generator's ground truth where the old heuristic errs.
    use super::*;
    use std::time::{Duration, Instant};

    // ---- Reference implementation (quadratic checks and scans) ----

    fn heading_at_ref(body: &str, pos: usize) -> Option<String> {
        let mut stack: Vec<(usize, String)> = Vec::new();
        let mut offset = 0usize;
        for line in body.split_inclusive('\n') {
            if offset > pos {
                break;
            }
            offset += line.len();
            let t = line.trim_start();
            if let Some(rest) = t.strip_prefix('#') {
                let level = 1 + rest.chars().take_while(|c| *c == '#').count();
                let text = rest.trim_start_matches('#').trim();
                if text.is_empty() || !(1..=6).contains(&level) {
                    continue;
                }
                while stack.last().map(|(l, _)| *l >= level).unwrap_or(false) {
                    stack.pop();
                }
                stack.push((level, text.to_string()));
            }
        }
        if stack.is_empty() {
            None
        } else {
            Some(
                stack
                    .iter()
                    .map(|(_, t)| t.as_str())
                    .collect::<Vec<_>>()
                    .join(" > "),
            )
        }
    }

    pub(super) fn line_of_ref(body: &str, byte: usize) -> usize {
        body.as_bytes()[..byte.min(body.len())]
            .iter()
            .filter(|b| **b == b'\n')
            .count()
            + 1
    }

    /// Heading path at a byte offset; the only thing the reference chunker lets
    /// the caller choose.
    type HeadingOf<'a> = &'a dyn Fn(usize) -> Option<String>;

    fn emit_ref(
        body: &str,
        path: &str,
        (start, end): (usize, usize),
        seq: usize,
        heading_of: HeadingOf<'_>,
        out: &mut Vec<Chunk>,
    ) {
        let slice = &body[start..end];
        let text = slice.trim();
        if text.is_empty() {
            return;
        }
        let heading = heading_of(start);
        let text_hash = {
            let mut h = Sha256::new();
            h.update(text.as_bytes());
            hex::encode(h.finalize())
        };
        out.push(Chunk {
            chunk_id: format!(
                "ck_{}",
                &sha256_hex(format!("{path}\u{0}{seq}\u{0}{text_hash}").as_bytes())[..24]
            ),
            seq,
            line_start: line_of_ref(body, start),
            line_end: line_of_ref(body, start) + slice.trim_end_matches(['\r', '\n']).lines().count() - 1,
            heading,
            text: text.to_string(),
            text_hash,
        });
    }

    fn chunk_body_for_ref(
        path: &str,
        body: &str,
        opts: ChunkOptions,
        heading_of: HeadingOf<'_>,
    ) -> Vec<Chunk> {
        let target = opts.target_chars.max(64);
        let overlap = opts.overlap_chars.min(target / 2);
        let min_chars = opts.min_chars.min(target);
        let mut offsets: Vec<usize> = body.char_indices().map(|(b, _)| b).collect();
        offsets.push(body.len());
        let nchars = offsets.len() - 1;
        let breaks = collect_breaks(body);
        let mut chunks = Vec::new();
        let mut start_char = 0usize;
        let mut seq = 0usize;
        while start_char < nchars {
            let start_byte = offsets[start_char];
            let window_char = (start_char + target).min(nchars);
            let window_byte = offsets[window_char];
            if window_char >= nchars {
                emit_ref(body, path, (start_byte, body.len()), seq, heading_of, &mut chunks);
                break;
            }
            let mut best: Option<(usize, f32)> = None;
            for b in breaks.iter().filter(|b| b.byte > start_byte && b.byte <= window_byte) {
                let break_char = match offsets.binary_search(&b.byte) {
                    Ok(i) => i,
                    Err(_) => continue,
                };
                if break_char - start_char < min_chars {
                    continue;
                }
                let dist = (window_char - break_char) as f32;
                let norm = dist / target as f32;
                let adjusted = b.score * (1.0 - norm * norm * 0.7);
                if best.map(|(_, s)| adjusted > s).unwrap_or(true) {
                    best = Some((b.byte, adjusted));
                }
            }
            let cut_byte = match best {
                Some((byte, _)) if byte > start_byte => byte,
                _ => window_byte,
            };
            let cut_char = offsets.binary_search(&cut_byte).unwrap_or(window_char);
            let remaining = nchars - cut_char;
            if remaining > 0 && remaining < min_chars {
                emit_ref(body, path, (start_byte, body.len()), seq, heading_of, &mut chunks);
                break;
            }
            emit_ref(body, path, (start_byte, cut_byte), seq, heading_of, &mut chunks);
            seq += 1;
            let next_char = cut_char.saturating_sub(overlap).max(start_char + 1);
            start_char = next_char;
        }
        chunks
    }

    /// The reference windows with the historical "starts with `#`" headings.
    pub(super) fn chunk_body_for_old(path: &str, body: &str, opts: ChunkOptions) -> Vec<Chunk> {
        chunk_body_for_ref(path, body, opts, &|pos| heading_at_ref(body, pos))
    }

    type Key = (String, usize, usize, usize, Option<String>, String, String);

    fn key(c: &Chunk) -> Key {
        (
            c.chunk_id.clone(),
            c.seq,
            c.line_start,
            c.line_end,
            c.heading.clone(),
            c.text.clone(),
            c.text_hash.clone(),
        )
    }

    /// Every field, including the heading.
    fn assert_same(new: &[Chunk], old: &[Chunk], ctx: &str) {
        assert_eq!(new.len(), old.len(), "chunk count differs: {ctx}");
        for (i, (n, o)) in new.iter().zip(old).enumerate() {
            assert_eq!(key(n), key(o), "chunk {i} differs: {ctx}");
        }
    }

    /// Every field that a stored embedding or row depends on except `heading`.
    fn assert_same_but_heading(new: &[Chunk], old: &[Chunk], ctx: &str) {
        assert_eq!(new.len(), old.len(), "chunk count differs: {ctx}");
        for (i, (n, o)) in new.iter().zip(old).enumerate() {
            let (mut kn, mut ko) = (key(n), key(o));
            kn.4 = None;
            ko.4 = None;
            assert_eq!(kn, ko, "chunk {i} differs outside its heading: {ctx}");
        }
    }

    // ---- Deterministic document generators (splitmix64, no dependencies) ----

    pub(super) struct Rng(pub(super) u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        }
        pub(super) fn below(&mut self, n: usize) -> usize {
            (self.next() % n as u64) as usize
        }
        pub(super) fn pick<'a>(&mut self, items: &[&'a str]) -> &'a str {
            items[self.below(items.len())]
        }
    }

    const CJK: &[&str] = &[
        "现", "金", "流", "测", "试", "这", "是", "第", "行", "内", "容", "用", "来", "填", "充",
        "足", "够", "长", "的", "正", "文", "分", "块", "逻", "辑", "。", "，", "：", "「", "」",
    ];
    const ASCII: &[&str] = &[
        "alpha ", "beta ", "gamma", "delta ", "keen ", "index", "chunk ", "#tag ", "a#b ", "x",
        " ", "  ", "\t", "## ", "-",
    ];
    const EMOJI: &[&str] = &["😀", "🌏", "🎯", "👍🏽", "🇨🇳", "👨‍👩‍👧", "\u{3000}"];

    pub(super) fn words(rng: &mut Rng, n: usize) -> String {
        let mut s = String::new();
        for _ in 0..n {
            let pool = match rng.below(10) {
                0..=4 => CJK,
                5..=8 => ASCII,
                _ => EMOJI,
            };
            s.push_str(rng.pick(pool));
        }
        s
    }

    // -- Wild documents: anything goes, no ground truth. They prove that the
    // chunk boundaries, text, ids and line numbers match the old chunker no
    // matter what the input looks like (headings are not compared).

    fn heading_line(rng: &mut Rng) -> String {
        // U+3000 is Unicode whitespace, so trim_start strips it too.
        let indent = rng.pick(&["", "", "", " ", "  ", "   ", "\t", "\u{3000}"]);
        // Levels 7 and 8 must be skipped by the stack walk.
        let hashes = "#".repeat(1 + rng.below(8));
        let sep = rng.pick(&[" ", " ", "", "  ", "\t"]);
        let text = match rng.below(8) {
            0 => String::new(),
            1 => "##".to_string(),
            2 => " ## ".to_string(),
            3 => {
                let n = 1 + rng.below(3);
                format!("{} ##", words(rng, n))
            }
            _ => {
                let n = 1 + rng.below(8);
                words(rng, n)
            }
        };
        format!("{indent}{hashes}{sep}{text}")
    }

    pub(super) fn gen_doc(rng: &mut Rng, approx_bytes: usize) -> String {
        let eol_mode = rng.below(4); // 0,1: LF; 2: CRLF; 3: mixed
        let mut out = String::new();
        let mut in_fence = false;
        while out.len() < approx_bytes {
            let line = match rng.below(22) {
                0..=3 => heading_line(rng),
                4 => {
                    let n = 1 + rng.below(4);
                    format!("#{}", words(rng, n)) // `#tag`-style lines
                }
                5 => {
                    in_fence = !in_fence;
                    if in_fence {
                        rng.pick(&["```rust", "```", "~~~", "~~~ text", "  ```py"]).to_string()
                    } else {
                        rng.pick(&["```", "~~~", " ```"]).to_string()
                    }
                }
                6 | 7 => {
                    // Shell/Python comments: look like headings, inside or
                    // outside a fence.
                    let n = 1 + rng.below(6);
                    format!("{}# {}", rng.pick(&["", "    ", "  "]), words(rng, n))
                }
                8 | 9 => String::new(),
                10 => rng.pick(&["   ", "\t", "\u{3000}"]).to_string(),
                11 => rng
                    .pick(&["---", "***", "___", "- item", "* item", "+ item", "ab", "1.", "#"])
                    .to_string(),
                12 => {
                    let n = 200 + rng.below(1500);
                    words(rng, n) // very long line
                }
                13 => {
                    let n = 1 + rng.below(30);
                    (0..n).map(|_| rng.pick(EMOJI)).collect()
                }
                _ => {
                    let n = 1 + rng.below(60);
                    words(rng, n)
                }
            };
            out.push_str(&line);
            let eol = match eol_mode {
                0 | 1 => "\n",
                2 => "\r\n",
                _ => rng.pick(&["\n", "\n", "\r\n", "\n\n", "\r", "\r\n\r\n"]),
            };
            out.push_str(eol);
        }
        if rng.below(3) == 0 {
            // No trailing newline.
            while out.ends_with('\n') || out.ends_with('\r') {
                out.pop();
            }
        }
        out
    }

    // -- Structured documents: every block is generated, so the heading
    // structure is known. `clean` documents contain only constructs on which
    // the old scan and CommonMark agree; `dirty` ones add everything they
    // disagree on.

    /// A heading CommonMark finds: the line it starts on, its level and its
    /// label (inline source text, edges trimmed).
    pub(super) struct TrueHeading {
        pub(super) line_start: usize,
        pub(super) level: usize,
        pub(super) label: String,
    }

    /// "Last heading at or before `pos`", joined with " > ": the contract of
    /// `BodyIndex::heading_at`, replayed from the recorded truth.
    pub(super) fn heading_from_truth(truth: &[TrueHeading], pos: usize) -> Option<String> {
        let mut stack: Vec<(usize, &str)> = Vec::new();
        for h in truth.iter().take_while(|h| h.line_start <= pos) {
            while stack.last().map(|(l, _)| *l >= h.level).unwrap_or(false) {
                stack.pop();
            }
            stack.push((h.level, &h.label));
        }
        if stack.is_empty() {
            None
        } else {
            Some(stack.iter().map(|(_, t)| *t).collect::<Vec<_>>().join(" > "))
        }
    }

    const MARKUP: &[&str] = &[
        "**粗体**",
        "`code`",
        "[链接](https://example.com/a)",
        "*em*",
        "&amp;",
        "<b>x</b>",
        "![img](a.png)",
    ];

    struct Gen {
        out: String,
        truth: Vec<TrueHeading>,
        eol: &'static str,
        /// The last line is paragraph text: a `---` or `===` line directly
        /// below it would be a setext underline, and an indented line a
        /// continuation, so such blocks start with a blank line.
        para: bool,
    }

    impl Gen {
        fn line(&mut self, text: &str) {
            self.out.push_str(text);
            self.out.push_str(self.eol);
        }

        fn blank(&mut self) {
            self.line("");
            self.para = false;
        }

        fn need_blank(&mut self) {
            if self.para {
                self.blank();
            }
        }

        fn heading(&mut self, level: usize, label: &str) -> usize {
            let start = self.out.len();
            self.truth.push(TrueHeading { line_start: start, level, label: label.to_string() });
            start
        }

        /// A label that survives both parsers unchanged: no edge whitespace,
        /// never ends in `#`, optional inline markup.
        fn label(rng: &mut Rng) -> String {
            let n = 1 + rng.below(6);
            let mut raw = words(rng, n);
            if rng.below(4) == 0 {
                raw = format!("{raw} {}", rng.pick(MARKUP));
            }
            let t = raw.trim().trim_end_matches(|c: char| c == '#' || c.is_whitespace());
            if t.is_empty() {
                "字".to_string()
            } else {
                t.to_string()
            }
        }

        /// Text that cannot start any block: a CJK first character.
        fn text(rng: &mut Rng) -> String {
            let n = 1 + rng.below(40);
            format!("字{}", words(rng, n))
        }

        fn atx(&mut self, rng: &mut Rng, dirty: bool) {
            let indent = " ".repeat(rng.below(4));
            let level = 1 + rng.below(6);
            let sep = rng.pick(&[" ", " ", "  ", "\t"]);
            let label = Self::label(rng);
            // A closing sequence is CommonMark, but the old scan kept it.
            let tail = if dirty {
                rng.pick(&["", " ", "\t", " ##", " ### ", "  #"])
            } else {
                rng.pick(&["", "", " ", "\t"])
            };
            let line = format!("{indent}{}{sep}{label}{tail}", "#".repeat(level));
            self.heading(level, &label);
            self.line(&line);
            self.para = false;
        }

        fn paragraph(&mut self, rng: &mut Rng) {
            for _ in 0..1 + rng.below(3) {
                let t = Self::text(rng);
                self.line(&t);
            }
            self.para = true;
        }

        fn list_of_text(&mut self, rng: &mut Rng) {
            self.need_blank();
            for _ in 0..1 + rng.below(3) {
                let t = Self::text(rng);
                self.line(&format!("- {t}"));
            }
            self.close_container(rng);
        }

        fn rule(&mut self, rng: &mut Rng) {
            self.need_blank();
            self.line(rng.pick(&["---", "***", "___", "- - -", "-----", "* * *"]));
        }

        /// Headings that only the old scan sees as empty or not at all.
        fn empty_heading(&mut self, rng: &mut Rng) {
            self.line(rng.pick(&["#", "# ", "###"]));
            self.para = false;
        }

        fn fence(&mut self, rng: &mut Rng, hashes_inside: bool) {
            let ch = rng.pick(&["`", "~"]);
            let len = 3 + rng.below(2);
            let info = rng.pick(&["", "rust", "sh", "text x"]);
            let open = format!("{}{}{}", " ".repeat(rng.below(4)), ch.repeat(len), info);
            self.line(&open);
            for _ in 0..rng.below(5) {
                let l = if hashes_inside {
                    rng.pick(&[
                        "# comment",
                        "## also a comment",
                        "#!/bin/sh",
                        "    # indented comment",
                        "###### deep",
                        "# 字 heading-like",
                    ])
                    .to_string()
                } else {
                    Self::text(rng)
                };
                self.line(&l);
            }
            let close = format!("{}{}", " ".repeat(rng.below(4)), ch.repeat(len + rng.below(3)));
            self.line(&close);
            self.para = false;
        }

        /// Lines the old scan took for headings and CommonMark reads as text.
        fn not_a_heading(&mut self, rng: &mut Rng) {
            let n = 1 + rng.below(3);
            let w = words(rng, n);
            let line = match rng.below(7) {
                0 => format!("#tag{w}"),
                1 => "#todo 字".to_string(),
                2 => "#2024-01-01".to_string(),
                3 => "\u{3000}# 全角缩进".to_string(),
                4 => "#\u{3000}全角空格".to_string(),
                5 => "####### seven hashes".to_string(),
                _ => "\\# escaped".to_string(),
            };
            self.line(&line);
            self.para = true;
        }

        fn setext(&mut self, rng: &mut Rng) {
            self.need_blank();
            let start = self.out.len();
            let rows = 1 + rng.below(2);
            let mut label = Vec::new();
            for _ in 0..rows {
                let l = format!("字{}", Self::label(rng));
                self.line(&format!("{}{l}", " ".repeat(rng.below(4))));
                label.push(l);
            }
            let (ch, level) = if rng.below(2) == 0 { ("=", 1) } else { ("-", 2) };
            let under = format!("{}{}", " ".repeat(rng.below(4)), ch.repeat(3 + rng.below(5)));
            self.line(&under);
            self.truth.push(TrueHeading { line_start: start, level, label: label.join(" ") });
            self.para = false;
        }

        fn indented_code(&mut self, rng: &mut Rng) {
            self.need_blank();
            for _ in 0..1 + rng.below(3) {
                let indent = rng.pick(&["    ", "\t", "     ", "      "]);
                let body = rng.pick(&["# code", "## still code", "#!/bin/sh", "字 code"]);
                self.line(&format!("{indent}{body}"));
            }
            self.para = false;
        }

        /// A container block ends with a blank line, a text line at column 0
        /// and another blank line, so nothing generated afterwards can be
        /// absorbed by it.
        fn close_container(&mut self, rng: &mut Rng) {
            self.blank();
            let t = Self::text(rng);
            self.line(&t);
            self.blank();
        }

        fn quoted(&mut self, rng: &mut Rng) {
            self.need_blank();
            let indent = " ".repeat(rng.below(4));
            for i in 0..1 + rng.below(3) {
                let marks = rng.pick(&["> ", "> ", "> > ", ">"]);
                if i == 0 || rng.below(2) == 0 {
                    let level = 1 + rng.below(6);
                    let label = Self::label(rng);
                    self.heading(level, &label);
                    self.line(&format!("{indent}{marks}{} {label}", "#".repeat(level)));
                } else {
                    let t = Self::text(rng);
                    self.line(&format!("{indent}{marks}{t}"));
                }
            }
            self.close_container(rng);
        }

        fn listed(&mut self, rng: &mut Rng) {
            self.need_blank();
            let indent = " ".repeat(rng.below(4));
            let bullet = rng.pick(&["-", "*", "+"]);
            let ordered = rng.below(3) == 0;
            for i in 0..1 + rng.below(3) {
                let marker = if ordered { format!("{}.", i + 1) } else { bullet.to_string() };
                if i == 0 || rng.below(2) == 0 {
                    let level = 1 + rng.below(6);
                    let label = Self::label(rng);
                    self.heading(level, &label);
                    self.line(&format!("{indent}{marker} {} {label}", "#".repeat(level)));
                } else {
                    let t = Self::text(rng);
                    self.line(&format!("{indent}{marker} {t}"));
                }
            }
            self.close_container(rng);
        }

        fn html(&mut self, rng: &mut Rng) {
            self.need_blank();
            let inner = |rng: &mut Rng| {
                rng.pick(&["# not a heading", "## nor this", "字 text", "###### nor this"])
            };
            match rng.below(3) {
                0 => {
                    self.line(rng.pick(&["<div>", "<details>", "<section class=\"x\">"]));
                    for _ in 0..1 + rng.below(3) {
                        self.line(inner(rng));
                    }
                    self.line("</div>");
                }
                1 => {
                    self.line("<!--");
                    for _ in 0..1 + rng.below(3) {
                        self.line(inner(rng));
                    }
                    self.line("-->");
                }
                _ => {
                    self.line("<pre>");
                    for _ in 0..1 + rng.below(3) {
                        self.line(inner(rng));
                    }
                    self.line("</pre>");
                }
            }
            // Type 6 blocks end at a blank line.
            self.blank();
        }
    }

    pub(super) fn gen_structured(
        rng: &mut Rng,
        approx_bytes: usize,
        dirty: bool,
    ) -> (String, Vec<TrueHeading>) {
        let eol = if rng.below(3) == 0 { "\r\n" } else { "\n" };
        let mut g = Gen { out: String::new(), truth: Vec::new(), eol, para: false };
        while g.out.len() < approx_bytes {
            match rng.below(if dirty { 17 } else { 8 }) {
                0 | 1 => g.atx(rng, false),
                2 | 3 => g.paragraph(rng),
                4 => g.blank(),
                5 => g.fence(rng, false),
                6 => g.rule(rng),
                7 => {
                    if rng.below(2) == 0 {
                        g.empty_heading(rng)
                    } else {
                        g.list_of_text(rng)
                    }
                }
                // Dirty documents only.
                8 => g.fence(rng, true),
                9 => g.not_a_heading(rng),
                10 => g.setext(rng),
                11 => g.indented_code(rng),
                12 => g.quoted(rng),
                13 => g.listed(rng),
                14 => g.html(rng),
                15 => g.atx(rng, true),
                _ => {
                    // The old scan reads these as a heading with text "##".
                    g.line(rng.pick(&["##  ##", "### ###"]));
                    g.para = false;
                }
            }
        }
        if dirty && rng.below(4) == 0 {
            // An unterminated fence runs to the end of the document.
            g.line("```");
            g.line("# trailing comment");
            g.line("## and another");
        }
        if rng.below(3) == 0 {
            // No trailing newline.
            while g.out.ends_with('\n') || g.out.ends_with('\r') {
                g.out.pop();
            }
        }
        (g.out, g.truth)
    }

    fn option_sets() -> Vec<ChunkOptions> {
        vec![
            ChunkOptions::default(),
            ChunkOptions {
                target_chars: 64,
                overlap_chars: 0,
                min_chars: 5,
                ..ChunkOptions::default()
            },
            // target is clamped up to 64; min 0 never folds a tail.
            ChunkOptions {
                target_chars: 10,
                overlap_chars: 3,
                min_chars: 0,
                ..ChunkOptions::default()
            },
            // overlap is clamped to target / 2: advances can be a single char.
            ChunkOptions {
                target_chars: 120,
                overlap_chars: 100,
                min_chars: 30,
                ..ChunkOptions::default()
            },
            // min > target: clamp to the window size.
            ChunkOptions {
                target_chars: 200,
                overlap_chars: 20,
                min_chars: 250,
                ..ChunkOptions::default()
            },
            ChunkOptions {
                target_chars: 97,
                overlap_chars: 17,
                min_chars: 13,
                ..ChunkOptions::default()
            },
            // The writer tests' fixture options.
            ChunkOptions {
                target_chars: 60,
                overlap_chars: 0,
                min_chars: 10,
                ..ChunkOptions::default()
            },
        ]
    }

    /// Documents on which the old scan and CommonMark agree.
    pub(super) const EDGE_SAME: &[&str] = &[
        "",
        "\n",
        "\n\n\n",
        "   ",
        "#",
        "# ",
        "#\n",
        "# a",
        "# a\n",
        "####### seven\n# one\n######## eight\n",
        "## two first\n# one\n### three\n## two again\n",
        "# A\n## B\n### C\n## D\n#### E\n# F\n",
        "# A\r\n\r\n## B\r\nbody\r\n",
        "text\n# H",
        "😀\n# 🎯\n👍🏽",
        "# 现金流笔记\n\n## 一\n\n资金流入与流出的时间序列要按周对齐，口径和账期一起看，不能只看余额。\n\n\
         ## 二\n\n沉没成本已经发生且不可回收，只比较未来的增量收益与增量成本。\n\n\
         ## 三\n\n检索底座的向量分层决定回填成本。\n",
    ];

    /// A heading CommonMark finds: (line start byte, level, label).
    pub(super) type EdgeHeading = (usize, usize, &'static str);

    /// Documents on which they disagree, with the headings CommonMark finds as
    /// (line start byte, level, label).
    pub(super) const EDGE_CHANGED: &[(&str, &[EdgeHeading])] = &[
        // `#tag` lines are text.
        ("#a\n##b\n###c\n", &[]),
        // A closing sequence is not part of the label; an empty heading is
        // skipped (the old scan kept "##" as its text).
        ("# A ##\n##  ##\n## B ## \n", &[(0, 1, "A"), (14, 2, "B")]),
        // Only spaces indent a heading, at most three.
        ("\u{3000}# 全角缩进\n\t## tab\n    # four\n", &[]),
        // A fence hides `#` lines (the old comment said: "heading_at sees it").
        ("```\n# not a heading\n```\nafter\n", &[]),
        ("# Real\n```sh\n# comment\n```\n## Next\n", &[(0, 1, "Real"), (27, 2, "Next")]),
        // Setext headings.
        ("Title\n=====\n\nSub\n---\n", &[(0, 1, "Title"), (13, 2, "Sub")]),
    ];

    fn truth_of(heads: &[(usize, usize, &str)]) -> Vec<TrueHeading> {
        heads
            .iter()
            .map(|&(line_start, level, label)| TrueHeading {
                line_start,
                level,
                label: label.to_string(),
            })
            .collect()
    }

    /// Both lookups are piecewise constant: `heading_at` can only change at a
    /// line start and `line_of` only just past a '\n'. Probing every such
    /// boundary and its neighbours (plus a stride of interior bytes and the
    /// out-of-range tail) is therefore as strong as probing every byte.
    fn check_index(doc: &str, expected_heading: Option<HeadingOf<'_>>, ctx: &str) {
        let index = BodyIndex::new(doc);
        let mut probes: Vec<usize> = vec![0, 1, doc.len(), doc.len() + 1, doc.len() + 2, usize::MAX];
        let mut offset = 0usize;
        for line in doc.split_inclusive('\n') {
            probes.extend([offset.saturating_sub(1), offset, offset + 1]);
            offset += line.len();
        }
        for (i, b) in doc.bytes().enumerate() {
            if b == b'\n' || i % 61 == 0 {
                probes.extend([i, i + 1]);
            }
        }
        probes.sort_unstable();
        probes.dedup();
        for pos in probes {
            if let Some(expected) = expected_heading {
                assert_eq!(index.heading_at(pos), expected(pos), "heading_at({pos}) differs: {ctx}");
            }
            assert_eq!(index.line_of(pos), line_of_ref(doc, pos), "line_of({pos}) differs: {ctx}");
        }
    }

    #[test]
    fn index_matches_the_references_at_every_boundary() {
        for (i, doc) in EDGE_SAME.iter().enumerate() {
            let old = |pos: usize| heading_at_ref(doc, pos);
            check_index(doc, Some(&old), &format!("same edge doc {i}: {doc:?}"));
        }
        for (i, (doc, heads)) in EDGE_CHANGED.iter().enumerate() {
            let truth = truth_of(heads);
            let expected = |pos: usize| heading_from_truth(&truth, pos);
            check_index(doc, Some(&expected), &format!("changed edge doc {i}: {doc:?}"));
        }
        // Wild documents: line numbers only.
        for seed in 0..200u64 {
            let mut rng = Rng(seed);
            let size = rng.below(2000);
            let doc = gen_doc(&mut rng, size);
            check_index(&doc, None, &format!("wild seed {seed}"));
        }
        for seed in 0..100u64 {
            for dirty in [false, true] {
                let mut rng = Rng(0x5EED ^ seed);
                let size = rng.below(2500);
                let (doc, truth) = gen_structured(&mut rng, size, dirty);
                let expected = |pos: usize| heading_from_truth(&truth, pos);
                let ctx = format!("structured seed {seed}, dirty {dirty}");
                check_index(&doc, Some(&expected), &ctx);
                if !dirty {
                    let old = |pos: usize| heading_at_ref(&doc, pos);
                    check_index(&doc, Some(&old), &format!("{ctx} vs the old scan"));
                }
            }
        }
    }

    fn documents(label: &str, seeds: u64, wild: bool, dirty: bool) -> Vec<(String, String, Vec<TrueHeading>)> {
        (0..seeds)
            .map(|seed| {
                let mut rng = Rng(0xC0FFEE ^ seed ^ u64::from(dirty) << 40);
                let size = match rng.below(10) {
                    0 => rng.below(64),
                    1..=7 => rng.below(1500),
                    _ => 1500 + rng.below(3000),
                };
                let (doc, truth) = if wild {
                    (gen_doc(&mut rng, size), Vec::new())
                } else {
                    gen_structured(&mut rng, size, dirty)
                };
                (format!("{label} seed {seed}"), doc, truth)
            })
            .collect()
    }

    /// The path only feeds chunk_id; alternate it instead of doubling the
    /// (quadratic) reference work.
    fn path_for(i: usize) -> &'static str {
        if i.is_multiple_of(2) {
            ""
        } else {
            "notes/日志.md"
        }
    }

    #[test]
    fn boundaries_ids_and_lines_match_the_old_chunker_on_any_input() {
        let opts = option_sets();
        let mut compared = 0usize;
        let mut docs: Vec<(String, String)> = EDGE_SAME
            .iter()
            .chain(EDGE_CHANGED.iter().map(|(d, _)| d))
            .enumerate()
            .map(|(i, d)| (format!("edge doc {i}"), d.to_string()))
            .collect();
        docs.extend(documents("wild", 120, true, false).into_iter().map(|(n, d, _)| (n, d)));
        docs.extend(documents("dirty", 60, false, true).into_iter().map(|(n, d, _)| (n, d)));
        for (di, (name, doc)) in docs.iter().enumerate() {
            let path = path_for(di);
            for (oi, o) in opts.iter().enumerate() {
                let new = chunk_body_for(path, doc, *o);
                let old = chunk_body_for_old(path, doc, *o);
                assert_same_but_heading(&new, &old, &format!("{name}, opts #{oi}, path {path:?}"));
                compared += new.len();
            }
        }
        eprintln!("oracle compared {compared} chunks over {} documents", docs.len());
        assert!(compared > 8_000, "oracle compared only {compared} chunks");
    }

    #[test]
    fn documents_without_fenced_hashes_or_setext_are_byte_identical_to_the_old_chunker() {
        let opts = option_sets();
        let (mut compared, mut with_heading) = (0usize, 0usize);
        let docs = documents("clean", 150, false, false);
        for (di, (name, doc, truth)) in docs.iter().enumerate() {
            let path = path_for(di);
            for (oi, o) in opts.iter().enumerate() {
                let new = chunk_body_for(path, doc, *o);
                let old = chunk_body_for_old(path, doc, *o);
                assert_same(&new, &old, &format!("{name}, opts #{oi}, path {path:?}"));
                let by_truth = chunk_body_for_ref(path, doc, *o, &|p| heading_from_truth(truth, p));
                assert_same(&new, &by_truth, &format!("{name} vs ground truth, opts #{oi}"));
                compared += new.len();
                with_heading += new.iter().filter(|c| c.heading.is_some()).count();
            }
        }
        eprintln!("clean docs: {compared} chunks byte-identical, {with_heading} carry a heading");
        assert!(compared > 8_000, "compared only {compared} chunks");
        assert!(with_heading > 2_000, "only {with_heading} chunks had a heading");
    }

    #[test]
    fn documents_with_fenced_hashes_and_setext_differ_only_where_the_old_heading_was_wrong() {
        let opts = option_sets();
        let (mut compared, mut changed, mut old_wrong_none) = (0usize, 0usize, 0usize);
        let docs = documents("dirty", 150, false, true);
        for (di, (name, doc, truth)) in docs.iter().enumerate() {
            let path = path_for(di);
            for (oi, o) in opts.iter().enumerate() {
                let ctx = format!("{name}, opts #{oi}, path {path:?}");
                let new = chunk_body_for(path, doc, *o);
                let old = chunk_body_for_old(path, doc, *o);
                // Nothing a vector or a row depends on moved.
                assert_same_but_heading(&new, &old, &ctx);
                // The heading is the CommonMark one.
                let by_truth = chunk_body_for_ref(path, doc, *o, &|p| heading_from_truth(truth, p));
                assert_same(&new, &by_truth, &format!("{ctx} vs ground truth"));
                compared += new.len();
                for (n, o) in new.iter().zip(&old) {
                    if n.heading != o.heading {
                        changed += 1;
                        old_wrong_none += usize::from(o.heading.is_none());
                    }
                }
            }
        }
        eprintln!("dirty docs: {compared} chunks, {changed} headings corrected");
        assert!(compared > 8_000, "compared only {compared} chunks");
        assert!(changed > 500, "only {changed} headings differ: the generator is vacuous");
        assert!(old_wrong_none > 0, "no chunk gained a heading from setext");
    }

    #[test]
    fn a_larger_document_keeps_its_boundaries_with_default_options() {
        let mut rng = Rng(42);
        let doc = gen_doc(&mut rng, 96 * 1024);
        let new = chunk_body_for("big.md", &doc, ChunkOptions::default());
        let old = chunk_body_for_old("big.md", &doc, ChunkOptions::default());
        assert!(new.len() > 100, "only {} chunks", new.len());
        assert_same_but_heading(&new, &old, "96 KiB doc");
    }

    #[test]
    fn four_mib_document_chunks_in_linear_time() {
        // The rescanning implementation took 3.6 / 9.3 / 50.9 s for 1 / 2 / 4
        // MiB. Linear chunking is well under a second per MiB even in debug;
        // the bound is loose for slow shared CI hosts.
        let mut rng = Rng(7);
        let doc = gen_doc(&mut rng, 4 << 20);
        let started = Instant::now();
        let chunks = chunk_body_for("big.md", &doc, ChunkOptions::default());
        let elapsed = started.elapsed();
        eprintln!(
            "chunked {} bytes into {} chunks in {:?}",
            doc.len(),
            chunks.len(),
            elapsed
        );
        assert!(chunks.len() > 5_000, "only {} chunks", chunks.len());
        let lines = doc.bytes().filter(|b| *b == b'\n').count() + 1;
        assert!(chunks.iter().all(|c| c.line_start <= c.line_end && c.line_end <= lines));
        assert!(chunks.windows(2).all(|w| w[0].line_start <= w[1].line_start));
        assert!(elapsed < Duration::from_secs(20), "4 MiB took {elapsed:?}");
    }
}

#[cfg(test)]
mod commonmark_headings {
    //! Headings follow CommonMark: what a Markdown renderer shows as a heading
    //! is one, whatever else starts with `#` is not.
    use super::*;
    use std::time::{Duration, Instant};

    /// (level, label) of every heading in body order.
    fn headings(body: &str) -> Vec<(usize, String)> {
        BodyIndex::new(body)
            .headings
            .iter()
            .map(|h| (h.level, h.text.to_string()))
            .collect()
    }

    fn h(level: usize, label: &str) -> (usize, String) {
        (level, label.to_string())
    }

    #[test]
    fn hash_lines_in_a_backtick_fence_are_not_headings() {
        let body = "# Real\n\n```sh\n# comment\n## also a comment\n```\n\n## Next\n";
        assert_eq!(headings(body), [h(1, "Real"), h(2, "Next")]);
    }

    #[test]
    fn hash_lines_in_a_tilde_fence_are_not_headings() {
        let body = "# Real\n\n~~~\n# comment\n~~~\n\n## Next\n";
        assert_eq!(headings(body), [h(1, "Real"), h(2, "Next")]);
    }

    #[test]
    fn a_longer_fence_is_not_closed_by_a_shorter_one() {
        let body = "# Real\n\n````\n```\n# still code\n```\n````\n\n## Next\n";
        assert_eq!(headings(body), [h(1, "Real"), h(2, "Next")]);
    }

    #[test]
    fn an_unterminated_fence_hides_the_rest_of_the_document() {
        let body = "# Real\n\n```\n# comment\n## more\n";
        assert_eq!(headings(body), [h(1, "Real")]);
    }

    #[test]
    fn hashtags_are_text() {
        let body = "# Real\n#hashtag\n#todo later\n#2024-01-01\n";
        assert_eq!(headings(body), [h(1, "Real")]);
    }

    #[test]
    fn a_hash_needs_a_space_or_tab_and_at_most_six_of_them() {
        let body = "#\u{3000}ideographic space\n####### seven\n\\# escaped\n#\ttab\n";
        assert_eq!(headings(body), [h(1, "tab")]);
    }

    #[test]
    fn indented_code_is_not_a_heading() {
        let body = "# Real\n\n    # four spaces\n\n\t# tab\n\n## Next\n";
        assert_eq!(headings(body), [h(1, "Real"), h(2, "Next")]);
    }

    #[test]
    fn up_to_three_spaces_of_indent_still_make_a_heading() {
        assert_eq!(headings("   ### three\n"), [h(3, "three")]);
        assert!(headings("\u{3000}# ideographic indent\n").is_empty());
    }

    #[test]
    fn setext_headings_are_headings() {
        let body = "Title\n=====\n\nSub\n---\n\ntext\n";
        assert_eq!(headings(body), [h(1, "Title"), h(2, "Sub")]);
        let index = BodyIndex::new(body);
        assert_eq!(index.heading_at(0).as_deref(), Some("Title"));
        assert_eq!(index.heading_at(13).as_deref(), Some("Title > Sub"));
    }

    #[test]
    fn a_rule_after_a_blank_line_is_not_a_setext_underline() {
        assert!(headings("para\n\n---\n\n***\n").is_empty());
    }

    #[test]
    fn a_multi_line_setext_label_is_joined_with_single_spaces() {
        assert_eq!(headings("  first line  \n   second line\n---\n"), [h(2, "first line second line")]);
        assert_eq!(headings("first\r\nsecond\r\n===\r\n"), [h(1, "first second")]);
    }

    #[test]
    fn headings_inside_block_quotes_and_lists_are_headings() {
        let body = "> # Quoted\n\ntext\n\n- ## In list\n\n1. ### Ordered\n\n> > #### Nested quote\n";
        assert_eq!(
            headings(body),
            [h(1, "Quoted"), h(2, "In list"), h(3, "Ordered"), h(4, "Nested quote")]
        );
        let at_end = BodyIndex::new(body).heading_at(body.len());
        assert_eq!(at_end.as_deref(), Some("Quoted > In list > Ordered > Nested quote"));
    }

    #[test]
    fn hash_lines_in_an_html_block_are_not_headings() {
        let body = "# Real\n\n<div>\n# not a heading\n</div>\n\n<!--\n## nor this\n-->\n\n## Next\n";
        assert_eq!(headings(body), [h(1, "Real"), h(2, "Next")]);
    }

    #[test]
    fn crlf_documents_give_the_same_headings_without_carriage_returns() {
        let lf = "# A\n\n```\n# c\n```\n\nSetext\n---\n\n> ## Q\n\n## B ##\n";
        let crlf = lf.replace('\n', "\r\n");
        assert_eq!(headings(&crlf), headings(lf));
        assert_eq!(
            headings(lf),
            [h(1, "A"), h(2, "Setext"), h(2, "Q"), h(2, "B")]
        );
        let (a, b) = (BodyIndex::new(lf), BodyIndex::new(&crlf));
        assert_eq!(a.heading_at(lf.len()), b.heading_at(crlf.len()));
    }

    #[test]
    fn a_lone_carriage_return_does_not_end_a_heading_line() {
        // Old Mac line endings: CommonMark treats `\r` as a line ending, the
        // line table only counts `\n`. Two headings can then share a "line".
        let body = "# One\r## Two\r";
        assert_eq!(headings(body), [h(1, "One"), h(2, "Two")]);
        let index = BodyIndex::new(body);
        assert_eq!(index.heading_at(0).as_deref(), Some("One > Two"));
    }

    #[test]
    fn labels_keep_inline_markup_and_drop_the_closing_sequence() {
        let body = "## **Plan** and `code` [link](u) ##\n\n#  spaced   out  \n\n### &amp; entity\n";
        assert_eq!(
            headings(body),
            [h(2, "**Plan** and `code` [link](u)"), h(1, "spaced   out"), h(3, "&amp; entity")]
        );
    }

    #[test]
    fn empty_headings_do_not_touch_the_stack() {
        let body = "# A\n##\n#\n##  ##\n### B\n";
        assert_eq!(headings(body), [h(1, "A"), h(3, "B")]);
        let at_end = BodyIndex::new(body).heading_at(body.len());
        assert_eq!(at_end.as_deref(), Some("A > B"));
    }

    #[test]
    fn a_chunk_after_a_fenced_comment_keeps_the_real_heading() {
        let body = "# Real\n\n```sh\n# a shell comment\necho hi\n```\n\nafter the fence, still under Real\n";
        let opts = ChunkOptions { target_chars: 64, overlap_chars: 0, min_chars: 5, ..ChunkOptions::default() };
        let chunks = chunk_body_for("n.md", body, opts);
        assert!(chunks.len() >= 2, "{chunks:#?}");
        assert!(chunks.iter().all(|c| c.heading.as_deref() == Some("Real")), "{chunks:#?}");
    }

    #[test]
    fn a_setext_heading_titles_the_chunks_below_it() {
        let body = "Setext title\n============\n\nbody text under the title\n";
        let chunks = chunk_body_for("n.md", body, ChunkOptions::default());
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].heading.as_deref(), Some("Setext title"));
    }

    /// pulldown-cmark parses inline markup whether or not a heading follows, so
    /// inputs with a known history of superlinear behaviour in Markdown
    /// parsers must stay cheap: indexing runs this over every note.
    #[test]
    fn pathological_inputs_parse_in_bounded_time() {
        let n = 200_000usize;
        let cases: Vec<(&str, String)> = vec![
            ("open brackets", "[".repeat(n)),
            ("emphasis runs", "*a ".repeat(n / 2)),
            ("unmatched backticks", "`a".repeat(n / 2)),
            ("nested block quotes", format!("{}# deep\n", "> ".repeat(n / 2))),
            ("nested list markers", format!("{}# deep\n", "- ".repeat(n / 2))),
            ("link reference definitions", "[a]: /u\n".repeat(n / 8)),
            ("angle brackets", "<a ".repeat(n / 2)),
            ("many headings", "# h\n".repeat(n / 2)),
            ("table rows", "| a | b |\n".repeat(n / 8)),
        ];
        for (name, body) in cases {
            let started = Instant::now();
            let chunks = chunk_body_for("p.md", &body, ChunkOptions::default());
            let elapsed = started.elapsed();
            eprintln!("{name}: {} bytes, {} chunks, {elapsed:?}", body.len(), chunks.len());
            assert!(elapsed < Duration::from_secs(20), "{name} took {elapsed:?}");
        }
    }
}

#[cfg(test)]
mod markdown_strategy {
    use super::linear_index_oracle::{
        gen_doc, gen_structured, heading_from_truth, line_of_ref, words, Rng, EDGE_CHANGED, EDGE_SAME,
    };
    use super::*;
    use std::time::{Duration, Instant};

    fn md(target_chars: usize, overlap_chars: usize) -> ChunkOptions {
        ChunkOptions {
            target_chars,
            overlap_chars,
            strategy: Strategy::Markdown,
            ..ChunkOptions::default()
        }
    }

    /// Everything that identifies a chunk for a comparison.
    type ChunkKey = (String, usize, usize, usize, Option<String>, String, String);

    fn keys(chunks: &[Chunk]) -> Vec<ChunkKey> {
        chunks
            .iter()
            .map(|c| {
                (
                    c.chunk_id.clone(),
                    c.seq,
                    c.line_start,
                    c.line_end,
                    c.heading.clone(),
                    c.text.clone(),
                    c.text_hash.clone(),
                )
            })
            .collect()
    }

    /// Ranges are in order, and only whitespace lies between them (or before
    /// the first, or after the last): every other byte is in some chunk.
    fn assert_covers(body: &str, ranges: &[(usize, usize)], ctx: &str) {
        let mut covered = vec![false; body.len()];
        let mut prev: Option<(usize, usize)> = None;
        for &(start, end) in ranges {
            assert!(start <= end && end <= body.len(), "range {start}..{end} out of bounds: {ctx}");
            assert!(
                body.is_char_boundary(start) && body.is_char_boundary(end),
                "range {start}..{end} splits a character: {ctx}"
            );
            if body[start..end].trim().is_empty() {
                continue;
            }
            if let Some((ps, pe)) = prev {
                assert!(start > ps && end > pe, "ranges out of order: {ps}..{pe}, {start}..{end}: {ctx}");
            }
            covered[start..end].fill(true);
            prev = Some((start, end));
        }
        for (i, ch) in body.char_indices() {
            assert!(ch.is_whitespace() || covered[i], "byte {i} ({ch:?}) is in no chunk: {ctx}");
        }
    }

    /// Everything that must hold for any body, then the chunks.
    fn check(body: &str, opts: ChunkOptions, ctx: &str) -> Vec<Chunk> {
        let chunks = chunk_body_for("n.md", body, opts);
        let again = chunk_body_for("n.md", body, opts);
        assert_eq!(keys(&chunks), keys(&again), "not deterministic: {ctx}");
        assert_eq!(chunks.is_empty(), body.trim().is_empty(), "chunks of a blank body: {ctx}");
        let target = opts.target_chars.max(64);
        let lines = body.bytes().filter(|b| *b == b'\n').count() + 1;
        let mut previous_line = 1;
        for (i, c) in chunks.iter().enumerate() {
            assert_eq!(c.seq, i, "seq is not contiguous: {ctx}");
            assert!(!c.text.is_empty() && c.text == c.text.trim(), "untrimmed chunk {i}: {ctx}");
            let size = c.text.chars().count();
            assert!(size <= target, "chunk {i} has {size} chars, target {target}: {ctx}");
            assert!(body.contains(&c.text), "chunk {i} is not a slice of the body: {ctx}");
            assert_eq!(c.text_hash, sha256_hex(c.text.as_bytes()), "hash of chunk {i}: {ctx}");
            let id = sha256_hex(format!("n.md\u{0}{i}\u{0}{}", c.text_hash).as_bytes());
            assert_eq!(c.chunk_id, format!("ck_{}", &id[..24]), "id of chunk {i}: {ctx}");
            assert!(
                1 <= c.line_start && c.line_start <= c.line_end && c.line_end <= lines,
                "lines {}..{} of chunk {i} (document has {lines}): {ctx}",
                c.line_start,
                c.line_end
            );
            assert!(c.line_start >= previous_line, "chunk {i} starts above its predecessor: {ctx}");
            previous_line = c.line_start;
        }
        assert_covers(body, &markdown_ranges(body, opts), ctx);
        chunks
    }

    fn corpus() -> Vec<(String, String)> {
        let mut docs: Vec<(String, String)> = EDGE_SAME
            .iter()
            .chain(EDGE_CHANGED.iter().map(|(d, _)| d))
            .enumerate()
            .map(|(i, d)| (format!("edge doc {i}"), d.to_string()))
            .collect();
        let specials = [
            ("empty", String::new()),
            ("whitespace", " \n\t\r\n \u{3000}\n".to_string()),
            ("only a heading", "# Only a heading".to_string()),
            ("only a heading and a newline", "# Only a heading\n".to_string()),
            ("only a rule", "---\n".to_string()),
            ("only a fence", "```\n```\n".to_string()),
            ("crlf", "# A\r\n\r\ntext\r\n\r\n```\r\n# c\r\n```\r\n\r\n## B\r\n\r\nmore\r\n".to_string()),
            ("a CJK line without punctuation", "现金流".repeat(1_000)),
            ("an ASCII line without spaces", "a".repeat(5_000)),
            ("a long line of words", "word ".repeat(3_000)),
            ("emoji", "👨‍👩‍👧🇨🇳👍🏽".repeat(200)),
            ("combining marks", "e\u{301}".repeat(2_000)),
            ("a table", format!("| a | b |\n|---|---|\n{}", "| 现金 | 流 |\n".repeat(60))),
            ("a long code fence", format!("```rust\n{}```\n", "let x = 1; // 一行\n".repeat(80))),
            ("a long list", "- 一项条目\n".repeat(100)),
            ("many tiny blocks", "a\n\n".repeat(500)),
            ("leading indentation", "    indented\n\n\tnext\n".repeat(50)),
        ];
        docs.extend(specials.into_iter().map(|(n, d)| (n.to_string(), d)));
        for seed in 0..30u64 {
            let mut rng = Rng(0xAB ^ seed);
            let size = rng.below(3_000);
            docs.push((format!("wild seed {seed}"), gen_doc(&mut rng, size)));
        }
        for seed in 0..25u64 {
            let mut rng = Rng(0xCD ^ seed);
            let size = rng.below(3_000);
            docs.push((format!("dirty seed {seed}"), gen_structured(&mut rng, size, true).0));
        }
        docs
    }

    #[test]
    fn any_utf8_chunks_deterministically_in_order_and_within_capacity() {
        let options = [
            ChunkOptions { strategy: Strategy::Markdown, ..ChunkOptions::default() },
            md(64, 0),
            md(10, 3),     // clamped up to 64
            md(120, 100),  // overlap clamped to half the target
            md(200, 20),
        ];
        let mut chunks_seen = 0usize;
        let docs = corpus();
        for (name, doc) in &docs {
            for (oi, o) in options.iter().enumerate() {
                chunks_seen += check(doc, *o, &format!("{name}, opts #{oi}")).len();
            }
        }
        eprintln!("checked {chunks_seen} chunks over {} documents", docs.len());
        assert!(chunks_seen > 3_000, "only {chunks_seen} chunks");
    }

    /// Units that fit the target, generated so each can be looked up verbatim.
    #[derive(Default)]
    struct Units {
        fences: Vec<String>,
        tables: Vec<String>,
        items: Vec<String>,
        /// A heading and the paragraph right below it.
        pairs: Vec<String>,
    }

    /// Filler of `min..min + spread` characters.
    fn prose(rng: &mut Rng, min: usize, spread: usize) -> String {
        let chars = min + rng.below(spread);
        const SENTENCES: &[&str] = &[
            "这是一段用来填充的正文。",
            "Retrieval works on chunks, so their edges matter. ",
            "资金流入与流出的时间序列要按周对齐。",
            "Sunk costs are sunk. ",
        ];
        let mut s = String::new();
        while s.chars().count() < chars {
            s.push_str(rng.pick(SENTENCES));
        }
        s.trim().to_string()
    }

    fn structured_markdown(rng: &mut Rng) -> (String, Units) {
        let mut units = Units::default();
        let mut parts: Vec<String> = Vec::new();
        for n in 0..14 {
            match rng.below(6) {
                0 => {
                    parts.push(prose(rng, 20, 250));
                }
                1 => {
                    let pair = format!("## Section {n}\n\n{}", prose(rng, 30, 80));
                    units.pairs.push(pair.clone());
                    parts.push(pair);
                }
                2 => {
                    let mut t = String::from("| name | value |\n|---|---|\n");
                    for r in 0..2 + rng.below(3) {
                        let cell = rng.pick(&["Sunk costs.", "资金流入。", "Retrieval works."]);
                        t.push_str(&format!("| row {r} | {cell} |\n"));
                    }
                    let t = t.trim_end().to_string();
                    units.tables.push(t.clone());
                    parts.push(t);
                }
                3 => {
                    let items: Vec<String> = (0..3 + rng.below(3))
                        .map(|i| format!("- item {i} {}", prose(rng, 10, 25)))
                        .collect();
                    units.items.extend(items.iter().cloned());
                    parts.push(items.join("\n"));
                }
                _ => {
                    let mut f = String::from("```sh\n");
                    for _ in 0..2 + rng.below(4) {
                        let line = rng.pick(&["# a comment", "echo hello world", "## not a heading", "ls -la"]);
                        f.push_str(line);
                        f.push('\n');
                    }
                    f.push_str("```");
                    units.fences.push(f.clone());
                    parts.push(f);
                }
            }
        }
        let all = units.fences.iter().chain(&units.tables).chain(&units.items).chain(&units.pairs);
        for unit in all {
            assert!(unit.chars().count() <= 190, "the generator made a unit that cannot fit: {unit:?}");
        }
        (parts.join("\n\n") + "\n", units)
    }

    #[test]
    fn units_that_fit_are_never_split() {
        let mut checked = 0usize;
        for seed in 0..60u64 {
            let mut rng = Rng(0xFACE ^ seed);
            let (body, units) = structured_markdown(&mut rng);
            for (target, overlap) in [(340, 0), (340, 51), (200, 0), (200, 30)] {
                let chunks = chunk_body_for("n.md", &body, md(target, overlap));
                let holds = |unit: &str| chunks.iter().any(|c| c.text.contains(unit));
                let ctx = format!("seed {seed}, target {target}, overlap {overlap}\n{body}");
                for f in &units.fences {
                    assert!(holds(f), "code fence split: {f:?}\n{ctx}");
                }
                // A table is a container: it continues in the next chunk between
                // rows when it does not fit in what is left of this one.
                for row in units.tables.iter().flat_map(|t| t.lines()) {
                    assert!(holds(row), "table row cut: {row:?}\n{ctx}");
                }
                for i in &units.items {
                    assert!(holds(i), "list item split: {i:?}\n{ctx}");
                }
                for p in &units.pairs {
                    assert!(holds(p), "heading separated from its paragraph: {p:?}\n{ctx}");
                }
                checked += units.fences.len() + units.tables.len() + units.items.len() + units.pairs.len();
            }
        }
        assert!(checked > 1_000, "only {checked} units checked");
    }

    #[test]
    fn a_unit_larger_than_the_target_is_split_at_its_own_structure() {
        // A 200-line fence cannot fit; it splits between lines, not inside them.
        let line = "let value = compute(1, 2);";
        let body = format!("```rust\n{}```\n", format!("{line}\n").repeat(200));
        let chunks = check(&body, md(340, 0), "long fence");
        assert!(chunks.len() > 10);
        let inner = chunks.iter().skip(1).take(chunks.len() - 2);
        for c in inner {
            assert!(c.text.lines().all(|l| l == line), "a line was cut: {:?}", c.text);
        }
    }

    #[test]
    fn a_lone_heading_is_a_chunk_of_its_own() {
        let chunks = check("# Only a heading\n", md(340, 51), "lone heading");
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].text, "# Only a heading");
        assert_eq!(chunks[0].heading.as_deref(), Some("Only a heading"));
        assert_eq!((chunks[0].line_start, chunks[0].line_end), (1, 1));
    }

    #[test]
    fn blank_bodies_have_no_chunks() {
        for body in ["", " ", "\n\n", "\t\r\n \u{3000}"] {
            assert!(chunk_body_for("n.md", body, md(340, 51)).is_empty(), "{body:?}");
        }
    }

    #[test]
    fn a_chunk_after_a_fenced_comment_keeps_the_real_heading() {
        let body = "# Real\n\n```sh\n# a shell comment\necho hi\n```\n\nafter the fence, still under Real\n";
        let chunks = check(body, md(64, 0), "fenced comment");
        assert!(chunks.len() >= 2, "{chunks:#?}");
        assert!(chunks.iter().all(|c| c.heading.as_deref() == Some("Real")), "{chunks:#?}");
    }

    /// The same emit path as the windows: every chunk's heading is the
    /// CommonMark heading in effect where the chunk starts, and its first line
    /// is the line that offset is on.
    #[test]
    fn headings_and_lines_follow_the_ground_truth() {
        let mut compared = 0usize;
        for seed in 0..60u64 {
            let mut rng = Rng(0xBEEF ^ seed);
            let size = 500 + rng.below(3_000);
            let (body, truth) = gen_structured(&mut rng, size, true);
            for opts in [md(340, 51), md(120, 0)] {
                let starts: Vec<usize> = markdown_ranges(&body, opts)
                    .into_iter()
                    .filter(|&(s, e)| !body[s..e].trim().is_empty())
                    .map(|(s, _)| s)
                    .collect();
                let chunks = chunk_body_for("n.md", &body, opts);
                assert_eq!(chunks.len(), starts.len(), "seed {seed}");
                for (c, &start) in chunks.iter().zip(&starts) {
                    assert_eq!(c.heading, heading_from_truth(&truth, start), "seed {seed}, start {start}");
                    assert_eq!(c.line_start, line_of_ref(&body, start), "seed {seed}, start {start}");
                    compared += 1;
                }
            }
        }
        assert!(compared > 500, "compared only {compared} chunks");
    }

    #[test]
    fn a_short_chunk_folds_into_its_predecessor_only_when_the_union_fits() {
        // "aaaa" (0..4), a gap, "b" (6..7), "cccccc" (9..15), "d" (17..18).
        let body = "aaaa\n\nb\n\ncccccc\n\nd";
        let ranges = vec![(0, 4), (6, 7), (9, 15), (17, 18)];
        // min 2: only "b" and "d" are short. "b" joins "aaaa" (7 chars, gap
        // included); "d" would make 9 chars with "cccccc", more than 8: no.
        assert_eq!(merge_short(body, ranges.clone(), 2, 8), [(0, 7), (9, 15), (17, 18)]);
        // A target of 9 takes "d" too.
        assert_eq!(merge_short(body, ranges.clone(), 2, 9), [(0, 7), (9, 18)]);
        // min 0 never merges; the first range has no predecessor whatever its size.
        assert_eq!(merge_short(body, ranges.clone(), 0, 100), ranges);
        assert_eq!(merge_short(body, ranges, 100, 7), [(0, 7), (9, 15), (17, 18)]);
    }

    #[test]
    fn merging_keeps_ranges_ordered_and_within_the_target() {
        // Overlapping ranges, as the splitter produces with an overlap.
        let body = "0123456789abcdefghij";
        let ranges = vec![(0, 8), (6, 10), (9, 20)];
        assert_eq!(merge_short(body, ranges, 5, 12), [(0, 10), (9, 20)]);
    }

    #[test]
    fn notes_shorter_than_the_target_chunk_identically_under_both_strategies() {
        // Switching strategy costs nothing for a note that fits in one chunk:
        // same text, same hash, so its vector is reused.
        let notes = [
            "# 标题\n\n一段不到三百四十个字符的正文。\n",
            "just one line",
            "# A\n\nfirst\n\n## B\n\nsecond\n\n- a\n- b\n\n```\ncode\n```\n",
            "  \n# Padded\n\ntext\n\n\n",
        ];
        for note in notes {
            let window = chunk_body_for("n.md", note, ChunkOptions::default());
            let markdown = chunk_body_for("n.md", note, md(TARGET_CHARS, OVERLAP_CHARS));
            let hashes = |c: &[Chunk]| c.iter().map(|c| c.text_hash.clone()).collect::<Vec<_>>();
            assert_eq!(hashes(&window), hashes(&markdown), "{note:?}");
            assert_eq!(keys(&window)[0].1..=keys(&window)[0].2, keys(&markdown)[0].1..=keys(&markdown)[0].2);
        }
    }

    #[test]
    fn a_collection_chooses_its_strategy() {
        use crate::config::Collection;
        assert_eq!(ChunkOptions::default().strategy, Strategy::Window);
        let mut c = Collection::default();
        assert_eq!(ChunkOptions::for_collection(&c).strategy, Strategy::Window);
        c.chunking = Strategy::Markdown;
        let o = ChunkOptions::for_collection(&c);
        assert_eq!(o.strategy, Strategy::Markdown);
        assert_eq!(
            (o.target_chars, o.overlap_chars, o.min_chars),
            (TARGET_CHARS, OVERLAP_CHARS, MIN_CHARS)
        );
        assert_eq!(o.strategy.as_str(), "markdown");
        assert_eq!(Strategy::Window.as_str(), "window");
    }

    #[test]
    fn large_and_pathological_inputs_chunk_in_bounded_time() {
        let mut rng = Rng(11);
        // Deeply nested containers and one long run of CJK without punctuation
        // are quadratic inside text-splitter, so they stay small here.
        let n = 100_000usize;
        let cases: Vec<(&str, String)> = vec![
            ("256 KiB of mixed markup", gen_doc(&mut rng, 256 << 10)),
            ("open brackets", "[".repeat(n)),
            ("emphasis runs", "*a ".repeat(n / 2)),
            ("unmatched backticks", "`a".repeat(n / 2)),
            ("nested block quotes", format!("{}# deep\n", "> ".repeat(5_000))),
            ("nested list markers", format!("{}# deep\n", "- ".repeat(5_000))),
            ("one 12 KB CJK line", "现金流".repeat(1_300)),
            ("one 400 KB ASCII line", "a".repeat(400_000)),
            ("many tiny paragraphs", "a\n\n".repeat(n)),
        ];
        for (name, body) in cases {
            let started = Instant::now();
            let chunks = chunk_body_for("p.md", &body, md(TARGET_CHARS, OVERLAP_CHARS));
            let elapsed = started.elapsed();
            eprintln!("{name}: {} bytes, {} chunks, {elapsed:?}", body.len(), chunks.len());
            assert!(elapsed < Duration::from_secs(60), "{name} took {elapsed:?}");
        }
    }

    #[test]
    fn words_helper_is_used_so_the_generator_stays_in_sync() {
        // `words` feeds both generators; a guard against it silently emptying.
        let mut rng = Rng(1);
        assert!(!words(&mut rng, 20).is_empty());
    }

    #[test]
    fn rolling_window_matches_full_offset_reference_on_multibyte_and_edges() {
        let long_cjk = format!(
            "# 现金流\n\n{}\n\n## 二节\n\n{}\n",
            "经营性现金流与自由现金流口径不同，需要逐月核对。".repeat(25),
            "🚀emoji混合ASCII_word与汉字边界测试。".repeat(25)
        );
        let single_line = "汉字🚀ab".repeat(300);
        let short_tail = format!("{}\n\n短尾", "a".repeat(330));
        let docs = [
            ("cjk-emoji.md", long_cjk.as_str()),
            ("single.md", single_line.as_str()),
            ("tail.md", short_tail.as_str()),
            ("empty.md", ""),
        ];
        let opts_list = [
            ChunkOptions { target_chars: 120, overlap_chars: 0, min_chars: 30, strategy: Strategy::Window },
            ChunkOptions { target_chars: 120, overlap_chars: 60, min_chars: 30, strategy: Strategy::Window },
            ChunkOptions::default(),
        ];
        for (path, body) in docs {
            for opts in opts_list {
                let got = chunk_body_for(path, body, opts);
                let ref_chunks = super::linear_index_oracle::chunk_body_for_old(path, body, opts);
                assert_eq!(got.len(), ref_chunks.len(), "{path} {opts:?}");
                for (a, b) in got.iter().zip(&ref_chunks) {
                    assert_eq!(
                        (&a.chunk_id, a.seq, a.line_start, a.line_end, &a.heading, &a.text),
                        (&b.chunk_id, b.seq, b.line_start, b.line_end, &b.heading, &b.text),
                        "{path} {opts:?} seq={}",
                        a.seq
                    );
                }
            }
        }
    }

    #[test]
    fn chunk_body_with_links_keeps_heading_and_ignores_code_wikilinks() {
        let body = "# 关于 [[foo]] 的说明\n\n正文见 [[bar|别名]] 与 `[[inline_fake]]`。\n\n```md\n[[fenced_fake]]\n```\n";
        let (chunks, links, title) = chunk_body_with_links("note.md", body, ChunkOptions::default());
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].heading.as_deref(), Some("关于 [[foo]] 的说明"));
        assert_eq!(title.as_deref(), Some("关于 [[foo]] 的说明"));
        assert_eq!(first_heading(body).as_deref(), Some("关于 [[foo]] 的说明"));
        assert_eq!(links, vec!["foo".to_string(), "bar".to_string()]);
    }
}
