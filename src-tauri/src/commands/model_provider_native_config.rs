//! Phase 5 — native-config projection for the agents that cannot take the
//! shared Model Provider source through a session workspace or launch env:
//! **OpenClaw**, **Command Code**, and **MiniMax Code**.
//!
//! These three CLIs resolve their model providers from config files that are
//! read by a long-lived runtime or resolved through paths codeg cannot
//! redirect per process (a gateway daemon, a `HOME`-anchored config dir the
//! CLI shares with auth and skills), so the established projection mechanisms
//! do not apply:
//!
//! * **OpenClaw** — the `openclaw acp` bridge connects to a running gateway;
//!   the model roster comes from the gateway's `~/.openclaw/openclaw.json`
//!   (`models.providers` + `agents.defaults.model.primary`; a provider's
//!   `models` is an array of `{ id, ... }` entries). The bridge
//!   exposes no model selection over ACP, so the config file is the only
//!   integration surface. (Precedent: codeg's MCP settings already write the
//!   same file — see `commands::mcp::upsert_openclaw_server`.)
//! * **Command Code** — models from other providers are declared in
//!   `~/.commandcode/providers.json`; the `apiKey` field must be a *reference*
//!   (`"$ENV_VAR"`), raw secrets are rejected. The key itself travels in the
//!   launch env (`CODEG_CMD_PROVIDER_KEY`), and the session model is picked
//!   over ACP as `<provider>/<model>` — see `commands::acp`'s composite
//!   replay injection.
//! * **MiniMax Code** — BYOK providers live under `custom_provider` in the
//!   active data dir's `config.yaml` (`mcode provider add` writes exactly
//!   this tree; raw `options.apiKey` is how the CLI itself stores keys, and
//!   the file is 0600). The runtime model key is
//!   `custom_provider:<key>/<model>`.
//!
//! Unlike every other adapter, this one **touches the user's real config
//! files**. The contract that keeps that safe:
//!
//! 1. **Namespace ownership** — only entries under the `codeg-` key prefix
//!    (the map keys codeg manages) are created, updated, or removed. Any
//!    other entry — including the user's own providers — is preserved
//!    verbatim.
//! 2. **Merge, never replace** — the provider entry is upserted and stale
//!    `codeg-*` siblings removed; the models collection inside it gains the
//!    selected model without dropping previously projected ones, so
//!    concurrent conversations on different models of the same provider keep
//!    working (Command Code stores a map; OpenClaw's schema types `models`
//!    as an array of `{ id, ... }` entries).
//! 3. **Deterministic and idempotent** — re-running for the same selection
//!    rewrites the same bytes (modulo sibling removals), so resume and retry
//!    are no-ops.
//!
//! Wire formats were verified against the shipped CLIs: OpenClaw 2026.11.4
//! (`config schema`), `command-code@1.94.0` (`dist/cli.mjs`), and the
//! MiniMax Code source (`packages/config`, `packages/tui/src/acp`).

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

use crate::acp::error::AcpError;
use crate::commands::acp::ResolvedConversationModelSelection;
use crate::models::agent::AgentType;
use crate::models::model_provider_file::{ModelEntryFile, ModelProviderApiType};

/// Prefix for the map keys codeg manages inside the native provider tables.
/// Everything under this prefix is codeg's namespace in the target file.
pub const CODEG_MANAGED_PREFIX: &str = "codeg-";

/// Launch-env key carrying the provider API key for Command Code's
/// `providers.json` entry, which stores a `"$CODEG_CMD_PROVIDER_KEY"`
/// reference instead of the raw secret (raw secrets are rejected by the CLI).
///
/// The adapter injects a second key alongside it,
/// `acp::command_code::COMMAND_CODE_API_KEY_ENV`: the CLI's sign-in gate
/// accepts only that env value or the `~/.commandcode/auth.json` login, and
/// a BYO provider has neither, so the provider key doubles as the sign-in.
pub const COMMAND_CODE_KEY_ENV: &str = "CODEG_CMD_PROVIDER_KEY";

/// MiniMax Code's runtime provider-id prefix for user (BYOK) providers.
pub const MINIMAX_CUSTOM_PROVIDER_PREFIX: &str = "custom_provider:";

// ---------------------------------------------------------------------------
// Managed keys
// ---------------------------------------------------------------------------

/// Deterministic, collision-free managed key for a catalog provider id inside
/// a native provider table.
///
/// The catalog allows uppercase and up to 128 chars; Command Code's provider
/// ids must match `^[a-z0-9][a-z0-9_.-]{0,63}$`. The key lowercases the id,
/// folds every other character to `-`, truncates, and appends a short digest
/// of the original id so distinct catalog providers never collide on the same
/// managed key.
pub fn managed_key(provider_id: &str) -> String {
    let trimmed = provider_id.trim();
    let mut slug = String::with_capacity(trimmed.len());
    for ch in trimmed.chars() {
        if ch.is_ascii_lowercase() || ch.is_ascii_digit() || matches!(ch, '.' | '_' | '-') {
            slug.push(ch);
        } else if ch.is_ascii_uppercase() {
            slug.push(ch.to_ascii_lowercase());
        } else {
            slug.push('-');
        }
    }
    // Trim to leave room for the prefix and the digest suffix.
    let mut slug = slug.trim_matches('-').to_string();
    if slug.is_empty() {
        slug.push_str("provider");
    }
    slug.truncate(48);
    let digest = short_digest(trimmed);
    format!("{CODEG_MANAGED_PREFIX}{slug}-{digest}")
}

fn short_digest(input: &str) -> String {
    // Cheap deterministic 6-hex digest; not security-sensitive — the digest
    // only disambiguates keys in the user's own config file.
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in input.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{hash:06x}")
}

/// The OpenClaw default-model value for a selection.
fn openclaw_primary(provider_id: &str, model_id: &str) -> String {
    format!("{}/{}", managed_key(provider_id), model_id)
}

/// The Command Code ACP `model` option value for a selection.
pub fn command_code_model_value(provider_id: &str, model_id: &str) -> String {
    format!("{}/{}", managed_key(provider_id), model_id)
}

/// The MiniMax Code ACP `model` option value for a selection.
pub fn mini_max_model_value(provider_id: &str, model_id: &str) -> String {
    format!(
        "{}{}/{}",
        MINIMAX_CUSTOM_PROVIDER_PREFIX,
        managed_key(provider_id),
        model_id
    )
}

/// The composite ACP `model` value an agent expects for a catalog selection,
/// or `None` for agents whose model selection is not replayed over ACP
/// (OpenClaw reads the default from its gateway config; the env/workspace
/// agents project the model at launch).
pub fn composite_model_value(
    agent_type: &AgentType,
    provider_id: &str,
    model_id: &str,
) -> Option<String> {
    match agent_type {
        AgentType::CommandCode => Some(command_code_model_value(provider_id, model_id)),
        AgentType::MiniMaxCode => Some(mini_max_model_value(provider_id, model_id)),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Dispatch
// ---------------------------------------------------------------------------

/// Apply the native-config adapter for one resolved selection. Runs at spawn
/// (before the agent process starts) for both the conversation and the
/// pre-bind launch paths.
pub(crate) fn apply_native_config_adapter(
    agent_type: AgentType,
    selection: &ResolvedConversationModelSelection,
    runtime_env: &mut std::collections::BTreeMap<String, String>,
) -> Result<(), AcpError> {
    let home = dirs::home_dir().ok_or_else(|| {
        AcpError::protocol("cannot resolve the home directory for the native provider config")
    })?;
    match agent_type {
        AgentType::OpenClaw => patch_openclaw(selection, &home)?,
        AgentType::CommandCode => {
            patch_command_code(selection, &home)?;
            if let Some(key) = non_empty(selection.provider.api_key.as_deref()) {
                runtime_env.insert(COMMAND_CODE_KEY_ENV.to_string(), key.to_string());
                // The CLI's sign-in gate reads only this env value or the
                // stored `~/.commandcode/auth.json` login; a BYO provider has
                // neither, so the provider key doubles as the sign-in.
                // Inference still routes through the `providers.json` entry.
                runtime_env.insert(
                    crate::acp::command_code::COMMAND_CODE_API_KEY_ENV.to_string(),
                    key.to_string(),
                );
            }
        }
        AgentType::MiniMaxCode => patch_mini_max(selection, &home)?,
        other => {
            return Err(AcpError::protocol(format!(
                "{other:?} has no native-config Model Provider adapter"
            )))
        }
    }
    Ok(())
}

fn non_empty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|s| !s.is_empty())
}

// ---------------------------------------------------------------------------
// OpenClaw  (~/.openclaw/openclaw.json)
// ---------------------------------------------------------------------------

/// Upsert the selection into the gateway config.
///
/// Touches exactly two surfaces: `models.providers.<codeg-key>` (created,
/// updated; stale `codeg-*` siblings removed) and
/// `agents.defaults.model.primary` (the gateway's default model for new
/// sessions). The running gateway reads the file at startup, so a change
/// applies to sessions started after the gateway (re)reads its config — the
/// same contract `openclaw config set` documents as "Restart the gateway to
/// apply".
pub(crate) fn patch_openclaw(
    selection: &ResolvedConversationModelSelection,
    home: &Path,
) -> Result<(), AcpError> {
    let path = home.join(".openclaw").join("openclaw.json");
    let mut root = read_json(&path)?;

    let key = managed_key(&selection.provider_id);

    // models.providers — upsert ours, drop stale codeg siblings.
    let obj = root.as_object_mut().ok_or_else(|| invalid(&path, "root"))?;
    if !obj.get("models").map(Value::is_object).unwrap_or(false) {
        obj.insert("models".to_string(), Value::Object(Map::new()));
    }
    let models = obj
        .get_mut("models")
        .and_then(Value::as_object_mut)
        .ok_or_else(|| invalid(&path, "models"))?;
    if !models
        .get("providers")
        .map(Value::is_object)
        .unwrap_or(false)
    {
        models.insert("providers".to_string(), Value::Object(Map::new()));
    }
    let providers = models
        .get_mut("providers")
        .and_then(Value::as_object_mut)
        .ok_or_else(|| invalid(&path, "models.providers"))?;
    retain_managed_other_keys(providers, &key);
    let entry = match providers.get(&key).cloned() {
        Some(Value::Object(old)) => {
            Value::Object(merge_openclaw_entry(openclaw_provider_entry(selection), old))
        }
        _ => Value::Object(openclaw_provider_entry(selection)),
    };
    providers.insert(key.clone(), entry);

    // agents.defaults.model.primary — the gateway's default model.
    if !obj.get("agents").map(Value::is_object).unwrap_or(false) {
        obj.insert("agents".to_string(), Value::Object(Map::new()));
    }
    let agents = obj
        .get_mut("agents")
        .and_then(Value::as_object_mut)
        .ok_or_else(|| invalid(&path, "agents"))?;
    if !agents.get("defaults").map(Value::is_object).unwrap_or(false) {
        agents.insert("defaults".to_string(), Value::Object(Map::new()));
    }
    let defaults = agents
        .get_mut("defaults")
        .and_then(Value::as_object_mut)
        .ok_or_else(|| invalid(&path, "agents.defaults"))?;
    if !defaults.get("model").map(Value::is_object).unwrap_or(false) {
        defaults.insert("model".to_string(), Value::Object(Map::new()));
    }
    let model = defaults
        .get_mut("model")
        .and_then(Value::as_object_mut)
        .ok_or_else(|| invalid(&path, "agents.defaults.model"))?;
    model.insert(
        "primary".to_string(),
        Value::String(openclaw_primary(&selection.provider_id, &selection.model_id)),
    );

    write_json(&path, &root)
}

fn openclaw_provider_entry(
    selection: &ResolvedConversationModelSelection,
) -> Map<String, Value> {
    let api = selection
        .provider
        .api
        .unwrap_or(ModelProviderApiType::OpenAiCompletions);
    let mut entry = Map::new();
    if let Some(name) = non_empty(selection.provider.name.as_deref()) {
        entry.insert("name".to_string(), Value::String(name.to_string()));
    }
    entry.insert("api".to_string(), Value::String(api.as_str().to_string()));
    if let Some(url) = non_empty(selection.provider.base_url.as_deref()) {
        entry.insert("baseUrl".to_string(), Value::String(url.to_string()));
    }
    if let Some(key) = non_empty(selection.provider.api_key.as_deref()) {
        entry.insert("apiKey".to_string(), Value::String(key.to_string()));
    }
    let mut model = openclaw_model_entry(&selection.model);
    model.insert(
        "id".to_string(),
        Value::String(selection.model_id.clone()),
    );
    // The provider schema types `models` as an array of `{ id, ... }` entries;
    // an object is rejected by the gateway at runtime ("expected array,
    // received object").
    entry.insert(
        "models".to_string(),
        Value::Array(vec![Value::Object(model)]),
    );
    entry
}

fn openclaw_model_entry(model: &ModelEntryFile) -> Map<String, Value> {
    let mut entry = Map::new();
    // `name` is a required string in OpenClaw's model schema; fall back to
    // the id so a nameless model entry still passes config validation.
    entry.insert(
        "name".to_string(),
        Value::String(
            non_empty(model.name.as_deref())
                .unwrap_or(&model.id)
                .to_string(),
        ),
    );
    entry.insert("reasoning".to_string(), Value::Bool(model.reasoning));
    if !model.input.is_empty() {
        entry.insert(
            "input".to_string(),
            Value::Array(
                model
                    .input
                    .iter()
                    .map(|kind| Value::String(kind.as_str().to_string()))
                    .collect(),
            ),
        );
    }
    if let Some(window) = positive_int(model.context_window) {
        entry.insert("contextWindow".to_string(), Value::Number(window.into()));
    }
    if let Some(max) = positive_int(model.max_tokens) {
        entry.insert("maxTokens".to_string(), Value::Number(max.into()));
    }
    entry
}

// ---------------------------------------------------------------------------
// Command Code  (~/.commandcode/providers.json)
// ---------------------------------------------------------------------------

/// Upsert the selection into `providers.json`.
///
/// The `apiKey` field stores a `"$CODEG_CMD_PROVIDER_KEY"` reference — raw
/// secrets are rejected by the CLI — and the actual key is injected into the
/// agent process env at spawn (see [`apply_native_config_adapter`]).
pub(crate) fn patch_command_code(
    selection: &ResolvedConversationModelSelection,
    home: &Path,
) -> Result<(), AcpError> {
    let path = home.join(".commandcode").join("providers.json");
    let mut root = read_json(&path)?;

    let key = managed_key(&selection.provider_id);
    let obj = root.as_object_mut().ok_or_else(|| invalid(&path, "root"))?;
    // The CLI reads either `providers` or `provider` as the map root; only
    // `providers` is written by `command-code provider add` and only that one
    // is created here — a user relying on the legacy `provider` spelling keeps
    // their entries untouched.
    if !obj.get("providers").map(Value::is_object).unwrap_or(false) {
        obj.insert("providers".to_string(), Value::Object(Map::new()));
    }
    let providers = obj
        .get_mut("providers")
        .and_then(Value::as_object_mut)
        .ok_or_else(|| invalid(&path, "providers"))?;
    retain_managed_other_keys(providers, &key);
    let entry = match providers.get(&key).cloned() {
        Some(Value::Object(old)) => {
            Value::Object(merge_codeg_entry(command_code_provider_entry(selection), old))
        }
        _ => Value::Object(command_code_provider_entry(selection)),
    };
    providers.insert(key.clone(), entry);

    write_json(&path, &root)
}

fn command_code_provider_entry(
    selection: &ResolvedConversationModelSelection,
) -> Map<String, Value> {
    let api = selection
        .provider
        .api
        .unwrap_or(ModelProviderApiType::OpenAiCompletions);
    let mut entry = Map::new();
    if let Some(name) = non_empty(selection.provider.name.as_deref()) {
        entry.insert("name".to_string(), Value::String(name.to_string()));
    }
    entry.insert("api".to_string(), Value::String(api.as_str().to_string()));
    if let Some(url) = non_empty(selection.provider.base_url.as_deref()) {
        entry.insert("baseURL".to_string(), Value::String(url.to_string()));
    }
    entry.insert(
        "apiKey".to_string(),
        Value::String(format!("${COMMAND_CODE_KEY_ENV}")),
    );
    if let Some(headers) = non_empty_headers(selection.provider.headers.as_ref()) {
        let mut header_map = Map::new();
        for (k, v) in headers {
            header_map.insert(k.clone(), Value::String(v.clone()));
        }
        entry.insert("headers".to_string(), Value::Object(header_map));
    }
    let mut models = Map::new();
    models.insert(
        selection.model_id.clone(),
        Value::Object(command_code_model_entry(&selection.model)),
    );
    entry.insert("models".to_string(), Value::Object(models));
    entry
}

fn command_code_model_entry(model: &ModelEntryFile) -> Map<String, Value> {
    let mut entry = Map::new();
    if let Some(name) = non_empty(model.name.as_deref()) {
        entry.insert("name".to_string(), Value::String(name.to_string()));
    }
    if let Some(window) = positive_int(model.context_window) {
        entry.insert("contextWindow".to_string(), Value::Number(window.into()));
    }
    if let Some(max) = positive_int(model.max_tokens) {
        entry.insert("maxOutput".to_string(), Value::Number(max.into()));
    }
    if model.reasoning {
        entry.insert("reasoning".to_string(), Value::Bool(true));
    }
    entry
}

// ---------------------------------------------------------------------------
// MiniMax Code  (<dataDir>/config.yaml → custom_provider)
// ---------------------------------------------------------------------------

/// Upsert the selection into the `custom_provider` tree of mcode's active
/// data dir (`MINIMAX_DATA_DIR` / `MAVIS_DATA_DIR` override, else the existing
/// config.yaml under `~/.minimax` or `~/.minimax-code`, else `~/.minimax` —
/// the npm CLI's documented default).
///
/// The raw key goes into `options.apiKey` exactly as `mcode provider add`
/// stores it; the file is written 0600, matching the CLI's own writer.
/// serde_yaml round-trips the document, so hand-written comments in an
/// existing config.yaml are not preserved.
pub(crate) fn patch_mini_max(
    selection: &ResolvedConversationModelSelection,
    home: &Path,
) -> Result<(), AcpError> {
    let path = mini_max_config_path(home);
    let mut root = read_yaml(&path)?;

    let key = managed_key(&selection.provider_id);
    let map = root.as_mapping_mut().ok_or_else(|| invalid(&path, "root"))?;
    use serde_yaml::Value as YamlValue;
    let custom = map
        .entry(YamlValue::String("custom_provider".to_string()))
        .or_insert_with(|| YamlValue::Mapping(serde_yaml::Mapping::new()));
    let custom = custom
        .as_mapping_mut()
        .ok_or_else(|| invalid(&path, "custom_provider"))?;
    retain_managed_other_yaml_keys(custom, &key);
    let new_entry = mini_max_provider_entry(selection);
    let merged = match custom.get(YamlValue::String(key.clone())) {
        Some(YamlValue::Mapping(old)) => merge_codeg_yaml_entry(new_entry, old.clone()),
        _ => new_entry,
    };
    custom.insert(
        YamlValue::String(key.clone()),
        YamlValue::Mapping(merged),
    );

    write_yaml(&path, &root)
}

/// Resolve mcode's active data dir the way its own loader does, preferring a
/// directory that already holds a config.yaml.
pub fn mini_max_config_path(home: &Path) -> PathBuf {
    for var in ["MINIMAX_DATA_DIR", "MAVIS_DATA_DIR"] {
        if let Ok(value) = std::env::var(var) {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                return PathBuf::from(trimmed).join("config.yaml");
            }
        }
    }
    let mut candidates = [
        home.join(".minimax").join("config.yaml"),
        home.join(".minimax-code").join("config.yaml"),
    ];
    candidates.sort_by_key(|p| {
        if p.exists() {
            // Existing file wins: a config the CLI already wrote is the
            // authoritative location. Existing paths sort first.
            0
        } else {
            1
        }
    });
    candidates
        .into_iter()
        .find(|p| p.exists())
        .unwrap_or_else(|| home.join(".minimax").join("config.yaml"))
}

fn mini_max_provider_entry(
    selection: &ResolvedConversationModelSelection,
) -> serde_yaml::Mapping {
    use serde_yaml::Value as YamlValue;
    let api = selection
        .provider
        .api
        .unwrap_or(ModelProviderApiType::OpenAiCompletions);
    let mut entry = serde_yaml::Mapping::new();
    if let Some(name) = non_empty(selection.provider.name.as_deref()) {
        entry.insert(
            YamlValue::String("name".to_string()),
            YamlValue::String(name.to_string()),
        );
    }
    entry.insert(
        YamlValue::String("kind".to_string()),
        YamlValue::String("custom".to_string()),
    );
    entry.insert(
        YamlValue::String("enabled".to_string()),
        YamlValue::Bool(true),
    );
    entry.insert(
        YamlValue::String("api".to_string()),
        YamlValue::String(api.as_str().to_string()),
    );
    let mut options = serde_yaml::Mapping::new();
    if let Some(key) = non_empty(selection.provider.api_key.as_deref()) {
        options.insert(
            YamlValue::String("apiKey".to_string()),
            YamlValue::String(key.to_string()),
        );
    }
    if let Some(url) = non_empty(selection.provider.base_url.as_deref()) {
        options.insert(
            YamlValue::String("baseURL".to_string()),
            YamlValue::String(url.to_string()),
        );
    }
    options.insert(
        YamlValue::String("authMode".to_string()),
        YamlValue::String("api-key".to_string()),
    );
    if let Some(headers) = non_empty_headers(selection.provider.headers.as_ref()) {
        let mut header_map = serde_yaml::Mapping::new();
        for (k, v) in headers {
            header_map.insert(
                YamlValue::String(k.clone()),
                YamlValue::String(v.clone()),
            );
        }
        options.insert(
            YamlValue::String("headers".to_string()),
            YamlValue::Mapping(header_map),
        );
    }
    entry.insert(
        YamlValue::String("options".to_string()),
        YamlValue::Mapping(options),
    );
    let mut model = serde_yaml::Mapping::new();
    if let Some(window) = positive_int(selection.model.context_window) {
        let mut limit = serde_yaml::Mapping::new();
        limit.insert(
            YamlValue::String("context".to_string()),
            YamlValue::Number(window.into()),
        );
        if let Some(max) = positive_int(selection.model.max_tokens) {
            limit.insert(
                YamlValue::String("output".to_string()),
                YamlValue::Number(max.into()),
            );
        }
        model.insert(
            YamlValue::String("limit".to_string()),
            YamlValue::Mapping(limit),
        );
    }
    let mut models = serde_yaml::Mapping::new();
    models.insert(
        YamlValue::String(selection.model_id.clone()),
        YamlValue::Mapping(model),
    );
    entry.insert(
        YamlValue::String("models".to_string()),
        YamlValue::Mapping(models),
    );
    entry
}

// ---------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------

/// Merge a freshly built `codeg-*` entry over a previously written one:
/// the fresh entry wins on every connection field, but the `models` map
/// gains the selected model without dropping the ones earlier conversations
/// projected (only the selected model itself is refreshed).
///
/// Command Code's `models` is a plain id → entry map, so the union is keyed
/// by map key.
fn merge_codeg_entry(fresh: Map<String, Value>, old: Map<String, Value>) -> Map<String, Value> {
    let mut merged = fresh;
    let models = merged.get("models").and_then(Value::as_object).cloned();
    if let (Some(new_models), Some(old_models)) = (
        models,
        old.get("models").and_then(Value::as_object).cloned(),
    ) {
        let mut combined = old_models;
        for (id, entry) in new_models {
            combined.insert(id, entry);
        }
        merged.insert("models".to_string(), Value::Object(combined));
    }
    merged
}

/// Merge a freshly built OpenClaw `codeg-*` entry over a previously written
/// one. OpenClaw's provider schema types `models` as an **array** of
/// `{ id, ... }` objects, so the union is keyed by each entry's `id`: the
/// freshly selected model wins on a same-id collision and earlier
/// projections are kept. An entry left behind by the previous object-shaped
/// writer (`{ "<id>": {...} }`) is healed into the array form first, so a
/// config broken by the old bug repairs itself on the next patch.
fn merge_openclaw_entry(fresh: Map<String, Value>, old: Map<String, Value>) -> Map<String, Value> {
    let mut merged = fresh;
    let old_models: Vec<Value> = match old.get("models") {
        Some(Value::Array(entries)) => entries.clone(),
        // Legacy object shape: turn each key into that entry's `id`.
        Some(Value::Object(map)) => map
            .iter()
            .map(|(id, model)| {
                let mut model = model.clone();
                if let Some(obj) = model.as_object_mut() {
                    obj.entry("id".to_string())
                        .or_insert_with(|| Value::String(id.clone()));
                }
                model
            })
            .collect(),
        _ => Vec::new(),
    };
    if old_models.is_empty() {
        return merged;
    }
    let fresh_models = merged
        .get("models")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut combined = fresh_models;
    for model in old_models {
        let id = model.get("id").and_then(Value::as_str);
        if let Some(id) = id {
            if combined
                .iter()
                .any(|m| m.get("id").and_then(Value::as_str) == Some(id))
            {
                continue;
            }
        }
        combined.push(model);
    }
    merged.insert("models".to_string(), Value::Array(combined));
    merged
}

fn merge_codeg_yaml_entry(
    fresh: serde_yaml::Mapping,
    old: serde_yaml::Mapping,
) -> serde_yaml::Mapping {
    use serde_yaml::Value as YamlValue;
    let mut merged = fresh;
    let new_models = merged
        .get(YamlValue::String("models".to_string()))
        .and_then(YamlValue::as_mapping)
        .cloned();
    let old_models = old
        .get(YamlValue::String("models".to_string()))
        .and_then(YamlValue::as_mapping)
        .cloned();
    if let (Some(new_models), Some(old_models)) = (new_models, old_models) {
        let mut combined = old_models;
        for (id, entry) in new_models {
            combined.insert(id, entry);
        }
        merged.insert(
            YamlValue::String("models".to_string()),
            YamlValue::Mapping(combined),
        );
    }
    merged
}

/// Remove every managed (`codeg-*`) key except `keep`, so a renamed provider
/// leaves no ghost entry behind.
fn retain_managed_other_keys(map: &mut Map<String, Value>, keep: &str) {
    let stale: Vec<String> = map
        .keys()
        .filter(|k| k.starts_with(CODEG_MANAGED_PREFIX) && k.as_str() != keep)
        .cloned()
        .collect();
    for k in stale {
        map.remove(&k);
    }
}

fn retain_managed_other_yaml_keys(map: &mut serde_yaml::Mapping, keep: &str) {
    use serde_yaml::Value as YamlValue;
    let stale: Vec<YamlValue> = map
        .iter()
        .filter_map(|(k, _)| k.as_str())
        .filter(|k| k.starts_with(CODEG_MANAGED_PREFIX) && *k != keep)
        .map(|k| YamlValue::String(k.to_string()))
        .collect();
    for k in stale {
        map.remove(&k);
    }
}

fn non_empty_headers(value: Option<&BTreeMap<String, String>>) -> Option<&BTreeMap<String, String>> {
    value.filter(|m| !m.is_empty())
}

fn positive_int(value: Option<i64>) -> Option<i64> {
    value.filter(|v| *v > 0)
}

fn read_json(path: &Path) -> Result<Value, AcpError> {
    match fs::read_to_string(path) {
        Ok(body) => serde_json::from_str(&body)
            .map_err(|e| AcpError::protocol(format!("parse {} failed: {e}", path.display()))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Value::Object(Map::new())),
        Err(e) => Err(AcpError::protocol(format!(
            "read {} failed: {e}",
            path.display()
        ))),
    }
}

fn write_json(path: &Path, root: &Value) -> Result<(), AcpError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| AcpError::protocol(format!("create {} failed: {e}", parent.display())))?;
    }
    let body = serde_json::to_string_pretty(root)
        .map_err(|e| AcpError::protocol(format!("serialize {} failed: {e}", path.display())))?;
    fs::write(path, format!("{body}\n"))
        .map_err(|e| AcpError::protocol(format!("write {} failed: {e}", path.display())))?;
    secret_mode(path)
}

fn read_yaml(path: &Path) -> Result<serde_yaml::Value, AcpError> {
    match fs::read_to_string(path) {
        Ok(body) => serde_yaml::from_str(&body)
            .map_err(|e| AcpError::protocol(format!("parse {} failed: {e}", path.display()))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(serde_yaml::Value::Mapping(
            serde_yaml::Mapping::new(),
        )),
        Err(e) => Err(AcpError::protocol(format!(
            "read {} failed: {e}",
            path.display()
        ))),
    }
}

fn write_yaml(path: &Path, root: &serde_yaml::Value) -> Result<(), AcpError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| AcpError::protocol(format!("create {} failed: {e}", parent.display())))?;
    }
    let body = serde_yaml::to_string(root)
        .map_err(|e| AcpError::protocol(format!("serialize {} failed: {e}", path.display())))?;
    fs::write(path, body)
        .map_err(|e| AcpError::protocol(format!("write {} failed: {e}", path.display())))?;
    secret_mode(path)
}

/// Enforce 0600 on a file that carries a raw credential. Best-effort: the
/// write itself already succeeded, and Windows builds have no unix mode bits.
fn secret_mode(path: &Path) -> Result<(), AcpError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).map_err(|e| {
            AcpError::protocol(format!("chmod {} failed: {e}", path.display()))
        })?;
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

fn invalid(path: &Path, what: &str) -> AcpError {
    AcpError::protocol(format!(
        "{} has an invalid {what} node; refusing to rewrite it",
        path.display()
    ))
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::model_provider_file::{ModelEntryFile, ModelInputKind, ProviderFile};

    fn selection(api: ModelProviderApiType) -> ResolvedConversationModelSelection {
        ResolvedConversationModelSelection {
            provider_id: "Prov.Example".to_string(),
            model_id: "model-1".to_string(),
            provider: ProviderFile {
                enabled: true,
                api: Some(api),
                base_url: Some("https://api.example.com/v1".to_string()),
                proxy: None,
                api_key: Some("sk-test-123".to_string()),
                auth_header: false,
                name: Some("Example Provider".to_string()),
                compat: None,
                headers: None,
                models: vec![],
            },
            model: ModelEntryFile {
                id: "model-1".to_string(),
                name: Some("Model One".to_string()),
                reasoning: true,
                input: vec![ModelInputKind::Text, ModelInputKind::Image],
                context_window: Some(131_072),
                max_tokens: Some(8_192),
                base_instructions: None,
                compat: None,
            },
        }
    }

    #[test]
    fn managed_key_is_lowercase_slug_with_digest_suffix() {
        let key = managed_key("Prov.Example");
        assert!(key.starts_with(CODEG_MANAGED_PREFIX));
        assert!(key.len() <= 64);
        for ch in key.chars() {
            assert!(
                ch.is_ascii_lowercase()
                    || ch.is_ascii_digit()
                    || matches!(ch, '.' | '_' | '-'),
                "invalid char {ch} in {key}"
            );
        }
        // Distinct ids never collapse onto one key, even after lowercasing.
        assert_ne!(managed_key("MyProv"), managed_key("myprov"));
        assert_eq!(managed_key("Prov.Example"), managed_key(" Prov.Example "));
    }

    #[test]
    fn openclaw_patch_upserts_provider_and_primary() {
        let home = tempfile::tempdir().unwrap();
        let s = selection(ModelProviderApiType::OpenAiCompletions);
        patch_openclaw(&s, home.path()).unwrap();

        let doc: Value = serde_json::from_str(
            &fs::read_to_string(home.path().join(".openclaw/openclaw.json")).unwrap(),
        )
        .unwrap();
        let key = managed_key("Prov.Example");
        let provider = &doc["models"]["providers"][&key];
        assert_eq!(provider["api"], "openai-completions");
        assert_eq!(provider["baseUrl"], "https://api.example.com/v1");
        assert_eq!(provider["apiKey"], "sk-test-123");
        let models = provider["models"].as_array().expect("models is an array");
        assert_eq!(models.len(), 1);
        assert_eq!(models[0]["id"], "model-1");
        assert_eq!(models[0]["name"], "Model One");
        assert_eq!(models[0]["reasoning"], true);
        assert_eq!(models[0]["contextWindow"], 131_072);
        assert_eq!(doc["agents"]["defaults"]["model"]["primary"], format!("{key}/model-1"));
    }

    #[test]
    fn openclaw_patch_preserves_user_content_and_removes_stale_codeg_entries() {
        let home = tempfile::tempdir().unwrap();
        let config = home.path().join(".openclaw").join("openclaw.json");
        fs::create_dir_all(config.parent().unwrap()).unwrap();
        fs::write(
            &config,
            serde_json::json!({
                "models": {
                    "mode": "merge",
                    "providers": {
                        "mine": { "api": "openai-completions", "models": [] },
                        "codeg-old": { "api": "anthropic-messages", "models": [] }
                    }
                },
                "agents": { "defaults": { "model": { "primary": "mine/m1" } } },
                "gateway": { "mode": "local" }
            })
            .to_string(),
        )
        .unwrap();

        patch_openclaw(&selection(ModelProviderApiType::AnthropicMessages), home.path()).unwrap();

        let doc: Value =
            serde_json::from_str(&fs::read_to_string(&config).unwrap()).unwrap();
        let providers = &doc["models"]["providers"];
        assert!(providers.get("mine").is_some(), "user provider preserved");
        assert!(providers.get("codeg-old").is_none(), "stale codeg entry removed");
        assert_eq!(doc["models"]["mode"], "merge");
        assert_eq!(doc["gateway"]["mode"], "local");
        assert_eq!(
            doc["agents"]["defaults"]["model"]["primary"],
            format!("{}/model-1", managed_key("Prov.Example"))
        );
    }

    #[test]
    fn openclaw_patch_heals_legacy_object_models() {
        let home = tempfile::tempdir().unwrap();
        let config = home.path().join(".openclaw").join("openclaw.json");
        fs::create_dir_all(config.parent().unwrap()).unwrap();
        let key = managed_key("Prov.Example");
        fs::write(
            &config,
            serde_json::json!({
                "models": { "providers": {
                    &key: { "api": "openai-completions", "models": {
                        "earlier-model": { "name": "Earlier" } } } }
                }
            })
            .to_string(),
        )
        .unwrap();

        patch_openclaw(&selection(ModelProviderApiType::OpenAiCompletions), home.path()).unwrap();

        let doc: Value = serde_json::from_str(&fs::read_to_string(&config).unwrap()).unwrap();
        let models = doc["models"]["providers"][&key]["models"]
            .as_array()
            .expect("legacy object models healed to the array shape");
        let earlier = models
            .iter()
            .find(|m| m["id"] == "earlier-model")
            .expect("prior model kept");
        assert_eq!(earlier["name"], "Earlier");
        assert!(models.iter().any(|m| m["id"] == "model-1"), "new model present");
        assert_eq!(
            doc["agents"]["defaults"]["model"]["primary"],
            format!("{key}/model-1")
        );
    }

    #[test]
    fn command_code_patch_stores_env_reference_and_removes_stale_entries() {
        let home = tempfile::tempdir().unwrap();
        let s = selection(ModelProviderApiType::OpenAiResponses);
        patch_command_code(&s, home.path()).unwrap();

        let doc: Value = serde_json::from_str(
            &fs::read_to_string(home.path().join(".commandcode/providers.json")).unwrap(),
        )
        .unwrap();
        let key = managed_key("Prov.Example");
        let provider = &doc["providers"][&key];
        assert_eq!(provider["api"], "openai-responses");
        assert_eq!(provider["baseURL"], "https://api.example.com/v1");
        assert_eq!(provider["apiKey"], format!("${COMMAND_CODE_KEY_ENV}"));
        assert_eq!(provider["models"]["model-1"]["maxOutput"], 8_192);
        assert_eq!(provider["models"]["model-1"]["reasoning"], true);
    }

    #[test]
    fn command_code_patch_keeps_user_providers_and_prior_models() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join(".commandcode").join("providers.json");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let key = managed_key("Prov.Example");
        fs::write(
            &path,
            serde_json::json!({
                "providers": {
                    "own": { "baseURL": "https://own.example/v1", "apiKey": false, "models": { "m": {} } },
                    &key: { "baseURL": "https://api.example.com/v1", "apiKey": "$CODEG_CMD_PROVIDER_KEY",
                            "models": { "earlier-model": { "name": "Earlier" } } }
                },
                "disabled": []
            })
            .to_string(),
        )
        .unwrap();

        // Switching the conversation's model must keep the earlier one.
        patch_command_code(&selection(ModelProviderApiType::OpenAiCompletions), home.path())
            .unwrap();

        let doc: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        let models = &doc["providers"][&key]["models"];
        assert!(models.get("earlier-model").is_some(), "prior model kept");
        assert!(models.get("model-1").is_some(), "new model present");
        assert!(doc["providers"].get("own").is_some());
        assert_eq!(doc["disabled"], serde_json::json!([]));
    }

    #[test]
    fn command_code_adapter_injects_sign_in_and_reference_keys() {
        let s = selection(ModelProviderApiType::OpenAiCompletions);
        let mut env = std::collections::BTreeMap::new();
        apply_native_config_adapter(AgentType::CommandCode, &s, &mut env).unwrap();
        assert_eq!(
            env.get(COMMAND_CODE_KEY_ENV).map(String::as_str),
            Some("sk-test-123"),
            "providers.json $reference resolves from this key"
        );
        assert_eq!(
            env.get(crate::acp::command_code::COMMAND_CODE_API_KEY_ENV)
                .map(String::as_str),
            Some("sk-test-123"),
            "sign-in gate accepts this key without an auth.json login"
        );
    }

    #[test]
    fn mini_max_patch_writes_custom_provider_tree() {
        let home = tempfile::tempdir().unwrap();
        patch_mini_max(&selection(ModelProviderApiType::AnthropicMessages), home.path())
            .unwrap();

        let text =
            fs::read_to_string(home.path().join(".minimax/config.yaml")).unwrap();
        let doc: serde_yaml::Value = serde_yaml::from_str(&text).unwrap();
        let key = managed_key("Prov.Example");
        let provider = &doc["custom_provider"][key.as_str()];
        assert_eq!(provider["kind"], "custom");
        assert_eq!(provider["enabled"], true);
        assert_eq!(provider["api"], "anthropic-messages");
        assert_eq!(provider["options"]["apiKey"], "sk-test-123");
        assert_eq!(provider["options"]["baseURL"], "https://api.example.com/v1");
        assert_eq!(provider["options"]["authMode"], "api-key");
        assert_eq!(provider["models"]["model-1"]["limit"]["context"], 131_072);
        assert_eq!(provider["models"]["model-1"]["limit"]["output"], 8_192);
        // Credentials in the file: enforce the CLI's own file mode.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode =
                fs::metadata(home.path().join(".minimax/config.yaml")).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[test]
    fn mini_max_patch_honors_data_dir_env() {
        let home = tempfile::tempdir().unwrap();
        temp_env::with_vars([("MINIMAX_DATA_DIR", Some("/native/minimax"))], || {
            assert_eq!(
                mini_max_config_path(home.path()),
                PathBuf::from("/native/minimax/config.yaml")
            );
        });
        temp_env::with_vars(
            [
                ("MINIMAX_DATA_DIR", None::<&str>),
                ("MAVIS_DATA_DIR", Some("/legacy/mavis")),
            ],
            || {
                assert_eq!(
                    mini_max_config_path(home.path()),
                    PathBuf::from("/legacy/mavis/config.yaml")
                );
            },
        );
    }

    #[test]
    fn mini_max_patch_prefers_existing_config_location() {
        let home = tempfile::tempdir().unwrap();
        let legacy = home.path().join(".minimax-code");
        fs::create_dir_all(&legacy).unwrap();
        fs::write(legacy.join("config.yaml"), "").unwrap();
        temp_env::with_vars(
            [("MINIMAX_DATA_DIR", None::<&str>), ("MAVIS_DATA_DIR", None::<&str>)],
            || {
                assert_eq!(mini_max_config_path(home.path()), legacy.join("config.yaml"));
            },
        );
    }

    #[test]
    fn patches_merge_prior_models_across_rounds() {
        let home = tempfile::tempdir().unwrap();
        // Round 1: project model A for the provider.
        let mut s = selection(ModelProviderApiType::OpenAiCompletions);
        s.model_id = "model-a".to_string();
        s.model.id = "model-a".to_string();
        patch_openclaw(&s, home.path()).unwrap();
        patch_command_code(&s, home.path()).unwrap();
        patch_mini_max(&s, home.path()).unwrap();
        // Round 2: the same provider, model B.
        let mut s2 = selection(ModelProviderApiType::OpenAiCompletions);
        s2.model_id = "model-b".to_string();
        s2.model.id = "model-b".to_string();
        patch_openclaw(&s2, home.path()).unwrap();
        patch_command_code(&s2, home.path()).unwrap();
        patch_mini_max(&s2, home.path()).unwrap();

        let key = managed_key("Prov.Example");
        let openclaw: Value = serde_json::from_str(
            &fs::read_to_string(home.path().join(".openclaw/openclaw.json")).unwrap(),
        )
        .unwrap();
        let openclaw_models = openclaw["models"]["providers"][&key]["models"]
            .as_array()
            .expect("OpenClaw models is an array");
        for model_id in ["model-a", "model-b"] {
            assert!(openclaw_models.iter().any(|m| m["id"] == model_id));
        }
        let command: Value = serde_json::from_str(
            &fs::read_to_string(home.path().join(".commandcode/providers.json")).unwrap(),
        )
        .unwrap();
        for model_id in ["model-a", "model-b"] {
            assert!(command["providers"][&key]["models"].get(model_id).is_some());
        }
        let mini_max: serde_yaml::Value =
            serde_yaml::from_str(&fs::read_to_string(home.path().join(".minimax/config.yaml"))
                .unwrap())
            .unwrap();
        let models = &mini_max["custom_provider"][key.as_str()]["models"];
        assert!(models.get("model-a").is_some());
        assert!(models.get("model-b").is_some());
    }

    #[test]
    fn composite_values_use_each_cli_vocabulary() {
        let provider = "Prov.Example";
        assert_eq!(
            command_code_model_value(provider, "model-1"),
            format!("{}/model-1", managed_key(provider))
        );
        assert_eq!(
            mini_max_model_value(provider, "model-1"),
            format!("{}{}/model-1", MINIMAX_CUSTOM_PROVIDER_PREFIX, managed_key(provider))
        );
        assert_eq!(
            composite_model_value(&AgentType::OpenClaw, provider, "model-1"),
            None,
            "OpenClaw reads the default model from its gateway config"
        );
    }
}
