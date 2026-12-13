//! Sampling options shared by the genai chat and completion backends.
//!
//! Chat and completion carry separate but identical `LLMOptions` messages, so the
//! translation into genai `ChatOptions` lives here to keep both backends in step.
//! `repeat_penalty` / `repeat_last_n` are intentionally absent: genai has no
//! provider-neutral equivalent, and only the Ollama backend honors them.

use genai::chat::ChatOptions;
use jobworkerp_runner::jobworkerp::runner::llm::{llm_chat_args, llm_completion_args};

/// Sampling-related request options, copied from either chat or completion `LLMOptions`.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct SamplingParams {
    pub temperature: Option<f32>,
    pub max_tokens: Option<i32>,
    pub top_p: Option<f32>,
    pub seed: Option<i32>,
}

macro_rules! impl_from_llm_options {
    ($options:ty) => {
        impl From<&$options> for SamplingParams {
            fn from(opt: &$options) -> Self {
                Self {
                    temperature: opt.temperature,
                    max_tokens: opt.max_tokens,
                    top_p: opt.top_p,
                    seed: opt.seed,
                }
            }
        }
    };
}
impl_from_llm_options!(llm_chat_args::LlmOptions);
impl_from_llm_options!(llm_completion_args::LlmOptions);

impl SamplingParams {
    /// genai takes the seed as `u64`. A negative proto seed has no meaningful
    /// unsigned counterpart (`as u64` would sign-extend it to a huge value), so
    /// it is dropped with a warning instead of silently changing the request.
    fn genai_seed(&self) -> Option<u64> {
        let seed = self.seed?;
        u64::try_from(seed)
            .inspect_err(|_| tracing::warn!("negative seed {seed} is not sent to genai"))
            .ok()
    }

    pub fn apply_to_genai(&self, chat_opts: &mut ChatOptions) {
        chat_opts.temperature = self.temperature.map(f64::from);
        chat_opts.max_tokens = self.max_tokens.map(|v| v as u32);
        chat_opts.top_p = self.top_p.map(f64::from);
        chat_opts.seed = self.genai_seed();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn applied(params: SamplingParams) -> ChatOptions {
        let mut opts = ChatOptions::default();
        params.apply_to_genai(&mut opts);
        opts
    }

    #[test]
    fn copies_fields_from_both_option_types() {
        let chat = llm_chat_args::LlmOptions {
            temperature: Some(0.3),
            max_tokens: Some(2048),
            top_p: Some(0.8),
            seed: Some(42),
            repeat_penalty: Some(1.1),
            ..Default::default()
        };
        let completion = llm_completion_args::LlmOptions {
            temperature: Some(0.3),
            max_tokens: Some(2048),
            top_p: Some(0.8),
            seed: Some(42),
            repeat_last_n: Some(5),
            ..Default::default()
        };
        let expected = SamplingParams {
            temperature: Some(0.3),
            max_tokens: Some(2048),
            top_p: Some(0.8),
            seed: Some(42),
        };
        assert_eq!(SamplingParams::from(&chat), expected);
        assert_eq!(SamplingParams::from(&completion), expected);
    }

    #[test]
    fn applies_sampling_fields() {
        let opts = applied(SamplingParams {
            temperature: Some(0.25),
            max_tokens: Some(128),
            top_p: Some(0.5),
            seed: Some(7),
        });
        assert_eq!(opts.temperature, Some(0.25));
        assert_eq!(opts.max_tokens, Some(128));
        assert_eq!(opts.top_p, Some(0.5));
        assert_eq!(opts.seed, Some(7));
    }

    #[test]
    fn seed_is_sent_only_when_non_negative() {
        for (seed, expected) in [
            (0, Some(0)),
            (i32::MAX, Some(i32::MAX as u64)),
            (-1, None),
            (i32::MIN, None),
        ] {
            let opts = applied(SamplingParams {
                seed: Some(seed),
                ..Default::default()
            });
            assert_eq!(opts.seed, expected, "seed={seed}");
        }
    }

    #[test]
    fn unset_fields_stay_unset() {
        let opts = applied(SamplingParams::default());
        assert_eq!(opts.temperature, None);
        assert_eq!(opts.max_tokens, None);
        assert_eq!(opts.top_p, None);
        assert_eq!(opts.seed, None);
    }
}
