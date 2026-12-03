use serde::{Deserialize, Serialize};

/// Model and decoding settings, shared by every LLM feature.
///
/// Decoding is greedy on purpose. A spike measured `repetition_penalty` and
/// `no_repeat_ngram_size` dropping clean structured output from 3/10 to 1/10,
/// because a widget spec repeats attribute names by nature.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ModelConfig {
    pub model_id: String,
    pub dtype: String,
    pub max_new_tokens: u32,
    pub do_sample: bool,
}

impl Default for ModelConfig {
    fn default() -> Self {
        Self {
            model_id: "HuggingFaceTB/SmolLM2-360M-Instruct".to_owned(),
            dtype: "q4f16".to_owned(),
            max_new_tokens: 110,
            do_sample: false,
        }
    }
}

impl ModelConfig {
    /// Serialised for the JS worker. Key names are camelCase to match the
    /// worker's destructuring.
    pub fn to_json(&self) -> String {
        serde_json::json!({
            "modelId": self.model_id,
            "dtype": self.dtype,
            "maxNewTokens": self.max_new_tokens,
            "doSample": self.do_sample,
        })
        .to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_is_the_measured_configuration() {
        let c = ModelConfig::default();
        assert_eq!(c.model_id, "HuggingFaceTB/SmolLM2-360M-Instruct");
        assert_eq!(c.dtype, "q4f16");
        assert_eq!(c.max_new_tokens, 110);
        assert!(!c.do_sample, "greedy decoding is required");
    }

    #[test]
    fn to_json_emits_exactly_the_keys_the_worker_reads() {
        let json = ModelConfig::default().to_json();
        let v: serde_json::Value = serde_json::from_str(&json).expect("valid json");
        assert_eq!(v["modelId"], "HuggingFaceTB/SmolLM2-360M-Instruct");
        assert_eq!(v["dtype"], "q4f16");
        assert_eq!(v["maxNewTokens"], 110);
        assert_eq!(v["doSample"], false);
        assert!(
            v.get("repetitionPenalty").is_none(),
            "repetition penalty must never be sent: it drops clean output from 3/10 to 1/10"
        );
    }
}
