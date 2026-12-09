//! Cumulative accounting from the adjacent Droid settings file.

use std::path::Path;

use anyhow::{Context, Result};
use serde_json::{Map, Value};

use super::super::utils::read_capped;

pub(super) fn append_metadata(path: &Path, metadata: &mut Value) -> Result<()> {
    let contents = match read_capped(path) {
        Err(error)
            if error
                .get_ref()
                .is_some_and(|cause| cause.is::<std::str::Utf8Error>()) =>
        {
            return Ok(());
        }
        result => result.with_context(|| format!("read Factory settings {}", path.display()))?,
    };
    let Some(contents) = contents else {
        return Ok(());
    };
    let Ok(settings) = serde_json::from_str::<Value>(contents.trim_start_matches('\u{feff}'))
    else {
        return Ok(());
    };
    if let Some(model) = settings["model"].as_str() {
        metadata["model"] = model.into();
    }
    if let Some(provider) = settings["providerLock"]
        .as_str()
        .or_else(|| settings["apiProviderLock"].as_str())
    {
        metadata["provider"] = provider.into();
    }

    // The parent records its own usage separately from its children's
    // inclusive totals. Preserve that distinction even if the child also
    // left a transcript. Neither is usage attributable to a single turn.
    if let Some(usage) = counters(&settings["tokenUsage"]) {
        metadata["tokenUsage"] = usage;
    }
    if let Some(children) = settings["childInclusiveTokenUsageBySessionId"].as_object() {
        let usage: Map<_, _> = children
            .iter()
            .filter_map(|(id, v)| Some((id.clone(), counters(v)?)))
            .collect();
        if !usage.is_empty() {
            metadata["childInclusiveTokenUsageBySessionId"] = Value::Object(usage);
        }
    }
    Ok(())
}

fn counters(value: &Value) -> Option<Value> {
    let mut counts = Map::new();
    for name in [
        "inputTokens",
        "outputTokens",
        "thinkingTokens",
        "cacheReadTokens",
        "cacheCreationTokens",
    ] {
        if let Some(count) = value[name].as_u64() {
            counts.insert(name.to_owned(), count.into());
        }
    }
    if let Some(credits) = value["factoryCredits"].as_number()
        && credits.as_f64().is_some_and(|n| n >= 0.0)
    {
        counts.insert("factoryCredits".to_owned(), Value::Number(credits.clone()));
    }
    (!counts.is_empty()).then_some(Value::Object(counts))
}
