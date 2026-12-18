//! Local BM25 retrieval over an attached document. Pure Rust, no web APIs, so
//! it is tested on the host. A long attachment is split into overlapping chunks
//! and only the few passages that best match the question are sent to the model.

use std::collections::HashMap;

pub const CHUNK_CHARS: usize = 800;
pub const OVERLAP_CHARS: usize = 100;
const K1: f64 = 1.2;
const B: f64 = 0.75;

const STOPWORDS: &[&str] = &[
    "a", "an", "the", "and", "or", "of", "to", "in", "on", "is", "are", "was", "were", "it", "this",
    "that", "for", "with", "as", "by", "at", "be", "what", "which", "who", "how", "do", "does",
];

/// A chunk of the source: byte range `start..end` and its position in document order.
#[derive(Clone, Debug, PartialEq)]
pub struct Chunk {
    pub start: usize,
    pub end: usize,
}

/// A retrieved passage (`index` is 0-based chunk position).
#[derive(Clone, Debug, PartialEq)]
pub struct Passage {
    pub index: usize,
    pub start: usize,
    pub end: usize,
    pub score: f64,
}

fn is_cjk(c: char) -> bool {
    matches!(c as u32, 0x3040..=0x9FFF | 0xAC00..=0xD7AF)
}

/// Lowercase alphanumeric tokens; CJK characters are one token each; stopwords
/// and single-character non-CJK tokens are dropped.
pub fn tokenize(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let flush = |cur: &mut String, out: &mut Vec<String>| {
        if cur.chars().count() > 1 && !STOPWORDS.contains(&cur.as_str()) {
            out.push(std::mem::take(cur));
        } else {
            cur.clear();
        }
    };
    for c in text.chars() {
        if is_cjk(c) {
            flush(&mut cur, &mut out);
            out.push(c.to_string());
        } else if c.is_alphanumeric() {
            cur.extend(c.to_lowercase());
        } else {
            flush(&mut cur, &mut out);
        }
    }
    flush(&mut cur, &mut out);
    out
}

/// Split into ~`CHUNK_CHARS` chunks overlapping by `OVERLAP_CHARS`, cutting at a
/// paragraph, then sentence, then word boundary found in the last quarter.
pub fn chunk_text(text: &str) -> Vec<Chunk> {
    let idx: Vec<(usize, char)> = text.char_indices().collect();
    let n = idx.len();
    let byte = |i: usize| if i >= n { text.len() } else { idx[i].0 };
    let mut chunks = Vec::new();
    let mut start = 0;
    while start < n {
        let mut end = (start + CHUNK_CHARS).min(n);
        if end < n {
            let lo = (start + CHUNK_CHARS * 3 / 4).max(start + 1);
            let find = |pred: &dyn Fn(usize) -> bool| (lo..end).rev().find(|&i| pred(i));
            let para = find(&|i| idx[i].1 == '\n' && i > 0 && idx[i - 1].1 == '\n').map(|i| i + 1);
            let sent = || {
                find(&|i| {
                    matches!(idx[i].1, '.' | '!' | '?' | '。' | '！' | '？')
                        && idx.get(i + 1).is_none_or(|x| x.1.is_whitespace() || is_cjk(idx[i].1))
                })
                .map(|i| i + 1)
            };
            let word = || find(&|i| idx[i].1.is_whitespace()).map(|i| i + 1);
            end = para.or_else(sent).or_else(word).unwrap_or(end);
        }
        chunks.push(Chunk { start: byte(start), end: byte(end) });
        if end >= n {
            break;
        }
        start = end.saturating_sub(OVERLAP_CHARS).max(start + 1);
    }
    chunks
}

/// The `k` best chunks for `question` by BM25, returned in document order.
/// Empty when no chunk shares a term with the question.
pub fn top_k(text: &str, question: &str, k: usize) -> (usize, Vec<Passage>) {
    let chunks = chunk_text(text);
    let n = chunks.len();
    let q: Vec<String> = {
        let mut q = tokenize(question);
        q.sort();
        q.dedup();
        q
    };
    if q.is_empty() || k == 0 {
        return (n, Vec::new());
    }
    let docs: Vec<Vec<String>> = chunks.iter().map(|c| tokenize(&text[c.start..c.end])).collect();
    let avg = docs.iter().map(Vec::len).sum::<usize>() as f64 / n.max(1) as f64;
    let mut df: HashMap<&str, usize> = HashMap::new();
    for d in &docs {
        let mut seen: Vec<&str> = d.iter().map(String::as_str).collect();
        seen.sort_unstable();
        seen.dedup();
        for t in seen {
            *df.entry(t).or_default() += 1;
        }
    }
    let mut scored: Vec<Passage> = Vec::new();
    for (i, d) in docs.iter().enumerate() {
        let mut tf: HashMap<&str, usize> = HashMap::new();
        for t in d {
            *tf.entry(t.as_str()).or_default() += 1;
        }
        let mut score = 0.0;
        for t in &q {
            let f = tf.get(t.as_str()).copied().unwrap_or(0) as f64;
            if f == 0.0 {
                continue;
            }
            let nt = df[t.as_str()] as f64;
            let idf = (1.0 + (n as f64 - nt + 0.5) / (nt + 0.5)).ln();
            let norm = 1.0 - B + B * d.len() as f64 / avg.max(1.0);
            score += idf * f * (K1 + 1.0) / (f + K1 * norm);
        }
        if score > 0.0 {
            scored.push(Passage { index: i, start: chunks[i].start, end: chunks[i].end, score });
        }
    }
    scored.sort_by(|a, b| b.score.total_cmp(&a.score).then(a.index.cmp(&b.index)));
    scored.truncate(k);
    scored.sort_by_key(|p| p.index);
    (n, scored)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn long_doc() -> String {
        let mut s = String::new();
        for i in 0..40 {
            s.push_str(&format!(
                "Section {i} covers general background material about regional logistics and planning. \
                 It repeats routine remarks about schedules and staffing for the quarter.\n\n"
            ));
            if i == 20 {
                s.push_str(
                    "The zeppelin maintenance budget was approved at 4.2 million after the audit. \
                     Zeppelin hangar upgrades follow in spring.\n\n",
                );
            }
        }
        s
    }

    #[test]
    fn chunks_cover_text_with_overlap_and_bounded_size() {
        let doc = long_doc();
        let ch = chunk_text(&doc);
        assert!(ch.len() > 5);
        assert_eq!(ch[0].start, 0);
        assert_eq!(ch.last().unwrap().end, doc.len());
        for w in ch.windows(2) {
            assert!(w[1].start < w[0].end, "chunks overlap");
            assert!(w[1].start > w[0].start, "progress");
        }
        for c in &ch {
            assert!(doc[c.start..c.end].chars().count() <= CHUNK_CHARS);
        }
    }

    #[test]
    fn chunks_prefer_paragraph_boundaries() {
        let doc = long_doc();
        let ch = chunk_text(&doc);
        assert!(doc[..ch[0].end].ends_with("\n\n"));
    }

    #[test]
    fn short_and_empty_text() {
        assert!(chunk_text("").is_empty());
        let c = chunk_text("hi there");
        assert_eq!(c, vec![Chunk { start: 0, end: 8 }]);
    }

    #[test]
    fn tokenizer_lowercases_drops_stopwords_and_handles_unicode() {
        assert_eq!(tokenize("The Quick, brown-fox!"), ["quick", "brown", "fox"]);
        assert_eq!(tokenize("Café ÜBER"), ["café", "über"]);
        assert_eq!(tokenize("你好世界"), ["你", "好", "世", "界"]);
    }

    #[test]
    fn bm25_ranks_the_relevant_middle_chunk_first() {
        let doc = long_doc();
        let (n, top) = top_k(&doc, "How much was the zeppelin maintenance budget?", 1);
        assert_eq!(top.len(), 1);
        assert!(doc[top[0].start..top[0].end].contains("zeppelin"));
        assert!(top[0].index > 2 && top[0].index < n - 3, "answer is in the middle");
    }

    #[test]
    fn top_k_is_in_document_order() {
        let doc = long_doc();
        let (_, top) = top_k(&doc, "zeppelin logistics staffing", 3);
        assert_eq!(top.len(), 3);
        assert!(top.windows(2).all(|w| w[0].index < w[1].index));
    }

    #[test]
    fn no_term_overlap_yields_nothing() {
        let (_, top) = top_k(&long_doc(), "quantum chromodynamics", 3);
        assert!(top.is_empty());
        assert!(top_k(&long_doc(), "the of and", 3).1.is_empty());
    }

    #[test]
    fn unicode_text_never_panics_on_boundaries() {
        let doc = "日本語のテキスト。".repeat(500) + &"émoji 🎉 naïve café ".repeat(300);
        let ch = chunk_text(&doc);
        for c in &ch {
            let _ = &doc[c.start..c.end];
        }
        let (_, top) = top_k(&doc, "naïve café 日", 3);
        assert!(!top.is_empty());
    }
}
