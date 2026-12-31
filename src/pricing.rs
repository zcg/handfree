//! USD per token: the prices the model sees in its status line. An unknown model shows no cost rather than a wrong
//! one. Official standard rates as FreeHand lists them (input, cached input, cache write, output per million); a
//! request with more input than its `long_above` (default 272,000) is billed entirely at its "long" rates.
//! `pricing_per_token` in a session's config.json overrides this table, and models.json fills in for models not in it.

use crate::config::{Config, number};
use serde_json::{Value, json};
use std::collections::HashMap;

const LONG_CONTEXT_ABOVE: f64 = 272_000.0;

type Rates = (f64, f64, f64, f64);

/// A model's row in the table: its name, its standard rates, and its long-context rates with their threshold.
type Row = (&'static str, Rates, Option<(Rates, Option<f64>)>);

/// (model, standard rates, long-context rates and their threshold).
const PRICING: &[Row] = &[
    (
        "gpt-6.2-astra",
        (8.0, 0.40, 10.0, 40.0),
        Some(((16.0, 0.80, 20.0, 60.0), None)),
    ),
    (
        "gpt-6.2-sol",
        (2.0, 0.10, 2.50, 10.0),
        Some(((4.0, 0.20, 5.0, 15.0), None)),
    ),
    (
        "gpt-6.1-sol",
        (2.0, 0.10, 2.50, 10.0),
        Some(((4.0, 0.20, 5.0, 15.0), None)),
    ),
    (
        "gpt-6.1-terra",
        (1.0, 0.05, 1.25, 5.0),
        Some(((2.0, 0.10, 2.50, 7.50), None)),
    ),
    (
        "gpt-6-astra",
        (10.0, 1.0, 12.50, 50.0),
        Some(((20.0, 2.0, 25.0, 75.0), None)),
    ),
    (
        "gpt-6-sol",
        (2.0, 0.20, 2.50, 10.0),
        Some(((4.0, 0.40, 5.0, 15.0), None)),
    ),
    (
        "gpt-6-luna",
        (0.10, 0.01, 0.125, 0.50),
        Some(((0.20, 0.02, 0.25, 0.75), None)),
    ),
    (
        "gpt-5.6-sol",
        (4.0, 0.40, 5.0, 20.0),
        Some(((8.0, 0.80, 10.0, 30.0), None)),
    ),
    (
        "gpt-5.6-terra",
        (2.0, 0.20, 2.50, 12.0),
        Some(((4.0, 0.40, 5.0, 18.0), None)),
    ),
    (
        "gpt-5.6-luna",
        (0.20, 0.02, 0.25, 1.20),
        Some(((0.40, 0.04, 0.50, 1.80), None)),
    ),
    ("claude-fable-5-2", (8.0, 0.20, 10.0, 40.0), None),
    ("claude-fable-5-1", (10.0, 0.25, 12.50, 50.0), None),
    ("claude-fable-5", (10.0, 1.0, 12.50, 50.0), None),
    ("claude-opus-5-5", (4.0, 0.20, 5.0, 20.0), None),
    ("claude-opus-5", (5.0, 0.50, 6.25, 25.0), None),
    ("claude-opus-4-8", (5.0, 0.50, 6.25, 25.0), None),
    ("claude-opus-4-7", (5.0, 0.50, 6.25, 25.0), None),
    ("claude-opus-4-6", (5.0, 0.50, 6.25, 25.0), None),
    ("claude-sonnet-4-6", (3.0, 0.30, 3.75, 15.0), None),
    ("claude-sonnet-5-5", (2.0, 0.20, 2.50, 10.0), None),
    ("claude-sonnet-5", (2.0, 0.20, 2.50, 10.0), None),
    (
        "claude-haiku-5-5",
        (0.10, 0.01, 0.125, 0.50),
        Some(((0.50, 0.05, 0.625, 2.50), Some(100_000.0))),
    ),
    ("claude-haiku-4-5", (1.0, 0.10, 1.25, 5.0), None),
    ("claude-sonnet-4-5", (3.0, 0.30, 3.75, 15.0), None),
    ("claude-opus-4-5", (5.0, 0.50, 6.25, 25.0), None),
    ("gemini-4-neon", (3.00, 0.15, 3.00, 15.00), None),
    ("gemini-4-hydrogen", (1.50, 0.075, 1.50, 7.50), None),
    ("gemini-4-carbon", (2.00, 0.10, 2.00, 10.00), None),
    ("gemini-4-argon", (2.00, 0.10, 2.00, 10.00), None),
    (
        "gemini-2.5-pro",
        (1.25, 0.125, 1.25, 10.0),
        Some(((2.50, 0.25, 2.50, 15.0), Some(200_000.0))),
    ),
    ("gemini-2.5-flash", (0.30, 0.03, 0.30, 2.50), None),
    ("gemini-2.5-flash-lite", (0.10, 0.01, 0.10, 0.40), None),
    ("deepseek-v4-pro", (0.66, 0.022, 0.66, 1.98), None),
    ("deepseek-v4.1-flash", (0.15, 0.003, 0.15, 0.60), None),
    ("deepseek-v4-flash", (0.15, 0.003, 0.15, 0.60), None),
    ("deepseek-chat", (0.28, 0.028, 0.28, 0.42), None),
    ("deepseek-reasoner", (0.28, 0.028, 0.28, 0.42), None),
    ("kimi-k3.1-pro", (2.00, 0.20, 2.00, 10.00), None),
    ("kimi-k3", (2.00, 0.20, 3.00, 10.00), None),
    ("kimi-k2.7-code", (0.60, 0.10, 0.60, 3.50), None),
    ("kimi-k2.6", (0.60, 0.10, 0.60, 3.00), None),
    ("qwen3.8-max", (2.00, 0.25, 2.50, 6.00), None),
    ("qwen3.8-flash", (0.15, 0.016, 0.20, 0.47), None),
    ("glm-5.3", (1.40, 0.26, 1.40, 4.40), None),
    ("glm-5", (1.00, 0.20, 1.00, 3.20), None),
    ("glm-4.7", (0.60, 0.11, 0.60, 2.20), None),
    (
        "minimax-m3",
        (0.30, 0.06, 0.30, 1.20),
        Some(((0.60, 0.12, 0.60, 2.40), Some(512_000.0))),
    ),
    ("minimax-m3.1-flash", (0.15, 0.015, 0.15, 0.60), None),
    ("mistral-large-4", (0.70, 0.07, 0.70, 2.10), None),
    ("gpt-oss-120b", (0.15, 0.075, 0.15, 0.60), None),
    (
        "grok-4.7",
        (2.00, 0.50, 2.00, 6.00),
        Some(((4.00, 1.00, 4.00, 12.00), Some(200_000.0))),
    ),
    ("grok-4", (3.00, 0.75, 3.00, 15.00), None),
];

fn per_token((input, cached, write, output): Rates) -> Value {
    json!({"input": input / 1e6, "cached_input": cached / 1e6, "cache_write": write / 1e6, "output": output / 1e6})
}

/// The table's entry for `model` in the shape config.json's `pricing_per_token` has.
pub fn builtin(model: &str) -> Option<Value> {
    let (_, rates, long) = PRICING.iter().find(|(name, _, _)| *name == model)?;
    let mut entry = per_token(*rates);
    if let Some((long_rates, above)) = long {
        entry["long"] = per_token(*long_rates);
        if let Some(above) = above {
            entry["long_above"] = json!(*above as i64);
        }
    }
    Some(entry)
}

fn model_slug(model: &str) -> &str {
    let name = model.split('@').next().unwrap_or("");
    name.rsplit('/')
        .next()
        .unwrap_or("")
        .split(':')
        .next()
        .unwrap_or("")
}

/// The model's own name without a gateway or provider prefix: gw-gpt-6-astra -> gpt-6-astra,
/// deepseek/deepseek-reasoner -> deepseek-reasoner, my-gateway-claude-opus-5-5 -> claude-opus-5-5.
pub fn base_model(model: &str) -> String {
    let slug = model_slug(model);
    let low = slug.to_lowercase();
    if PRICING.iter().any(|(n, _, _)| *n == low) {
        return low;
    }
    for family in [
        "claude-",
        "gemini-",
        "deepseek-",
        "kimi-",
        "qwen",
        "glm-",
        "minimax-",
        "grok-",
    ] {
        if let Some(i) = low.find(family) {
            return low[i..].to_string();
        }
    }
    PRICING
        .iter()
        .map(|(n, _, _)| *n)
        .filter(|n| low.ends_with(&format!("-{n}")))
        .max_by_key(|n| n.len())
        .map_or_else(|| slug.to_string(), str::to_string)
}

/// Prefer the service's exact price, then the longest matching name in the synced catalog.
pub fn catalog_pricing(model: &str, models: &serde_json::Map<String, Value>) -> Option<Value> {
    let pricing = |key: &str| {
        models
            .get(key)
            .and_then(|e| e.get("pricing"))
            .filter(|p| p.is_object())
            .cloned()
    };
    if let Some(found) = pricing(model) {
        return Some(found);
    }
    let slug = model_slug(model);
    // A new model may not be in PRICING yet. Probe suffixes instead of scanning the catalog for each model.
    let mut name = slug.to_string();
    while !name.is_empty() {
        if let Some(found) = pricing(&name) {
            return Some(found);
        }
        if let Some(found) = pricing(&name.to_lowercase()) {
            return Some(found);
        }
        match name.split_once('-') {
            Some((_, rest)) => name = rest.to_string(),
            None => break,
        }
    }
    // Keep recognizing family names even without a separating hyphen.
    pricing(&base_model(model))
}

/// Pricing from models.json (`handfree models --sync`), for a model the table does not have.
pub fn cached_pricing(model: &str) -> Option<Value> {
    let data = crate::home::read_json(&crate::home::home().join("models.json"))?;
    let models = data.get("models")?.as_object()?;
    catalog_pricing(model, models)
}

/// The rates for a session: its own `pricing_per_token`, else the table, else models.json.
pub fn rates_for(cfg: &Config) -> Option<Value> {
    rates_for_lookup(cfg, true, false)
}

/// Rates for one call. `table` false means a reported bring-your-own-key total is used instead of the table;
/// `byok` allows OpenRouter's dotted Claude names to match the table's dashed ones.
pub fn rates_for_lookup(cfg: &Config, table: bool, byok: bool) -> Option<Value> {
    let configured = cfg.get("pricing_per_token");
    if crate::config::truthy(configured) {
        return Some(configured.clone());
    }
    if !table {
        return None;
    }
    let model = cfg.model();
    let base = base_model(&model);
    let mut found = builtin(&base);
    if found.is_none() && byok && base.starts_with("claude-") && base.contains('.') {
        found = builtin(&base.replace('.', "-"));
    }
    found.or_else(|| cached_pricing(&model))
}

/// The rates that apply to a call of `input` tokens: the long-context rates when the model has them and the call
/// is above their threshold, else the standard ones. `None` when the model has no price known.
pub fn rates_at(cfg: &Config, input: i64) -> Option<Value> {
    let pricing = rates_for(cfg)?;
    let above = number(&pricing["long_above"])
        .filter(|a| *a != 0.0)
        .unwrap_or(LONG_CONTEXT_ABOVE);
    if crate::config::truthy(&pricing["long"]) && input as f64 > above.trunc() {
        Some(pricing["long"].clone())
    } else {
        Some(pricing)
    }
}

/// The cost of one call: input neither read from nor written to the cache at the input rate, cache reads and writes
/// at theirs (a write at the input rate when no write rate is given), output at the output rate.
pub fn cost(pricing: &Value, input: i64, cached: i64, written: i64, output: i64) -> f64 {
    let above = number(&pricing["long_above"])
        .filter(|a| *a != 0.0)
        .unwrap_or(LONG_CONTEXT_ABOVE);
    let rate = if crate::config::truthy(&pricing["long"]) && input as f64 > above.trunc() {
        &pricing["long"]
    } else {
        pricing
    };
    let r = |key: &str| rate.get(key).and_then(number).unwrap_or(0.0);
    let write_rate = rate
        .get("cache_write")
        .and_then(number)
        .unwrap_or_else(|| r("input"));
    let plain = (input - cached - written).max(0) as f64;
    plain * r("input")
        + cached as f64 * r("cached_input")
        + written as f64 * write_rate
        + output as f64 * r("output")
}

/// Reference prices, not a connection's negotiated rate: [input, cached read, cache write, output] per million
/// tokens as formatted strings, read once from the table or the synced catalog.
pub fn standard_prices(models: &[String]) -> HashMap<String, [String; 4]> {
    let catalog = crate::settings::models_cache();
    let fields = ["input", "cached_input", "cache_write", "output"];
    let amount = |value: &Value| -> String {
        match value.as_f64() {
            Some(value) if value.is_finite() && (0.0..1e300).contains(&value) => {
                format!("${}", crate::pyjson::fmt_g(value * 1e6))
            }
            _ => "—".into(),
        }
    };
    let mut out = HashMap::new();
    for model in models {
        let base = base_model(model);
        let mut rate = builtin(&base);
        if rate.is_none()
            && let Some(entries) = catalog.get("models").and_then(Value::as_object)
        {
            rate = catalog_pricing(model, entries);
        }
        if let Some(rate) = rate {
            out.insert(model.clone(), fields.map(|field| amount(&rate[field])));
        }
    }
    out
}

pub fn price_hint(prices: &[String; 4]) -> String {
    let [input, read, write, output] = prices;
    format!("in {input}  read {read}  write {write}  out {output}")
}

/// What `handfree stats` estimates a model's tokens cost, as FreeHand's stats.py does: the table (by the exact name,
/// then the base model), else models.json, at the standard rates only.
pub fn estimate(model: &str, input: i64, cached: i64, written: i64, output: i64) -> Option<f64> {
    let mut pricing = builtin(model)
        .or_else(|| builtin(&base_model(model)))
        .or_else(|| cached_pricing(model))?;
    pricing.as_object_mut()?.shift_remove("long");
    Some(cost(&pricing, input, cached, written, output))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base_model_strips_gateway_prefixes() {
        assert_eq!(base_model("gw-gpt-6-astra"), "gpt-6-astra");
        assert_eq!(
            base_model("deepseek/deepseek-reasoner"),
            "deepseek-reasoner"
        );
        assert_eq!(base_model("my-gateway-claude-opus-5-5"), "claude-opus-5-5");
        assert_eq!(base_model("gw/gpt-6-astra@team"), "gpt-6-astra");
        assert_eq!(base_model("Local-Model"), "Local-Model");
    }

    #[test]
    fn long_context_rates_apply_above_the_threshold() {
        let p = builtin("gpt-6-astra").unwrap();
        let short = cost(&p, 1000, 0, 0, 0);
        assert!((short - 0.01).abs() < 1e-12);
        let long = cost(&p, 300_000, 0, 0, 0);
        assert!((long - 6.0).abs() < 1e-9);
    }

    #[test]
    fn the_stats_estimate_ignores_long_context_rates() {
        let at_standard = 300_000.0 * 10.0 / 1e6;
        assert!((estimate("gpt-6-astra", 300_000, 0, 0, 0).unwrap() - at_standard).abs() < 1e-9);
        assert!((estimate("gw-gpt-6-astra", 300_000, 0, 0, 0).unwrap() - at_standard).abs() < 1e-9);
        assert_eq!(estimate("nonesuch", 1, 0, 0, 0), None);
    }

    #[test]
    fn catalog_pricing_probes_suffixes_behind_a_gateway_prefix() {
        let all = json!({"kimi-k3.1-pro": {"pricing": {"input": 2.0}},
                         "kimi-k3.1": {"pricing": {"input": 3.0}}});
        let models = all.as_object().unwrap();
        assert_eq!(
            catalog_pricing("gw-prod-kimi-k3.1-pro", models).unwrap()["input"],
            2.0
        );
        assert_eq!(
            catalog_pricing("team/Kimi-K3.1", models).unwrap()["input"],
            3.0
        );
        assert!(catalog_pricing("nonesuch", models).is_none());
    }

    #[test]
    fn cache_reads_and_writes_have_their_own_rates() {
        let p = json!({"input": 1e-5, "cached_input": 1e-6, "output": 5e-5});
        let c = cost(&p, 1000, 900, 50, 50);
        assert!((c - (50.0 * 1e-5 + 900.0 * 1e-6 + 50.0 * 1e-5 + 50.0 * 5e-5)).abs() < 1e-15);
    }
}
