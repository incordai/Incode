//! AN AGENT CLI'S CONTEXT, KEPT BY INCODE (the owner, 2026-11-27: incode runs the CLIs as models in `-p` mode, so
//! their context is incode's to control: keep the prompts, the model's words and its tools' names, never the calls,
//! their output or the thinking).
//!
//! A CLI resumes its own session each turn, which is cheap: measured against Claude Code 2.1.229, a fresh session
//! writes ~36k tokens of cache, a resumed one ~1.8k ([`super::AgentBackend::run_turn`]). So a CLI keeps resuming
//! while its context is small. Meanwhile incode keeps each turn folded: the prompt, the words of the answer and the
//! tools it used by name. Once the CLI's context passes [`DEFAULT_FOLD_AT_PERCENT`] of its window (admin.json
//! `cli_fold_at_percent`; 0 never folds), the next turn starts a fresh session, its prompt carrying the folded
//! history ahead of what was asked: one fresh session then, in place of every old tool call the CLI was carrying.
//! The owner chose this over a fresh session every turn (2026-11-27). The API route folds its own conversation
//! ([`super::compact::fold_tool_turns`]); this is the same rule for a CLI. Wrapped around every session's CLI backend
//! by `cli::route_backend`.

use super::{AgentBackend, AgentError, AgentEvent, TurnOutcome};

/// How full a CLI's context may get, in percent of its window, before the next turn starts fresh on the folded history.
pub const DEFAULT_FOLD_AT_PERCENT: u64 = 50;

/// The window assumed for a CLI that reports its tokens but not its window (Codex, Antigravity).
const ASSUMED_WINDOW: u64 = super::compact::DEFAULT_CONTEXT_WINDOW;

/// One finished turn, folded: what was asked, the words of the answer, the tools used as their cards name them
/// ([`super::compact::tool_label`]), and the plan as the turn left it ([`super::compact::plan_line`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Folded {
    prompt: String,
    answer: String,
    tools: Vec<String>,
    plan: Option<String>,
}

/// A CLI backend whose context incode keeps (see the module).
pub struct FoldingCli {
    inner: Box<dyn AgentBackend>,
    history: Vec<Folded>,
    fold_at_percent: u64,
    /// The next turn starts a fresh session on the folded history.
    fresh_next: bool,
}

impl FoldingCli {
    /// `inner`, folded once its context passes `fold_at_percent` of its window; 0 never folds.
    #[must_use]
    pub fn new(inner: Box<dyn AgentBackend>, fold_at_percent: u64) -> Self {
        Self { inner, history: Vec::new(), fold_at_percent, fresh_next: false }
    }

    /// The setting from admin.json, else the default.
    #[must_use]
    pub fn from_settings(inner: Box<dyn AgentBackend>) -> Self {
        let at = crate::admin::AdminConfig::load_default().cli_fold_at_percent.unwrap_or(DEFAULT_FOLD_AT_PERCENT);
        Self::new(inner, at)
    }
}

/// The prompt a fresh session starts with: the folded history, then what is asked now. Pure.
fn seeded_prompt(history: &[Folded], prompt: &str) -> String {
    let mut out = String::from(
        "[Earlier in this conversation, kept short: each request, the answer's words and the tools used by name. \
         The tools' output is not kept; use a tool again for anything you need from it.]\n",
    );
    for turn in history {
        out.push_str("\nUser: ");
        out.push_str(turn.prompt.trim());
        out.push_str("\nAssistant: ");
        out.push_str(turn.answer.trim());
        if !turn.tools.is_empty() {
            if !turn.answer.trim().is_empty() {
                out.push(' ');
            }
            out.push_str(&format!("[tools used: {}]", turn.tools.join(", ")));
        }
        if let Some(plan) = &turn.plan {
            out.push(' ');
            out.push_str(plan);
        }
        out.push('\n');
    }
    out.push_str("\n[Now]\n");
    out.push_str(prompt);
    out
}

/// What one turn's events say: the answer's words, the tools used by name, and how full the context got
/// (`(used, window)`: the CLI's own report, else the last tokens it read against [`ASSUMED_WINDOW`]).
#[derive(Debug, Default)]
struct Heard {
    deltas: String,
    texts: Vec<String>,
    tools: Vec<String>,
    plan: Option<String>,
    window: Option<(u64, u64)>,
    read: Option<u64>,
}

impl Heard {
    fn hear(&mut self, event: &AgentEvent) {
        match event {
            AgentEvent::TextDelta(text) => self.deltas.push_str(text),
            AgentEvent::Text(text) => self.texts.push(text.clone()),
            AgentEvent::ToolUse { name, input, .. } => {
                let input: serde_json::Value = serde_json::from_str(input).unwrap_or(serde_json::Value::Null);
                if let Some(plan) = super::compact::plan_line(&input) {
                    self.plan = Some(plan);
                    return;
                }
                let label = super::compact::tool_label(name, &input);
                if !self.tools.contains(&label) {
                    self.tools.push(label);
                }
            }
            AgentEvent::Context { used, size } => self.window = Some((*used, *size)),
            AgentEvent::Usage { input_tokens, cache_creation_tokens, cache_read_tokens, .. } => {
                self.read = Some(u64::from(*input_tokens) + u64::from(*cache_creation_tokens) + u64::from(*cache_read_tokens));
            }
            _ => {}
        }
    }

    fn answer(&self) -> String {
        if self.deltas.trim().is_empty() { self.texts.join("\n\n") } else { self.deltas.clone() }
    }

    /// How full the context got, in percent of its window; `None` when the CLI said nothing of it.
    fn percent_full(&self) -> Option<u64> {
        let (used, window) = self.window.or_else(|| self.read.map(|read| (read, ASSUMED_WINDOW)))?;
        (window > 0).then(|| used.saturating_mul(100) / window)
    }
}

impl AgentBackend for FoldingCli {
    fn id(&self) -> &str {
        self.inner.id()
    }

    fn run_turn(&mut self, prompt: &str, on_event: &mut dyn FnMut(&AgentEvent)) -> Result<TurnOutcome, AgentError> {
        let sent = if self.fresh_next && !self.history.is_empty() {
            self.inner.clear_session();
            crate::trace!("cli", "starting a fresh session on the folded history of {} turn(s)", self.history.len());
            seeded_prompt(&self.history, prompt)
        } else {
            prompt.to_string()
        };
        self.fresh_next = false;
        let mut heard = Heard::default();
        let outcome = self.inner.run_turn(&sent, &mut |event| {
            heard.hear(event);
            on_event(event);
        })?;
        // A turn that wrote no plan keeps the one before it: the plan stands until it is written again.
        let plan = heard.plan.clone().or_else(|| self.history.last().and_then(|t| t.plan.clone()));
        self.history.push(Folded { prompt: prompt.to_string(), answer: heard.answer(), tools: heard.tools.clone(), plan });
        if self.fold_at_percent > 0 && heard.percent_full().is_some_and(|p| p >= self.fold_at_percent) {
            self.fresh_next = true;
        }
        Ok(outcome)
    }

    fn enforces(&self) -> crate::guards::Enforcement {
        self.inner.enforces()
    }

    fn agent_failed(&self, outcome: &TurnOutcome) -> bool {
        self.inner.agent_failed(outcome)
    }

    fn system_context(&self) -> &[String] {
        self.inner.system_context()
    }

    fn ladder_for(&self, role: &str) -> Vec<String> {
        self.inner.ladder_for(role)
    }

    fn session_id(&self) -> Option<&str> {
        self.inner.session_id()
    }

    fn choose_model(&mut self, model: &str) {
        self.inner.choose_model(model);
    }

    fn set_effort(&mut self, effort: Option<&str>) {
        self.inner.set_effort(effort);
    }

    fn effort(&self) -> Option<&str> {
        self.inner.effort()
    }

    fn set_models(&mut self, candidates: &[String]) {
        self.inner.set_models(candidates);
    }

    fn set_extra_dirs(&mut self, dirs: Vec<std::path::PathBuf>) {
        self.inner.set_extra_dirs(dirs);
    }

    fn set_team_identity(&mut self, role: &str) {
        self.inner.set_team_identity(role);
    }

    fn deny_rules(&self) -> &[String] {
        self.inner.deny_rules()
    }

    fn set_cancel(&mut self, token: crate::runtime::cancel::CancelToken) {
        self.inner.set_cancel(token);
    }

    fn set_prompter(&mut self, prompter: std::sync::Arc<dyn crate::hooks::engine::Prompter>) {
        self.inner.set_prompter(prompter);
    }

    fn set_owner(&mut self, owner: std::sync::Arc<dyn crate::hooks::engine::Prompter>) {
        self.inner.set_owner(owner);
    }

    fn share_allowed_writes(&mut self, record: std::sync::Arc<crate::toolbox::AllowedWrites>) {
        self.inner.share_allowed_writes(record);
    }

    fn api_route(&self) -> Option<&crate::agent::api::Settings> {
        self.inner.api_route()
    }

    fn share_session_tools(&mut self, state: std::sync::Arc<crate::toolbox::SessionTools>) {
        self.inner.share_session_tools(state);
    }

    fn runs_tools_here(&self) -> bool {
        self.inner.runs_tools_here()
    }

    fn model(&self) -> Option<&str> {
        self.inner.model()
    }

    /// A new conversation: the folded history goes with the old one.
    fn clear_session(&mut self) {
        self.history.clear();
        self.fresh_next = false;
        self.inner.clear_session();
    }

    /// `/compact` on a CLI: incode's own fold, now — the next turn starts fresh on the folded history.
    fn compact(&mut self, instructions: &str) -> Option<Result<String, String>> {
        if let Some(done) = self.inner.compact(instructions) {
            return Some(done);
        }
        if self.history.is_empty() {
            return Some(Err("nothing to fold yet".to_string()));
        }
        self.fresh_next = true;
        Some(Ok(format!(
            "the next turn starts a fresh session on {} folded turn(s): the requests, the answers' words and the tools' names",
            self.history.len()
        )))
    }

    fn set_permission_mode(&mut self, mode: &str) {
        self.inner.set_permission_mode(mode);
    }

    /// Resuming another conversation: the folded history is this one's, not that one's.
    fn set_session_id(&mut self, session_id: &str) {
        self.history.clear();
        self.fresh_next = false;
        self.inner.set_session_id(session_id);
    }

    fn set_memory_session(&mut self, session: &str) {
        self.inner.set_memory_session(session);
    }

    fn end_code_edits(&mut self) {
        self.inner.end_code_edits();
    }

    fn set_system_context(&mut self, blocks: Vec<String>) {
        self.inner.set_system_context(blocks);
    }

    fn children(&self) -> Vec<(String, String)> {
        self.inner.children()
    }

    fn offered_tools(&self) -> Vec<String> {
        self.inner.offered_tools()
    }

    fn set_watch(&mut self, watch: std::sync::Arc<dyn crate::watch::Watch>) {
        self.inner.set_watch(watch);
    }

    fn attach_images(&mut self, images: Vec<crate::toolbox::Image>) -> Result<(), String> {
        self.inner.attach_images(images)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A CLI stand-in: it reports how full its context is, and records each prompt and whether it was resumed.
    struct Cli {
        prompts: std::sync::Arc<std::sync::Mutex<Vec<(String, bool)>>>,
        session: Option<String>,
        used: u64,
    }

    impl AgentBackend for Cli {
        fn id(&self) -> &str {
            "claude-code"
        }

        fn run_turn(&mut self, prompt: &str, on_event: &mut dyn FnMut(&AgentEvent)) -> Result<TurnOutcome, AgentError> {
            self.prompts.lock().unwrap().push((prompt.to_string(), self.session.is_some()));
            self.session = Some("s".into());
            on_event(&AgentEvent::Text("looking".into()));
            on_event(&AgentEvent::ToolUse { id: "1".into(), name: "Read".into(), input: r#"{"file_path":"src/a.rs","limit":40}"#.into() });
            on_event(&AgentEvent::ToolResult { id: "1".into(), output: "fn main() {}".into(), is_error: false });
            if prompt == "first" {
                on_event(&AgentEvent::ToolUse {
                    id: "2".into(),
                    name: "TodoWrite".into(),
                    input: r#"{"todos":[{"content":"read a.rs","status":"completed"},{"content":"fix the parser","status":"pending"}]}"#.into(),
                });
            }
            on_event(&AgentEvent::Text("done".into()));
            on_event(&AgentEvent::Context { used: self.used, size: 1_000 });
            Ok(TurnOutcome { session_id: "s".into(), stop_reason: "end_turn".into(), is_error: false, detail: None, served_by: Vec::new() })
        }

        fn session_id(&self) -> Option<&str> {
            self.session.as_deref()
        }

        fn clear_session(&mut self) {
            self.session = None;
        }
    }

    /// **A CLI RESUMES WHILE SMALL, THEN STARTS FRESH ON THE FOLDED HISTORY** (the owner, 2026-11-27): under the
    /// share it resumes its own session; past it, the next turn starts a fresh session whose prompt carries each
    /// earlier request, the answer's words and the tools by name, never a call's input or its output.
    #[test]
    fn a_cli_resumes_while_small_then_starts_fresh_on_the_folded_history() {
        let prompts = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut cli = FoldingCli::new(Box::new(Cli { prompts: prompts.clone(), session: None, used: 100 }), 50);
        let mut quiet = |_: &AgentEvent| {};
        cli.run_turn("first", &mut quiet).expect("turn");
        cli.run_turn("second", &mut quiet).expect("turn");
        {
            let sent = prompts.lock().unwrap();
            assert_eq!(sent[1], ("second".to_string(), true), "small: resumed, sent as asked");
        }

        // The CLI reports 60% full: the turn after this one starts fresh.
        cli.inner = Box::new(Cli { prompts: prompts.clone(), session: Some("s".into()), used: 600 });
        cli.run_turn("third", &mut quiet).expect("turn");
        cli.run_turn("fourth", &mut quiet).expect("turn");
        let sent = prompts.lock().unwrap();
        let (fourth, resumed) = &sent[3];
        assert!(!resumed, "past the share: a fresh session");
        assert!(
            fourth.contains(
                "User: first\nAssistant: looking\n\ndone [tools used: Read src/a.rs] \
                 [plan: done: read a.rs | next: fix the parser]"
            ),
            "{fourth}"
        );
        assert!(
            fourth.contains("User: third\nAssistant: looking\n\ndone [tools used: Read src/a.rs] [plan: done: read a.rs | next: fix the parser]"),
            "the plan stands until it is written again: {fourth}"
        );
        assert!(fourth.ends_with("[Now]\nfourth"), "{fourth}");
        assert!(!fourth.contains("fn main") && !fourth.contains("limit"), "no output, nor the rest of a call's input: {fourth}");
    }

    /// 0 never folds; a new or resumed conversation forgets the folded history of the old one.
    #[test]
    fn zero_never_folds_and_a_new_conversation_forgets_the_old_history() {
        let prompts = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut cli = FoldingCli::new(Box::new(Cli { prompts: prompts.clone(), session: None, used: 900 }), 0);
        let mut quiet = |_: &AgentEvent| {};
        cli.run_turn("a", &mut quiet).expect("turn");
        cli.run_turn("b", &mut quiet).expect("turn");
        assert_eq!(prompts.lock().unwrap()[1], ("b".to_string(), true));

        let mut folding = FoldingCli::new(Box::new(Cli { prompts: prompts.clone(), session: None, used: 900 }), 50);
        folding.run_turn("x", &mut quiet).expect("turn");
        folding.set_session_id("other");
        assert!(folding.history.is_empty() && !folding.fresh_next);
    }
}
