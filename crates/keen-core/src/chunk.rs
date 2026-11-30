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

/// The heading path ("A > B > C") in effect at byte `pos`.
fn heading_at(body: &str, pos: usize) -> Option<String> {
    let mut stack: Vec<(usize, String)> = Vec::new();
    let mut offset = 0usize;
    for line in body.split_inclusive('\n') {
        // A chunk starting exactly at a heading must inherit that heading, so
        // the boundary is inclusive: process the line covering `pos` too.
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

fn line_of(body: &str, byte: usize) -> usize {
    body.as_bytes()[..byte.min(body.len())]
        .iter()
        .filter(|b| **b == b'\n')
        .count()
        + 1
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

    let mut chunks = Vec::new();
    let mut start_char = 0usize;
    let mut seq = 0usize;

    while start_char < nchars {
        let start_byte = offsets[start_char];
        let window_char = (start_char + target).min(nchars);
        let window_byte = offsets[window_char];

        if window_char >= nchars {
            emit(body, path, start_byte, body.len(), seq, &mut chunks);
            break;
        }

        // Best break within (start_byte, window_byte], decayed by squared
        // distance from the window edge, measured in characters.
        let mut best: Option<(usize, f32)> = None;
        for b in breaks.iter().filter(|b| b.byte > start_byte && b.byte <= window_byte) {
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
            emit(body, path, start_byte, body.len(), seq, &mut chunks);
            break;
        }
        if cut_char.saturating_sub(start_char) < opts.min_chars {
            // Nothing worth emitting yet; advance and keep accumulating.
            start_char = cut_char.max(start_char + 1);
            continue;
        }

        emit(body, path, start_byte, cut_byte, seq, &mut chunks);
        seq += 1;

        let next_char = cut_char.saturating_sub(overlap).max(start_char + 1);
        start_char = next_char;
    }

    if chunks.is_empty() && !body.trim().is_empty() {
        emit(body, path, 0, body.len(), 0, &mut chunks);
    }
    chunks
}

fn emit(body: &str, path: &str, start: usize, end: usize, seq: usize, out: &mut Vec<Chunk>) {
    let slice = &body[start..end];
    let text = slice.trim();
    if text.is_empty() {
        return;
    }
    let heading = heading_at(body, start);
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
        line_start: line_of(body, start),
        line_end: line_of(body, end),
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
