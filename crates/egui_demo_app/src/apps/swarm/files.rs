//! Private shared files: a peer lets the swarm's questions be answered from its
//! OWN files without handing those files to anyone. Pure (no clock, no I/O), so
//! it is tested on the host.
//!
//! What stays local: the library itself (names and contents), the retrieved
//! passages and the prompt built from them. What leaves the peer: only the
//! model's answer, after [`finish_answer`] has capped verbatim quoting and
//! redacted file names. Nothing about the library is gossiped (Hello is
//! unchanged: no `has_files` bit, no names, no keywords), because even a
//! one-bit "this peer holds files" would tell the hub and every peer who to
//! target; the asker learns grounding only from sealed replies.
//!
//! What this does NOT prevent: the model can paraphrase or summarise sensitive
//! content (the quote cap only stops long verbatim copies), a determined asker
//! can extract a file piece by piece with many questions, and facts below the
//! quote cap (a name, a number, a short sentence) are by design quotable. The
//! user chose to share these files; this limits accidents, not intent.

use crate::apps::ui_nodes::{request::PERSIST_ATTACHMENT_MAX, retrieve};
use serde::{Deserialize, Serialize};
use std::{cell::RefCell, rc::Rc};

/// Largest single file (same limit as chat attachments).
pub const MAX_FILE_BYTES: usize = 256 * 1024;
pub const MAX_FILES: usize = 20;
pub const MAX_TOTAL_BYTES: usize = 1024 * 1024;
/// Longest run of consecutive words a reply may copy from a private passage.
pub const DEFAULT_QUOTE_CAP_WORDS: usize = 25;
/// A passage is relevant when it contains at least this share of the question's
/// distinct content terms (BM25 alone has no absolute scale on a tiny corpus).
pub const MIN_COVERAGE: f64 = 0.5;
/// Passages handed to the model.
pub const MAX_PASSAGES: usize = 3;

/// Prefix the asker puts on a task's text to require a file-grounded answer.
pub const FILES_MARKER: &str = "[[swarm:files]] ";
/// The reply of a peer that was asked for a file-grounded answer and has nothing
/// relevant. Human-readable on purpose: an old peer shows it as-is.
pub const NO_RELEVANT: &str = "(nothing relevant in this peer's shared files)";

/// Mark `text` as a question that wants file-grounded answers.
pub fn mark(text: &str) -> String {
    format!("{FILES_MARKER}{text}")
}

/// `(file-grounded answer required, text without the marker)`.
pub fn strip(text: &str) -> (bool, &str) {
    match text.strip_prefix(FILES_MARKER) {
        Some(rest) => (true, rest),
        None => (false, text),
    }
}

/// `text` as a person should read it: the wire marker (and the blank after it)
/// removed. Use this for anything shown in the UI; never for what goes on the wire.
pub fn for_display(text: &str) -> &str {
    let t = text.trim_start();
    match t.strip_prefix(FILES_MARKER.trim_end()) {
        Some(rest) => rest.trim_start(),
        None => super::docs_remote::for_display(text),
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SharedFile {
    pub name: String,
    pub content: String,
    /// Owner opt-in: the name may appear in answers. Off by default.
    pub share_name: bool,
    /// Content too large to keep across a reload (name and size remain).
    pub content_dropped: bool,
    pub size: usize,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FileLibrary {
    files: Vec<SharedFile>,
}

/// The tab's one library, shared by the UI and the session's agent.
pub type SharedLibrary = Rc<RefCell<FileLibrary>>;

thread_local! {
    static LIBRARY: SharedLibrary = Rc::new(RefCell::new(FileLibrary::default()));
}

pub fn shared_library() -> SharedLibrary {
    LIBRARY.with(Rc::clone)
}

/// Passages found for a question, and where they came from (local only).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Grounding {
    pub passages: Vec<String>,
    /// `(file name, owner opted in to naming it)` of each contributing file.
    pub sources: Vec<(String, bool)>,
}

impl FileLibrary {
    pub fn len(&self) -> usize {
        self.files.len()
    }
    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }
    pub fn files(&self) -> &[SharedFile] {
        &self.files
    }
    fn total_bytes(&self) -> usize {
        self.files.iter().map(|f| f.size).sum()
    }

    /// Add (or replace, by name) a text file. UTF-8 only, within the limits.
    pub fn add_bytes(&mut self, name: &str, bytes: &[u8]) -> Result<(), &'static str> {
        if bytes.len() > MAX_FILE_BYTES {
            return Err("too large (text files up to 256 KB)");
        }
        let text = std::str::from_utf8(bytes).map_err(|_err| "not a text file")?;
        if text.contains('\0') {
            return Err("not a text file");
        }
        let existing = self.files.iter().position(|f| f.name == name);
        let others = self.total_bytes() - existing.map_or(0, |i| self.files[i].size);
        if others + bytes.len() > MAX_TOTAL_BYTES {
            return Err("library is full (1 MB in total)");
        }
        if existing.is_none() && self.files.len() >= MAX_FILES {
            return Err("library is full (20 files)");
        }
        let file = SharedFile {
            name: name.to_owned(),
            content: text.to_owned(),
            share_name: existing.is_some_and(|i| self.files[i].share_name),
            content_dropped: false,
            size: bytes.len(),
        };
        match existing {
            Some(i) => self.files[i] = file,
            None => self.files.push(file),
        }
        Ok(())
    }

    pub fn add_text(&mut self, name: &str, text: &str) -> Result<(), &'static str> {
        self.add_bytes(name, text.as_bytes())
    }

    pub fn remove(&mut self, index: usize) {
        if index < self.files.len() {
            self.files.remove(index);
        }
    }

    pub fn set_share_name(&mut self, index: usize, on: bool) {
        if let Some(f) = self.files.get_mut(index) {
            f.share_name = on;
        }
    }

    /// The copy kept in browser storage: large content is dropped (as for chat
    /// attachments), so a big file must be re-added after a reload.
    pub fn persisted(&self) -> Self {
        let mut l = self.clone();
        for f in &mut l.files {
            if f.content.len() > PERSIST_ATTACHMENT_MAX {
                f.content.clear();
                f.content_dropped = true;
            }
        }
        l
    }

    /// Passages of this library relevant to `question`, best first; `None` when
    /// no passage covers enough of the question's terms.
    pub fn ground(&self, question: &str) -> Option<Grounding> {
        let q_terms = distinct_terms(question);
        if q_terms.is_empty() {
            return None;
        }
        // (coverage, bm25 score, passage text, file index)
        let mut found: Vec<(f64, f64, String, usize)> = Vec::new();
        for (fi, f) in self.files.iter().enumerate() {
            if f.content.is_empty() {
                continue;
            }
            let (_n, top) = retrieve::top_k(&f.content, question, MAX_PASSAGES);
            for p in top {
                let text = &f.content[p.start..p.end];
                let have = distinct_terms(text);
                let hit = q_terms.iter().filter(|t| have.contains(t)).count();
                let coverage = hit as f64 / q_terms.len() as f64;
                if coverage >= MIN_COVERAGE {
                    found.push((coverage, p.score, text.to_owned(), fi));
                }
            }
        }
        if found.is_empty() {
            return None;
        }
        found.sort_by(|a, b| b.0.total_cmp(&a.0).then(b.1.total_cmp(&a.1)));
        found.truncate(MAX_PASSAGES);
        let mut sources: Vec<(String, bool)> = Vec::new();
        for (_, _, _, fi) in &found {
            let f = &self.files[*fi];
            if !sources.iter().any(|(n, _)| n == &f.name) {
                sources.push((f.name.clone(), f.share_name));
            }
        }
        Some(Grounding { passages: found.into_iter().map(|f| f.2).collect(), sources })
    }
}

fn distinct_terms(text: &str) -> Vec<String> {
    let mut t = retrieve::tokenize(text);
    t.sort();
    t.dedup();
    t
}

/// The prompt a grounded answer is generated from. It carries no file names.
pub fn grounded_prompt(g: &Grounding, question: &str) -> String {
    let notes = g.passages.join("\n---\n");
    format!(
        "Answer the question using the private notes below when they contain the answer. \
         Put it in your own words; do not copy long passages from the notes.\n\n\
         NOTES:\n{notes}\n\nQUESTION: {question}"
    )
}

/// What this peer remembers about one file-grounded task while it runs.
#[derive(Clone, Debug)]
pub struct GroundedRun {
    /// The passages (local only; used to cap quoting).
    pub passages: Vec<String>,
    pub sources: Vec<(String, bool)>,
    /// Names of every file in the library, for redaction.
    pub all_names: Vec<(String, bool)>,
    /// No relevant passage: reply [`NO_RELEVANT`] instead of generating.
    pub nothing: bool,
    pub cap_words: usize,
}

/// Post-process a model answer for sending. `(text to send, grounded)`.
pub fn finish_answer(run: &GroundedRun, answer: &str) -> (String, bool) {
    if run.nothing {
        return (NO_RELEVANT.to_owned(), false);
    }
    let capped = cap_quotes(answer, &run.passages, run.cap_words);
    let mut out = redact_names(&capped, &run.all_names);
    let named: Vec<&str> =
        run.sources.iter().filter(|(_, opt)| *opt).map(|(n, _)| n.as_str()).collect();
    if !named.is_empty() {
        out.push_str("\n[from: ");
        out.push_str(&named.join(", "));
        out.push(']');
    }
    // Privacy meter (security review M7): this answer was built from the user's private files and is
    // about to leave the device as a swarm result.
    crate::apps::landing::mark_files_sent(out.len());
    (out, true)
}

fn norm_word(w: &str) -> String {
    w.trim_matches(|c: char| !c.is_alphanumeric()).to_lowercase()
}

/// Truncate any run of more than `n` consecutive words of `answer` that also
/// appears consecutively in one of `passages`: the first `n` words stay, the
/// rest of the run becomes an ellipsis. Shorter copies are kept.
pub fn cap_quotes(answer: &str, passages: &[String], n: usize) -> String {
    use std::collections::HashSet;
    let n = n.max(1);
    let mut grams: HashSet<String> = HashSet::new();
    for p in passages {
        let w: Vec<String> =
            p.split_whitespace().map(norm_word).filter(|w| !w.is_empty()).collect();
        for win in w.windows(n + 1) {
            grams.insert(win.join(" "));
        }
    }
    if grams.is_empty() {
        return answer.to_owned();
    }
    // Words of the answer with their byte spans (punctuation-only tokens skipped).
    let mut words: Vec<(String, usize, usize)> = Vec::new();
    let mut pos = 0;
    for tok in answer.split_whitespace() {
        let start = answer[pos..].find(tok).map_or(pos, |o| o + pos);
        let end = start + tok.len();
        pos = end;
        let w = norm_word(tok);
        if !w.is_empty() {
            words.push((w, start, end));
        }
    }
    let gram_at = |i: usize| -> String {
        words[i..=i + n].iter().map(|w| w.0.as_str()).collect::<Vec<_>>().join(" ")
    };
    let mut cuts: Vec<(usize, usize)> = Vec::new(); // byte spans to replace
    let mut i = 0;
    while i + n < words.len() {
        if grams.contains(&gram_at(i)) {
            let mut j = i + n + 1; // run is words[i..j]
            while j < words.len() && grams.contains(&gram_at(j - n)) {
                j += 1;
            }
            cuts.push((words[i + n].1, words[j - 1].2));
            i = j;
        } else {
            i += 1;
        }
    }
    let mut out = String::with_capacity(answer.len());
    let mut at = 0;
    for (s, e) in cuts {
        out.push_str(&answer[at..s]);
        out.push('…');
        at = e;
    }
    out.push_str(&answer[at..]);
    out
}

/// Replace every file name not opted in (and distinctive stems) with
/// "a private file". Case-insensitive for ASCII.
pub fn redact_names(text: &str, names: &[(String, bool)]) -> String {
    let mut out = text.to_owned();
    for (name, opted) in names {
        if *opted || name.is_empty() {
            continue;
        }
        out = replace_ci(&out, name, "a private file");
        if let Some((stem, _)) = name.rsplit_once('.') {
            // Only stems that cannot be ordinary words (a separator or digit).
            if stem.len() >= 4 && stem.chars().any(|c| c == '_' || c == '-' || c.is_ascii_digit()) {
                out = replace_ci(&out, stem, "a private file");
            }
        }
    }
    out
}

fn replace_ci(hay: &str, needle: &str, with: &str) -> String {
    let (h, n) = (hay.as_bytes(), needle.as_bytes());
    if n.is_empty() || h.len() < n.len() {
        return hay.to_owned();
    }
    let mut out = String::with_capacity(hay.len());
    let mut i = 0;
    let mut last = 0;
    while i + n.len() <= h.len() {
        if h[i..i + n.len()].eq_ignore_ascii_case(n) {
            out.push_str(&hay[last..i]);
            out.push_str(with);
            i += n.len();
            last = i;
        } else {
            i += 1;
        }
    }
    out.push_str(&hay[last..]);
    out
}

/// Test-mode seeding: `?test=1&files=<text>` puts `text` in the library as
/// `seed.txt` (several files separated by `||`: `seed1.txt`, `seed2.txt`, ...).
/// `value` is the already-decoded `files` parameter.
pub fn seed_library(value: &str) -> FileLibrary {
    let mut lib = FileLibrary::default();
    let parts: Vec<&str> = value.split("||").filter(|p| !p.trim().is_empty()).collect();
    for (i, p) in parts.iter().enumerate() {
        let name = if parts.len() == 1 { "seed.txt".to_owned() } else { format!("seed{}.txt", i + 1) };
        let _ = lib.add_text(&name, p);
    }
    lib
}

#[cfg(test)]
mod tests {
    use super::*;

    const DOC: &str = "The zeppelin maintenance budget was approved at 4.2 million after the audit. \
                       Zeppelin hangar upgrades follow in spring.";

    fn lib() -> FileLibrary {
        let mut l = FileLibrary::default();
        l.add_text("q3_budget.txt", DOC).unwrap();
        l
    }

    fn words(n: usize, tag: &str) -> String {
        (0..n).map(|i| format!("{tag}{i}")).collect::<Vec<_>>().join(" ")
    }

    #[test]
    fn relevance_threshold() {
        let l = lib();
        let g = l.ground("what was the zeppelin maintenance budget?").expect("relevant");
        assert!(g.passages[0].contains("4.2 million"));
        assert!(l.ground("quantum chromodynamics lattice").is_none());
        // One shared term out of four is below the coverage threshold.
        assert!(l.ground("zeppelin quantum chromodynamics lattice").is_none());
        assert!(FileLibrary::default().ground("zeppelin").is_none());
    }

    #[test]
    fn for_display_hides_the_marker_but_the_wire_text_keeps_it() {
        let wire = mark("what is the budget?");
        assert!(wire.starts_with(FILES_MARKER));
        assert_eq!(for_display(&wire), "what is the budget?");
        assert_eq!(for_display("plain question"), "plain question");
        assert_eq!(for_display("[[swarm:files]]   spaced"), "spaced");
        assert_eq!(for_display("[[swarm:files]]"), "");
        // Only a leading marker is a marker.
        assert_eq!(for_display("a [[swarm:files]] b"), "a [[swarm:files]] b");
        assert!(!for_display(&wire).contains("swarm:files"));
    }

    #[test]
    fn nothing_relevant_reply_is_structured_and_ungrounded() {
        let run = GroundedRun {
            passages: vec![],
            sources: vec![],
            all_names: vec![],
            nothing: true,
            cap_words: 25,
        };
        assert_eq!(finish_answer(&run, "ignored guess"), (NO_RELEVANT.to_owned(), false));
    }

    #[test]
    fn quote_cap_cuts_long_runs_and_keeps_short_ones() {
        let passage = words(40, "w");
        let ps = [passage.clone()];
        let long = format!("Sure: {passage} done");
        let out = cap_quotes(&long, &ps, 25);
        assert!(out.contains("w24") && !out.contains("w25"), "{out}");
        assert!(out.contains('…') && out.starts_with("Sure:") && out.ends_with("done"));
        // A 25-word copy (not more than the cap) and a 20-word copy survive.
        for k in [20, 25] {
            let short = format!("Sure: {} done", words(k, "w"));
            assert_eq!(cap_quotes(&short, &ps, 25), short);
        }
        // A 26-word copy is cut by one word.
        let cut = cap_quotes(&words(26, "w"), &ps, 25);
        assert!(cut.ends_with('…') && !cut.contains("w25"));
        // Two separate long runs are both cut; the text between stays.
        let two = format!("{} and also {}", words(30, "w"), words(30, "w"));
        assert_eq!(cap_quotes(&two, &ps, 25).matches('…').count(), 2);
    }

    #[test]
    fn quote_cap_ignores_case_and_punctuation_and_unrelated_text() {
        let ps = [words(40, "w")];
        let shouty = words(30, "W").to_uppercase().replace(' ', ", ");
        assert!(cap_quotes(&shouty, &ps, 25).contains('…'));
        let own = words(60, "z");
        assert_eq!(cap_quotes(&own, &ps, 25), own);
    }

    #[test]
    fn file_names_never_leak_unless_opted_in() {
        let names = vec![("q3_budget.txt".to_owned(), false), ("pub.md".to_owned(), true)];
        let out = redact_names("see Q3_Budget.txt and q3_budget, also pub.md", &names);
        assert!(!out.to_lowercase().contains("q3_budget"), "{out}");
        assert!(out.contains("pub.md"));
        let run = GroundedRun {
            passages: vec![],
            sources: vec![("pub.md".into(), true)],
            all_names: names,
            nothing: false,
            cap_words: 25,
        };
        let before = crate::apps::landing::marked_files_bytes();
        let (text, grounded) = finish_answer(&run, "from q3_budget.txt: 4.2m");
        assert!(grounded && !text.contains("q3_budget") && text.ends_with("[from: pub.md]"));
        // M7: an answer built from private files marks the privacy meter with what is sent.
        assert_eq!(crate::apps::landing::marked_files_bytes() - before, text.len() as u64);
        // "nothing relevant" sends no file-derived bytes.
        let none = GroundedRun { nothing: true, passages: vec![], sources: vec![], all_names: vec![], cap_words: 25 };
        let before = crate::apps::landing::marked_files_bytes();
        finish_answer(&none, "x");
        assert_eq!(crate::apps::landing::marked_files_bytes(), before);
        // The prompt carries no names either.
        let g = lib().ground("zeppelin budget").unwrap();
        assert!(!grounded_prompt(&g, "zeppelin budget").contains("q3_budget"));
    }

    #[test]
    fn library_limits_and_persistence_round_trip() {
        let mut l = lib();
        assert!(l.add_bytes("big", &vec![b'a'; MAX_FILE_BYTES + 1]).is_err());
        assert!(l.add_bytes("bin", b"a\0b").is_err());
        assert!(l.add_bytes("bad", &[0xff, 0xfe]).is_err());
        l.set_share_name(0, true);
        let big = "word ".repeat(PERSIST_ATTACHMENT_MAX / 4);
        l.add_text("big.txt", &big).unwrap();
        let p = l.persisted();
        let back: FileLibrary = serde_json::from_str(&serde_json::to_string(&p).unwrap()).unwrap();
        assert_eq!(back, p);
        assert!(back.files()[0].share_name && back.files()[0].content == DOC);
        assert!(back.files()[1].content_dropped && back.files()[1].content.is_empty());
        assert!(back.ground("zeppelin budget").is_some());
        // Replacing by name keeps one entry; remove works.
        l.add_text("q3_budget.txt", "other").unwrap();
        assert_eq!(l.len(), 2);
        l.remove(0);
        assert_eq!(l.len(), 1);
        for i in 0..MAX_FILES {
            let _ = l.add_text(&format!("f{i}"), "x");
        }
        assert!(l.len() <= MAX_FILES);
    }

    #[test]
    fn marker_round_trip() {
        assert_eq!(strip(&mark("why?")), (true, "why?"));
        assert_eq!(strip("why?"), (false, "why?"));
    }

    #[test]
    fn seed_parser() {
        let one = seed_library("alpha beta");
        assert_eq!((one.len(), one.files()[0].name.as_str()), (1, "seed.txt"));
        let two = seed_library("a b||c d");
        assert_eq!(two.files()[1].name, "seed2.txt");
        assert!(seed_library("  ").is_empty());
    }
}
