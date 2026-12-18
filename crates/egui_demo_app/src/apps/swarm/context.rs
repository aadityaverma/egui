//! Stage 3: deterministic per-node prompt assembly and context budgeting.
//!
//! Pure and host-testable. Fragments are addressed by id so the root can track
//! provenance; deduplication is by id (first copy wins). Truncation is explicit
//! and lossy — it never claims to be lossless.

// Only the lease-based fan-out assembles prompts.
#![cfg_attr(not(any(test, feature = "swarm-leases")), expect(dead_code))]

/// Default prompt budget in characters, not bytes. Keep this conservative:
/// tokenizers do not map characters to tokens one-to-one.
#[cfg_attr(not(feature = "swarm-leases"), expect(dead_code))]
pub const DEFAULT_BUDGET_CHARS: usize = 4096;

/// Prompt template identity. Bumping this invalidates peers that cached the
/// old rendering; the root should re-render rather than guess.
pub const PROMPT_TEMPLATE_ID: &str = "swarm-prompt";
pub const PROMPT_TEMPLATE_VERSION: u32 = 1;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fragment {
    pub id: String,
    pub text: String,
}

impl Fragment {
    pub fn new(id: impl Into<String>, text: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            text: text.into(),
        }
    }

    #[expect(dead_code)]
    pub fn bytes(&self) -> usize {
        self.text.len()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Assembled {
    pub prompt: String,
    /// Fragment ids that did not fit and were omitted.
    pub omitted: Vec<String>,
    /// True when the final prompt was cut to the budget.
    pub truncated: bool,
    /// True when anything was dropped or cut; safe to surface to the root.
    pub lossy: bool,
}

/// Assemble a worker prompt under a hard character budget.
///
/// Order is deterministic: system, task, then fragments in input order. Fragments
/// that do not fit are omitted (not partially included) unless the whole prompt
/// still exceeds the budget, in which case the tail is truncated. The returned
/// prompt is never longer than `budget_chars` (for budgets > 0).
pub fn assemble(
    system: &str,
    task: &str,
    fragments: &[Fragment],
    budget_chars: usize,
) -> Assembled {
    if budget_chars == 0 {
        return Assembled {
            prompt: String::new(),
            omitted: fragments.iter().map(|f| f.id.clone()).collect(),
            truncated: false,
            lossy: true,
        };
    }

    let mut seen = std::collections::HashSet::new();
    let mut unique: Vec<&Fragment> = Vec::new();
    for f in fragments {
        if seen.insert(f.id.clone()) {
            unique.push(f);
        }
    }

    let mut prompt = format!(
        "Template: {}/{}\nTask: {task}\nSystem: {system}\n",
        PROMPT_TEMPLATE_ID, PROMPT_TEMPLATE_VERSION
    );
    let mut omitted = Vec::new();
    for f in &unique {
        let candidate = format!("{prompt}[{}]\n{}\n", f.id, f.text);
        if candidate.chars().count() <= budget_chars {
            prompt = candidate;
        } else {
            omitted.push(f.id.clone());
        }
    }

    let mut truncated = false;
    if prompt.chars().count() > budget_chars {
        prompt = prompt.chars().take(budget_chars).collect();
        truncated = true;
    }

    let lossy = truncated || !omitted.is_empty();
    Assembled {
        prompt,
        omitted,
        truncated,
        lossy,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frag(id: &str, text: impl Into<String>) -> Fragment {
        Fragment::new(id, text)
    }

    #[test]
    fn assembled_prompt_respects_the_budget() {
        let fragments = vec![frag("a", "x".repeat(100)), frag("b", "y".repeat(100))];
        let out = assemble("sys", "task", &fragments, 80);
        assert!(out.prompt.chars().count() <= 80);
        assert!(out.truncated || !out.omitted.is_empty());
        assert!(out.lossy);
    }

    #[test]
    fn duplicate_fragment_ids_are_kept_once() {
        let fragments = vec![frag("a", "hello"), frag("a", "hello"), frag("b", "world")];
        let out = assemble("sys", "task", &fragments, 1000);
        assert_eq!(out.prompt.matches("[a]").count(), 1);
        assert!(!out.lossy);
    }

    #[test]
    fn omitted_fragments_are_reported_and_not_in_prompt() {
        let fragments = vec![frag("keep", "small"), frag("drop", "z".repeat(500))];
        let out = assemble("sys", "task", &fragments, 120);
        assert!(out.omitted.contains(&"drop".to_string()));
        assert!(!out.prompt.contains("[drop]"));
        assert!(out.prompt.contains("[keep]"));
        assert!(out.lossy);
    }

    #[test]
    fn exact_fit_is_not_lossy() {
        let fragments = vec![frag("a", "one"), frag("b", "two")];
        let out = assemble("sys", "task", &fragments, 1000);
        assert!(!out.truncated);
        assert!(out.omitted.is_empty());
        assert!(!out.lossy);
        assert!(out.prompt.contains("[a]"));
        assert!(out.prompt.contains("[b]"));
    }

    #[test]
    fn prompt_template_is_versioned() {
        let out = assemble("sys", "task", &[], 1000);
        assert!(out.prompt.contains("Template: swarm-prompt/1"));
    }

    #[test]
    fn three_nodes_get_their_own_budget_compliant_prompts() {
        let fragments = vec![frag("root", "r".repeat(200))];
        let budgets = [80usize, 160, 400];
        for (i, budget) in budgets.iter().enumerate() {
            let task = format!("task-{i}");
            let mut fs = fragments.clone();
            fs.push(frag("child", &task));
            let out = assemble("sys", &task, &fs, *budget);
            assert!(out.prompt.chars().count() <= *budget);
            assert!(out.prompt.contains("Template: swarm-prompt/1"));
            assert!(out.prompt.contains(&task));
        }
    }

    #[test]
    fn zero_budget_yields_empty_prompt() {
        let out = assemble("sys", "task", &[frag("a", "x")], 0);
        assert_eq!(out.prompt, "");
        assert_eq!(out.omitted, vec!["a".to_string()]);
        assert!(out.lossy);
    }
}
