//! The bridge's typed errors (`code`, `retryAfterMs`; pocagi `ui/search/errors.js`
//! and `openai_compat.js`) in plain words.

/// What a rejected bridge promise carried.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BridgeError {
    pub code: Option<String>,
    pub message: String,
    pub retry_after_ms: Option<u64>,
}

impl BridgeError {
    /// The code, or what the message of an older bridge (no `code`) says it is.
    fn code_or_guess(&self) -> Option<&str> {
        if let Some(c) = &self.code {
            return Some(c);
        }
        let m = &self.message;
        if m.contains("HTTP 429") {
            Some("rate_limited")
        } else if m.contains("HTTP 401")
            || m.contains("rejected the API key")
            || m.contains("requires an API key")
        {
            Some("auth_failed")
        } else if m.contains("had an internal error") || m.contains("Could not reach") {
            Some("transient")
        } else {
            None
        }
    }
}

/// "30 seconds", "2 minutes".
pub fn wait_text(ms: u64) -> String {
    let s = ms.div_ceil(1000).max(1);
    let (n, unit) = if s < 120 {
        (s, "second")
    } else if s < 7200 {
        (s.div_ceil(60), "minute")
    } else {
        (s.div_ceil(3600), "hour")
    };
    format!("{n} {unit}{}", if n == 1 { "" } else { "s" })
}

/// Remove keys from text that will be shown or stored.
pub fn scrub(text: &str, secrets: &[&str]) -> String {
    secrets
        .iter()
        .filter(|k| !k.is_empty())
        .fold(text.to_owned(), |t, k| t.replace(k, "[key hidden]"))
}

/// The line shown for a failed reply.
pub fn describe(e: &BridgeError, secrets: &[&str]) -> String {
    let message = e.message.trim();
    let message = message.strip_prefix("Error: ").unwrap_or(message);
    let detail = |head: &str| {
        if message.is_empty() {
            head.to_owned()
        } else {
            format!("{head}\n{message}")
        }
    };
    let text = match e.code_or_guess() {
        Some("rate_limited") => detail(&match e.retry_after_ms {
            Some(ms) => format!("Rate limited. Try again in {}.", wait_text(ms)),
            None => "Rate limited. Wait a moment, then try again.".to_owned(),
        }),
        Some("auth_failed") => {
            detail("The API key was not accepted. Check it in the model picker.")
        }
        Some("transient" | "timeout") => detail("Temporary problem. Try again."),
        Some("permanent" | "schema_invalid") => detail("The request cannot be completed."),
        Some("blocked") => detail("Blocked."),
        _ => message.to_owned(),
    };
    scrub(&text, secrets)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn err(code: &str, message: &str, retry: Option<u64>) -> BridgeError {
        BridgeError {
            code: (!code.is_empty()).then(|| code.to_owned()),
            message: message.to_owned(),
            retry_after_ms: retry,
        }
    }

    #[test]
    fn each_code_reads_as_plain_words() {
        let first = |e: &BridgeError| describe(e, &[]).lines().next().unwrap().to_owned();
        assert_eq!(
            first(&err("rate_limited", "x", Some(30_000))),
            "Rate limited. Try again in 30 seconds."
        );
        assert!(first(&err("rate_limited", "x", None)).contains("Wait a moment"));
        assert!(first(&err("auth_failed", "x", None)).contains("API key"));
        assert!(first(&err("transient", "x", None)).contains("Temporary"));
        assert!(first(&err("permanent", "x", None)).contains("cannot be completed"));
        assert_eq!(first(&err("blocked", "", None)), "Blocked.");
        assert_eq!(first(&err("", "Model reload", None)), "Model reload");
    }

    #[test]
    fn an_older_bridge_without_codes_is_read_from_its_message() {
        let e = err("", "Error: h had trouble (HTTP 429). Wait.", None);
        assert!(describe(&e, &[]).starts_with("Rate limited"));
        let e = err("", "h rejected the API key (HTTP 403).", None);
        assert!(describe(&e, &[]).starts_with("The API key"));
    }

    #[test]
    fn keys_are_scrubbed_and_waits_are_readable() {
        let e = err("auth_failed", "bad key abcd1234", None);
        assert!(!describe(&e, &["abcd1234"]).contains("abcd1234"));
        assert_eq!(wait_text(1), "1 second");
        assert_eq!(wait_text(150_000), "3 minutes");
        assert_eq!(wait_text(7_200_000), "2 hours");
    }
}
