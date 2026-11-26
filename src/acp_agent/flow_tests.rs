//! The pickers, the client's MCP servers, `/run` as a plan, and loading a
//! session — each driven by a fake ACP client over a real pipe.

use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::run::LedgerRuns;
use super::tests::{client, prompt_in, text_of, updates_of, Behaviour, Client, Script};
use super::transport;
use crate::permissions::PermissionMode;
use crate::runtime::cancel::CancelToken;

/// How long the fake ledger worker waits for a cancel before finishing on
/// its own — shorter than a test's own wait, so a cancel that never lands
/// shows up as the wrong answer rather than a hang.
const WORKER_PATIENCE: Duration = Duration::from_secs(8);

/// `/run` for the fake sessions: the ledger in the workspace, worked by
/// [`WaitingWorker`] through the same stop watch, loop and report the REPL's
/// `/run` uses.
pub(super) struct FakeRuns;

impl LedgerRuns for FakeRuns {
    fn run(
        &mut self,
        workspace: &Path,
        cancel: &CancelToken,
        _mode: PermissionMode,
        progress: &mut dyn crate::runner::Progress,
    ) {
        let mut ledger = match crate::ledger::Ledger::load(workspace) {
            Ok(ledger) => ledger,
            Err(e) => return crate::cli::render::print_error(&e),
        };
        let _stop = crate::cli::run_ledger::watch_for_stop(cancel, workspace);
        let mut worker = WaitingWorker {
            cancel: cancel.clone(),
            first: true,
        };
        let outcome = crate::cli::run_ledger::work(
            &mut ledger,
            crate::cli::run_ledger::Crew {
                worker: &mut worker,
                owner: &mut crate::runner::NoOwner,
                journal: &mut crate::runner::NoJournal,
                replanner: &mut crate::runner::NoReplan,
                goals: &mut crate::runner::NoGoals,
                lanes: &crate::runner::NoLanes,
            },
            workspace,
            &mut crate::budget::Budget::default(),
            cancel,
            progress,
        );
        crate::cli::run_ledger::report(&outcome, &ledger, workspace);
    }
}

/// Its first task lasts until the run is cancelled (bounded); every other
/// task is done at once.
struct WaitingWorker {
    cancel: CancelToken,
    first: bool,
}

impl crate::runner::TaskWorker for WaitingWorker {
    fn work(&mut self, task: &crate::ledger::Task) -> Result<String, String> {
        if std::mem::take(&mut self.first) {
            let deadline = Instant::now() + WORKER_PATIENCE;
            while !self.cancel.is_cancelled() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        Ok(format!("worked {}", task.id))
    }
}

fn result_of(reply: &Value) -> &Value {
    assert!(reply.get("error").is_none(), "{reply}");
    &reply["result"]
}

/// The select with `id` among `options`.
fn option<'a>(options: &'a Value, id: &str) -> &'a Value {
    options
        .as_array()
        .and_then(|all| all.iter().find(|o| o["id"] == id))
        .unwrap_or_else(|| panic!("no `{id}` option in {options}"))
}

fn new_session(client: &mut Client, cwd: &Path, servers: Value) -> (String, Value) {
    let reply = client.call("session/new", json!({"cwd": cwd, "mcpServers": servers}));
    let result = result_of(&reply).clone();
    let id = result["sessionId"].as_str().expect("an id").to_string();
    (id, result)
}

/// **THE AGENT PICKER CHANGES WHO SERVES THE NEXT TURN.** `session/new`
/// offers the catalogue's usable agents and the roles; picking `codex` is
/// answered at once with the options as they now stand, and the next turn
/// is served by the agent picked — in this session, not the next one.
#[test]
fn a_picked_agent_serves_the_next_turn_of_this_session() {
    let script = Script::new(Behaviour::Named);
    let mut client = Client::start(
        script.clone(),
        PermissionMode::WorkspaceWrite,
        transport::MAX_LINE_BYTES,
    );
    let dir = tempfile::tempdir().expect("ws");
    let (session, opened) = new_session(&mut client, dir.path(), json!([]));
    let agent = option(&opened["configOptions"], "agent");
    assert_eq!(agent["type"], "select", "{agent}");
    assert_eq!(agent["currentValue"], "claude-code", "{agent}");
    // Grouped under their headings; each agent once, in catalogue order.
    let offered: Vec<&str> = agent["options"]
        .as_array()
        .expect("groups")
        .iter()
        .flat_map(|group| group["options"].as_array().expect("options").iter())
        .filter_map(|o| o["value"].as_str())
        .collect();
    assert_eq!(offered, ["claude-code", "codex"], "{agent}");
    let role = option(&opened["configOptions"], "role");
    assert_eq!(role["currentValue"], "plan", "{role}");

    let (said, _) = prompt_in(&mut client, &session, "who is there");
    assert!(
        text_of(&said).contains("served by claude-code"),
        "{said:#?}"
    );

    let set = client.call(
        "session/set_config_option",
        json!({"sessionId": session, "configId": "agent", "value": "codex"}),
    );
    let now = option(&result_of(&set)["configOptions"], "agent").clone();
    assert_eq!(now["currentValue"], "codex", "{set}");

    let refused = client.call(
        "session/set_config_option",
        json!({"sessionId": session, "configId": "agent", "value": "not-installed"}),
    );
    assert_eq!(refused["error"]["code"], -32602, "{refused}");

    let (said, reply) = prompt_in(&mut client, &session, "who is there now");
    assert_eq!(reply["result"]["stopReason"], "end_turn", "{reply}");
    assert!(text_of(&said).contains("served by codex"), "{said:#?}");
    let ran = script.ran.lock().expect("ran").clone();
    assert!(
        ran.last().is_some_and(|r| r.starts_with("codex ")),
        "{ran:?}"
    );
    // The mode the session runs under reached the agent switched in.
    assert_eq!(
        script
            .modes
            .lock()
            .expect("modes")
            .last()
            .map(String::as_str),
        Some(PermissionMode::WorkspaceWrite.agent_mode())
    );
    client.close();
}

/// **THE ROLE PICKER DECIDES THE NEXT TURN'S MODEL, AND THE CLIENT IS
/// TOLD.** `explore` is assigned `small-model` in the session's role table;
/// once picked, the next turn asks for it, and a `config_option_update`
/// names it.
#[test]
fn a_picked_role_routes_the_next_turns_model() {
    let script = Script::new(Behaviour::Named);
    let mut client = Client::start(
        script.clone(),
        PermissionMode::WorkspaceWrite,
        transport::MAX_LINE_BYTES,
    );
    let dir = tempfile::tempdir().expect("ws");
    let (session, _) = new_session(&mut client, dir.path(), json!([]));
    let asked = client.request(
        "session/set_config_option",
        json!({"sessionId": session, "configId": "role", "value": "explore"}),
    );
    // Applied at once while the session is idle, so the session's update can
    // race the reply: what came before the reply is kept and looked at too.
    let (mut seen, set) = client.until_response(asked);
    assert_eq!(
        option(&result_of(&set)["configOptions"], "role")["currentValue"],
        "explore"
    );
    let (said, _) = prompt_in(&mut client, &session, "look around");
    assert!(
        text_of(&said).contains("on small-model"),
        "the turn after the pick runs on the role's model: {said:#?}"
    );
    seen.extend(said);
    let updates = updates_of(&seen);
    let told = updates
        .iter()
        .find(|u| u["sessionUpdate"] == "config_option_update")
        .unwrap_or_else(|| panic!("no config_option_update: {seen:#?}"));
    let role = option(&told["configOptions"], "role");
    assert!(
        role["description"]
            .as_str()
            .is_some_and(|d| d.contains("small-model")),
        "{role}"
    );
    client.close();
}

/// **A PINNED MODEL RUNS THE NEXT TURN, OVER THE ROLE'S.** The owner's app
/// lists every agent CLI's own models and pins the one picked; `default`
/// hands the choice back to the role.
#[test]
fn a_pinned_model_runs_the_next_turn_over_the_roles() {
    let script = Script::new(Behaviour::Named);
    let mut client = Client::start(
        script.clone(),
        PermissionMode::WorkspaceWrite,
        transport::MAX_LINE_BYTES,
    );
    let dir = tempfile::tempdir().expect("ws");
    let (session, opened) = new_session(&mut client, dir.path(), json!([]));
    assert_eq!(option(&opened["configOptions"], "model")["currentValue"], "default");
    let asked = client.request(
        "session/set_config_option",
        json!({"sessionId": session, "configId": "model", "value": "pinned-model-7"}),
    );
    let (_, set) = client.until_response(asked);
    assert_eq!(
        option(&result_of(&set)["configOptions"], "model")["currentValue"],
        "pinned-model-7"
    );
    let (said, _) = prompt_in(&mut client, &session, "look around");
    assert!(text_of(&said).contains("on pinned-model-7"), "{said:#?}");

    let refused = client.call(
        "session/set_config_option",
        json!({"sessionId": session, "configId": "model", "value": "--dangerously-skip-permissions"}),
    );
    assert_eq!(refused["error"]["code"], -32602, "{refused}");

    let asked = client.request(
        "session/set_config_option",
        json!({"sessionId": session, "configId": "role", "value": "explore"}),
    );
    let _ = client.until_response(asked);
    let asked = client.request(
        "session/set_config_option",
        json!({"sessionId": session, "configId": "model", "value": "default"}),
    );
    let _ = client.until_response(asked);
    let (said, _) = prompt_in(&mut client, &session, "look again");
    assert!(
        text_of(&said).contains("on small-model"),
        "unpinned, the role's model runs again: {said:#?}"
    );
    client.close();
}

/// **THE CLIENT'S STDIO MCP SERVER IS INCODE'S OWN TOOL.** Started with the
/// session, its tool is called through the Toolbox's gate — shown as
/// incode's own tool call — and refused once the session is read-only,
/// without reaching the server.
#[test]
fn a_clients_mcp_server_is_called_through_the_gate_and_refused_read_only() {
    let logs = tempfile::tempdir().expect("logs");
    let log = logs.path().join("calls.log");
    let spec = crate::toolbox::fake_server("fake", &log);
    let crate::toolbox::Transport::Stdio { command, args, env } = spec.transport else {
        panic!("the fake is a stdio server");
    };
    let server = json!({
        "name": spec.name,
        "command": command,
        "args": args,
        "env": env.iter().map(|(name, value)| json!({"name": name, "value": value})).collect::<Vec<_>>(),
    });
    called_through_the_gate_and_refused_read_only(server, "1 tool(s)", || {
        crate::toolbox::client_server_calls(&log).len()
    });
}

/// **THE CLIENT'S HTTP MCP SERVER IS INCODE'S OWN TOOL TOO** — the entry the
/// desktop app sends once `mcpCapabilities.http` is true: connected over
/// Streamable HTTP, called through the same gate, refused read-only.
#[test]
fn a_clients_http_mcp_server_is_called_through_the_gate_and_refused_read_only() {
    let fake = crate::toolbox::FakeHttp::start();
    let server = json!({
        "type": "http",
        "name": "fake",
        "url": fake.url,
        "headers": [{"name": "x-fake-token", "value": "t0ken-value"}],
    });
    called_through_the_gate_and_refused_read_only(server, "4 tool(s)", || fake.calls());
}

/// The text of every message from the client's next ones, read until one
/// says `wanted` — at most 20 messages.
fn said_until(client: &mut Client, wanted: &str) -> String {
    let mut said = String::new();
    for _ in 0..20 {
        let message = client.next();
        if let Some(text) = message["params"]["update"]["content"]["text"].as_str() {
            said.push_str(text);
        }
        if said.contains(wanted) {
            return said;
        }
    }
    panic!("never said {wanted:?}: {said}");
}

/// **THE MODEL IS TOLD WHICH SERVERS ARE STILL CONNECTING**, by name, and
/// told nothing when none is.
#[test]
fn the_model_is_told_which_servers_are_still_connecting() {
    assert_eq!(super::connecting_note(&[]), None);
    let note =
        super::connecting_note(&["incord-memory".to_string(), "web".to_string()]).expect("a note");
    assert!(note.contains("`incord-memory`, `web`"), "{note}");
    assert!(note.contains("still connecting"), "{note}");
}

/// **`session/new` DOES NOT WAIT FOR THE CLIENT'S MCP SERVERS.** A server
/// that takes 4 s to list its tools does not hold the answer; the client is
/// told it is connecting, then — once it has listed — its tools, and a later
/// turn calls one through the gate.
#[test]
fn session_new_answers_before_a_slow_server_has_listed_its_tools() {
    let logs = tempfile::tempdir().expect("logs");
    let log = logs.path().join("calls.log");
    let spec = crate::toolbox::slow_fake_server("fake", &log, 4000);
    let crate::toolbox::Transport::Stdio { command, args, env } = spec.transport else {
        panic!("the fake is a stdio server");
    };
    let server = json!({
        "name": spec.name,
        "command": command,
        "args": args,
        "env": env.iter().map(|(name, value)| json!({"name": name, "value": value})).collect::<Vec<_>>(),
    });
    let mut client = client(Behaviour::CallMcp);
    let dir = tempfile::tempdir().expect("ws");
    let asked = Instant::now();
    let id = client.request(
        "session/new",
        json!({"cwd": dir.path(), "mcpServers": [server]}),
    );
    let (_, reply) = client.until_response(id);
    let answered = asked.elapsed();
    assert!(
        answered < Duration::from_millis(3000),
        "session/new waited for the server: {answered:?}"
    );
    let session = result_of(&reply)["sessionId"]
        .as_str()
        .expect("id")
        .to_string();
    let said = said_until(&mut client, "MCP server `fake`: 1 tool(s)");
    assert!(said.contains("connecting in the background"), "{said}");
    assert!(
        asked.elapsed() >= Duration::from_secs(4),
        "listed before its delay"
    );

    let (streamed, reply) = prompt_in(&mut client, &session, "call the echo");
    assert_eq!(reply["result"]["stopReason"], "end_turn", "{reply}");
    let updates = updates_of(&streamed);
    let result = updates
        .iter()
        .find(|u| u["sessionUpdate"] == "tool_call_update" && u["toolCallId"] == "m1")
        .unwrap_or_else(|| panic!("no result: {streamed:#?}"));
    assert_eq!(result["status"], "completed", "{result}");
    assert_eq!(crate::toolbox::client_server_calls(&log).len(), 1);
    client.close();
}

/// A workspace whose `.mcp.json` names the fake server as `fake`, logging
/// its calls to `log`.
fn workspace_with_project_server(log: &Path) -> tempfile::TempDir {
    let spec = crate::toolbox::fake_server("fake", log);
    let crate::toolbox::Transport::Stdio { command, args, env } = spec.transport else {
        panic!("the fake is a stdio server");
    };
    let dir = tempfile::tempdir().expect("ws");
    let env: serde_json::Map<String, Value> = env
        .into_iter()
        .map(|(name, value)| (name, Value::String(value)))
        .collect();
    std::fs::write(
        dir.path().join(crate::mcp_config::PROJECT_FILE),
        json!({"mcpServers": {"fake": {"command": command, "args": args, "env": env}}}).to_string(),
    )
    .expect("write .mcp.json");
    dir
}

/// Open a session in a workspace whose `.mcp.json` names a server not yet
/// approved, and return the client, the session, the workspace and the
/// `session/request_permission` it was sent about the server — checked to
/// come after `session/new` was answered.
fn asked_about_a_project_server(log: &Path) -> (Client, String, tempfile::TempDir, Value) {
    let mut client = client(super::tests::Behaviour::CallMcp);
    let ws = workspace_with_project_server(log);
    let id = client.request("session/new", json!({"cwd": ws.path(), "mcpServers": []}));
    let (before, reply) = client.until_response(id);
    assert!(
        before
            .iter()
            .all(|m| m["method"] != "session/request_permission"),
        "asked before the session was answered: {before:#?}"
    );
    let session = result_of(&reply)["sessionId"]
        .as_str()
        .expect("id")
        .to_string();
    let asked = loop {
        let message = client.next();
        if message["method"] == "session/request_permission" {
            break message;
        }
    };
    let params = &asked["params"];
    assert_eq!(params["sessionId"], session, "{asked}");
    assert!(
        params["toolCall"]["title"]
            .as_str()
            .is_some_and(|t| t.contains("MCP server `fake`") && t.contains(".mcp.json")),
        "{asked}"
    );
    let kinds: Vec<&str> = params["options"]
        .as_array()
        .expect("options")
        .iter()
        .filter_map(|o| o["kind"].as_str())
        .collect();
    assert_eq!(
        kinds,
        ["allow_once", "allow_always", "reject_once"],
        "{asked}"
    );
    (client, session, ws, asked)
}

fn answer(client: &mut Client, asked: &Value, option: &str) {
    client.send_raw(
        &json!({"jsonrpc": "2.0", "id": asked["id"],
                "result": {"outcome": {"outcome": "selected", "optionId": option}}})
        .to_string(),
    );
}

/// Call `mcp__fake__echo` in `session` and say whether it ran.
fn echo_runs(client: &mut Client, session: &str) -> bool {
    let (streamed, reply) = prompt_in(client, session, "call the echo");
    assert_eq!(reply["result"]["stopReason"], "end_turn", "{reply}");
    updates_of(&streamed)
        .iter()
        .find(|u| u["sessionUpdate"] == "tool_call_update" && u["toolCallId"] == "m1")
        .is_some_and(|u| u["status"] == "completed")
}

fn approved(client: &Client, ws: &Path) -> bool {
    let file = crate::mcp_config::read(&ws.join(crate::mcp_config::PROJECT_FILE)).expect("read");
    crate::mcp_config::is_approved(client.data_dir(), "fake", &file.servers["fake"])
}

/// **A PROJECT'S SERVER IS ASKED ABOUT OVER ACP — ALLOW ONCE.** Once the
/// session is answered the client is asked; allowed once, the server
/// connects and its tool runs, and nothing is remembered.
#[test]
fn a_project_server_allowed_once_connects_and_is_not_remembered() {
    let logs = tempfile::tempdir().expect("logs");
    let log = logs.path().join("calls.log");
    let (mut client, session, ws, asked) = asked_about_a_project_server(&log);
    answer(&mut client, &asked, "allow");
    said_until(&mut client, "MCP server `fake`: 1 tool(s)");
    assert!(echo_runs(&mut client, &session));
    assert_eq!(crate::toolbox::client_server_calls(&log).len(), 1);
    assert!(!approved(&client, ws.path()), "allow once was remembered");
    client.close();
}

/// **ALLOW ALWAYS** connects it and remembers the approval as `incode mcp
/// approve` would: the next session starts it without asking.
#[test]
fn a_project_server_allowed_always_is_remembered() {
    let logs = tempfile::tempdir().expect("logs");
    let log = logs.path().join("calls.log");
    let (mut client, session, ws, asked) = asked_about_a_project_server(&log);
    answer(&mut client, &asked, "allow-always");
    said_until(&mut client, "MCP server `fake`: 1 tool(s)");
    assert!(echo_runs(&mut client, &session));
    assert!(
        approved(&client, ws.path()),
        "allow always was not remembered"
    );

    let id = client.request("session/new", json!({"cwd": ws.path(), "mcpServers": []}));
    client.until_response(id);
    let said = said_until(&mut client, "MCP server `fake`: 1 tool(s)");
    assert!(!said.contains("approve"), "{said}");
    client.close();
}

/// **REJECT** leaves it unstarted, says so, and remembers nothing.
#[test]
fn a_rejected_project_server_is_not_started() {
    let logs = tempfile::tempdir().expect("logs");
    let log = logs.path().join("calls.log");
    let (mut client, session, ws, asked) = asked_about_a_project_server(&log);
    answer(&mut client, &asked, "reject");
    said_until(&mut client, "was not approved and is not started");
    assert!(!echo_runs(&mut client, &session));
    assert!(crate::toolbox::client_server_calls(&log).is_empty());
    assert!(!approved(&client, ws.path()));
    client.close();
}

/// **A CLIENT THAT CANNOT ASK** — it answers "method not found" — gets what
/// `-t` gets: the server skipped, with the command that approves it.
#[test]
fn a_client_that_cannot_ask_leaves_the_project_server_skipped() {
    let logs = tempfile::tempdir().expect("logs");
    let log = logs.path().join("calls.log");
    let (mut client, _session, ws, asked) = asked_about_a_project_server(&log);
    client.send_raw(
        &json!({"jsonrpc": "2.0", "id": asked["id"],
                "error": {"code": -32601, "message": "method not found"}})
        .to_string(),
    );
    said_until(&mut client, "`incode mcp approve fake` approves it");
    assert!(!approved(&client, ws.path()));
    client.close();
}

/// Open a session handed `server` — a fake whose tools include `echo` —
/// call `mcp__fake__echo` through the gate, then again once read-only.
/// `calls` counts the calls that reached the server.
fn called_through_the_gate_and_refused_read_only(
    server: Value,
    listed: &str,
    calls: impl Fn() -> usize,
) {
    let mut client = client(Behaviour::CallMcp);
    let dir = tempfile::tempdir().expect("ws");
    let id = client.request(
        "session/new",
        json!({"cwd": dir.path(), "mcpServers": [server]}),
    );
    let (_, reply) = client.until_response(id);
    let session = result_of(&reply)["sessionId"]
        .as_str()
        .expect("id")
        .to_string();
    // The commands, that the server is connecting, then — from the
    // background — what it listed.
    let said = said_until(&mut client, &format!("MCP server `fake`: {listed}"));
    assert!(said.contains("connecting in the background"), "{said}");

    let (streamed, reply) = prompt_in(&mut client, &session, "call the echo");
    assert_eq!(reply["result"]["stopReason"], "end_turn", "{reply}");
    let updates = updates_of(&streamed);
    let result = updates
        .iter()
        .find(|u| u["sessionUpdate"] == "tool_call_update" && u["toolCallId"] == "m1")
        .unwrap_or_else(|| panic!("no result: {streamed:#?}"));
    assert_eq!(result["status"], "completed", "{result}");
    assert!(
        result.to_string().contains("echo: from the model"),
        "{result}"
    );
    assert_eq!(calls(), 1);

    let set = client.call(
        "session/set_mode",
        json!({"sessionId": session, "modeId": "read-only"}),
    );
    assert!(set.get("result").is_some(), "{set}");
    let (streamed, _) = prompt_in(&mut client, &session, "call it again");
    let updates = updates_of(&streamed);
    let refused = updates
        .iter()
        .find(|u| u["sessionUpdate"] == "tool_call_update" && u["toolCallId"] == "m1")
        .unwrap_or_else(|| panic!("no result: {streamed:#?}"));
    assert_eq!(refused["status"], "failed", "{refused}");
    assert!(refused.to_string().contains("read-only"), "{refused}");
    assert_eq!(calls(), 1, "a refused call reached the server");
    client.close();
}

/// A ledger of three tasks, each proved by a command that passes.
fn three_tasks(workspace: &Path) {
    let tasks = (1..=3)
        .map(|n| {
            crate::ledger::Task::new(format!("t-{n}"), format!("r-{n}"), format!("task {n}"))
                .with_verify(["cargo", "--version"])
        })
        .collect();
    crate::ledger::Ledger { version: 1, tasks }
        .save(workspace)
        .expect("ledger");
}

/// The plan entries of one `plan` update, as `(status, content)`.
fn entries(update: &Value) -> Vec<(String, String)> {
    update["entries"]
        .as_array()
        .expect("entries")
        .iter()
        .map(|e| {
            (
                e["status"].as_str().unwrap_or_default().to_string(),
                e["content"].as_str().unwrap_or_default().to_string(),
            )
        })
        .collect()
}

/// **`/run` IS A LIVE PLAN, AND A CANCEL STOPS IT.** One plan entry per
/// ledger task, the running one `in_progress`; the cancel lands when that
/// task ends, the plan shows 1 of 3 done, the run says why it stopped, and
/// the prompt answers `cancelled`.
#[test]
fn run_streams_the_ledger_as_a_plan_and_stops_when_cancelled() {
    let mut client = client(Behaviour::Stream);
    let dir = tempfile::tempdir().expect("ws");
    three_tasks(dir.path());
    let session = client.open_session(dir.path());
    let prompt = client.request(
        "session/prompt",
        json!({"sessionId": session, "prompt": [{"type": "text", "text": "/run"}]}),
    );
    let mut seen = Vec::new();
    // Until the first task is running.
    loop {
        let message = client.next();
        let update = &message["params"]["update"];
        let running = update["sessionUpdate"] == "plan"
            && entries(update)
                .first()
                .is_some_and(|(s, _)| s == "in_progress");
        seen.push(message);
        if running {
            break;
        }
    }
    let started = Instant::now();
    client.notify("session/cancel", json!({"sessionId": session}));
    let (rest, reply) = client.until_response(prompt);
    seen.extend(rest);
    assert_eq!(reply["result"]["stopReason"], "cancelled", "{reply}");
    assert!(
        started.elapsed() < WORKER_PATIENCE,
        "the cancel must stop the run, not wait it out: {:?}",
        started.elapsed()
    );

    let plans: Vec<Vec<(String, String)>> = updates_of(&seen)
        .into_iter()
        .filter(|u| u["sessionUpdate"] == "plan")
        .map(entries)
        .collect();
    let first = plans.first().expect("a plan");
    assert_eq!(first.len(), 3, "{plans:?}");
    assert!(
        first.iter().all(|(status, _)| status == "pending"),
        "{plans:?}"
    );
    assert_eq!(first[0].1, "task 1", "{plans:?}");
    let last = plans.last().expect("a plan");
    let statuses: Vec<&str> = last.iter().map(|(s, _)| s.as_str()).collect();
    assert_eq!(statuses, ["completed", "pending", "pending"], "{plans:?}");
    let said = text_of(&seen);
    assert!(said.contains("Stopped: cancelled."), "{said}");
    assert!(said.contains("1 completed, 1 attempt(s) made."), "{said}");
    client.close();
}

/// **A SESSION IS LOADED AGAIN: ITS HISTORY IS REPLAYED, AND ITS MODEL'S
/// CONVERSATION IS RESUMED WHERE THE AGENT HOLDS IT.** On the same agent the
/// conversation id is handed back; opened on another agent, the transcript is
/// carried into the next turn as context instead. `session/list` names both.
#[test]
fn a_loaded_session_replays_its_history_and_resumes_the_model() {
    let script = Script::new(Behaviour::Named);
    let mut client = Client::start(
        script.clone(),
        PermissionMode::WorkspaceWrite,
        transport::MAX_LINE_BYTES,
    );
    let dir = tempfile::tempdir().expect("ws");

    // One session on the lead, one moved to `codex` before its turn.
    let (kept, _) = new_session(&mut client, dir.path(), json!([]));
    let _ = prompt_in(&mut client, &kept, "remember the parser");
    let (moved, _) = new_session(&mut client, dir.path(), json!([]));
    let _ = client.call(
        "session/set_config_option",
        json!({"sessionId": moved, "configId": "agent", "value": "codex"}),
    );
    let _ = prompt_in(&mut client, &moved, "remember the lexer");
    for id in [&kept, &moved] {
        let closed = client.call("session/close", json!({"sessionId": id}));
        assert!(closed.get("result").is_some(), "{closed}");
    }

    let listed = client.call("session/list", json!({"cwd": dir.path()}));
    let titles: Vec<&str> = result_of(&listed)["sessions"]
        .as_array()
        .expect("sessions")
        .iter()
        .filter_map(|s| s["title"].as_str())
        .collect();
    assert!(titles.contains(&"remember the parser"), "{listed}");
    assert!(titles.contains(&"remember the lexer"), "{listed}");

    // The same agent: history replayed BEFORE the answer, conversation
    // resumed, nothing replayed into the next turn.
    let id = client.request(
        "session/load",
        json!({"sessionId": kept, "cwd": dir.path(), "mcpServers": []}),
    );
    let (replayed, reply) = client.until_response(id);
    let loaded = result_of(&reply);
    assert_eq!(
        loaded["modes"]["currentModeId"], "workspace-write",
        "{reply}"
    );
    assert!(loaded["configOptions"].is_array(), "{reply}");
    let kinds: Vec<&str> = updates_of(&replayed)
        .iter()
        .filter_map(|u| u["sessionUpdate"].as_str())
        .collect();
    assert_eq!(
        kinds,
        ["user_message_chunk", "agent_message_chunk"],
        "{replayed:#?}"
    );
    assert_eq!(
        updates_of(&replayed)[0]["content"]["text"],
        "remember the parser"
    );
    assert!(
        script
            .resumed
            .lock()
            .expect("resumed")
            .contains(&"conv-claude-code".to_string()),
        "the model's own conversation is resumed"
    );
    let (said, _) = prompt_in(&mut client, &kept, "and now?");
    assert!(
        !text_of(&said).contains("earlier-conversation"),
        "a resumed conversation is not replayed as well: {said:#?}"
    );

    // Opened on another agent than the one holding its conversation: the
    // transcript rides the next turn instead.
    let id = client.request(
        "session/load",
        json!({"sessionId": moved, "cwd": dir.path(), "mcpServers": []}),
    );
    let (_, reply) = client.until_response(id);
    let _ = result_of(&reply);
    assert!(
        !script
            .resumed
            .lock()
            .expect("resumed")
            .contains(&"conv-codex".to_string()),
        "another agent's conversation id must not be handed over"
    );
    let (said, _) = prompt_in(&mut client, &moved, "and now?");
    let said = text_of(&said);
    assert!(said.contains("earlier-conversation"), "{said}");
    assert!(said.contains("Person: remember the lexer"), "{said}");

    let unknown = client.call(
        "session/load",
        json!({"sessionId": "no-such-session", "cwd": dir.path(), "mcpServers": []}),
    );
    assert_eq!(unknown["error"]["code"], -32602, "{unknown}");
    client.close();
}
