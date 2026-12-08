//! Fetched catalogs: models.dev metadata narrowed to provider-owned ids, plus account inventories,
//! written per provider beside the bundled floor.

use std::collections::HashSet;
use std::path::Path;
use std::time::{Duration, SystemTime};

use serde_json::{Map, Value, json};
use yi_types::model::{Model, ModelCost};

use crate::catalog::{Catalog, SCHEMA};
use crate::request::{DEFAULT_READ_TIMEOUT, ProxyConfig, get_json, post_json};

pub const MODELS_DEV: &str = "https://models.dev/api.json";
pub const CAP_BYTES: usize = 16 * 1024 * 1024;
pub const DEFAULT_REFRESH_HOURS: u64 = 24;
const OPENRELAY_MODELS_URL: &str = "http://127.0.0.1:31337/models";
const OPENRELAY_CHAT_URL: &str = "http://127.0.0.1:31337/v1";
const OPENRELAY_ANTHROPIC_URL: &str = "http://127.0.0.1:31337/anthropic";

fn openrelay_field<'a>(entry: &'a Map<String, Value>, key: &str) -> Option<&'a Value> {
    entry
        .get(key)
        .or_else(|| entry.get("metadata").and_then(|metadata| metadata.get(key)))
}

fn openrelay_cost_component(
    cost: &Map<String, Value>,
    camel: &str,
    snake: &str,
    required: bool,
) -> Result<Value, String> {
    match cost.get(camel).or_else(|| cost.get(snake)) {
        Some(value)
            if value
                .as_number()
                .and_then(serde_json::Number::as_f64)
                .is_some_and(|price| price.is_finite() && price >= 0.0) =>
        {
            Ok(value.clone())
        }
        None if !required => Ok(json!(0)),
        _ => Err("openrelay: invalid cost metadata".to_owned()),
    }
}

fn openrelay_supports_image(entry: &Map<String, Value>, protocol: &str) -> bool {
    let capabilities = openrelay_field(entry, "capabilities").and_then(Value::as_object);
    openrelay_field(entry, "image_input_protocols")
        .or_else(|| capabilities.and_then(|capabilities| capabilities.get("image_input_protocols")))
        .and_then(Value::as_array)
        .is_some_and(|protocols| {
            protocols
                .iter()
                .any(|value| value.as_str() == Some(protocol))
        })
}

fn openrelay_thinking_level_map(
    entry: &Map<String, Value>,
    reasoning: bool,
) -> Result<(bool, Option<Value>), String> {
    let Some(variants) = entry.get("variants") else {
        return Ok((reasoning, None));
    };
    let variants = variants
        .as_object()
        .ok_or("openrelay: invalid reasoning variants")?;
    let mut levels = Map::new();
    let mut has_reasoning_effort = false;
    let mut uses_budget_thinking = false;
    for (name, variant) in variants {
        let variant = variant
            .as_object()
            .ok_or("openrelay: invalid reasoning variant")?;
        uses_budget_thinking |= variant
            .get("thinking")
            .and_then(Value::as_object)
            .and_then(|thinking| thinking.get("type"))
            .and_then(Value::as_str)
            == Some("enabled");
        if let Some(effort) = variant.get("reasoningEffort") {
            let effort = effort
                .as_str()
                .filter(|effort| !effort.trim().is_empty())
                .ok_or("openrelay: invalid reasoning effort")?;
            has_reasoning_effort = true;
            levels.insert(name.clone(), Value::String(effort.to_owned()));
        }
    }
    let reasoning = (has_reasoning_effort || !uses_budget_thinking) && reasoning;
    if reasoning {
        let off = levels
            .get("none")
            .filter(|effort| effort.as_str() == Some("none"))
            .cloned()
            .unwrap_or(Value::Null);
        levels.insert("off".to_owned(), off);
        Ok((reasoning, Some(Value::Object(levels))))
    } else {
        Ok((reasoning, None))
    }
}

fn openrelay_catalog(list: &Value) -> Result<(Value, usize), String> {
    let rows = list
        .get("data")
        .and_then(Value::as_array)
        .ok_or("openrelay: /models has no data list")?;
    if rows.is_empty() {
        return Err("openrelay: /models listed no models".to_owned());
    }
    if rows.len() > 256 {
        return Err("openrelay: /models exceeds the 256-model catalog bound".to_owned());
    }
    let mut by_api = Map::new();
    let mut loaded = 0usize;
    for row in rows {
        let entry = row
            .as_object()
            .ok_or("openrelay: /models contains a non-object model")?;
        let id = entry
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| {
                !id.is_empty()
                    && !id.contains('/')
                    && !id.chars().any(char::is_whitespace)
                    && !id.chars().any(char::is_control)
            })
            .ok_or("openrelay: /models contains an invalid model id")?;
        let protocols = entry
            .get("protocols")
            .and_then(Value::as_array)
            .ok_or("openrelay: /models model has no protocols list")?;
        if protocols.iter().any(|protocol| !protocol.is_string()) {
            return Err("openrelay: /models model has an invalid protocol".to_owned());
        }
        if !protocols
            .iter()
            .filter_map(Value::as_str)
            .any(|protocol| matches!(protocol, "chat" | "responses" | "anthropic"))
        {
            continue;
        }
        let limits = openrelay_field(entry, "limit")
            .or_else(|| openrelay_field(entry, "limits"))
            .and_then(Value::as_object);
        let context_window = limits
            .and_then(|limit| limit.get("context"))
            .or_else(|| openrelay_field(entry, "contextWindow"))
            .or_else(|| openrelay_field(entry, "context_window"))
            .or_else(|| openrelay_field(entry, "context"))
            .and_then(Value::as_u64)
            .filter(|limit| *limit > 0)
            .ok_or("openrelay: /models model has no positive context limit")?;
        let max_tokens = openrelay_field(entry, "max_output_tokens")
            .and_then(Value::as_u64)
            .filter(|limit| *limit > 0)
            .ok_or("openrelay: /models model has no positive output limit")?;
        let cost = openrelay_field(entry, "cost")
            .and_then(Value::as_object)
            .ok_or("openrelay: /models model has no cost metadata")?;
        let cost_value = json!({
            "input": openrelay_cost_component(cost, "input", "input", true)?,
            "output": openrelay_cost_component(cost, "output", "output", true)?,
            "cacheRead": openrelay_cost_component(cost, "cacheRead", "cache_read", false)?,
            "cacheWrite": openrelay_cost_component(cost, "cacheWrite", "cache_write", false)?,
        });
        let cost: ModelCost = serde_json::from_value(cost_value)
            .map_err(|_| "openrelay: invalid cost metadata".to_owned())?;
        let name = ["displayName", "display_name", "name"]
            .into_iter()
            .find_map(|key| {
                openrelay_field(entry, key)
                    .and_then(Value::as_str)
                    .filter(|name| !name.trim().is_empty())
            })
            .unwrap_or(id)
            .to_owned();
        let reasoning = openrelay_field(entry, "reasoning")
            .and_then(Value::as_bool)
            .or_else(|| {
                openrelay_field(entry, "capabilities")
                    .and_then(|capabilities| capabilities.get("reasoning"))
                    .and_then(Value::as_bool)
            })
            .unwrap_or(false);
        let (reasoning, thinking_level_map) = openrelay_thinking_level_map(entry, reasoning)?;
        for protocol in protocols.iter().filter_map(Value::as_str) {
            let (api, base_url) = match protocol {
                "chat" => ("openai-completions", OPENRELAY_CHAT_URL),
                "responses" => ("openai-responses", OPENRELAY_CHAT_URL),
                "anthropic" => ("anthropic-messages", OPENRELAY_ANTHROPIC_URL),
                _ => continue,
            };
            let input = if openrelay_supports_image(entry, protocol) {
                vec!["text".to_owned(), "image".to_owned()]
            } else {
                vec!["text".to_owned()]
            };
            let model = Model {
                id: id.to_owned(),
                name: name.clone(),
                api: api.to_owned(),
                provider: "openrelay".to_owned(),
                base_url: base_url.to_owned(),
                reasoning,
                input,
                cost: cost.clone(),
                context_window,
                max_tokens,
                compat: None,
                thinking_level_map: thinking_level_map.clone(),
                headers: None,
                read_timeout_secs: None,
            };
            let group = by_api
                .entry(api.to_owned())
                .or_insert_with(|| Value::Object(Map::new()));
            let Some(group) = group.as_object_mut() else {
                return Err("openrelay: invalid native API bucket".to_owned());
            };
            if group.contains_key(id) {
                return Err("openrelay: duplicate model protocol mapping".to_owned());
            }
            group.insert(
                id.to_owned(),
                serde_json::to_value(model).map_err(|_| "openrelay: invalid model metadata")?,
            );
            loaded = loaded.saturating_add(1);
        }
    }
    if loaded == 0 {
        return Err("openrelay: /models listed no supported models".to_owned());
    }
    by_api.insert("schema".to_owned(), json!(SCHEMA));
    Ok((Value::Object(by_api), loaded))
}

fn write_openrelay(dir: &Path, list: &Value) -> Result<usize, String> {
    let (catalog, count) = openrelay_catalog(list)?;
    write_atomic(&cache_path(dir, "openrelay"), &catalog)?;
    Ok(count)
}

fn refresh_openrelay(
    dir: &Path,
    key: Option<&str>,
    proxy: Option<&ProxyConfig>,
) -> Result<usize, String> {
    let key = key
        .filter(|key| !key.is_empty())
        .ok_or("openrelay: no credential")?;
    let list = get_json(
        OPENRELAY_MODELS_URL,
        &[("authorization", format!("Bearer {key}"))],
        proxy,
        CAP_BYTES,
    )?;
    write_openrelay(dir, &list)
}

/// The per-provider facts models.dev does not carry: yi's adapter, its endpoint and the effort
/// ladder a new id inherits; the request shape is derived (`compat`), so no flag is copied.
fn adapter(provider: &str) -> Option<(&'static str, &'static str, Value)> {
    Some(match provider {
        "anthropic" => (
            "anthropic-messages",
            "https://api.anthropic.com",
            json!({"off": null, "xhigh": "xhigh", "max": "max"}),
        ),
        "openai" => ("openai-responses", "https://api.openai.com/v1", Value::Null),
        "openrouter" => (
            "openai-completions",
            "https://openrouter.ai/api/v1",
            json!({"off": null}),
        ),
        "fireworks" => (
            "openai-completions",
            "https://api.fireworks.ai/inference/v1",
            json!({"off": null, "minimal": "low", "xhigh": "max", "max": "max"}),
        ),
        _ => return None,
    })
}

/// Invariant: models.dev keys Fireworks as `fireworks-ai`, so a lookup by Yi's id misses it.
fn models_dev_key(provider: &str) -> &str {
    match provider {
        "fireworks" => "fireworks-ai",
        other => other,
    }
}

pub fn list_url(provider: &str) -> Option<String> {
    Some(
        match provider {
            "openrelay" => OPENRELAY_MODELS_URL,
            "openai" => "https://api.openai.com/v1/models",
            "openrouter" => "https://openrouter.ai/api/v1/models",
            "cursor" => crate::cursor::MODELS_URL,
            "fireworks" => "https://api.fireworks.ai/inference/v1/models",
            "kimi" => return crate::kimi::api_base().map(|base| format!("{base}/models")),
            _ => return None,
        }
        .to_owned(),
    )
}

/// `data[].id` from a provider's own list; `None` when the shape is not that, so an unexpected
/// payload widens nothing and narrows nothing.
pub fn reachable_ids(list: &Value) -> Option<HashSet<String>> {
    let rows = list.get("data")?.as_array()?;
    Some(
        rows.iter()
            .filter_map(|row| row.get("id").and_then(Value::as_str))
            .map(str::to_owned)
            .collect(),
    )
}

fn number(value: Option<&Value>) -> serde_json::Number {
    value
        .and_then(Value::as_number)
        .cloned()
        .unwrap_or_else(|| serde_json::Number::from(0))
}

fn u64_at(value: Option<&Value>) -> u64 {
    value.and_then(Value::as_u64).unwrap_or(0)
}

/// One models.dev entry as a yi [`Model`]; `known` is the bundled entry whose compat and effort
/// ladder it keeps.
fn model_from(
    provider: &str,
    id: &str,
    entry: &Map<String, Value>,
    known: Option<&Model>,
) -> Option<Model> {
    let (api, base_url, ladder) = adapter(provider)?;
    let cost = entry.get("cost").and_then(Value::as_object);
    let limit = entry.get("limit").and_then(Value::as_object);
    let cost_json = json!({
        "input": number(cost.and_then(|c| c.get("input"))),
        "output": number(cost.and_then(|c| c.get("output"))),
        "cacheRead": number(cost.and_then(|c| c.get("cache_read"))),
        "cacheWrite": number(cost.and_then(|c| c.get("cache_write"))),
    });
    let input = entry
        .get("modalities")
        .and_then(|m| m.get("input"))
        .and_then(Value::as_array)
        .map(|kinds| {
            kinds
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_else(|| vec!["text".to_owned()]);
    Some(Model {
        id: id.to_owned(),
        name: entry
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or(id)
            .to_owned(),
        api: api.to_owned(),
        provider: provider.to_owned(),
        base_url: base_url.to_owned(),
        reasoning: entry
            .get("reasoning")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        input,
        cost: serde_json::from_value(cost_json).ok()?,
        context_window: u64_at(limit.and_then(|l| l.get("context"))),
        max_tokens: u64_at(limit.and_then(|l| l.get("output"))),
        compat: known.and_then(|k| k.compat.clone()),
        thinking_level_map: match known {
            Some(known) => known.thinking_level_map.clone(),
            None => (!ladder.is_null()).then_some(ladder),
        },
        headers: known.and_then(|k| k.headers.clone()),
        read_timeout_secs: known.and_then(|k| k.read_timeout_secs),
    })
}

/// Every model models.dev lists for `provider`, narrowed to `reachable` when the provider's
/// own list parsed; the result is the on-disk shape the bundled files use, `{api: {id: Model}}`.
pub fn catalog_from(
    models_dev: &Value,
    provider: &str,
    reachable: Option<&HashSet<String>>,
    bundled: &Catalog,
) -> Value {
    let mut by_id: Map<String, Value> = Map::new();
    let entries = models_dev
        .get(models_dev_key(provider))
        .and_then(|p| p.get("models"))
        .and_then(Value::as_object);
    for (id, entry) in entries.into_iter().flatten() {
        if reachable.is_some_and(|ids| !ids.contains(id)) {
            continue;
        }
        let Some(entry) = entry.as_object() else {
            continue;
        };
        if let Some(model) = model_from(provider, id, entry, bundled.get(provider, id))
            && let Ok(value) = serde_json::to_value(&model)
        {
            by_id.insert(id.clone(), value);
        }
    }
    let api = adapter(provider).map_or("", |(api, ..)| api);
    json!({ api: by_id, "schema": SCHEMA })
}

pub fn cache_path(dir: &Path, provider: &str) -> std::path::PathBuf {
    dir.join(format!("{provider}.json"))
}

pub fn age(dir: &Path, provider: &str, now: SystemTime) -> Option<Duration> {
    let modified = std::fs::metadata(cache_path(dir, provider))
        .ok()?
        .modified()
        .ok()?;
    now.duration_since(modified).ok()
}

/// Missing, older than `hours`, or written under another [`SCHEMA`].
pub fn is_stale(dir: &Path, provider: &str, hours: u64, now: SystemTime) -> bool {
    let current = || {
        std::fs::read(cache_path(dir, provider))
            .ok()
            .and_then(|data| serde_json::from_slice::<Value>(&data).ok())
            .is_some_and(|catalog| catalog.get("schema").and_then(Value::as_u64) == Some(SCHEMA))
    };
    age(dir, provider, now).is_none_or(|age| age >= Duration::from_secs(hours.saturating_mul(3600)))
        || !current()
}

pub(crate) fn write_atomic(path: &Path, value: &Value) -> Result<(), String> {
    let parent = path.parent().ok_or("cache path has no parent")?;
    std::fs::create_dir_all(parent).map_err(|error| format!("{}: {error}", parent.display()))?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, value.to_string())
        .map_err(|error| format!("{}: {error}", tmp.display()))?;
    std::fs::rename(&tmp, path).map_err(|error| format!("{}: {error}", path.display()))
}

/// The window Cursor's own tooltip states ("300k context window", "1M ..."): the list has no
/// numeric field for it.
fn tooltip_window(row: &Value) -> Option<u64> {
    let text = row.pointer("/tooltipData/markdownContent")?.as_str()?;
    let head = text.split("context window").next()?;
    let word = head.rsplit("<br />").next()?.trim();
    let (digits, scale) = match word.char_indices().last()? {
        (at, 'k' | 'K') => (word.get(..at)?, 1_000),
        (at, 'm' | 'M') => (word.get(..at)?, 1_000_000),
        _ => return None,
    };
    let value: f64 = digits.trim().parse().ok()?;
    (value > 0.0).then_some((value * scale as f64) as u64)
}

/// The account list as the on-disk catalog. It carries names, not prices.
pub fn cursor_catalog(list: &Value) -> Result<Value, String> {
    let rows = list
        .get("models")
        .and_then(Value::as_array)
        .ok_or("cursor: AvailableModels has no models")?;
    let mut by_id = Map::new();
    for row in rows {
        let Some(id) = row
            .get("name")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
        else {
            continue;
        };
        let mut model = crate::cursor::model_for(id);
        if let Some(name) = row.get("clientDisplayName").and_then(Value::as_str)
            && !name.is_empty()
        {
            model.name = name.to_owned();
        }
        model.reasoning = row
            .get("supportsThinking")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if row.get("supportsImages").and_then(Value::as_bool) == Some(true) {
            model.input = vec!["text".to_owned(), "image".to_owned()];
        }
        if let Some(window) = tooltip_window(row) {
            model.context_window = window;
        }
        by_id.insert(
            id.to_owned(),
            serde_json::to_value(&model).map_err(|error| error.to_string())?,
        );
    }
    if by_id.is_empty() {
        return Err("cursor: AvailableModels listed nothing".to_owned());
    }
    Ok(json!({ "cursor-agent": by_id, "schema": SCHEMA }))
}

/// A provider whose inventory needs its credential; without one there is nothing to fetch,
/// which is a skip, not a failed refresh.
pub fn needs_credential(provider: &str) -> bool {
    matches!(provider, "cursor" | "kimi" | "antigravity" | "openrelay")
}

fn refresh_cursor(
    dir: &Path,
    key: Option<&str>,
    proxy: Option<&ProxyConfig>,
) -> Result<usize, String> {
    let key = key.ok_or("cursor: no credential")?;
    let list = post_json(
        crate::cursor::MODELS_URL,
        &[
            ("authorization", format!("Bearer {key}")),
            ("connect-protocol-version", "1".to_owned()),
        ],
        "{}",
        proxy,
        CAP_BYTES,
        DEFAULT_READ_TIMEOUT,
    )
    .map_err(|error| error.to_string())?;
    let catalog = cursor_catalog(&list)?;
    let count = catalog["cursor-agent"]
        .as_object()
        .map(Map::len)
        .unwrap_or(0);
    write_atomic(&cache_path(dir, "cursor"), &catalog)?;
    Ok(count)
}

fn refresh_antigravity(
    dir: &Path,
    key: Option<&str>,
    proxy: Option<&ProxyConfig>,
) -> Result<usize, String> {
    let key = key.ok_or("antigravity: no credential")?;
    let list = post_json(
        crate::cloudcode::MODELS_URL,
        &[
            ("authorization", format!("Bearer {key}")),
            ("user-agent", yi_oauth::antigravity::user_agent()),
        ],
        "{}",
        proxy,
        CAP_BYTES,
        DEFAULT_READ_TIMEOUT,
    )
    .map_err(|error| error.to_string())?;
    let catalog = crate::cloudcode::catalog_from(&list)?;
    let count = catalog["cloudcode"].as_object().map(Map::len).unwrap_or(0);
    write_atomic(&cache_path(dir, "antigravity"), &catalog)?;
    Ok(count)
}

/// Fetch, narrow, write. Returns the model count written. Never touches the running process's
/// catalog: the next session reads the file.
pub fn refresh(
    dir: &Path,
    provider: &str,
    key: Option<&str>,
    proxy: Option<&ProxyConfig>,
) -> Result<usize, String> {
    match provider {
        "cursor" => return refresh_cursor(dir, key, proxy),
        "kimi" => return crate::kimi::refresh(dir, key, proxy),
        "antigravity" => return refresh_antigravity(dir, key, proxy),
        "openrelay" => return refresh_openrelay(dir, key, proxy),
        _ => {}
    }
    let url = list_url(provider).ok_or_else(|| format!("no adapter for provider {provider}"))?;
    let models_dev = get_json(MODELS_DEV, &[], proxy, CAP_BYTES)?;
    let headers: Vec<(&str, String)> = match (provider, key) {
        ("anthropic", Some(key)) => vec![
            ("x-api-key", key.to_owned()),
            (
                "anthropic-version",
                crate::anthropic::ANTHROPIC_VERSION.to_owned(),
            ),
        ],
        (_, Some(key)) => vec![("authorization", format!("Bearer {key}"))],
        (_, None) => Vec::new(),
    };
    let reachable = get_json(&url, &headers, proxy, CAP_BYTES)
        .ok()
        .and_then(|list| reachable_ids(&list));
    let catalog = catalog_from(
        &models_dev,
        provider,
        reachable.as_ref(),
        &Catalog::bundled().with_cache(dir),
    );
    let count: usize = catalog
        .as_object()
        .map(|by_api| {
            by_api
                .values()
                .filter_map(Value::as_object)
                .map(Map::len)
                .sum()
        })
        .unwrap_or(0);
    if count == 0 {
        return Err(format!(
            "{provider}: models.dev listed nothing reachable; cache left as is"
        ));
    }
    write_atomic(&cache_path(dir, provider), &catalog)?;
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bundled_model(provider: &str, id: &str) -> Result<Model, Box<dyn std::error::Error>> {
        Catalog::bundled()
            .get(provider, id)
            .cloned()
            .ok_or_else(|| format!("the bundle no longer carries {provider}/{id}").into())
    }

    #[test]
    fn a_known_model_without_a_ladder_gains_none_on_refresh()
    -> Result<(), Box<dyn std::error::Error>> {
        let known = bundled_model("anthropic", "claude-haiku-4-5")?;
        let entry = Map::new();
        let model = |known| model_from("anthropic", "claude-haiku-4-5", &entry, known);
        let kept = model(Some(&known)).ok_or("anthropic no longer has an adapter")?;
        let new = model(None).ok_or("anthropic no longer has an adapter")?;
        assert_eq!(kept.thinking_level_map, None);
        assert!(new.thinking_level_map.is_some());
        Ok(())
    }

    #[test]
    fn a_refreshed_model_carries_the_deadline_the_cache_held()
    -> Result<(), Box<dyn std::error::Error>> {
        let known = bundled_model("openai", "gpt-5.6-luna")?;
        let entry = Map::new();
        let refreshed = model_from("openai", "gpt-5.6-luna", &entry, Some(&known))
            .ok_or("openai no longer has an adapter")?;
        let mut hand = known;
        hand.read_timeout_secs = Some(600);
        let kept = model_from("openai", "gpt-5.6-luna", &entry, Some(&hand))
            .ok_or("openai no longer has an adapter")?;
        assert_eq!(refreshed.read_timeout_secs, None);
        assert_eq!(kept.read_timeout_secs, Some(600));
        assert_eq!(kept.api, "openai-responses");
        Ok(())
    }
    #[test]
    fn an_antigravity_cache_under_schema_two_is_stale_inside_its_window()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = std::env::temp_dir().join(format!("yi-refresh-schema-{}", std::process::id()));
        std::fs::create_dir_all(&dir)?;
        let path = cache_path(&dir, "antigravity");
        std::fs::write(&path, json!({"cloudcode": {}, "schema": 2}).to_string())?;
        let written = std::fs::metadata(&path)?.modified()?;
        let hour_later = written + Duration::from_secs(3600);
        let stale_v2 = is_stale(&dir, "antigravity", 24, hour_later);
        std::fs::write(
            &path,
            json!({"cloudcode": {}, "schema": SCHEMA}).to_string(),
        )?;
        let stale_current = is_stale(&dir, "antigravity", 24, hour_later);
        std::fs::remove_dir_all(&dir)?;
        assert!(stale_v2);
        assert!(!stale_current);
        Ok(())
    }
}
#[cfg(test)]
mod openrelay_tests;
