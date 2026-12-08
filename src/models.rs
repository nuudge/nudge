use anyhow::Result;

use crate::core::ModelInfo;
use crate::llm;

// (display label, API model id). Fallback when the owner's `list_models` call fails.
pub const MODELS: &[(&str, &str)] = &[
    ("Fable 5", "claude-fable-5"),
    ("Mythos 5", "claude-mythos-5"),
    ("Mythos Preview", "claude-mythos-preview"),
    ("Opus 4.8", "claude-opus-4-8"),
    ("Opus 4.7", "claude-opus-4-7"),
    ("Opus 4.6", "claude-opus-4-6"),
    ("Sonnet 4.6", "claude-sonnet-4-6"),
];

pub fn owned_models(pairs: &[(&str, &str)]) -> Vec<ModelInfo> {
    pairs
        .iter()
        .map(|(l, i)| ModelInfo {
            id: i.to_string(),
            label: l.to_string(),
            context_window: None,
        })
        .collect()
}

// Fetched so newly released models show up without a code change.
pub async fn resolve_models(
    provider: &llm::AnthropicProvider,
    fallback: &[(&str, &str)],
) -> Vec<ModelInfo> {
    let fetched = provider.list_models().await.map(|models| {
        models
            .into_iter()
            .map(|(label, id, context_window)| ModelInfo {
                id,
                label,
                context_window,
            })
            .collect()
    });
    pick_models(fetched, fallback)
}

fn pick_models(fetched: Result<Vec<ModelInfo>>, fallback: &[(&str, &str)]) -> Vec<ModelInfo> {
    match fetched {
        Ok(models) if !models.is_empty() => models,
        Ok(_) => owned_models(fallback),
        Err(e) => {
            tracing::warn!("[models] falling back to built-in list: {e:#}");
            owned_models(fallback)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FALLBACK: &[(&str, &str)] = &[("Fallback", "fallback-1")];

    #[test]
    fn pick_models_prefers_a_nonempty_fetch() {
        let fresh = vec![ModelInfo {
            id: "fresh-1".into(),
            label: "Fresh".into(),
            context_window: Some(200_000),
        }];
        assert_eq!(pick_models(Ok(fresh.clone()), FALLBACK), fresh);
    }

    #[test]
    fn pick_models_falls_back_on_empty_fetch() {
        assert_eq!(
            pick_models(Ok(Vec::new()), FALLBACK),
            owned_models(FALLBACK)
        );
    }

    #[test]
    fn pick_models_falls_back_on_fetch_error() {
        let fetched = Err(anyhow::anyhow!("network down"));
        assert_eq!(pick_models(fetched, FALLBACK), owned_models(FALLBACK));
    }
}
