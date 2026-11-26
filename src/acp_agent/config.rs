//! The session's pickers: which agent serves the turns, and which role's
//! model the next turn asks for — `configOptions` in `session/new` and
//! `session/load`, changed with `session/set_config_option`, and re-sent as
//! `config_option_update` whenever they change for any other reason (a
//! standby that took over, a model the agent settled on).
//!
//! # Where the truth is
//!
//! The client's choice is kept here, on the reader, so `set_config_option`
//! is answered at once — like `set_mode`, it applies from the next turn. The
//! session's thread applies it before that turn (or at once when it is
//! idle) and reports the model the turn will actually ask for.

use agent_client_protocol_schema::v1 as acp;

use super::transport::Outbox;
use super::{Held, Shared};

/// The agent select's id.
pub(super) const AGENT: &str = "agent";
/// The role select's id.
pub(super) const ROLE: &str = "role";
/// The model select's id: the exact model the client pins for the agent it
/// picked, over the role's. Its values are the client's to name (the owner's
/// app lists each agent CLI's own models); [`DEFAULT_MODEL`] goes back to the
/// role's routing.
pub(super) const MODEL: &str = "model";
/// The model select's value for "no pinned model: the role decides".
pub(super) const DEFAULT_MODEL: &str = "default";
/// The longest model id a client may pin.
const MODEL_ID_MAX: usize = 200;
/// The effort select's id: how hard the model thinks, as each agent's tool takes it (agent/backend.rs `set_effort`).
pub(super) const EFFORT: &str = "effort";
/// The effort select's value for "the agent's own default".
pub(super) const DEFAULT_EFFORT: &str = "default";
/// The effort levels offered, lowest first: the levels the CLIs name (claude `--effort`, codex
/// `model_reasoning_effort`, agy's model-id suffixes). A route that cannot take a level runs at its own default.
pub(super) const EFFORT_LEVELS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];

/// The role a session opens on: the one `prepare_session` routes the
/// session's model by.
pub(super) const OPENING_ROLE: &str = "plan";

/// One agent a client may pick.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Pick {
    pub(super) id: String,
    pub(super) name: String,
    /// What the agent's backend calls itself may be its command (`agy`)
    /// rather than its catalogue id.
    pub(super) command: String,
    /// The heading it is listed under (`Claude Code CLI`, the operator's `Anthropic API`, …):
    /// [`crate::agent::catalogue::Catalogue::listing_of`].
    pub(super) group: String,
}

/// What the pickers offer, and what is chosen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Choices {
    /// The usable agents, in catalogue order.
    pub(super) agents: Vec<Pick>,
    /// Each known role, with the operator's models for it.
    pub(super) roles: Vec<(String, Vec<String>)>,
    /// The agent chosen — for the next turn, until it is applied.
    pub(super) agent: String,
    /// The role chosen.
    pub(super) role: String,
    /// The model the next turn asks for, as the session last reported it.
    pub(super) model: Option<String>,
    /// The model the client pinned, over the role's; `None` lets the role decide.
    pub(super) pinned: Option<String>,
    /// The effort the client picked; `None` is the agent's own default.
    pub(super) effort: Option<String>,
}

/// A model id a client may pin: what an agent CLI takes after `--model`, so
/// nothing that could read as another flag or argument.
fn pinnable_model(value: &str) -> Result<String, String> {
    let id = value.trim();
    let well_formed = !id.is_empty()
        && id.len() <= MODEL_ID_MAX
        && !id.starts_with('-')
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/' | ':' | '@' | '[' | ']'));
    if well_formed {
        Ok(id.to_string())
    } else {
        Err(format!("`{value}` is not a model id this agent can pin"))
    }
}

impl Choices {
    /// The agent whose backend calls itself `backend_id`.
    pub(super) fn agent_for_backend(&self, backend_id: &str) -> Option<&Pick> {
        self.agents
            .iter()
            .find(|pick| pick.id == backend_id || pick.command == backend_id)
    }

    /// Record a client's choice. `Err` names what is offered.
    pub(super) fn choose(&mut self, config_id: &str, value: &str) -> Result<(), String> {
        match config_id {
            AGENT => {
                if !self.agents.iter().any(|pick| pick.id == value) {
                    return Err(format!(
                        "`{value}` is not an agent this session can use: {}",
                        self.agents
                            .iter()
                            .map(|pick| pick.id.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    ));
                }
                self.agent = value.to_string();
                Ok(())
            }
            ROLE => {
                if !self.roles.iter().any(|(role, _)| role == value) {
                    return Err(format!(
                        "`{value}` is not a role: {}",
                        crate::roles::KNOWN_ROLES.join(", ")
                    ));
                }
                self.role = value.to_string();
                Ok(())
            }
            MODEL => {
                self.pinned = if value.trim() == DEFAULT_MODEL {
                    None
                } else {
                    Some(pinnable_model(value)?)
                };
                Ok(())
            }
            EFFORT => {
                let level = value.trim().to_ascii_lowercase();
                self.effort = if level == DEFAULT_EFFORT {
                    None
                } else if EFFORT_LEVELS.contains(&level.as_str()) {
                    Some(level)
                } else {
                    return Err(format!(
                        "`{value}` is not an effort: {DEFAULT_EFFORT}, {}",
                        EFFORT_LEVELS.join(", ")
                    ));
                };
                Ok(())
            }
            other => Err(format!(
                "`{other}` is not an option this agent offers: {AGENT}, {ROLE}, {MODEL}, {EFFORT}"
            )),
        }
    }

    /// The options, in the protocol's shape.
    pub(super) fn options(&self) -> Vec<acp::SessionConfigOption> {
        // Under their headings, in catalogue order (the owner, 2026-11-26: CLI and API models titled apart).
        let mut agents: Vec<acp::SessionConfigSelectGroup> = Vec::new();
        for pick in &self.agents {
            let option = acp::SessionConfigSelectOption::new(pick.id.clone(), pick.name.clone())
                .description(format!("`{}` in incode's agent catalogue", pick.id));
            match agents.iter_mut().find(|group| group.name == pick.group) {
                Some(group) => group.options.push(option),
                None => agents.push(acp::SessionConfigSelectGroup::new(
                    group_id(&pick.group),
                    pick.group.clone(),
                    vec![option],
                )),
            }
        }
        let roles: Vec<acp::SessionConfigSelectOption> = self
            .roles
            .iter()
            .map(|(role, models)| {
                let said = if models.is_empty() {
                    "No model assigned: the agent's own model for this kind of work".to_string()
                } else {
                    format!("Assigned: {}", models.join(" > "))
                };
                acp::SessionConfigSelectOption::new(role.clone(), capitalised(role))
                    .description(said)
            })
            .collect();
        let model = self.model.as_deref().map_or_else(
            || "the agent's own default".to_string(),
            |m| format!("`{m}`"),
        );
        let mut models = vec![acp::SessionConfigSelectOption::new(
            DEFAULT_MODEL,
            "The role's model",
        )
        .description("No pinned model: the role routes the turn's model")];
        if let Some(pinned) = &self.pinned {
            models.push(acp::SessionConfigSelectOption::new(pinned.clone(), pinned.clone()));
        }
        let pinned = self.pinned.clone().unwrap_or_else(|| DEFAULT_MODEL.to_string());
        let mut efforts = vec![acp::SessionConfigSelectOption::new(DEFAULT_EFFORT, "Default")
            .description("The agent's own effort")];
        efforts.extend(EFFORT_LEVELS.iter().map(|level| {
            let name = if *level == "xhigh" { "XHigh".to_string() } else { capitalised(level) };
            acp::SessionConfigSelectOption::new(*level, name)
        }));
        let effort = self.effort.clone().unwrap_or_else(|| DEFAULT_EFFORT.to_string());
        vec![
            acp::SessionConfigOption::select(AGENT, "Agent", self.agent.clone(), agents)
                .description(
                    "The agent that serves this session's turns, from the next turn. Another \
                     agent starts a fresh conversation there; incode's tools, guards and memory \
                     stay the same.",
                ),
            acp::SessionConfigOption::select(ROLE, "Role", self.role.clone(), roles)
                .description(format!(
                    "Which kind of work the next turn is, which decides its model. The next \
                     turn asks for {model}."
                ))
                .category(acp::SessionConfigOptionCategory::Model),
            acp::SessionConfigOption::select(MODEL, "Model", pinned, models)
                .description(
                    "The exact model the picked agent runs, over the role's, from the next turn. \
                     Any model that agent's own CLI takes may be named; `default` lets the role \
                     decide.",
                )
                .category(acp::SessionConfigOptionCategory::Model),
            acp::SessionConfigOption::select(EFFORT, "Effort", effort, efforts)
                .description(
                    "How hard the model thinks, from the next turn, passed the way the picked agent \
                     takes it; one it cannot take runs at its own default.",
                )
                .category(acp::SessionConfigOptionCategory::ThoughtLevel),
        ]
    }
}

/// The pickers a session opens with: the catalogue's usable agents, the lead
/// chosen, and the role its model was routed by.
pub(super) fn opening(
    settings: &super::commands::Settings,
    roles: &crate::roles::RoleTable,
    model: Option<&str>,
) -> Choices {
    let agents = settings
        .catalogue
        .usable_chain(None)
        .unwrap_or_default()
        .into_iter()
        .map(|agent| {
            let (group, model) = settings
                .catalogue
                .listing_of(&agent.id)
                .map(|(group, model)| (group.to_string(), model.map(str::to_string)))
                .unwrap_or_else(|| (format!("{} CLI", agent.display_name), None));
            // An API agent is named by its model, which is what a person picks it for.
            let name = match model {
                Some(model) => format!("{} · {model}", agent.id),
                None => agent.display_name,
            };
            Pick {
                id: agent.id,
                name,
                command: agent.command,
                group,
            }
        })
        .collect();
    Choices {
        agents,
        roles: crate::roles::KNOWN_ROLES
            .iter()
            .map(|role| ((*role).to_string(), roles.candidates_for(role).to_vec()))
            .collect(),
        agent: settings.lead.id.clone(),
        role: OPENING_ROLE.to_string(),
        model: model.map(str::to_string),
        pinned: None,
        effort: None,
    }
}

/// Apply what the client picked, on the session's thread, before a turn — or
/// at once when it is idle. A new agent is built the way the session's own
/// was and switched in; the role then routes its model.
pub(super) fn apply(
    held: &mut Held,
    shared: &Shared,
    outbox: &Outbox,
    session_id: &acp::SessionId,
) {
    let Some(wanted) = shared.choices().clone() else {
        return;
    };
    let mut switched = false;
    if wanted.agent != held.lead {
        let agent = held
            .settings
            .catalogue
            .usable_chain(None)
            .unwrap_or_default()
            .into_iter()
            .find(|agent| agent.id == wanted.agent);
        match agent {
            Some(agent) => {
                let backend = (held.build)(&agent);
                held.session.switch_backend(backend);
                crate::trace!("acp", "agent switched to {} for the next turn", agent.id);
                held.lead = agent.id.clone();
                held.settings.lead = agent;
                switched = true;
            }
            // No longer usable since it was offered: the picker goes back to
            // the agent that is really serving.
            None => {
                if let Some(choices) = shared.choices().as_mut() {
                    choices.agent.clone_from(&held.lead);
                }
            }
        }
    }
    if switched || wanted.role != held.role || wanted.pinned != held.pinned {
        // A pinned model wins over the role's; a new agent is told it again.
        let model = match &wanted.pinned {
            // A model the client named outright, as `-m` and `/model` are: any id the service offers (an API route
            // takes it as written; a CLI checks it against its own list). Through `set_models` a role table's
            // candidate rule dropped every model of the service but its two defaults (the owner's Mac, 2026-11-27:
            // an OpenRouter free model picked in a chat was sent as the paid default and refused 402).
            Some(pinned) => {
                held.session.choose_model(pinned);
                held.session.model().map(str::to_string)
            }
            None => held
                .session
                .use_role(&held.roles, &wanted.role)
                .map(str::to_string),
        };
        crate::trace!(
            "acp",
            "role {} pinned {:?} -> {model:?}",
            wanted.role,
            wanted.pinned
        );
        held.role = wanted.role;
        held.pinned = wanted.pinned;
    }
    // The effort, again on a new agent: its backend starts at its own default.
    if switched || wanted.effort != held.effort {
        held.session.set_effort(wanted.effort.as_deref());
        crate::trace!("acp", "effort {:?}", wanted.effort);
        held.effort = wanted.effort;
    }
    report(held, shared, outbox, session_id);
}

/// Tell the client the pickers again when they changed for a reason other
/// than its own request: the agent that serves the session is now another
/// (a standby took over), or the model the next turn asks for moved.
pub(super) fn report(
    held: &mut Held,
    shared: &Shared,
    outbox: &Outbox,
    session_id: &acp::SessionId,
) {
    let options = {
        let mut guard = shared.choices();
        let Some(choices) = guard.as_mut() else {
            return;
        };
        let serving = choices
            .agent_for_backend(held.session.backend_id())
            .map(|pick| pick.id.clone());
        if let Some(serving) = serving {
            if serving != held.lead {
                held.lead.clone_from(&serving);
                choices.agent = serving;
            }
        }
        choices.model = held.session.model().map(str::to_string);
        choices.options()
    };
    if options != held.shown {
        outbox.notify(
            acp::CLIENT_METHOD_NAMES.session_update,
            acp::SessionNotification::new(
                session_id.clone(),
                acp::SessionUpdate::ConfigOptionUpdate(acp::ConfigOptionUpdate::new(
                    options.clone(),
                )),
            ),
        );
        held.shown = options;
    }
}

/// A heading's id: its words in lower case, joined by `-` (`Claude Code CLI` is `claude-code-cli`).
fn group_id(title: &str) -> String {
    title
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_ascii_lowercase)
        .collect::<Vec<_>>()
        .join("-")
}

fn capitalised(word: &str) -> String {
    let mut chars = word.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn choices() -> Choices {
        Choices {
            agents: vec![
                Pick {
                    id: "claude-code".to_string(),
                    name: "Claude Code".to_string(),
                    command: "claude".to_string(),
                    group: "Claude Code CLI".to_string(),
                },
                Pick {
                    id: "antigravity".to_string(),
                    name: "Antigravity".to_string(),
                    command: "agy".to_string(),
                    group: "Antigravity CLI".to_string(),
                },
                Pick {
                    id: "anthropic".to_string(),
                    name: "anthropic · claude-opus-5-5".to_string(),
                    command: "anthropic".to_string(),
                    group: "Anthropic API".to_string(),
                },
            ],
            roles: crate::roles::KNOWN_ROLES
                .iter()
                .map(|r| ((*r).to_string(), Vec::new()))
                .collect(),
            agent: "claude-code".to_string(),
            role: OPENING_ROLE.to_string(),
            model: None,
            pinned: None,
            effort: None,
        }
    }

    /// The shape the owner's app reads: a flat option list per select,
    /// `currentValue` a string.
    #[test]
    fn the_options_are_flat_selects_the_app_reads() {
        let encoded = serde_json::to_value(choices().options()).expect("encodes");
        assert_eq!(encoded[0]["id"], "agent", "{encoded}");
        assert_eq!(encoded[0]["type"], "select", "{encoded}");
        assert_eq!(encoded[0]["currentValue"], "claude-code", "{encoded}");
        // The agents under their headings (the owner, 2026-11-26: CLI and API models titled apart).
        let groups = &encoded[0]["options"];
        assert_eq!(groups[0]["name"], "Claude Code CLI", "{encoded}");
        assert_eq!(groups[0]["group"], "claude-code-cli", "{encoded}");
        assert_eq!(groups[0]["options"][0]["value"], "claude-code", "{encoded}");
        assert_eq!(groups[1]["name"], "Antigravity CLI", "{encoded}");
        assert_eq!(groups[1]["options"][0]["value"], "antigravity", "{encoded}");
        assert_eq!(groups[2]["name"], "Anthropic API", "{encoded}");
        assert_eq!(groups[2]["options"][0]["name"], "anthropic · claude-opus-5-5", "{encoded}");
        assert_eq!(encoded[1]["id"], "role", "{encoded}");
        assert_eq!(encoded[1]["currentValue"], "plan", "{encoded}");
        assert_eq!(
            encoded[1]["options"].as_array().map(Vec::len),
            Some(crate::roles::KNOWN_ROLES.len()),
            "{encoded}"
        );
    }

    /// The effort picker (the owner, 2026-11-27: Incode's models had no high/low while every CLI's had): a level
    /// the CLIs name, or `default` for the agent's own; anything else is refused with the levels offered.
    #[test]
    fn the_effort_is_a_level_or_the_default() {
        let mut picks = choices();
        assert!(picks.choose(EFFORT, "High").is_ok());
        assert_eq!(picks.effort.as_deref(), Some("high"));
        let err = picks.choose(EFFORT, "turbo").unwrap_err();
        assert!(err.contains("low") && err.contains("max"), "{err}");
        assert_eq!(picks.effort.as_deref(), Some("high"), "a refused value leaves the choice as it was");
        let option = picks.options().into_iter().find(|o| o.id.to_string() == EFFORT).expect("the effort select");
        let shown = serde_json::to_value(&option).expect("serializes");
        assert_eq!(shown["currentValue"], "high");
        assert!(picks.choose(EFFORT, DEFAULT_EFFORT).is_ok());
        assert_eq!(picks.effort, None);
    }

    #[test]
    fn only_what_is_offered_can_be_chosen() {
        let mut picks = choices();
        assert!(picks.choose(AGENT, "antigravity").is_ok());
        assert!(picks.choose(AGENT, "not-installed").is_err());
        assert!(picks.choose(ROLE, "explore").is_ok());
        assert!(picks.choose(ROLE, "wizard").is_err());
        assert!(picks.choose("speed", "x").is_err());
        assert_eq!(picks.agent, "antigravity");
        assert_eq!(picks.role, "explore");
        assert_eq!(
            picks.agent_for_backend("agy").map(|p| p.id.as_str()),
            Some("antigravity")
        );
    }

    /// The owner's app pins each agent CLI's own model: any id that CLI takes,
    /// never one that reads as a flag; `default` hands the choice back to the role.
    #[test]
    fn a_model_is_pinned_over_the_role_and_default_unpins_it() {
        let mut picks = choices();
        assert!(picks.choose(MODEL, "claude-opus-5-5").is_ok());
        assert_eq!(picks.pinned.as_deref(), Some("claude-opus-5-5"));
        let encoded = serde_json::to_value(picks.options()).expect("encodes");
        assert_eq!(encoded[2]["id"], "model", "{encoded}");
        assert_eq!(encoded[2]["currentValue"], "claude-opus-5-5", "{encoded}");
        assert_eq!(encoded[2]["options"][1]["value"], "claude-opus-5-5", "{encoded}");
        assert!(picks.choose(MODEL, "anthropic/claude-sonnet-5.5").is_ok());
        for bad in ["--dangerously-skip-permissions", "a b", "", "x;rm"] {
            assert!(picks.choose(MODEL, bad).is_err(), "{bad}");
        }
        assert_eq!(picks.pinned.as_deref(), Some("anthropic/claude-sonnet-5.5"));
        assert!(picks.choose(MODEL, DEFAULT_MODEL).is_ok());
        assert_eq!(picks.pinned, None);
        let encoded = serde_json::to_value(picks.options()).expect("encodes");
        assert_eq!(encoded[2]["currentValue"], "default", "{encoded}");
    }
}
