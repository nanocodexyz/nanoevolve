//! Model, harness family, and thinking budget resolution for in-process nanocode execution.

use nanocode::RuntimeBackend;
use nanocode::prelude::{AntigravityHarness, PiHarness};
use nanocode::{ClaudeModel, HarnessFamily, Model, ModelSelection, ModelTransport, Thinking};
use std::str::FromStr;

/// Resolved nanocode model selection and normalized thinking budget.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedModel {
    pub selection: ModelSelection,
    pub thinking: Thinking,
}

/// Resolve a (model, harness, thinking) triple into a nanocode ModelSelection
/// and normalized Thinking level.
pub fn resolve_model(
    model: &str,
    harness: &str,
    thinking: &str,
    default_harness: &str,
) -> Result<ResolvedModel, String> {
    let harness_str = if !harness.trim().is_empty() {
        harness.trim().to_ascii_lowercase()
    } else if let Some(inferred) = infer_harness_from_model(model) {
        inferred.to_owned()
    } else if !default_harness.trim().is_empty() {
        default_harness.trim().to_ascii_lowercase()
    } else {
        "claude".to_owned()
    };

    let model_trimmed = model.trim();
    let selection = match harness_str.as_str() {
        "claude" | "anthropic" => {
            if model_trimmed.is_empty() {
                HarnessFamily::Claude.default_model()
            } else {
                let parsed = ClaudeModel::from_str(model_trimmed)
                    .map_or_else(|_| model_trimmed.to_owned(), |m| m.as_str().to_owned());
                ModelSelection::new(HarnessFamily::Claude, parsed)
            }
        }
        "codex" | "openai" => {
            if model_trimmed.is_empty() {
                HarnessFamily::Codex.default_model()
            } else {
                let parsed = Model::known(model_trimmed)
                    .map_or_else(|| model_trimmed.to_owned(), |m| m.as_str().to_owned());
                ModelSelection::new(HarnessFamily::Codex, parsed)
            }
        }
        "antigravity" | "google" | "gemini" => {
            if model_trimmed.is_empty() {
                AntigravityHarness::new().default_model()
            } else {
                AntigravityHarness::selection(model_trimmed)
            }
        }
        "pi" => {
            if model_trimmed.is_empty() {
                PiHarness::new().default_model()
            } else {
                PiHarness::selection(model_trimmed)
            }
        }
        other => {
            let model_id = if model_trimmed.is_empty() {
                "default"
            } else {
                model_trimmed
            };
            ModelSelection::new(HarnessFamily::new(other), model_id)
        }
    };

    let requested_thinking = parse_thinking(thinking)?;
    let normalized_thinking = normalize_thinking(&selection, requested_thinking);

    Ok(ResolvedModel {
        selection,
        thinking: normalized_thinking,
    })
}

/// Infer the harness family from a model identifier when harness is omitted.
pub fn infer_harness_from_model(model: &str) -> Option<&'static str> {
    let lower = model.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return None;
    }
    if lower.starts_with("claude")
        || lower.contains("opus")
        || lower.contains("sonnet")
        || lower.contains("haiku")
    {
        return Some("claude");
    }
    if lower.starts_with("gemini") {
        return Some("antigravity");
    }
    if lower.starts_with("gpt")
        || lower.starts_with("o1")
        || lower.starts_with("o3")
        || lower.starts_with("o4")
        || lower.starts_with("codex")
        || lower.starts_with("sol")
        || lower.starts_with("terra")
        || lower.starts_with("luna")
        || lower.starts_with("astra")
    {
        return Some("codex");
    }
    None
}

/// Parse a thinking level string ("", "none", "low", "medium", "high", "xhigh", "max").
pub fn parse_thinking(raw: &str) -> Result<Thinking, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "" | "high" => Ok(Thinking::High),
        "none" | "off" | "minimal" => Ok(Thinking::None),
        "low" => Ok(Thinking::Low),
        "medium" | "med" => Ok(Thinking::Medium),
        "xhigh" | "extra_high" | "extra-high" => Ok(Thinking::Xhigh),
        "max" | "ultra" => Ok(Thinking::Max),
        other => Err(format!(
            "unsupported thinking level {other:?} (expected one of: none, low, medium, high, xhigh, max)"
        )),
    }
}

fn normalize_thinking(selection: &ModelSelection, requested: Thinking) -> Thinking {
    selection
        .capabilities(ModelTransport::Native)
        .normalize_thinking(requested)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_all_builtin_harnesses() {
        let c = resolve_model("claude-sonnet-4-6", "", "high", "claude").unwrap();
        assert_eq!(c.selection.family(), HarnessFamily::Claude);
        assert_eq!(c.selection.model, "claude-sonnet-4-6");

        let x = resolve_model("gpt-5.4", "codex", "medium", "claude").unwrap();
        assert_eq!(x.selection.family(), HarnessFamily::Codex);
        assert_eq!(x.thinking, Thinking::Medium);

        let a = resolve_model("gemini-4-neon", "", "high", "claude").unwrap();
        assert_eq!(a.selection.family().as_str(), "antigravity");
        assert_eq!(a.selection.model, "gemini-4-neon");

        let p = resolve_model("pi-custom", "pi", "low", "claude").unwrap();
        assert_eq!(p.selection.family().as_str(), "pi");
        assert_eq!(p.selection.model, "pi-custom");
    }

    #[test]
    fn rejects_invalid_thinking() {
        assert!(parse_thinking("bogus").is_err());
    }
}
