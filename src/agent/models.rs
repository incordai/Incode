//! Which API route an id names, and the settings a backend is built from.
//!
//! # Two kinds of API route, one resolution, one file
//!
//! - A model in admin.json `api_models`, chosen by its `name`. Every service,
//!   a local server included, is one entry, differing only in what the
//!   operator wrote.
//! - An agent of a provider in admin.json `api_providers`, chosen as
//!   `<provider>/<agent>`. Its turns go to `{url}{turns_path}` (unset,
//!   [`DEFAULT_TURNS_PATH`]) in the chat-completions format, asking for the
//!   agent's id as the model — the provider contract's second half, beside
//!   the listing on [`super::catalogue`].
//!
//! Both are admin.json and nothing else: no environment variable configures
//! a route, so what `--admin` shows is every route there is.
//!
//! The catalogue lists a route as usable by exactly these functions, and every
//! place that builds a backend builds it from them, so the two cannot disagree
//! about whether an id can be driven.
//!
//! # The key
//!
//! Read from the environment variable the entry names, when it is needed, and
//! never written anywhere. It is sent only to `https`, or to plain `http` on
//! this machine ([`super::catalogue::key_may_travel_to`]).

use super::api::{Settings, WireFormat};
use crate::admin::{AdminConfig, ApiModel, ApiProvider};

/// Where a provider agent's turns are sent, under the provider's `url`,
/// unless its entry names another path (`turns_path`).
pub const DEFAULT_TURNS_PATH: &str = "/v1/chat/completions";

/// A path under a base url: `configured` when it names one, else `default`,
/// always with one leading `/`.
pub(crate) fn path_or(configured: Option<&str>, default: &str) -> String {
    let path = configured
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .unwrap_or(default);
    format!("/{}", path.trim_start_matches('/'))
}

/// The settings for one configured model, or why it cannot be driven now.
///
/// # Errors
///
/// When the entry is incomplete, its url would expose the key, or the
/// variable holding the key is not set — each said in words the operator can
/// act on.
pub fn model_settings(
    model: &ApiModel,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<Settings, String> {
    resolve_newest(entry_settings(model, env)?)
}

/// The settings for `id`'s admin.json `api_models` entry as written, a `newest:<family>` not yet resolved: what
/// reading its model list needs (`incode models`), which is what resolves it. `None` as [`settings_for`].
#[must_use]
pub fn listing_settings_for(id: &str) -> Option<Settings> {
    let admin = AdminConfig::load_default();
    let model = admin.api_models.iter().find(|m| m.name.trim().eq_ignore_ascii_case(id.trim()))?;
    entry_settings(model, &super::api::non_empty).ok()
}

/// [`model_settings`] before its `newest:<family>` values are resolved.
fn entry_settings(
    model: &ApiModel,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<Settings, String> {
    let name = model.name.trim();
    if name.is_empty() {
        return Err("this model has no name, so it could not be chosen".to_string());
    }
    let url = model.url.trim();
    if url.is_empty() {
        return Err("no url is configured".to_string());
    }
    super::catalogue::key_may_travel_to(url)?;
    let key = key_from(&model.key_env, env)?;
    Ok(Settings {
        endpoint: url.to_string(),
        key,
        model: model.model.trim().to_string(),
        format: model.format,
        auth: model.auth.unwrap_or_else(|| model.format.default_auth()),
        sub_model: model.sub_model.trim().to_string(),
        aliases: model
            .aliases
            .iter()
            .map(|(name, id)| (name.trim().to_string(), id.trim().to_string()))
            .filter(|(name, id)| !name.is_empty() && !id.is_empty())
            .collect(),
        // Zero would stop every turn before it starts, so it is read as unset.
        max_tokens: model
            .max_tokens
            .filter(|n| *n > 0)
            .unwrap_or(super::api::DEFAULT_MAX_TOKENS),
        max_steps: model
            .max_steps
            .filter(|n| *n > 0)
            .unwrap_or(super::api::DEFAULT_MAX_STEPS),
        timeout_secs: model
            .timeout_secs
            .filter(|n| *n > 0)
            .unwrap_or(super::api::DEFAULT_TIMEOUT_SECS),
        // Zero is meaningful here — never retry — so it is taken as given.
        max_retries: model.max_retries.unwrap_or(super::api::DEFAULT_MAX_RETRIES),
        prompt_cache: model.prompt_cache.unwrap_or(true),
        cache_ttl: model.cache_ttl.as_deref().map(str::trim).unwrap_or("").to_string(),
        cache_marks_for: model
            .cache_marks_for
            .iter()
            .map(|p| p.trim().to_string())
            .filter(|p| !p.is_empty())
            .collect(),
        session_field: model.session_field.as_deref().map(str::trim).unwrap_or("").to_string(),
        effort_field: model.effort_field.as_deref().map(str::trim).unwrap_or("").to_string(),
        // Zero is meaningful here — never fold — so it is taken as given.
        keep_tool_turns: model
            .keep_tool_turns
            .unwrap_or(super::api::DEFAULT_KEEP_TOOL_TURNS),
        api_version: model
            .api_version
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .unwrap_or(super::api::DEFAULT_API_VERSION)
            .to_string(),
        route: name.to_string(),
        // Zero is meaningful here — never compact on its own — so it is taken
        // as given.
        context_window: model
            .context_window
            .unwrap_or(super::compact::DEFAULT_CONTEXT_WINDOW),
    })
}

/// The settings for one agent a provider lists, or why it cannot be driven.
///
/// # Errors
///
/// As [`model_settings`], for the provider's url and key.
pub fn provider_settings(
    provider: &ApiProvider,
    agent: &str,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<Settings, String> {
    let url = provider.url.trim();
    if url.is_empty() {
        return Err("no url is configured".to_string());
    }
    super::catalogue::key_may_travel_to(url)?;
    let key = key_from(&provider.key_env, env)?;
    Ok(Settings {
        endpoint: format!(
            "{}{}",
            url.trim_end_matches('/'),
            path_or(provider.turns_path.as_deref(), DEFAULT_TURNS_PATH)
        ),
        key,
        model: agent.to_string(),
        format: WireFormat::Openai,
        auth: WireFormat::Openai.default_auth(),
        // A provider agent is one model; its sub-agents are the same agent.
        sub_model: String::new(),
        aliases: std::collections::BTreeMap::new(),
        route: format!("{}/{agent}", provider.name.trim()),
        ..Settings::default()
    })
}

/// Where a route's service lists its models: beside the endpoint turns go to
/// — `…/v1/messages` lists at `…/v1/models`, `…/chat/completions` at
/// `…/models`. `None` for an endpoint that ends in neither, which does not say.
#[must_use]
pub fn models_url(settings: &Settings) -> Option<String> {
    let endpoint = settings.endpoint.trim_end_matches('/');
    let base = endpoint
        .strip_suffix("/messages")
        .or_else(|| endpoint.strip_suffix("/chat/completions"))?;
    Some(format!("{base}/models"))
}

/// How many pages of a model list are followed before stopping. A service
/// that pages forever is a bug on its side, not a reason to hang here.
const MAX_MODEL_PAGES: usize = 10;

/// The ids of the models the route's service offers, as its own list says.
///
/// # Errors
///
/// When the endpoint does not say where the list is, the key may not travel
/// there, the service does not answer, or its answer is not a model list.
pub fn list_models(settings: &Settings) -> Result<Vec<String>, String> {
    Ok(listed_models(settings)?.into_iter().map(|m| m.id).collect())
}

/// One model a service lists: its id, the name it gives it, and whether it is
/// free to use (a router marks those with a `:free` id, or prices them at 0).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ListedModel {
    pub id: String,
    pub name: String,
    pub free: bool,
}

/// The models the route's service offers, with their names and whether each
/// is free, as its own list says: what `incode models` prints for a host to
/// offer every one of them (the owner, 2026-11-27).
///
/// # Errors
///
/// As [`list_models`].
pub fn listed_models(settings: &Settings) -> Result<Vec<ListedModel>, String> {
    let url = models_url(settings).ok_or_else(|| {
        format!(
            "{} does not end in /messages or /chat/completions, so where its model list is \
             is not known",
            settings.endpoint
        )
    })?;
    super::catalogue::key_may_travel_to(&url)?;
    let mut models: Vec<ListedModel> = Vec::new();
    let mut after: Option<String> = None;
    for _ in 0..MAX_MODEL_PAGES {
        let page = fetch_models_page(settings, &url, after.as_deref())?;
        let (page_models, next) = parse_model_page(&page)?;
        models.extend(page_models);
        match next {
            Some(last) => after = Some(last),
            None => return Ok(models),
        }
    }
    Ok(models)
}

/// The folder each route's last read list is kept in, under incode's data directory.
const LISTS_DIR: &str = "lists";

/// Where `route`'s last read list is kept: `<data dir>/lists/<route>.json`; `None` for a name that is not a plain
/// word (it names a file).
fn list_file(route: &str) -> Option<std::path::PathBuf> {
    let route = route.trim();
    let plain = !route.is_empty() && route.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'));
    plain.then(|| AdminConfig::default_dir().join(LISTS_DIR).join(format!("{route}.json")))
}

/// Keep `route`'s list as read, for [`resolve_newest`] to read without asking the service again. `incode models`
/// calls it each time it reads the list (the host runs it at start, when a key is saved, and every few hours).
///
/// # Errors
///
/// When the folder or the file cannot be written.
pub fn remember_list(route: &str, models: &[ListedModel]) -> Result<(), String> {
    let path = list_file(route).ok_or_else(|| format!("`{route}` is not a route name a list can be kept for"))?;
    let dir = path.parent().ok_or_else(|| "the list has no folder".to_string())?;
    std::fs::create_dir_all(dir).map_err(|e| format!("could not make {}: {e}", dir.display()))?;
    let text = serde_json::to_string(models).map_err(|e| e.to_string())?;
    // Written whole, then moved over the old one, so a reader never sees half a list.
    let partial = path.with_extension("json.part");
    std::fs::write(&partial, text).map_err(|e| format!("could not write {}: {e}", partial.display()))?;
    std::fs::rename(&partial, &path).map_err(|e| format!("could not replace {}: {e}", path.display()))
}

/// `route`'s kept list, empty when none was kept or it cannot be read.
fn remembered_list(route: &str) -> Vec<ListedModel> {
    list_file(route)
        .and_then(|path| std::fs::read_to_string(path).ok())
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

/// The family in a value written `newest:<family>` (`newest:haiku`): the newest model of that family in the route's
/// own list is meant (the project's rule: a model is named by its family, never by an id that goes stale).
fn newest_family(value: &str) -> Option<&str> {
    let value = value.trim();
    let (prefix, family) = value.split_at_checked("newest:".len())?;
    (prefix.eq_ignore_ascii_case("newest:") && !family.trim().is_empty()).then(|| family.trim())
}

/// The version an id carries, to order a family's models by, as numbers: from the first part that is a number, it
/// and the short number parts after it (`vendor-small-4-5` is `[4, 5]`, `vendor-big-4-1-20250805` is `[4, 1]`, a
/// date being no part of a version), or a dotted one (`router/vendor-small-4.5` is `[4, 5]`). `None` without one.
fn version_of(id: &str) -> Option<Vec<u64>> {
    let id = id.rsplit('/').next().unwrap_or(id);
    let id = id.split(':').next().unwrap_or(id);
    let mut parts = id.split('-').skip_while(|p| p.parse::<u64>().is_err() && !is_dotted(p));
    let first = parts.next()?;
    if is_dotted(first) {
        return first.split('.').map(|n| n.parse().ok()).collect();
    }
    let mut version: Vec<u64> = vec![first.parse().ok()?];
    version.extend(parts.take_while(|p| p.len() <= 3).map_while(|p| p.parse::<u64>().ok()));
    Some(version)
}

fn is_dotted(part: &str) -> bool {
    part.contains('.') && part.split('.').all(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()))
}

/// Of `ids`, the newest of `family` (one of its `-` or `/` separated words, any case): the highest version, then
/// the plainest id (a dated snapshot or a `:free` copy is longer), then the first listed. `None` when the list has
/// no versioned model of the family.
fn newest_of(family: &str, ids: &[String]) -> Option<String> {
    let of_family = |id: &str| id.split(['-', '/', ':']).any(|w| w.eq_ignore_ascii_case(family));
    let mut best: Option<((Vec<u64>, std::cmp::Reverse<usize>), &String)> = None;
    for id in ids.iter().filter(|id| of_family(id)) {
        let Some(version) = version_of(id) else { continue };
        let key = (version, std::cmp::Reverse(id.len()));
        if best.as_ref().is_none_or(|(k, _)| key > *k) {
            best = Some((key, id));
        }
    }
    best.map(|(_, id)| id.clone())
}

/// `value` as the id to send: a `newest:<family>` resolved against `ids` (`None` when the list has none of it), any
/// other value as it is.
fn resolve_in(value: &str, ids: &[String]) -> Option<String> {
    match newest_family(value) {
        Some(family) => newest_of(family, ids),
        None => Some(value.trim().to_string()),
    }
}

/// The settings with every `newest:<family>` in their model, sub-model and aliases resolved against the route's own
/// list, as `incode models` kept it. An alias whose family the list lacks is dropped, a sub-model left unset (the
/// model serves sub-agents); the model itself must be found.
///
/// # Errors
///
/// When a `newest:<family>` is asked for and no list is kept, or the model's family is not in it.
fn resolve_newest(mut settings: Settings) -> Result<Settings, String> {
    let wanted = std::iter::once(&settings.model)
        .chain(std::iter::once(&settings.sub_model))
        .chain(settings.aliases.iter().map(|(_, id)| id))
        .any(|value| newest_family(value).is_some());
    if !wanted {
        return Ok(settings);
    }
    // Only the kept list: this runs whenever the catalogue asks which routes are usable, which must never wait on
    // the network. `incode models <route>` reads and keeps it.
    let ids: Vec<String> = remembered_list(&settings.route).into_iter().map(|m| m.id).collect();
    if ids.is_empty() {
        return Err(format!(
            "{}'s model list is not read yet (`incode models {}`), so its newest model is not known",
            settings.route, settings.route
        ));
    }
    settings.model = resolve_in(&settings.model, &ids).ok_or_else(|| {
        format!("{} lists no model of `{}`, the model it is set to", settings.route, settings.model.trim())
    })?;
    settings.sub_model = resolve_in(&settings.sub_model, &ids).unwrap_or_default();
    settings.aliases = std::mem::take(&mut settings.aliases)
        .into_iter()
        .filter_map(|(name, id)| resolve_in(&id, &ids).map(|id| (name, id)))
        .collect();
    Ok(settings)
}

fn fetch_models_page(
    settings: &Settings,
    url: &str,
    after: Option<&str>,
) -> Result<String, String> {
    let mut query: Vec<(String, String)> = Vec::new();
    // The messages format pages its list; the most it hands over at once is
    // asked for, and the rest followed by `after_id`.
    if settings.format == WireFormat::Anthropic {
        query.push(("limit".to_string(), "1000".to_string()));
        if let Some(after) = after {
            query.push(("after_id".to_string(), after.to_string()));
        }
    }
    let (url, key, auth, format, version, timeout) = (
        url.to_string(),
        settings.key.clone(),
        settings.auth,
        settings.format,
        settings.api_version.clone(),
        std::time::Duration::from_secs(settings.timeout_secs),
    );
    crate::runtime::http::request_text(
        move |client| {
            let request = client.get(&url).query(&query).timeout(timeout);
            let request = match auth {
                super::api::KeyHeader::XApiKey => request.header("x-api-key", key),
                super::api::KeyHeader::Bearer => request.bearer_auth(key),
            };
            match format {
                WireFormat::Anthropic => request.header("anthropic-version", version),
                WireFormat::Openai => request,
            }
        },
        "model service",
    )
}

/// One page of a model list: its models, and the id to continue after when
/// the service says there is more. Both formats list under `data`, each with
/// an `id`, and a name as `display_name` or `name`; the messages format adds
/// `has_more` and `last_id`; a router adds `pricing`, which says what is free.
fn parse_model_page(body: &str) -> Result<(Vec<ListedModel>, Option<String>), String> {
    let value: serde_json::Value =
        serde_json::from_str(body).map_err(|e| format!("the model list did not parse: {e}"))?;
    let data = value
        .get("data")
        .and_then(serde_json::Value::as_array)
        .ok_or("the answer is not a model list: it has no data")?;
    let text = |m: &serde_json::Value, key: &str| {
        m.get(key)
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let zero = |price: Option<&serde_json::Value>| {
        price.is_some_and(|p| {
            p.as_str().and_then(|s| s.trim().parse::<f64>().ok()).or_else(|| p.as_f64()) == Some(0.0)
        })
    };
    let ids = data
        .iter()
        .filter_map(|m| {
            let id = text(m, "id")?;
            let pricing = m.get("pricing");
            let free = id.ends_with(":free")
                || (zero(pricing.and_then(|p| p.get("prompt")))
                    && zero(pricing.and_then(|p| p.get("completion"))));
            let name = text(m, "display_name").or_else(|| text(m, "name")).unwrap_or_else(|| id.clone());
            Some(ListedModel { id, name, free })
        })
        .collect();
    let more = value.get("has_more").and_then(serde_json::Value::as_bool) == Some(true);
    let next = if more {
        value
            .get("last_id")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
    } else {
        None
    };
    Ok((ids, next))
}

/// The key the variable `key_env` names holds.
fn key_from(key_env: &str, env: &dyn Fn(&str) -> Option<String>) -> Result<String, String> {
    let key_env = key_env.trim();
    if key_env.is_empty() {
        return Err("no key_env names the variable that holds its key".to_string());
    }
    env(key_env).ok_or_else(|| format!("{key_env} is not set"))
}

/// The settings for the API route `id` names in admin.json, with its key from
/// the environment; `None` when it names none, or one that cannot be driven
/// now.
#[must_use]
pub fn settings_for(id: &str) -> Option<Settings> {
    settings_in(id, &AdminConfig::load_default(), &super::api::non_empty)
}

/// [`settings_for`], from given inputs, so a test sets neither the process
/// environment nor the operator's file.
pub(crate) fn settings_in(
    id: &str,
    admin: &AdminConfig,
    env: &dyn Fn(&str) -> Option<String>,
) -> Option<Settings> {
    let id = id.trim();
    if let Some(model) = admin
        .api_models
        .iter()
        .find(|m| m.name.trim().eq_ignore_ascii_case(id))
    {
        return model_settings(model, env).ok();
    }
    let (provider, agent) = id.split_once('/')?;
    let provider = admin
        .api_providers
        .iter()
        .find(|p| p.name.trim().eq_ignore_ascii_case(provider))?;
    provider_settings(provider, agent, env).ok()
}

/// WHERE A FAILED API TURN GOES BEFORE ANY CLI (the owner, 2026-11-27: "when an API fails, fall back to another API, or
/// to a free API model the user selected", seen when two services had no balance left and the turn went silently to a
/// CLI): admin.json `api_fallback` in order, each a route or `<route>::<model>` (its model pinned), then
/// every other API route whose key is set, each on its own model. The lead route on its own model is never its own
/// fallback. Read by `cli::prepare` (a session's standby) and `task_run::drive` (a run's chain).
#[must_use]
pub fn api_standby(lead: &str, lead_model: &str) -> Vec<Settings> {
    api_standby_in(lead, lead_model, &AdminConfig::load_default(), &super::api::non_empty)
}

/// [`api_standby`], from given inputs. Pure.
pub(crate) fn api_standby_in(
    lead: &str,
    lead_model: &str,
    admin: &AdminConfig,
    env: &dyn Fn(&str) -> Option<String>,
) -> Vec<Settings> {
    let mut out: Vec<Settings> = Vec::new();
    let mut take = |settings: Settings| {
        let is_lead = settings.route.eq_ignore_ascii_case(lead.trim()) && settings.model == lead_model.trim();
        let seen = out.iter().any(|s| s.route.eq_ignore_ascii_case(&settings.route) && s.model == settings.model);
        if !is_lead && !seen {
            out.push(settings);
        }
    };
    for entry in admin.api_fallback.iter().map(|e| e.trim()).filter(|e| !e.is_empty()) {
        let (route, model) = entry.split_once("::").map_or((entry, ""), |(r, m)| (r.trim(), m.trim()));
        if let Some(mut settings) = settings_in(route, admin, env) {
            if !model.is_empty() {
                settings.model = model.to_string();
            }
            take(settings);
        }
    }
    for model in &admin.api_models {
        if !model.name.trim().eq_ignore_ascii_case(lead.trim()) {
            if let Some(settings) = settings_in(&model.name, admin, env) {
                take(settings);
            }
        }
    }
    out
}

/// Whether `id` names a route over an API rather than an installed CLI.
///
/// Such a route holds its conversation in this process: there is no session
/// on the far side to resume, and nothing to keep warm as a standby.
#[must_use]
pub fn is_api_route(id: &str) -> bool {
    let id = id.trim();
    // A local agent's id never holds a `/` (`registry::agent_table` refuses
    // one); a provider agent's always does.
    id.contains('/')
        || AdminConfig::load_default()
            .api_models
            .iter()
            .any(|m| m.name.trim().eq_ignore_ascii_case(id))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::api::KeyHeader;

    /// THE NEWEST OF A FAMILY, FROM THE ROUTE'S OWN LIST (the owner, 2026-11-27: the shipped defaults named an
    /// old model by id). Versions order as numbers, a date is no part of one, a dotted version reads as one, and a
    /// dated or `:free` copy loses a tie to the plain id.
    #[test]
    fn newest_picks_the_highest_version_of_the_family() {
        let ids: Vec<String> = [
            "claude-haiku-4-5-20251001",
            "claude-haiku-4-5",
            "claude-haiku-5-5",
            "claude-opus-4-1-20250805",
            "claude-opus-5-5",
            "claude-sonnet-5-5",
        ]
        .iter()
        .map(|s| (*s).to_string())
        .collect();
        assert_eq!(newest_of("haiku", &ids).as_deref(), Some("claude-haiku-5-5"));
        assert_eq!(newest_of("Opus", &ids).as_deref(), Some("claude-opus-5-5"));
        assert_eq!(newest_of("mystery", &ids), None);
        assert_eq!(version_of("claude-opus-4-1-20250805"), Some(vec![4, 1]));
        assert_eq!(version_of("anthropic/claude-haiku-4.5"), Some(vec![4, 5]));

        let routed: Vec<String> = ["anthropic/claude-haiku-4.5", "anthropic/claude-haiku-5.5:free", "anthropic/claude-haiku-5.5"]
            .iter()
            .map(|s| (*s).to_string())
            .collect();
        assert_eq!(newest_of("haiku", &routed).as_deref(), Some("anthropic/claude-haiku-5.5"));
        assert_eq!(resolve_in("newest:haiku", &routed).as_deref(), Some("anthropic/claude-haiku-5.5"));
        assert_eq!(resolve_in(" glm-5.3 ", &routed).as_deref(), Some("glm-5.3"), "an id is used as written");
    }

    /// A route whose model is `newest:<family>` is usable only once its list is kept, and then runs on the newest;
    /// a family missing from the list drops that alias and leaves the sub-model unset, never sends the word.
    #[test]
    fn newest_resolves_from_the_kept_list_only() {
        let _guard = crate::brief::ENV_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let dir = tempfile::tempdir().expect("temp dir");
        std::env::set_var(crate::admin::DATA_DIR_ENV, dir.path());
        let entry = ApiModel {
            name: "newest-route".to_string(),
            url: "https://api.example.test/v1/messages".to_string(),
            key_env: "NEWEST_TEST_KEY".to_string(),
            model: "newest:opus".to_string(),
            sub_model: "newest:nano".to_string(),
            aliases: [("haiku".to_string(), "newest:haiku".to_string())].into_iter().collect(),
            ..ApiModel::default()
        };
        let env = env_with(&[("NEWEST_TEST_KEY", "k")]);
        let unread = model_settings(&entry, &env).unwrap_err();
        assert!(unread.contains("not read yet"), "{unread}");
        let listed = |id: &str| ListedModel { id: id.to_string(), name: id.to_string(), free: false };
        remember_list("newest-route", &[listed("claude-opus-4-1"), listed("claude-opus-5-5"), listed("claude-haiku-5-5")])
            .expect("kept");
        let settings = model_settings(&entry, &env).expect("resolved");
        assert_eq!(settings.model, "claude-opus-5-5");
        assert_eq!(settings.sub_model, "", "no nano listed: unset, the model serves sub-agents");
        assert_eq!(settings.aliases.get("haiku").map(String::as_str), Some("claude-haiku-5-5"));
        assert_eq!(listing_settings_for("not-in-admin"), None);
        std::env::remove_var(crate::admin::DATA_DIR_ENV);
    }

    fn env_with(pairs: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
        move |name| {
            pairs
                .iter()
                .find(|(k, _)| *k == name)
                .map(|(_, v)| (*v).to_string())
        }
    }

    fn model(name: &str, format: WireFormat, url: &str) -> ApiModel {
        ApiModel {
            name: name.to_string(),
            group: String::new(),
            format,
            url: url.to_string(),
            key_env: "MODEL_KEY_VARIABLE".to_string(),
            model: "some-model".to_string(),
            sub_model: String::new(),
            aliases: std::collections::BTreeMap::new(),
            max_tokens: None,
            max_steps: None,
            timeout_secs: None,
            max_retries: None,
            prompt_cache: None,
            cache_ttl: None,
            cache_marks_for: Vec::new(),
            session_field: None,
            effort_field: None,
            keep_tool_turns: None,
            auth: None,
            api_version: None,
            context_window: None,
        }
    }

    fn admin() -> AdminConfig {
        AdminConfig {
            api_models: vec![
                model(
                    "messages-service",
                    WireFormat::Anthropic,
                    "https://a.invalid/v1/messages",
                ),
                ApiModel {
                    auth: Some(KeyHeader::Bearer),
                    sub_model: "a-fast-model".to_string(),
                    ..model(
                        "token-service",
                        WireFormat::Anthropic,
                        "https://b.invalid/v1/messages",
                    )
                },
                model(
                    "chat-service",
                    WireFormat::Openai,
                    "https://c.invalid/v1/chat/completions",
                ),
            ],
            api_providers: vec![ApiProvider {
                name: "team".to_string(),
                url: "https://team.invalid/".to_string(),
                key_env: "TEAM_KEY_VARIABLE".to_string(),
                ..ApiProvider::default()
            }],
            ..AdminConfig::default()
        }
    }

    const KEYS: &[(&str, &str)] = &[
        ("MODEL_KEY_VARIABLE", "k-model"),
        ("TEAM_KEY_VARIABLE", "k-team"),
    ];

    #[test]
    fn a_configured_model_resolves_with_its_own_format_and_header() {
        let env = env_with(KEYS);
        let messages = settings_in("messages-service", &admin(), &env).expect("resolves");
        assert_eq!(messages.route, "messages-service");
        assert_eq!(messages.format, WireFormat::Anthropic);
        assert_eq!(messages.auth, KeyHeader::XApiKey, "the format's own header");
        assert_eq!(messages.key, "k-model");
        assert_eq!(messages.model, "some-model");

        let token = settings_in("TOKEN-SERVICE", &admin(), &env).expect("case does not matter");
        assert_eq!(token.auth, KeyHeader::Bearer, "the entry's own choice wins");
        assert_eq!(
            token.sub_model, "a-fast-model",
            "its sub-agents' model travels too"
        );
        assert!(messages.sub_model.is_empty(), "none named, none invented");

        let chat = settings_in("chat-service", &admin(), &env).expect("resolves");
        assert_eq!(chat.format, WireFormat::Openai);
        assert_eq!(chat.auth, KeyHeader::Bearer);
    }

    /// **A PROVIDER AGENT IS DRIVEN**: chat completions at the contract's
    /// path, asking for the agent's id as the model.
    #[test]
    fn a_provider_agent_resolves_to_the_contract_endpoint() {
        let settings = settings_in("team/coder", &admin(), &env_with(KEYS)).expect("resolves");
        assert_eq!(
            settings.endpoint,
            "https://team.invalid/v1/chat/completions"
        );
        assert_eq!(settings.model, "coder");
        assert_eq!(settings.format, WireFormat::Openai);
        assert_eq!(settings.key, "k-team");
        assert_eq!(settings.route, "team/coder");
    }

    #[test]
    fn a_missing_key_or_an_unknown_id_resolves_to_nothing() {
        assert!(settings_in("chat-service", &admin(), &env_with(&[])).is_none());
        assert!(settings_in("team/coder", &admin(), &env_with(&[])).is_none());
        assert!(settings_in("claude-code", &admin(), &env_with(KEYS)).is_none());
        assert!(settings_in("nobody/coder", &admin(), &env_with(KEYS)).is_none());
    }

    /// The key never travels in clear to another machine, whichever kind of
    /// route it belongs to.
    #[test]
    fn a_key_is_never_sent_over_plain_http_to_another_machine() {
        let mut admin = admin();
        admin.api_models[0].url = "http://a.invalid/v1/messages".to_string();
        admin.api_providers[0].url = "http://team.invalid".to_string();
        let env = env_with(KEYS);
        let why = model_settings(&admin.api_models[0], &env).expect_err("refused");
        assert!(why.contains("https"), "{why}");
        assert!(settings_in("team/coder", &admin, &env).is_none());
        // The control: this machine is fine, as a local server is.
        admin.api_models[0].url = "http://127.0.0.1:8080/v1/messages".to_string();
        assert!(model_settings(&admin.api_models[0], &env).is_ok());
    }

    /// Serve `replies` in order, one per connection, returning each request's
    /// head (lowercased) from the join handle.
    fn serve(replies: Vec<&'static str>) -> (String, std::thread::JoinHandle<Vec<String>>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server = std::thread::spawn(move || {
            let mut heads = Vec::new();
            for reply in replies {
                let (mut conn, _) = listener.accept().expect("accept");
                let mut request = Vec::new();
                let mut buf = [0u8; 2048];
                while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                    let n = conn.read(&mut buf).expect("read");
                    if n == 0 {
                        break;
                    }
                    request.extend_from_slice(&buf[..n]);
                }
                heads.push(String::from_utf8_lossy(&request).to_ascii_lowercase());
                let answer = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply}",
                    reply.len()
                );
                conn.write_all(answer.as_bytes()).expect("write");
            }
            heads
        });
        (format!("http://{addr}"), server)
    }

    fn route(endpoint: String, format: WireFormat) -> Settings {
        Settings {
            endpoint,
            key: "k-9".to_string(),
            format,
            auth: format.default_auth(),
            route: "service".to_string(),
            ..Settings::default()
        }
    }

    #[test]
    fn the_model_list_sits_beside_the_endpoint() {
        let at = |endpoint: &str| models_url(&route(endpoint.to_string(), WireFormat::Anthropic));
        assert_eq!(
            at("https://api.invalid/v1/messages").as_deref(),
            Some("https://api.invalid/v1/models")
        );
        assert_eq!(
            at("https://router.invalid/api/v1/chat/completions/").as_deref(),
            Some("https://router.invalid/api/v1/models")
        );
        assert_eq!(at("https://odd.invalid/generate"), None);
    }

    /// **EVERY MODEL, NOT THE FIRST PAGE.** The messages format pages its
    /// list; each page is followed by `after_id` until it says there is no
    /// more, with the format's own key header and version on every request.
    #[test]
    fn the_messages_formats_model_list_is_followed_to_its_end() {
        let (base, server) = serve(vec![
            r#"{"data":[{"id":"model-a"},{"id":"model-b"}],"has_more":true,"last_id":"model-b"}"#,
            r#"{"data":[{"id":"model-c"}],"has_more":false,"last_id":"model-c"}"#,
        ]);
        let ids = list_models(&route(format!("{base}/v1/messages"), WireFormat::Anthropic))
            .expect("listed");
        // Checked BEFORE the server is waited on: a client that stopped early
        // leaves the server waiting for a request that never comes, and the
        // test must fail on the ids rather than hang on the join.
        assert_eq!(ids, ["model-a", "model-b", "model-c"]);
        let heads = server.join().expect("server");
        assert!(
            heads[0].starts_with("get /v1/models?limit=1000 "),
            "{}",
            heads[0]
        );
        assert!(heads[1].contains("after_id=model-b"), "{}", heads[1]);
        for head in &heads {
            assert!(head.contains("x-api-key: k-9"), "{head}");
            assert!(head.contains("anthropic-version: 2023-06-01"), "{head}");
            assert!(!head.contains("authorization:"), "{head}");
        }
    }

    /// The chat format's list: one page, the key as a bearer.
    #[test]
    fn the_chat_formats_model_list_is_read_with_a_bearer() {
        let (base, server) = serve(vec![r#"{"data":[{"id":"x/one"},{"id":"y/two"}]}"#]);
        let ids = list_models(&route(
            format!("{base}/api/v1/chat/completions"),
            WireFormat::Openai,
        ))
        .expect("listed");
        assert_eq!(ids, ["x/one", "y/two"]);
        let heads = server.join().expect("server");
        assert!(heads[0].starts_with("get /api/v1/models "), "{}", heads[0]);
        assert!(
            heads[0].contains("authorization: bearer k-9"),
            "{}",
            heads[0]
        );
        assert!(!heads[0].contains("anthropic-version"), "{}", heads[0]);
    }

    /// **EVERY MODEL WITH ITS NAME, THE FREE ONES MARKED** (the owner,
    /// 2026-11-27: list them all, the router's free ones apart): a name as
    /// `display_name` or `name`, else the id; free by a `:free` id or a price
    /// of 0 for both prompt and completion.
    #[test]
    fn a_listed_model_has_its_name_and_says_whether_it_is_free() {
        let (base, server) = serve(vec![
            r#"{"data":[
                {"id":"v/big","name":"Vendor: Big","pricing":{"prompt":"0.000003","completion":"0.000015"}},
                {"id":"v/small:free","name":"Vendor: Small (free)","pricing":{"prompt":"0","completion":"0"}},
                {"id":"w/zero","pricing":{"prompt":"0","completion":"0"}},
                {"id":"m-1","display_name":"Model One"}
            ]}"#,
        ]);
        let listed = listed_models(&route(format!("{base}/api/v1/chat/completions"), WireFormat::Openai))
            .expect("listed");
        server.join().expect("server");
        let seen: Vec<(&str, &str, bool)> = listed.iter().map(|m| (m.id.as_str(), m.name.as_str(), m.free)).collect();
        assert_eq!(
            seen,
            [
                ("v/big", "Vendor: Big", false),
                ("v/small:free", "Vendor: Small (free)", true),
                ("w/zero", "w/zero", true),
                ("m-1", "Model One", false),
            ]
        );
    }

    /// **ONE PLACE.** The variables that used to configure a route of their
    /// own configure nothing now: a route is an admin.json entry, and only
    /// its key comes from the environment.
    #[test]
    fn the_environment_configures_no_route() {
        let env = env_with(&[
            ("INCODE_API_URL", "https://x.invalid/v1/messages"),
            ("INCODE_API_KEY", "k"),
            ("INCODE_API_MODEL", "some-model"),
        ]);
        assert!(settings_in("api", &AdminConfig::default(), &env).is_none());
        assert!(settings_in("api", &admin(), &env).is_none());
    }

    /// **The protocol's own values are the entry's to change**: the version
    /// header, and a provider's turns path — each with the value the format
    /// documents when the entry is silent.
    #[test]
    fn a_version_and_a_turns_path_come_from_the_entry_or_the_default() {
        let env = env_with(KEYS);
        let silent = settings_in("messages-service", &admin(), &env).expect("resolves");
        assert_eq!(silent.api_version, super::super::api::DEFAULT_API_VERSION);

        let mut admin = admin();
        admin.api_models[0].api_version = Some(" 2099-01-01 ".to_string());
        admin.api_providers[0].turns_path = Some("chat/v2".to_string());
        let named = settings_in("messages-service", &admin, &env).expect("resolves");
        assert_eq!(named.api_version, "2099-01-01");
        let agent = settings_in("team/coder", &admin, &env).expect("resolves");
        assert_eq!(agent.endpoint, "https://team.invalid/chat/v2");

        admin.api_models[0].api_version = Some("  ".to_string());
        let blank = settings_in("messages-service", &admin, &env).expect("resolves");
        assert_eq!(
            blank.api_version,
            super::super::api::DEFAULT_API_VERSION,
            "blank is unset"
        );
    }

    /// The model list is asked with the route's own version, not a fixed one.
    #[test]
    fn the_model_list_is_asked_with_the_routes_version() {
        let (base, server) = serve(vec![r#"{"data":[{"id":"m"}],"has_more":false}"#]);
        let mut settings = route(format!("{base}/v1/messages"), WireFormat::Anthropic);
        settings.api_version = "2099-01-01".to_string();
        assert_eq!(list_models(&settings).expect("listed"), ["m"]);
        let heads = server.join().expect("server");
        assert!(
            heads[0].contains("anthropic-version: 2099-01-01"),
            "{}",
            heads[0]
        );
    }
}

/// **NO VENDOR IN THE API ROUTE'S CODE.** Which services, models and urls
/// exist is the operator's admin.json; one named here would have to be
/// edited out of the source to change it. The same rule `roles.rs` holds its
/// own source to, over every file of this route.
#[cfg(test)]
mod no_vendor_in_source {
    #[test]
    fn no_service_model_or_url_is_baked_into_the_api_route() {
        let files = [
            ("api.rs", include_str!("api.rs")),
            ("models.rs", include_str!("models.rs")),
            ("openai.rs", include_str!("openai.rs")),
            ("catalogue.rs", include_str!("catalogue.rs")),
        ];
        // Assembled, so this test's own list does not match itself.
        let names: Vec<String> = [
            ["clau", "de-"],
            ["gl", "m-"],
            ["gp", "t-"],
            ["gem", "ini"],
            ["open", "router"],
            ["z", ".ai"],
            ["api.anth", "ropic.com"],
        ]
        .iter()
        .map(|parts| parts.concat())
        .collect();
        for (file, source) in files {
            let production = source
                .split("\nmod tests")
                .next()
                .expect("a production half")
                .to_ascii_lowercase();
            for name in &names {
                assert!(
                    !production.contains(name.as_str()),
                    "`{name}` is named in {file}; a service is configuration, not code"
                );
            }
        }
    }
}

#[cfg(test)]
mod api_fallback_tests {
    use super::*;
    use crate::admin::ApiModel;

    fn route(name: &str, key_env: &str) -> ApiModel {
        ApiModel {
            name: name.to_string(),
            url: format!("https://{name}.invalid/v1/chat/completions"),
            format: WireFormat::Openai,
            key_env: key_env.to_string(),
            model: "its-model".to_string(),
            ..ApiModel::default()
        }
    }

    /// **A FAILED API TURN GOES TO ANOTHER API FIRST** (the owner, 2026-11-27): the operator's `api_fallback` in order,
    /// a pinned model kept (a router's free one), then every other API route whose key is set, each on its own model;
    /// never the lead on its own model, never a route without its key, never one twice.
    #[test]
    fn a_failed_api_turn_goes_to_the_chosen_fallback_then_the_other_apis() {
        let admin = AdminConfig {
            api_models: vec![route("paid", "PAID_KEY"), route("router", "ROUTER_KEY"), route("unkeyed", "NO_KEY")],
            api_fallback: vec![
                "router::free/model:free".to_string(),
                "paid".to_string(),
                "router::free/model:free".to_string(),
                "unkeyed".to_string(),
            ],
            ..AdminConfig::default()
        };
        let env = |name: &str| matches!(name, "PAID_KEY" | "ROUTER_KEY").then(|| "k".to_string());
        let standby: Vec<(String, String)> =
            api_standby_in("paid", "its-model", &admin, &env).into_iter().map(|s| (s.route, s.model)).collect();
        assert_eq!(
            standby,
            [
                ("router".to_string(), "free/model:free".to_string()),
                ("router".to_string(), "its-model".to_string()),
            ]
        );
        // No fallback set: every other keyed API route.
        let plain = AdminConfig { api_fallback: Vec::new(), ..admin };
        let routes: Vec<String> = api_standby_in("paid", "its-model", &plain, &env).into_iter().map(|s| s.route).collect();
        assert_eq!(routes, ["router"]);
    }
}
