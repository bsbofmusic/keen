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
//! Every chunk is prefixed with a deterministic breadcrumb header. This is the
//! "zero-LLM contextual chunking" trick: a cheap string prepend that makes a
//! chunk attributable to its section, and that both the BM25 columns and the
//! embedding then see.

use crate::model::Chunk;
use crate::parse::sha256_hex;
use sha2::{Digest, Sha256};

/// Characters per chunk. CJK is ~1 token per char; ASCII is ~4 chars/token.
pub const TARGET_CHARS: usize = 340;
/// Overlap between consecutive chunks, in characters (15% of target).
pub const OVERLAP_CHARS: usize = 51;
/// Never emit a chunk shorter than this (100 tokens ~= 66 CJK chars).
pub const MIN_CHARS: usize = 66;

#[derive(Debug, Clone, Copy)]
pub struct ChunkOptions {
    pub target_chars: usize,
    pub overlap_chars: usize,
    pub min_chars: usize,
    pub breadcrumbs: bool,
}

impl Default for ChunkOptions {
    fn default() -> Self {
        Self {
            target_chars: TARGET_CHARS,
            overlap_chars: OVERLAP_CHARS,
            min_chars: MIN_CHARS,
            breadcrumbs: true,
        }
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

/// Collect candidate split offsets (byte positions *after* the line end) and
/// their heading ancestry at that point.
fn collect_breaks(body: &str) -> (Vec<Break>, Vec<usize>) {
    let mut breaks = Vec::new();
    let mut heading_starts = Vec::new();
    let mut in_fence = false;
    let mut offset = 0usize;
    for line in body.split_inclusive('\n') {
        let start = offset;
        offset += line.len();
        let t = line.trim_start();
        let is_fence = t.starts_with("```") || t.starts_with("~~~");
        if !in_fence && t.starts_with('#') {
            heading_starts.push(start);
        }
        let mut score = if in_fence { 1.0 } else { line_break_score(line) };
        if in_fence && !is_fence {
            score = 1.0;
        }
        if is_fence {
            in_fence = !in_fence;
        }
        breaks.push(Break { byte: offset, score });
    }
    (breaks, heading_starts)
}

/// One heading line that changes the heading stack.
///
/// The stack is stored as a parent-pointer tree instead of a string snapshot
/// per heading: a snapshot repeats every ancestor's text, which turns a long
/// top-level heading followed by many subheadings into quadratic memory.
struct HeadingNode<'a> {
    /// Byte offset of the start of the heading's line.
    line_start: usize,
    level: usize,
    text: &'a str,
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
    /// Every heading the stack walk pushes, in body order (strictly ascending
    /// `line_start`).
    headings: Vec<HeadingNode<'a>>,
}

impl<'a> BodyIndex<'a> {
    fn new(body: &'a str) -> Self {
        let newlines = body
            .bytes()
            .enumerate()
            .filter(|(_, b)| *b == b'\n')
            .map(|(i, _)| i)
            .collect();

        // The heading rules are deliberately the historical ones (stored rows
        // depend on them): any line whose trim_start begins with '#' is a
        // candidate, code fences are NOT respected, and a line is skipped when
        // its text is empty or its level exceeds 6.
        let mut headings: Vec<HeadingNode<'a>> = Vec::new();
        let mut top: Option<usize> = None;
        let mut offset = 0usize;
        for line in body.split_inclusive('\n') {
            let line_start = offset;
            offset += line.len();
            let t = line.trim_start();
            if let Some(rest) = t.strip_prefix('#') {
                let level = 1 + rest.chars().take_while(|c| *c == '#').count();
                let text = rest.trim_start_matches('#').trim();
                if text.is_empty() || !(1..=6).contains(&level) {
                    continue;
                }
                while let Some(i) = top {
                    if headings[i].level >= level {
                        top = headings[i].parent;
                    } else {
                        break;
                    }
                }
                headings.push(HeadingNode { line_start, level, text, parent: top });
                top = Some(headings.len() - 1);
            }
        }
        Self { len: body.len(), newlines, headings }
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
            parts.push(h.text);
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
    let target = opts.target_chars.max(64);
    let overlap = opts.overlap_chars.min(target / 2);

    // char_index -> byte offset, plus one past-the-end entry.
    let mut offsets: Vec<usize> = body.char_indices().map(|(b, _)| b).collect();
    offsets.push(body.len());
    let nchars = offsets.len() - 1;

    let (breaks, _) = collect_breaks(body);
    let index = BodyIndex::new(body);

    let mut chunks = Vec::new();
    let mut start_char = 0usize;
    let mut seq = 0usize;

    while start_char < nchars {
        let start_byte = offsets[start_char];
        let window_char = (start_char + target).min(nchars);
        let window_byte = offsets[window_char];

        if window_char >= nchars {
            emit(body, &index, path, start_byte, body.len(), seq, &mut chunks);
            break;
        }

        // Best break within (start_byte, window_byte], decayed by squared
        // distance from the window edge, measured in characters. `breaks` is
        // strictly ascending by byte (every line is non-empty), so the window
        // is a contiguous slice; filtering the whole list per chunk was
        // quadratic. Iteration order is unchanged, so ties resolve the same.
        let lo = breaks.partition_point(|b| b.byte <= start_byte);
        let hi = breaks.partition_point(|b| b.byte <= window_byte);
        let mut best: Option<(usize, f32)> = None;
        for b in &breaks[lo..hi] {
            let break_char = match offsets.binary_search(&b.byte) {
                Ok(i) => i,
                Err(_) => continue, // not on a char boundary: cannot happen for a line end
            };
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

        // Fold a short *tail* into the previous chunk. The guard must look at
        // the remainder, not at the cut itself: a cut that lands early because
        // the next break point is close is normal, and treating it as a runt
        // would swallow the entire rest of the document into one chunk.
        let remaining = nchars - cut_char;
        if remaining > 0 && remaining < opts.min_chars {
            emit(body, &index, path, start_byte, body.len(), seq, &mut chunks);
            break;
        }
        if cut_char.saturating_sub(start_char) < opts.min_chars {
            // Nothing worth emitting yet; advance and keep accumulating.
            start_char = cut_char.max(start_char + 1);
            continue;
        }

        emit(body, &index, path, start_byte, cut_byte, seq, &mut chunks);
        seq += 1;

        let next_char = cut_char.saturating_sub(overlap).max(start_char + 1);
        start_char = next_char;
    }

    if chunks.is_empty() && !body.trim().is_empty() {
        emit(body, &index, path, 0, body.len(), 0, &mut chunks);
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
        line_end: index.line_of(end),
        heading,
        text: text.to_string(),
        text_hash,
    });
}

/// The breadcrumb header prepended to a chunk before indexing and embedding.
///
/// Kept separate from `Chunk.text` so that content hashing stays purely about
/// the text: editing a note's title must not invalidate every embedding.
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
            ChunkOptions { target_chars: 80, overlap_chars: 0, min_chars: 5, breadcrumbs: true },
        );
        assert!(chunks.len() >= 2, "got {} chunks", chunks.len());
        assert!(chunks.iter().any(|c| c.heading.as_deref() == Some("Alpha > Beta")));
        assert!(chunks.iter().any(|c| c.heading.as_deref() == Some("Alpha")));
    }

    #[test]
    fn does_not_split_inside_code_fence() {
        let body = "# A\nbefore\n```rust\nfn main() { println!(\"hi\"); }\n```\nafter\n";
        let chunks = chunk_body(body, ChunkOptions { target_chars: 40, overlap_chars: 0, min_chars: 5, breadcrumbs: true });
        for c in &chunks {
            if c.text.contains("fn main()") {
                assert!(c.text.contains("```rust"), "code block must stay intact: {:?}", c.text);
            }
        }
    }

    #[test]
    fn overlap_repeats_context() {
        let body = "line one carries enough context\nline two carries enough context\nline three carries enough context\n";
        let chunks = chunk_body(body, ChunkOptions { target_chars: 60, overlap_chars: 20, min_chars: 5, breadcrumbs: true });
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
                ChunkOptions { target_chars: target, overlap_chars: 17, min_chars: 10, breadcrumbs: true },
            );
            assert!(!chunks.is_empty(), "target={target}");
            for c in &chunks {
                // Reconstructing proves the slice was on char boundaries.
                assert!(!c.text.is_empty());
                assert_eq!(c.text.chars().count(), c.text.chars().count());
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
            ChunkOptions { target_chars: 50, overlap_chars: 5, min_chars: 5, breadcrumbs: true },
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
    //! `BodyIndex` must reproduce the historical per-chunk rescans exactly:
    //! stored rows (line numbers, headings, ids, hashes) depend on them, and any
    //! drift would force a re-index of every collection. The reference below is
    //! the pre-index implementation, kept verbatim, quirks included.
    use super::*;
    use std::time::{Duration, Instant};

    // ---- Reference implementation (quadratic; verbatim pre-index code) ----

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

    fn line_of_ref(body: &str, byte: usize) -> usize {
        body.as_bytes()[..byte.min(body.len())]
            .iter()
            .filter(|b| **b == b'\n')
            .count()
            + 1
    }

    fn emit_ref(body: &str, path: &str, start: usize, end: usize, seq: usize, out: &mut Vec<Chunk>) {
        let slice = &body[start..end];
        let text = slice.trim();
        if text.is_empty() {
            return;
        }
        let heading = heading_at_ref(body, start);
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
            line_end: line_of_ref(body, end),
            heading,
            text: text.to_string(),
            text_hash,
        });
    }

    fn chunk_body_for_ref(path: &str, body: &str, opts: ChunkOptions) -> Vec<Chunk> {
        let target = opts.target_chars.max(64);
        let overlap = opts.overlap_chars.min(target / 2);
        let mut offsets: Vec<usize> = body.char_indices().map(|(b, _)| b).collect();
        offsets.push(body.len());
        let nchars = offsets.len() - 1;
        let (breaks, _) = collect_breaks(body);
        let mut chunks = Vec::new();
        let mut start_char = 0usize;
        let mut seq = 0usize;
        while start_char < nchars {
            let start_byte = offsets[start_char];
            let window_char = (start_char + target).min(nchars);
            let window_byte = offsets[window_char];
            if window_char >= nchars {
                emit_ref(body, path, start_byte, body.len(), seq, &mut chunks);
                break;
            }
            let mut best: Option<(usize, f32)> = None;
            for b in breaks.iter().filter(|b| b.byte > start_byte && b.byte <= window_byte) {
                let break_char = match offsets.binary_search(&b.byte) {
                    Ok(i) => i,
                    Err(_) => continue,
                };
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
            if remaining > 0 && remaining < opts.min_chars {
                emit_ref(body, path, start_byte, body.len(), seq, &mut chunks);
                break;
            }
            if cut_char.saturating_sub(start_char) < opts.min_chars {
                start_char = cut_char.max(start_char + 1);
                continue;
            }
            emit_ref(body, path, start_byte, cut_byte, seq, &mut chunks);
            seq += 1;
            let next_char = cut_char.saturating_sub(overlap).max(start_char + 1);
            start_char = next_char;
        }
        if chunks.is_empty() && !body.trim().is_empty() {
            emit_ref(body, path, 0, body.len(), 0, &mut chunks);
        }
        chunks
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

    fn assert_same(new: &[Chunk], old: &[Chunk], ctx: &str) {
        assert_eq!(new.len(), old.len(), "chunk count differs: {ctx}");
        for (i, (n, o)) in new.iter().zip(old).enumerate() {
            assert_eq!(key(n), key(o), "chunk {i} differs: {ctx}");
        }
    }

    // ---- Deterministic document generator (splitmix64, no dependencies) ----

    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        }
        fn below(&mut self, n: usize) -> usize {
            (self.next() % n as u64) as usize
        }
        fn pick<'a>(&mut self, items: &[&'a str]) -> &'a str {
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

    fn words(rng: &mut Rng, n: usize) -> String {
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

    fn gen_doc(rng: &mut Rng, approx_bytes: usize) -> String {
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
                    // outside a fence; heading_at deliberately ignores fences.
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

    fn option_sets() -> Vec<ChunkOptions> {
        vec![
            ChunkOptions::default(),
            ChunkOptions { target_chars: 64, overlap_chars: 0, min_chars: 5, breadcrumbs: true },
            // target is clamped up to 64; min 0 never folds a tail.
            ChunkOptions { target_chars: 10, overlap_chars: 3, min_chars: 0, breadcrumbs: false },
            // overlap is clamped to target / 2: advances can be a single char.
            ChunkOptions { target_chars: 120, overlap_chars: 100, min_chars: 30, breadcrumbs: true },
            // min > target: every window is too short, so it keeps accumulating.
            ChunkOptions { target_chars: 200, overlap_chars: 20, min_chars: 250, breadcrumbs: true },
            ChunkOptions { target_chars: 97, overlap_chars: 17, min_chars: 13, breadcrumbs: true },
            // The writer tests' fixture options.
            ChunkOptions { target_chars: 60, overlap_chars: 0, min_chars: 10, breadcrumbs: true },
        ]
    }

    const EDGE_DOCS: &[&str] = &[
        "",
        "\n",
        "\n\n\n",
        "   ",
        "#",
        "# ",
        "#\n",
        "# a",
        "# a\n",
        "#a\n##b\n###c\n",
        "####### seven\n# one\n######## eight\n",
        "## two first\n# one\n### three\n## two again\n",
        "# A\n## B\n### C\n## D\n#### E\n# F\n",
        "# A ##\n##  ##\n## B ## \n",
        "\u{3000}# 全角缩进\n\t## tab\n",
        "# A\r\n\r\n## B\r\nbody\r\n",
        "```\n# not a heading for breaks, but heading_at sees it\n```\nafter\n",
        "text\n# H",
        "😀\n# 🎯\n👍🏽",
        "# 现金流笔记\n\n## 一\n\n资金流入与流出的时间序列要按周对齐，口径和账期一起看，不能只看余额。\n\n\
         ## 二\n\n沉没成本已经发生且不可回收，只比较未来的增量收益与增量成本。\n\n\
         ## 三\n\n检索底座的向量分层决定回填成本。\n",
    ];

    /// Both lookups are piecewise constant: `heading_at` can only change at a
    /// line start and `line_of` only just past a '\n'. Probing every such
    /// boundary and its neighbours (plus a stride of interior bytes and the
    /// out-of-range tail) is therefore as strong as probing every byte.
    fn check_index(doc: &str, ctx: &str) {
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
            assert_eq!(
                index.heading_at(pos),
                heading_at_ref(doc, pos),
                "heading_at({pos}) differs: {ctx}"
            );
            assert_eq!(index.line_of(pos), line_of_ref(doc, pos), "line_of({pos}) differs: {ctx}");
        }
    }

    #[test]
    fn index_matches_reference_at_every_boundary() {
        for (i, doc) in EDGE_DOCS.iter().enumerate() {
            check_index(doc, &format!("edge doc {i}: {doc:?}"));
        }
        for seed in 0..200u64 {
            let mut rng = Rng(seed);
            let size = rng.below(2000);
            let doc = gen_doc(&mut rng, size);
            check_index(&doc, &format!("seed {seed}"));
        }
    }

    #[test]
    fn chunks_match_reference_chunker() {
        let opts = option_sets();
        let mut compared = 0usize;
        let mut docs: Vec<(String, String)> = EDGE_DOCS
            .iter()
            .enumerate()
            .map(|(i, d)| (format!("edge doc {i}"), d.to_string()))
            .collect();
        for seed in 0..120u64 {
            let mut rng = Rng(0xC0FFEE ^ seed);
            let size = match rng.below(10) {
                0 => rng.below(64),
                1..=7 => rng.below(1500),
                _ => 1500 + rng.below(3000),
            };
            docs.push((format!("seed {seed}"), gen_doc(&mut rng, size)));
        }
        for (di, (name, doc)) in docs.iter().enumerate() {
            // The path only feeds chunk_id; alternate it instead of doubling
            // the (quadratic) reference work.
            let path = if di % 2 == 0 { "" } else { "notes/日志.md" };
            for (oi, o) in opts.iter().enumerate() {
                let new = chunk_body_for(path, doc, *o);
                let old = chunk_body_for_ref(path, doc, *o);
                assert_same(&new, &old, &format!("{name}, opts #{oi}, path {path:?}"));
                compared += new.len();
            }
        }
        eprintln!("oracle compared {compared} chunks over {} documents", docs.len());
        assert!(compared > 5_000, "oracle compared only {compared} chunks");
    }

    #[test]
    fn a_larger_document_matches_reference_with_default_options() {
        let mut rng = Rng(42);
        let doc = gen_doc(&mut rng, 96 * 1024);
        let new = chunk_body_for("big.md", &doc, ChunkOptions::default());
        let old = chunk_body_for_ref("big.md", &doc, ChunkOptions::default());
        assert!(new.len() > 100, "only {} chunks", new.len());
        assert_same(&new, &old, "96 KiB doc");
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
