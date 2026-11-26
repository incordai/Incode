//! `incode` — entry point for the coding harness CLI.
//!
//! The command is `incode`; the crate is still `incord-code`. A crate is named
//! once, a command is typed all day.
//!
//! The crate had no binary for the CLI itself, only the memory MCP server, so
//! everything here could be built and tested but never actually run.

use std::path::PathBuf;

use anyhow::Context;
use incord_code::completions;
use incord_code::{IncordCodeConfig, PermissionMode};

const USAGE: &str = "\
incode — autonomous coding harness

USAGE:
    incode [OPTIONS]
    incode update [--check]   Install the latest release over this program
                              (sha256 checked); --check only reports it
    incode review [--base <REF>] [-p]   Review the current change (see `incode review -h`)
    incode plugin list | add <git-url | path> | update [name] | remove <name>   [--project]
    incode mcp <list|get|add|remove|approve> ...   (see `incode mcp help`)
    incode lifecycle <show|approve>   This project's lifecycle commands, which run
                              only once approved (see `incode lifecycle help`)
    incode remote <run|list|logs> ...   Run a task with `incode -t` on GitHub
                              Actions and print its result (see `incode remote help`)
    incode completions <bash|zsh|fish|powershell>   Print a completion script
                              for that shell (the script says how to load it)

OPTIONS:
    -m, --model <NAME>        Model to use (or set INCODE_MODEL)
    -w, --workspace <PATH>    Workspace root (default: current directory)
    -p, --permission-mode <M> read-only | workspace-write | danger-full-access | prompt | allow
        --no-env-filter       Pass the full environment to spawned commands
        --admin               Print the operator's settings and where each came from
        --serve               Watch this workspace and serve what it is doing,
                              read-only, on 127.0.0.1 (see --port)
        --port <N>            Pin --serve to this port. Without it a free one is
                              chosen and written to .incode/serve.json
        --desktop-mcp         Speak MCP on stdin/stdout so an agent can see and
                              use this machine's screen. Launched BY an MCP
                              client, not by hand; stdout is the protocol.
        --desktop-journal <P> With --desktop-mcp, append what the desktop did to
                              this file so --serve can stream it to a watcher
        --acp                 Speak the Agent Client Protocol on stdin/stdout, as
                              the agent an editor drives. Launched BY an ACP
                              client, not by hand; stdout is the protocol.
                              Takes -p (read-only | workspace-write |
                              danger-full-access), -m and --no-env-filter
        --team-mcp            Speak MCP on stdin/stdout so a running agent can
                              reach its teammates. Needs --team-channel
        --team-channel <P>    The conversation --team-mcp joins
        --sandbox-exec        Apply this platform's OS sandbox to this process,
                              then exec the shell command after `--`. Launched BY
                              incode's Bash tool on Unix, not by hand
        --install-tools       Download, check (sha256) and unpack every tool in
                              admin.json `tools`, then exit
        --tool-server         Speak MCP on stdin/stdout, offering incode's tools to
                              an agent CLI that incode started. Runs nothing
                              itself: every call goes back to that incode.
                              Launched BY the agent CLI, not by hand
        --check-findings <P>  Exit 0 if P holds real findings, non-zero if not.
                              This is the CHECK for a research task, run by the
                              harness against its own deliverable — see
                              docs/RUNNER.md
        --desktop-stop        Halt the desktop driving this workspace (see -w).
                              Takes effect before its next action, permanently
                              for that session. Works while the harness is busy
    -t, --task <TEXT>         Run one instruction with an installed agent CLI
                              (uses its subscription; needs no API credential)
        --output-format <F>   With -t: text (default) | stream-json (one JSON
                              event per line: init, text, thinking, tool_use,
                              tool_result, usage, result) | json (the result
                              object alone). In the JSON forms stdout is JSON
                              only; everything else goes to stderr
        --spec-gate <on|off>  With -t: `off` lets this one run write source
                              without the spec set (docs/ARCHITECTURE.md and the
                              rest), for a task its caller already scoped; the
                              result says \"spec_gate\":\"off\". Default on; also
                              INCODE_SPEC_GATE=off. Guards, the sentinel and
                              verify still hold. The REPL, /run and --acp
                              ignore it
    -r, --resume <ID>         Continue an agent session by its id
        --add-dir <PATH>      Also work in this directory (repeatable)
    -h, --help                Print this help
    -V, --version             Print version
";

/// The command line as `incode completions` completes it. Kept beside
/// [`USAGE`]: the tests hold the two to the same flags, check that
/// [`parse_args`] accepts each one and that every fixed value is one the
/// parser takes, and drive the generated scripts in real shells.
const COMPLETION: completions::Command = {
    use completions::{Command, Flag, Value};
    const fn flag(
        long: &'static str,
        short: Option<&'static str>,
        value: Value,
        help: &'static str,
    ) -> Flag {
        Flag {
            long,
            short,
            value,
            help,
        }
    }
    const HELP: Flag = flag("--help", Some("-h"), Value::None, "Print help");
    Command {
        name: "incode",
        flags: &[
            flag("--model", Some("-m"), Value::Text, "Model to use"),
            flag("--workspace", Some("-w"), Value::Path, "Workspace root"),
            flag(
                "--permission-mode",
                Some("-p"),
                Value::Choice(&[
                    "read-only",
                    "workspace-write",
                    "danger-full-access",
                    "prompt",
                    "allow",
                ]),
                "What the agent may do",
            ),
            flag(
                "--no-env-filter",
                None,
                Value::None,
                "Pass the full environment",
            ),
            flag(
                "--admin",
                None,
                Value::None,
                "Print the operator's settings",
            ),
            flag(
                "--serve",
                None,
                Value::None,
                "Serve this workspace read-only",
            ),
            flag("--port", None, Value::Text, "Port for --serve"),
            flag(
                "--desktop-mcp",
                None,
                Value::None,
                "Desktop MCP server on stdio",
            ),
            flag(
                "--desktop-journal",
                None,
                Value::Path,
                "File the desktop appends to",
            ),
            flag("--acp", None, Value::None, "Agent Client Protocol on stdio"),
            flag("--team-mcp", None, Value::None, "Team MCP server on stdio"),
            flag(
                "--team-channel",
                None,
                Value::Path,
                "Conversation --team-mcp joins",
            ),
            flag(
                "--sandbox-exec",
                None,
                Value::None,
                "Run under the OS sandbox",
            ),
            flag(
                "--install-tools",
                None,
                Value::None,
                "Install admin.json tools",
            ),
            flag(
                "--tool-server",
                None,
                Value::None,
                "Offer incode's tools over MCP",
            ),
            flag(
                "--check-findings",
                None,
                Value::Path,
                "Check a findings file",
            ),
            flag("--desktop-stop", None, Value::None, "Halt the desktop"),
            flag("--task", Some("-t"), Value::Text, "Run one instruction"),
            flag(
                "--output-format",
                None,
                Value::Choice(&["text", "stream-json", "json"]),
                "Output of a -t run",
            ),
            flag(
                "--spec-gate",
                None,
                Value::Choice(&["on", "off"]),
                "Spec gate for a -t run",
            ),
            flag("--resume", Some("-r"), Value::Text, "Continue a session"),
            flag(
                "--add-dir",
                None,
                Value::Path,
                "Also work in this directory",
            ),
            HELP,
            flag("--version", Some("-V"), Value::None, "Print version"),
        ],
        verbs: &[],
        subcommands: &[
            Command {
                name: "update",
                flags: &[
                    flag("--check", None, Value::None, "Only report a newer release"),
                    HELP,
                ],
                verbs: &[],
                subcommands: &[],
            },
            Command {
                name: "review",
                flags: &[
                    flag("--base", None, Value::Text, "Compare with this ref"),
                    flag(
                        "--print",
                        Some("-p"),
                        Value::None,
                        "Print only the findings",
                    ),
                    flag("--model", Some("-m"), Value::Text, "Model to review with"),
                    flag(
                        "--workspace",
                        Some("-w"),
                        Value::Path,
                        "Repository to review",
                    ),
                    HELP,
                ],
                verbs: &[],
                subcommands: &[],
            },
            Command {
                name: "plugin",
                flags: &[flag(
                    "--project",
                    None,
                    Value::None,
                    "In this workspace's .incode/plugins",
                )],
                verbs: &["list", "add", "update", "remove", "approve", "help"],
                subcommands: &[],
            },
            Command {
                name: "lifecycle",
                flags: &[HELP],
                verbs: &["show", "approve", "help"],
                subcommands: &[],
            },
            Command {
                name: "remote",
                flags: &[
                    flag(
                        "--repo",
                        Some("-R"),
                        Value::Text,
                        "GitHub repository owner/name",
                    ),
                    flag("--ref", None, Value::Text, "Branch to run on"),
                    flag("--model", Some("-m"), Value::Text, "Model for the run"),
                    flag("--timeout", None, Value::Text, "Minutes to wait"),
                    flag("--no-wait", None, Value::None, "Return once started"),
                    HELP,
                ],
                verbs: &["run", "list", "logs", "help"],
                subcommands: &[],
            },
            Command {
                name: "mcp",
                flags: &[HELP],
                verbs: &[
                    "list", "get", "add", "remove", "approve", "login", "logout", "help",
                ],
                subcommands: &[],
            },
            Command {
                name: "completions",
                flags: &[HELP],
                verbs: &completions::Shell::NAMES,
                subcommands: &[],
            },
        ],
    }
};

/// The entry point, as the steps it takes in order: the insbx helper
/// (`incord_sandbox::enter_if_requested`), [`sandbox_exec_if_asked`],
/// [`run_subcommand`], [`parse_args`], [`carry_over_old_state`],
/// [`ignored_spec_gate`] and [`run_mode`] — and, when the arguments named no
/// other mode, the REPL ([`incord_code::cli::CliApp`]).
fn main() -> anyhow::Result<()> {
    // The insbx engine's helper (`incode __insbx-enter ...`): confine this
    // process and exec the command, before any thread starts. Returns at once
    // for every other invocation.
    incord_sandbox::enter_if_requested();
    let raw: Vec<String> = std::env::args().skip(1).collect();
    sandbox_exec_if_asked(&raw)?;
    if let Some(done) = run_subcommand(&raw) {
        return done;
    }
    // NOTE: the crate emits `tracing` events (MCP connection failures, tool
    // errors) but no subscriber is installed, so they currently go nowhere.
    // Installing one needs a new dependency, which is a decision to take
    // deliberately rather than as a side effect of adding this entry point.
    let parsed = match parse_args(std::env::args().skip(1)) {
        Ok(parsed) => parsed,
        Err(e) => {
            json_failure(std::env::args().skip(1), &e.to_string());
            return Err(e);
        }
    };
    let created_outside = carry_over_old_state(&parsed);
    if let Some(note) = ignored_spec_gate(
        &parsed,
        std::env::var(incord_code::spec::SpecGate::ENV)
            .ok()
            .as_deref(),
    ) {
        eprintln!("{note}");
    }
    match run_mode(parsed, &created_outside)? {
        Some(config) => on_a_runtime(|| incord_code::cli::CliApp::new(*config).run())?,
        None => Ok(()),
    }
}

/// `incode --sandbox-exec ...`, checked BEFORE ANYTHING ELSE, and before any
/// thread starts: this mode applies the OS sandbox to THIS process and then
/// execs the command, and an early Landlock ruleset binds only the thread that
/// set it. On success it never returns; it runs only on Unix (Windows launches
/// a confined child instead), so the argument is simply passed through to the
/// ordinary parser elsewhere. Returns at once for every other invocation.
fn sandbox_exec_if_asked(raw: &[String]) -> anyhow::Result<()> {
    if raw.first().map(String::as_str) == Some("--sandbox-exec") {
        #[cfg(unix)]
        {
            incord_code::sandbox::exec(&raw[1..])?;
            unreachable!("sandbox::exec replaces this process on success");
        }
        #[cfg(windows)]
        {
            let code = incord_code::sandbox::run_windows_helper(&raw[1..])?;
            std::process::exit(code);
        }
    }
    Ok(())
}

/// The subcommands with flags of their own, each read by the module that runs
/// it: `review`, `plugin`, `lifecycle` and `remote`. `Some`, with how it went,
/// when `raw` starts with one; `None` for every other invocation. (`update`,
/// `mcp` and `completions` are subcommands too, but [`parse_args`] reads them.)
fn run_subcommand(raw: &[String]) -> Option<anyhow::Result<()>> {
    let (name, rest) = raw.split_first()?;
    let run: fn(&[String]) -> anyhow::Result<()> = match name.as_str() {
        "review" => run_review,
        "plugin" => run_plugin_command,
        "lifecycle" => run_lifecycle_command,
        "remote" => run_remote,
        "models" => run_models,
        _ => return None,
    };
    Some(run(rest))
}

/// `incode models <name>`: every model the API route `<name>` (an admin.json
/// `api_models` entry, its key in the environment) offers, as its service's own
/// list says, printed as JSON `[{"id", "name", "free"}]`, so a host lists each
/// of them and the free ones apart (the owner, 2026-11-27). Fails, saying why,
/// for a name that is not such a route or a list that cannot be read.
fn run_models(rest: &[String]) -> anyhow::Result<()> {
    let Some(name) = rest.iter().map(|a| a.trim()).find(|a| !a.is_empty() && !a.starts_with('-')) else {
        anyhow::bail!("usage: incode models <api route name>");
    };
    // As written: its `newest:<family>` models are resolved from the list this reads.
    let settings = incord_code::agent::models::listing_settings_for(name)
        .ok_or_else(|| anyhow::anyhow!("`{name}` is not an API route whose key is set"))?;
    let models = incord_code::agent::models::listed_models(&settings).map_err(|why| anyhow::anyhow!(why))?;
    // Kept, so the route's newest model is known without asking the service on every turn.
    if let Err(why) = incord_code::agent::models::remember_list(name, &models) {
        eprintln!("incode: {why}");
    }
    println!("{}", serde_json::to_string(&models)?);
    Ok(())
}

/// `incode review`: a subcommand with its own few flags, read by the module
/// that runs it.
fn run_review(rest: &[String]) -> anyhow::Result<()> {
    let args = incord_code::review::Args::parse(rest).map_err(|e| anyhow::anyhow!(e))?;
    if args.help {
        println!("{}", incord_code::review::USAGE);
        return Ok(());
    }
    on_a_runtime(|| {
        incord_code::review::run(
            &args.workspace,
            args.base.as_deref(),
            args.model.as_deref(),
            args.print_only,
        )
    })?
    .map_err(|e| anyhow::anyhow!(e))
}

/// `incode plugin ...` manages plugin folders and runs nothing else.
fn run_plugin_command(rest: &[String]) -> anyhow::Result<()> {
    let workspace = std::env::current_dir()?;
    let said = incord_code::plugins::cli(rest, &workspace).map_err(|e| anyhow::anyhow!(e))?;
    println!("{}", said.trim_end());
    Ok(())
}

/// `incode lifecycle ...`: show or approve this project's lifecycle commands,
/// which run nowhere until approved.
fn run_lifecycle_command(rest: &[String]) -> anyhow::Result<()> {
    let workspace = std::env::current_dir()?;
    let said = incord_code::runtime::lifecycle::cli(
        rest,
        &workspace,
        &incord_code::admin::AdminConfig::default_dir(),
    )
    .map_err(|e| anyhow::anyhow!(e))?;
    println!("{}", said.trim_end());
    Ok(())
}

/// `incode remote ...`: run a task on GitHub Actions and print its result;
/// non-zero when the run or the task failed, or the wait ran out.
fn run_remote(rest: &[String]) -> anyhow::Result<()> {
    let workspace = std::env::current_dir()?;
    let outcome = incord_code::remote::cli(rest, &workspace).map_err(|e| anyhow::anyhow!(e))?;
    println!("{}", outcome.text.trim_end());
    if !outcome.ok {
        std::process::exit(1);
    }
    Ok(())
}

/// Before anything reads `~/.incode/` or a project's `.incode/`: state left
/// under the old names (`~/.incord-code/`, `.incord/`) is carried over, and the
/// reviewers incode ships are seeded. What was done is said on stderr, never
/// stdout: several modes speak a protocol on stdout. Returns the files written
/// outside the workspace, for a task to report (`task_run::RunOptions`).
fn carry_over_old_state(parsed: &Parsed) -> Vec<PathBuf> {
    let mut migrated = Vec::new();
    let mut created_outside = Vec::new();
    if parsed.reads_data_dir() {
        migrated.extend(incord_code::migrate::global_report());
        // The reviewers incode ships, written once into the operator's own
        // agents folder and theirs from then on.
        let seeded = incord_code::subagents::seed_operator_folder();
        migrated.extend(seeded.report());
        created_outside = seeded.paths();
    }
    if let Some(workspace) = parsed.workspace() {
        migrated.extend(incord_code::migrate::project_report(workspace));
        migrated.extend(incord_code::folders::heal(workspace));
    }
    for line in migrated {
        eprintln!("{line}");
    }
    created_outside
}

/// Run the mode the arguments named, one step per mode. `Some` with the
/// REPL's config when they named none (`Parsed::Run`), for [`main`] to start;
/// `None` once the mode ran.
/// The instruction a `-t` run works: as given, or, for `-t -`, everything on stdin. A program that runs incode as its
/// model (the Inmem engine, `agents/providers/incode`) sends a prompt of any length this way, past the command line's
/// limit (32,767 characters on Windows). An empty one is refused rather than run.
fn task_text(instruction: String, mut stdin: impl std::io::Read) -> anyhow::Result<String> {
    if instruction.trim() != "-" {
        return Ok(instruction);
    }
    let mut text = String::new();
    stdin
        .read_to_string(&mut text)
        .map_err(|e| anyhow::anyhow!("`-t -` could not read the task from stdin: {e}"))?;
    if text.trim().is_empty() {
        anyhow::bail!("`-t -` read no task from stdin");
    }
    Ok(text)
}

fn run_mode(
    parsed: Parsed,
    created_outside: &[PathBuf],
) -> anyhow::Result<Option<Box<IncordCodeConfig>>> {
    match parsed {
        Parsed::Run(config) => return Ok(Some(config)),
        Parsed::Exit(message) => println!("{message}"),
        Parsed::Task {
            workspace,
            instruction,
            model,
            format,
            spec_gate,
            permission_mode,
        } => run_task_mode(
            &workspace,
            task_text(instruction, std::io::stdin().lock())?,
            model,
            format,
            spec_gate,
            permission_mode,
            created_outside,
        )?,
        Parsed::DesktopMcp {
            journal,
            permission_mode,
        } => run_desktop_mcp(journal, permission_mode)?,
        // Its own threads, no runtime around them: the protocol is a
        // line-oriented pipe, and the HTTP helpers bring their own runtime
        // when none is ambient. Nothing may reach stdout — `run_stdio` moves
        // the standard handles before anything is printed.
        Parsed::Acp(config) => incord_code::acp_agent::run_stdio(*config)?,
        Parsed::Mcp(args) => run_mcp_command(&args)?,
        Parsed::InstallTools => run_install_tools()?,
        Parsed::Update { check_only } => run_update(check_only)?,
        // stdout is the protocol channel; this process prints nothing else
        // there, and runs no tool itself.
        Parsed::ToolServer => incord_code::tool_bridge::run_stdio()?,
        Parsed::TeamMcp { channel } => run_team_mcp(channel)?,
        Parsed::CheckFindings { workspace, path } => run_check_findings(&workspace, &path)?,
        Parsed::DesktopStop { workspace } => run_desktop_stop(&workspace)?,
        Parsed::Serve { workspace, port } => run_serve(workspace, port)?,
    }
    Ok(None)
}

/// `-t`: one instruction, run by an installed agent. `created_outside` is what
/// [`carry_over_old_state`] wrote outside the workspace, for the run's report.
///
/// Not named `run_task`: the wiring scan (`wiring.rs`) matches callers by
/// name, and a call to a `run_task` here would count as a caller of
/// `task_run::run_task`, which has none outside its tests.
fn run_task_mode(
    workspace: &std::path::Path,
    instruction: String,
    model: Option<String>,
    format: incord_code::task_run::OutputFormat,
    spec_gate: Option<incord_code::spec::SpecGate>,
    permission_mode: Option<incord_code::PermissionMode>,
    created_outside: &[PathBuf],
) -> anyhow::Result<()> {
    let spec_gate = incord_code::spec::SpecGate::resolve(
        spec_gate,
        std::env::var(incord_code::spec::SpecGate::ENV)
            .ok()
            .as_deref(),
    )
    .map_err(|e| {
        json_failure(std::env::args().skip(1), &e);
        anyhow::anyhow!(e)
    })?;
    // `-t "/name args"` runs the operator's custom command, held to its
    // `allowed-tools`.
    let task = incord_code::custom_commands::expand_task(workspace, instruction, model);
    on_a_runtime(|| {
        incord_code::task_run::run_task_as(
            workspace,
            &task.instruction,
            task.model.as_deref(),
            format,
            spec_gate,
            &incord_code::task_run::RunOptions {
                command_tools: &task.allowed_tools,
                permission_mode,
                created: created_outside,
            },
        )
    })?
    .map(|_| ())
    .map_err(|e| anyhow::anyhow!(e))
}

/// `--desktop-mcp`: the desktop server on stdio, under `permission_mode`.
///
/// Synchronous on this thread, deliberately: the protocol is a line-oriented
/// pipe and the input thread is its own OS thread, so a tokio runtime would add
/// a scheduler to a program that has nothing to schedule.
///
/// Nothing is printed to stdout — it is the protocol channel, and a banner
/// there is a parse error at the client.
fn run_desktop_mcp(
    journal: Option<PathBuf>,
    permission_mode: incord_code::PermissionMode,
) -> anyhow::Result<()> {
    // The operator's settings, read from `~/.incode/admin.json`. This process
    // holds no workspace, so a machine-wide file is the only place its
    // configuration can come from — and a guard on the desktop is a
    // machine-wide concern anyway.
    //
    // `load`, not `load_default`: a malformed file is refused here rather than
    // read as empty, because empty would start the desktop with no hooks and
    // default limits — a guard the operator wrote, silently gone.
    let admin =
        incord_code::admin::AdminConfig::load(&incord_code::admin::AdminConfig::default_dir())
            .map_err(|e| anyhow::anyhow!("the desktop will not start: {e}"))?;
    // The server itself is the `incord-desktop` crate's (`incu serve` is the
    // same code); this flag is its wrapper, so every agent config and installer
    // that launches `incode --desktop-mcp` is unchanged. The limits, the Linux
    // display and the hooks are `admin`'s; see `incord_code::desktop::serve`.
    incord_code::desktop::serve(journal, permission_mode, admin).map_err(|e| anyhow::anyhow!(e))
}

/// `incode mcp …`: the MCP servers of `.mcp.json` and `~/.incode/mcp.json`.
fn run_mcp_command(args: &[String]) -> anyhow::Result<()> {
    let workspace = std::env::current_dir()?;
    let data_dir = incord_code::admin::AdminConfig::default_dir();
    match incord_code::mcp_config::command(args, &workspace, &data_dir) {
        Ok(said) => println!("{said}"),
        Err(why) => anyhow::bail!("{why}"),
    }
    Ok(())
}

/// `--install-tools`: every tool `admin.json` names, installed; an error when
/// one is not.
fn run_install_tools() -> anyhow::Result<()> {
    let (lines, all) =
        incord_code::ext_tools::install_all(&incord_code::admin::AdminConfig::default_dir());
    for line in lines {
        println!("{line}");
    }
    if !all {
        anyhow::bail!("not every configured tool is installed");
    }
    Ok(())
}

/// `incode update`: no runtime around it, as the HTTP helpers bring their own
/// when none is ambient, as for `--install-tools`.
fn run_update(check_only: bool) -> anyhow::Result<()> {
    let said = incord_code::self_update::run(check_only)
        .map_err(|why| anyhow::anyhow!("incode update: {why}"))?;
    println!("{said}");
    Ok(())
}

/// `--team-mcp`: the team channel's MCP server on stdio.
fn run_team_mcp(channel: PathBuf) -> anyhow::Result<()> {
    let speaking_as = incord_code::team_mcp::Server::identity_from_env();
    // stderr, never stdout: stdout is the protocol channel and a banner there
    // is a parse error at the client.
    eprintln!("incode-team MCP server ready on stdio, speaking as `{speaking_as}`");
    let server =
        incord_code::team_mcp::Server::new(incord_code::team::Channel::at(channel), speaking_as);
    incord_code::team_mcp::run_stdio(server)?;
    Ok(())
}

/// `--check-findings`: stdout on a pass, an error on a failure, because that
/// is how `verify` reads a check: the exit code decides and the text is the
/// evidence either way. The failure text is written for the AGENT that reads it
/// on its next attempt, so it says what to do rather than merely that something
/// is wrong.
fn run_check_findings(workspace: &std::path::Path, path: &str) -> anyhow::Result<()> {
    let found =
        incord_code::findings::check(workspace, path).map_err(|e| anyhow::anyhow!("{e}"))?;
    println!("findings delivered: {found}");
    Ok(())
}

/// `--desktop-stop`: halt the desktop driving `workspace`.
fn run_desktop_stop(workspace: &std::path::Path) -> anyhow::Result<()> {
    let path = incord_desktop::safety::stop_path_in(workspace);
    // REPORTED, never swallowed. A stop request that silently failed is worse
    // than no stop button at all, because the operator walks away believing
    // the desktop is halted.
    incord_code::desktop::safety::request_stop(&path)
        .map_err(|e| anyhow::anyhow!("could not request a stop at {}: {e}", path.display()))?;
    println!("desktop stop requested: {}", path.display());
    println!(
        "It takes effect before the desktop's next action, and is permanent \
         for that session. Delete the file to allow a NEW session to act."
    );
    Ok(())
}

/// `--serve`: what the run is doing, served to a local interface.
///
/// The banner is printed by `listen`, AFTER the bind, because until then the
/// port is not known — asking the OS for a free one is the default. Announcing
/// an address before it is held would print a URL that may never answer.
fn run_serve(workspace: PathBuf, port: Option<u16>) -> anyhow::Result<()> {
    // AWAITED on its own runtime, not run inside one.
    //
    // `on_a_runtime` exists for the harness's SYNCHRONOUS work — a readline
    // loop whose callees need a runtime nearby — so it calls its closure from
    // within the runtime. This mode is itself the async work, and calling
    // `block_on` from in there panics with "Cannot start a runtime from within
    // a runtime". Measured, on the first run of this flag.
    let runtime = tokio::runtime::Runtime::new()?;
    runtime
        .block_on(incord_code::serve::http::listen(workspace, port))
        .map_err(anyhow::Error::from)
}

/// Run the CLI's blocking work with a tokio runtime available underneath it.
///
/// The harness itself is synchronous — a readline prompt driving turns — but
/// what it calls underneath is not. [`incord_code::agent::api`] looks up the
/// ambient runtime with `Handle::try_current()` before it can stream, and then
/// calls `tokio::task::block_in_place` to await the streaming task; the HTTP
/// calls into the memory service ([`incord_code::brief`],
/// [`incord_code::recall`]) are async for the same reason. Nothing in the crate
/// ever built a runtime, so that lookup always failed and the model path could
/// not run from this binary at all.
///
/// (This used to name `provider/anthropic.rs:397`. That module went with the
/// harness's own agentic loop — the reference outlived the file it pointed at,
/// which is exactly the kind of comment that sends the next reader looking for
/// code that is not there.)
///
/// It has to be MULTI-THREAD: `block_in_place` panics outright on a
/// current-thread runtime, so a smaller one would trade the error for a crash.
fn on_a_runtime<T>(work: impl FnOnce() -> T) -> anyhow::Result<T> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("could not start the async runtime the provider needs")?;

    // `block_on` drives the future on this thread inside the runtime's context,
    // which is exactly what `#[tokio::main]` expands to — and what the two call
    // sites above are written against.
    Ok(runtime.block_on(async move { work() }))
}

/// What the arguments asked for.
/// A `-t --output-format json|stream-json` run that fails before it starts
/// still ends with the one result object a script reads, on stdout: without
/// it the script sees no JSON at all, only an exit code and stderr. The
/// message is the error's first paragraph (the usage text after it is for a
/// person).
fn json_failure(args: impl Iterator<Item = String>, error: &str) {
    if let Some(line) = json_failure_line(args, error) {
        println!("{line}");
    }
}

fn json_failure_line(args: impl Iterator<Item = String>, error: &str) -> Option<String> {
    let args: Vec<String> = args.collect();
    let is_task = args.iter().any(|a| a == "-t" || a == "--task");
    let json = args.iter().enumerate().any(|(i, a)| {
        let value = match a.strip_prefix("--output-format=") {
            Some(v) => Some(v),
            None if a == "--output-format" => args.get(i + 1).map(String::as_str),
            None => None,
        };
        matches!(value, Some("json" | "stream-json"))
    });
    if !(is_task && json) {
        return None;
    }
    let message = error.split("\n\n").next().unwrap_or(error).trim();
    Some(serde_json::json!({"type": "result", "is_error": true, "error": message}).to_string())
}

#[derive(Debug)]
enum Parsed {
    Run(Box<IncordCodeConfig>),
    /// One instruction, run by an installed agent rather than a model.
    Task {
        workspace: PathBuf,
        instruction: String,
        model: Option<String>,
        /// How what happens is reported: text, or JSON for a script.
        format: incord_code::task_run::OutputFormat,
        /// `--spec-gate`, when given. The environment is read in `main`, not
        /// here, so parsing stays a function of the arguments alone.
        spec_gate: Option<incord_code::spec::SpecGate>,
        /// `-p`, when given: what every candidate agent may do. Unset, the run
        /// keeps its default (workspace-write, or `INCODE_PERMISSION_MODE` on
        /// a CLI agent).
        permission_mode: Option<incord_code::PermissionMode>,
    },
    Exit(String),
    /// Serve what the run is doing to a local interface, and nothing else.
    ///
    /// Its own mode rather than a flag on a run: this process does no work and
    /// drives no agent. It reads the ledger and the transcripts a run leaves
    /// behind — which is what lets it watch a run started from another terminal
    /// rather than needing to be the thing that started it.
    Serve {
        workspace: PathBuf,
        /// `None` means "any free port", published to `.incode/serve.json`.
        port: Option<u16>,
    },
    /// Speak MCP over stdin/stdout so a delegated agent can drive the desktop.
    ///
    /// Its own mode, and its own PROCESS, for the reasons in
    /// `docs/COMPUTER_USE.md` 4c: Windows per-monitor DPI awareness must be set
    /// before anything reads the screen and cannot be changed afterwards, so it
    /// needs a startup it owns. Keeping it separate also means a crash in
    /// desktop control cannot take down a live harness session.
    ///
    /// Carries no workspace: this process edits nothing except the one journal
    /// file it is handed, if it is handed one.
    DesktopMcp {
        /// Where to append the operator's view of what the desktop did. `None`
        /// means nobody is watching — a server started by hand for a protocol
        /// test writes nowhere.
        journal: Option<std::path::PathBuf>,
        /// What this desktop is allowed to do.
        ///
        /// Passed on the argv by whoever launched the server, because this is
        /// a separate process: the session's `-p` cannot reach it any other
        /// way, and for a while it did not reach it at all — a `read-only`
        /// session got a desktop that could type. See
        /// [`incord_code::permissions::PermissionPolicy::for_desktop`].
        permission_mode: incord_code::PermissionMode,
    },

    /// Halt the desktop driving this workspace.
    ///
    /// Its own mode rather than a flag on a run, because it must work when the
    /// harness is not running, when the workspace is half-set-up, and while
    /// something else holds the terminal. That is what "out-of-band" means in
    /// `COMPUTER_USE.md` 7b.
    DesktopStop {
        workspace: std::path::PathBuf,
    },

    /// Judge a research task's deliverable, and nothing else.
    ///
    /// # Why the harness checks itself
    ///
    /// A task that produces INFORMATION has no build to judge it — that is the
    /// whole reason such steps used to be folded into the change they served
    /// (see [`incord_code::findings`]). Giving them a check means giving them
    /// a COMMAND, because a command exiting zero is the only thing
    /// [`incord_code::verify`] accepts, and the only command that knows what a
    /// findings file must contain is this one. So the runner spawns its own
    /// binary as an ordinary subprocess: the law is untouched, and the exit
    /// code is as real as `cargo test`'s.
    CheckFindings {
        workspace: std::path::PathBuf,
        path: String,
    },

    /// Speak MCP on stdio so a running agent can reach its teammates.
    ///
    /// Carries the channel and nothing else: WHO it speaks for comes from
    /// [`incord_code::team_mcp::IDENTITY_ENV`], which the harness sets on the
    /// agent this is a child of. An identity taken from the command line would
    /// be fixed for the life of the agent CLI, and the role changes per task.
    TeamMcp {
        channel: std::path::PathBuf,
    },

    /// Offer incode's tools to the agent CLI incode started, over MCP.
    ///
    /// Carries nothing: which incode to answer to, and the turn's token, come
    /// from the environment that incode gave the CLI and the CLI passed on.
    ToolServer,

    /// Install every tool `admin.json` `tools` names, then exit.
    InstallTools,

    /// `incode update`: replace this program with the latest release, or with
    /// `--check` only say whether there is one.
    Update {
        check_only: bool,
    },
    /// `incode mcp …`: list, show, add, remove or approve the MCP servers of
    /// `.mcp.json` and `~/.incode/mcp.json` ([`incord_code::mcp_config`]).
    Mcp(Vec<String>),

    /// Be an Agent Client Protocol agent on stdio.
    ///
    /// Carries the config for the flags that apply to every session it opens
    /// (`-p`, `-m`, `--no-env-filter`). The workspace does NOT come from here:
    /// each `session/new` names its own `cwd`.
    Acp(Box<IncordCodeConfig>),
}

impl Parsed {
    /// The project this mode works in, when it names one up front. The REPL
    /// and `--acp` are left out: each session migrates its own workspace as
    /// it starts (`cli::prepare_session`), and under `--acp` that is the
    /// session's `cwd`, not this process's.
    fn workspace(&self) -> Option<&std::path::Path> {
        match self {
            Self::Task { workspace, .. }
            | Self::Serve { workspace, .. }
            | Self::DesktopStop { workspace }
            | Self::CheckFindings { workspace, .. } => Some(workspace),
            _ => None,
        }
    }

    /// Whether this mode reads incode's data directory (`~/.incode/`), and so
    /// must find the old one's contents there. The rest never open it, and
    /// `--check-findings` in particular runs as a subprocess of checks and of
    /// this crate's tests — copying the operator's settings is not its job.
    fn reads_data_dir(&self) -> bool {
        matches!(
            self,
            Self::Run(_)
                | Self::Acp(_)
                | Self::Task { .. }
                | Self::DesktopMcp { .. }
                | Self::InstallTools
                | Self::ToolServer
                | Self::Mcp(_)
        )
    }
}

/// Parse command-line arguments into a config.
///
/// An unknown flag or an unparseable value is an error rather than a silent
/// default: a mistyped `--permission-mode` must never quietly downgrade to
/// something the user did not ask for.
fn parse_args(args: impl Iterator<Item = String>) -> anyhow::Result<Parsed> {
    let mut config = IncordCodeConfig::default();
    let mut args = args.peekable();
    // Answered after the loop, not inside it: the report is about a workspace,
    // and `--admin -w some/path` must describe the path that was named.
    let mut admin_only = false;
    let mut serve = false;
    let mut desktop_mcp = false;
    let mut desktop_journal: Option<std::path::PathBuf> = None;
    let mut desktop_stop = false;
    let mut check_findings: Option<String> = None;
    let mut team_mcp = false;
    let mut team_channel: Option<std::path::PathBuf> = None;
    let mut acp = false;
    let mut tool_server = false;
    let mut install_tools = false;
    // `None` asks the OS for a free port and publishes the answer, so nothing
    // collides with whatever else this machine is already running.
    let mut port: Option<u16> = None;
    let mut task: Option<String> = None;
    let mut output_format: Option<incord_code::task_run::OutputFormat> = None;
    let mut spec_gate: Option<incord_code::spec::SpecGate> = None;
    // Whether `-p` was given, so a task applies it rather than the default.
    let mut permission_named = false;

    // A subcommand, not a flag, as `claude update` and the like are: only in
    // first place, and it takes nothing but its own `--check`.
    if args.peek().map(String::as_str) == Some("update") {
        args.next();
        let mut check_only = false;
        for arg in args {
            match arg.as_str() {
                "--check" => check_only = true,
                "-h" | "--help" => return Ok(Parsed::Exit(USAGE.to_string())),
                other => anyhow::bail!("unknown argument `{other}` for `incode update`\n\n{USAGE}"),
            }
        }
        return Ok(Parsed::Update { check_only });
    }
    // A subcommand, not a flag: everything after it is its own.
    if args.peek().map(String::as_str) == Some("mcp") {
        args.next();
        return Ok(Parsed::Mcp(args.collect()));
    }
    // A subcommand, in first place: one shell name, and the script for it is
    // the whole answer.
    if args.peek().map(String::as_str) == Some("completions") {
        args.next();
        let shells = completions::Shell::NAMES.join(", ");
        let words: Vec<String> = args.collect();
        let name = match words.as_slice() {
            [flag] if flag == "-h" || flag == "--help" => {
                return Ok(Parsed::Exit(format!(
                    "usage: incode completions <shell>   ({shells})"
                )))
            }
            [name] => name,
            _ => anyhow::bail!("usage: incode completions <shell>   ({shells})"),
        };
        let shell = completions::Shell::parse(name)
            .ok_or_else(|| anyhow::anyhow!("no completions for `{name}`. Shells: {shells}"))?;
        return completions::script(shell, &COMPLETION)
            .map(Parsed::Exit)
            .map_err(|e| anyhow::anyhow!(e));
    }

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => return Ok(Parsed::Exit(USAGE.to_string())),
            "-V" | "--version" => {
                return Ok(Parsed::Exit(format!(
                    "incode {}",
                    env!("CARGO_PKG_VERSION")
                )))
            }
            "-m" | "--model" => {
                let chosen = next_value(&mut args, &arg)?;
                // Recorded as a flag as well as a value: the admin layer gives a
                // deliberate flag precedence over every other source, and cannot
                // do that if a flag and a fallback look the same.
                config.model_from_flag = Some(chosen.clone());
                config.model = chosen;
            }
            "-w" | "--workspace" => {
                config.workspace = PathBuf::from(next_value(&mut args, &arg)?);
            }
            "-p" | "--permission-mode" => {
                let value = next_value(&mut args, &arg)?;
                // Reject rather than fall back: this flag decides what the
                // agent is allowed to do to the machine.
                if PermissionMode::parse(&value).is_none() {
                    anyhow::bail!(
                        "unknown permission mode `{value}`. Valid: read-only, \
                         workspace-write, danger-full-access, prompt, allow"
                    );
                }
                config.permission_mode = value;
                permission_named = true;
            }
            "--check-findings" => check_findings = Some(next_value(&mut args, &arg)?),
            "--admin" => admin_only = true,
            // Answered after the loop, like `--admin`, so `--serve -w path`
            // watches the path that was named rather than the default.
            "--serve" => serve = true,
            "--port" => {
                let value = next_value(&mut args, &arg)?;
                // Refused rather than defaulted: a mistyped port that silently
                // became 9181 would leave the interface talking to a server
                // watching a different project.
                port = Some(
                    value
                        .parse()
                        .map_err(|_| anyhow::anyhow!("`--port` needs a number, got `{value}`"))?,
                );
            }
            // One instruction, run by an installed agent on its own
            // subscription. No provider credential is read or needed.
            "-t" | "--task" => task = Some(next_value(&mut args, &arg)?),
            // Refused rather than defaulted: a script that asked for JSON and
            // got text would parse a person's prose.
            "--output-format" => {
                let value = next_value(&mut args, &arg)?;
                output_format = Some(
                    incord_code::task_run::OutputFormat::parse(&value).ok_or_else(|| {
                        anyhow::anyhow!(
                            "unknown output format `{value}`. Valid: text, stream-json, json"
                        )
                    })?,
                );
            }
            // Refused rather than defaulted, in both spellings: the flag
            // relaxes a law, and a typo must not decide which way.
            "--spec-gate" => {
                spec_gate = Some(
                    incord_code::spec::SpecGate::parse(&next_value(&mut args, &arg)?)
                        .map_err(|e| anyhow::anyhow!(e))?,
                );
            }
            // The id the agent assigned, which every session prints on the way
            // out. Promised by that message, so it has to exist.
            "-r" | "--resume" => config.resume_session = Some(next_value(&mut args, &arg)?),
            // Repeatable: each occurrence adds a root. Guards, the sentinel and
            // the checkpoint all extend to cover it.
            "--add-dir" => config
                .additional_dirs
                .push(std::path::PathBuf::from(next_value(&mut args, &arg)?)),
            "--no-env-filter" => config.env_filter_enabled = false,
            // Answered after the loop like `--serve` and `--admin`, though
            // unlike them it ignores the workspace entirely.
            "--desktop-mcp" => desktop_mcp = true,
            // Where to write the operator's view of what the desktop did.
            // A PATH, not a workspace: this process is told the one file it may
            // append to, which is what keeps "edits nothing" true in spirit
            // while still making the work watchable.
            "--desktop-journal" => {
                desktop_journal = Some(std::path::PathBuf::from(next_value(&mut args, &arg)?));
            }
            // The operator's half of the kill switch. Answered after the loop,
            // where the workspace is known.
            "--desktop-stop" => desktop_stop = true,
            "--team-mcp" => team_mcp = true,
            // Answered after the loop, before the workspace check.
            "--acp" => acp = true,
            "--tool-server" => tool_server = true,
            "--install-tools" => install_tools = true,
            // Which conversation. A PATH, like --desktop-journal: this process
            // is told the one file it may append to rather than given a
            // workspace to find its own way around.
            "--team-channel" => {
                team_channel = Some(std::path::PathBuf::from(next_value(&mut args, &arg)?));
            }
            other => {
                let Some(value) = other.strip_prefix("--spec-gate=") else {
                    anyhow::bail!("unknown argument `{other}`\n\n{USAGE}");
                };
                spec_gate = Some(
                    incord_code::spec::SpecGate::parse(value).map_err(|e| anyhow::anyhow!(e))?,
                );
            }
        }
    }

    // Before every mode returns: only a one-shot task honours it. The REPL,
    // `/run` and `--acp` are where an unspecified project costs the most, and
    // a flag they silently ignored would be believed.
    if spec_gate.is_some() && task.is_none() {
        anyhow::bail!(
            "`--spec-gate` only applies with `-t`/`--task`; the REPL, /run and --acp \
             always hold source to the spec set\n\n{USAGE}"
        );
    }

    // Before everything, and alone: the agent CLI starts this with whatever
    // cwd it has, and a flag beside it would be one this mode ignores.
    if tool_server {
        let alone = !acp
            && !install_tools
            && task.is_none()
            && !serve
            && !admin_only
            && !desktop_mcp
            && !desktop_stop
            && !team_mcp
            && check_findings.is_none()
            && desktop_journal.is_none()
            && team_channel.is_none();
        if !alone {
            anyhow::bail!(
                "`--tool-server` is its own mode and cannot be combined with another\n\n{USAGE}"
            );
        }
        return Ok(Parsed::ToolServer);
    }

    // Alone, and before the workspace check: it installs into the data
    // directory and touches no workspace.
    if install_tools {
        let alone = !acp
            && task.is_none()
            && !serve
            && !admin_only
            && !desktop_mcp
            && !desktop_stop
            && !team_mcp
            && check_findings.is_none()
            && desktop_journal.is_none()
            && team_channel.is_none();
        if !alone {
            anyhow::bail!(
                "`--install-tools` is its own mode and cannot be combined with another\n\n{USAGE}"
            );
        }
        return Ok(Parsed::InstallTools);
    }

    // FIRST, and before the workspace check: an ACP client launches this from
    // whatever directory it has, and every session names its own `cwd`.
    if acp {
        let other_mode = task.is_some()
            || serve
            || admin_only
            || desktop_mcp
            || desktop_stop
            || team_mcp
            || check_findings.is_some()
            || desktop_journal.is_some()
            || team_channel.is_some();
        if other_mode {
            anyhow::bail!("`--acp` is its own mode and cannot be combined with another\n\n{USAGE}");
        }
        // Each is refused rather than ignored: the client picks the workspace
        // and the conversation per session, and a flag that silently did
        // nothing would be believed.
        if config.resume_session.is_some() || !config.additional_dirs.is_empty() {
            anyhow::bail!(
                "`--resume` and `--add-dir` do not apply to `--acp`: the client names each \
                 session's workspace\n\n{USAGE}"
            );
        }
        // The modes a client can be offered. `prompt` and `allow` have no ACP
        // mode to show as current, so a session could not say what it runs as.
        if !matches!(
            PermissionMode::parse(&config.permission_mode),
            Some(
                PermissionMode::ReadOnly
                    | PermissionMode::WorkspaceWrite
                    | PermissionMode::DangerFullAccess
            )
        ) {
            anyhow::bail!(
                "`--acp` runs as read-only, workspace-write or danger-full-access, not `{}`",
                config.permission_mode
            );
        }
        return Ok(Parsed::Acp(Box::new(config)));
    }

    // BEFORE the workspace check, unlike every other mode. This process edits
    // nothing, and a client that launches it from a directory that has since
    // been removed would otherwise be refused with a message about a workspace
    // it never asked for.
    // BEFORE the workspace check, like `--desktop-mcp` and for the same
    // reason: an MCP client launches this with whatever cwd it happens to
    // have, and this process touches only the channel file it is handed.
    if team_mcp {
        let Some(channel) = team_channel else {
            anyhow::bail!("`--team-mcp` needs `--team-channel <PATH>`: there is no conversation to join without one\n\n{USAGE}");
        };
        return Ok(Parsed::TeamMcp { channel });
    }
    if let Some(path) = team_channel {
        anyhow::bail!(
            "`--team-channel {}` only applies with `--team-mcp`\n\n{USAGE}",
            path.display()
        );
    }

    if desktop_mcp {
        if desktop_stop {
            anyhow::bail!("`--desktop-stop` stops a desktop; it cannot also start one\n\n{USAGE}");
        }
        return Ok(Parsed::DesktopMcp {
            journal: desktop_journal,
            // `-p` was validated by the loop above, so this cannot silently
            // fall back — a typo was already refused with a message.
            permission_mode: incord_code::PermissionMode::from_str_lossy(&config.permission_mode),
        });
    }

    // Also before the workspace check. An operator reaching for the kill switch
    // must not be turned away because the folder is missing a document — this
    // is the one command whose whole purpose is to work when things are wrong.
    if desktop_stop {
        return Ok(Parsed::DesktopStop {
            workspace: config.workspace,
        });
    }

    // Also before the workspace check, and for a plainer reason than the
    // others: this reads one file and exits. The runner invokes it as a check
    // against a lane's own checkout, which has no brief and no settings of its
    // own, and refusing there would fail the task for the wrong reason.
    if let Some(path) = check_findings {
        return Ok(Parsed::CheckFindings {
            workspace: config.workspace,
            path,
        });
    }

    // A journal with nothing to journal is a typo worth naming rather than
    // ignoring: the operator asked to watch a desktop and would get silence.
    if let Some(path) = desktop_journal {
        anyhow::bail!(
            "`--desktop-journal {}` only applies with `--desktop-mcp`\n\n{USAGE}",
            path.display()
        );
    }

    if !config.workspace.is_dir() {
        anyhow::bail!(
            "workspace `{}` is not a directory",
            config.workspace.display()
        );
    }

    if let Some(instruction) = task {
        // Before anything that needs a provider, for the same reason `--admin`
        // is: this mode exists precisely for machines with no credential.
        return Ok(Parsed::Task {
            workspace: config.workspace,
            instruction,
            model: config.model_from_flag,
            format: output_format.unwrap_or_default(),
            spec_gate,
            permission_mode: permission_named
                .then(|| PermissionMode::parse(&config.permission_mode))
                .flatten(),
        });
    }
    // Only a one-shot task has an output to format; ignored anywhere else it
    // would be believed.
    if output_format.is_some() {
        anyhow::bail!("`--output-format` only applies with `-t`/`--task`\n\n{USAGE}");
    }

    if serve {
        // Before the provider-shaped paths, for the same reason `--admin` is:
        // watching a run needs no credential of its own.
        return Ok(Parsed::Serve {
            workspace: config.workspace,
            port,
        });
    }

    if admin_only {
        // Deliberately before anything that needs a provider: an operator
        // checking which model a run will use must not need a working
        // credential for that model to find out.
        let admin =
            incord_code::admin::AdminConfig::load(&incord_code::admin::AdminConfig::default_dir())
                .map_err(|e| anyhow::anyhow!(e))?;
        let report = admin.report(&config.workspace, config.model_from_flag.as_deref());
        return Ok(Parsed::Exit(report));
    }

    Ok(Parsed::Run(Box::new(config)))
}

/// What to say when `INCODE_SPEC_GATE` is set for a session that will not
/// honour it — the REPL (and `/run` inside it) or `--acp`.
///
/// Said rather than silently ignored: an operator who exported `off` for a
/// headless caller and then opened the REPL would otherwise believe the law
/// was off there too. The other modes edit no workspace, so they say nothing —
/// the tool server in particular inherits the variable from every `-t` run.
fn ignored_spec_gate(parsed: &Parsed, env: Option<&str>) -> Option<String> {
    let value = env.map(str::trim).filter(|v| !v.is_empty())?;
    let mode = match parsed {
        Parsed::Run(_) => "the interactive session and /run",
        Parsed::Acp(_) => "--acp",
        _ => return None,
    };
    Some(format!(
        "incode: {}={value} is set, but only `-t` honours it; {mode} always hold \
         source to the spec set. Unset it, or pass `--spec-gate=off` on the `-t` \
         run that needs it.",
        incord_code::spec::SpecGate::ENV
    ))
}

fn next_value(
    args: &mut std::iter::Peekable<impl Iterator<Item = String>>,
    flag: &str,
) -> anyhow::Result<String> {
    args.next()
        .ok_or_else(|| anyhow::anyhow!("`{flag}` requires a value"))
}

#[cfg(test)]
mod tests {

    use super::*;

    /// **`-t -` READS THE TASK FROM STDIN**, so a program running incode as its model is not held to the command
    /// line's length; any other task is taken as given, and an empty stdin is refused.
    #[test]
    fn a_dash_task_is_read_from_stdin() {
        let long = "x".repeat(40_000);
        assert_eq!(task_text("-".into(), long.as_bytes()).expect("read"), long);
        assert_eq!(task_text("look around".into(), &b"ignored"[..]).expect("given"), "look around");
        assert!(task_text("-".into(), &b"  \n"[..]).is_err());
    }

    /// **Reach is repeatable.** A person with three checkouts should not have
    /// to choose which two matter.
    #[test]
    fn add_dir_can_be_given_more_than_once() {
        match parse(&["--add-dir", "one", "--add-dir", "two"]).expect("valid") {
            Parsed::Run(config) => assert_eq!(
                config.additional_dirs,
                vec![
                    std::path::PathBuf::from("one"),
                    std::path::PathBuf::from("two")
                ]
            ),
            other => panic!("got {other:?}"),
        }
    }

    /// With none given, the workspace is the only root — the behaviour before
    /// the flag existed.
    #[test]
    fn no_add_dir_means_the_workspace_alone() {
        match parse(&["-w", "."]).expect("valid") {
            Parsed::Run(config) => assert!(config.additional_dirs.is_empty()),
            other => panic!("got {other:?}"),
        }
    }

    /// A flag with no value is refused rather than silently adding nothing.
    #[test]
    fn add_dir_without_a_path_is_refused() {
        assert!(parse(&["--add-dir"]).is_err());
    }

    /// **The CLI promises `--resume <id>` on the way out of every session.** A
    /// flag that is printed as the way back in must exist, or the message is an
    /// instruction to run something that errors.
    #[test]
    fn resume_takes_an_agent_session_id() {
        match parse(&["--resume", "845ef1d1-5bcc-49fb-ab40-e5d0fb539afa"]).expect("valid") {
            Parsed::Run(config) => assert_eq!(
                config.resume_session.as_deref(),
                Some("845ef1d1-5bcc-49fb-ab40-e5d0fb539afa")
            ),
            other => panic!("--resume must start a session, got {other:?}"),
        }
    }

    /// The short form is the one people type.
    #[test]
    fn resume_has_a_short_form() {
        match parse(&["-r", "abc"]).expect("valid") {
            Parsed::Run(config) => assert_eq!(config.resume_session.as_deref(), Some("abc")),
            other => panic!("got {other:?}"),
        }
    }

    /// A flag with no value is an error, not a silent no-op.
    #[test]
    fn resume_without_an_id_is_refused() {
        assert!(parse(&["--resume"]).is_err());
    }

    #[test]
    fn desktop_mcp_is_its_own_mode() {
        match parse(&["--desktop-mcp"]).expect("valid") {
            Parsed::DesktopMcp {
                journal,
                permission_mode,
            } => {
                assert_eq!(journal, None, "nobody asked for a journal");
                assert_eq!(
                    permission_mode,
                    incord_code::PermissionMode::WorkspaceWrite,
                    "a desktop started with no `-p` must run as an ordinary session does"
                );
            }
            other => panic!("--desktop-mcp must be its own mode, got {other:?}"),
        }
    }

    /// **THE SESSION'S `-p` MUST CROSS THE PROCESS BOUNDARY.**
    ///
    /// The desktop server is a child process with its own argv. For a while
    /// the mode stopped at the boundary, so `-p read-only` governed the
    /// agent's file writing and left it free to type into whatever was on the
    /// screen. The flag is the only way the restriction gets there.
    #[test]
    fn the_desktop_runs_under_the_mode_it_was_given() {
        match parse(&["--desktop-mcp", "-p", "read-only"]).expect("valid") {
            Parsed::DesktopMcp {
                permission_mode, ..
            } => assert_eq!(permission_mode, incord_code::PermissionMode::ReadOnly),
            other => panic!("got {other:?}"),
        }
    }

    /// **THE JOURNAL PATH MUST SURVIVE THE PARSE.**
    ///
    /// This is the whole cross-process seam: the harness cannot hand the
    /// desktop process a channel, only an argument. Drop it here and the
    /// server starts, works, and streams nothing — a viewer that is silently
    /// empty rather than visibly broken.
    #[test]
    fn the_desktop_takes_a_journal_path() {
        match parse(&["--desktop-mcp", "--desktop-journal", "/tmp/d.jsonl"]).expect("valid") {
            Parsed::DesktopMcp { journal, .. } => {
                assert_eq!(journal, Some(std::path::PathBuf::from("/tmp/d.jsonl")));
            }
            other => panic!("got {other:?}"),
        }
    }

    /// A journal without a desktop is a typo, and a silent one would leave the
    /// operator watching a file nothing ever writes.
    #[test]
    fn a_journal_without_the_desktop_is_refused() {
        let err = parse(&["--desktop-journal", "/tmp/d.jsonl", "-t", "do a thing"])
            .expect_err("must be refused");
        assert!(
            err.to_string().contains("--desktop-mcp"),
            "the error must say what it needs: {err}"
        );
    }

    /// A flag with no value is an error, not a silent no-op.
    #[test]
    fn the_journal_flag_needs_a_path() {
        assert!(parse(&["--desktop-mcp", "--desktop-journal"]).is_err());
    }

    /// **THE KILL SWITCH MUST NOT NEED A HEALTHY WORKSPACE.**
    ///
    /// Every other mode refuses a missing directory. This one cannot: an
    /// operator reaching for the stop is, by definition, in a situation where
    /// something is wrong, and being turned away over a missing folder is the
    /// one failure this command exists to not have.
    #[test]
    fn the_stop_works_even_when_the_workspace_does_not_exist() {
        match parse(&["--desktop-stop", "-w", "/no/such/directory/anywhere"]).expect("valid") {
            Parsed::DesktopStop { workspace } => {
                assert_eq!(
                    workspace,
                    std::path::PathBuf::from("/no/such/directory/anywhere")
                );
            }
            other => panic!("got {other:?}"),
        }
    }

    /// Starting a desktop and stopping one are opposite requests.
    ///
    /// Silently doing one of them would be the worst outcome: an operator who
    /// typed both means to stop, and a server that started instead is a desktop
    /// they believe is halted.
    #[test]
    fn starting_and_stopping_in_one_command_is_refused() {
        assert!(parse(&["--desktop-mcp", "--desktop-stop"]).is_err());
    }

    #[test]
    fn the_stop_appears_in_the_usage() {
        assert!(USAGE.contains("--desktop-stop"));
    }

    /// **THE CHANNEL PATH MUST SURVIVE THE PARSE.**
    ///
    /// The whole cross-process seam: the harness cannot hand a child a
    /// channel object, only an argument. Drop it and the server starts, works,
    /// and talks to nobody.
    #[test]
    fn the_team_server_takes_a_channel() {
        match parse(&["--team-mcp", "--team-channel", "/tmp/t.jsonl"]).expect("valid") {
            Parsed::TeamMcp { channel } => {
                assert_eq!(channel, std::path::PathBuf::from("/tmp/t.jsonl"));
            }
            other => panic!("got {other:?}"),
        }
    }

    /// A team server with no channel is refused, not started silently.
    ///
    /// Started anyway it would answer every tool call successfully and write
    /// to nothing — the worst failure shape there is, because both ends
    /// report success.
    #[test]
    fn a_team_server_without_a_channel_is_refused() {
        let err = parse(&["--team-mcp"]).expect_err("must be refused");
        assert!(err.to_string().contains("--team-channel"), "got: {err}");
    }

    /// A channel without the server is a typo worth naming.
    #[test]
    fn a_channel_without_the_team_server_is_refused() {
        assert!(parse(&["--team-channel", "/tmp/t.jsonl", "-t", "do a thing"]).is_err());
    }

    /// It must not care about the workspace, for the same reason
    /// `--desktop-mcp` does not: an MCP client launches it from wherever.
    #[test]
    fn the_team_server_starts_even_when_the_workspace_does_not_exist() {
        assert!(parse(&[
            "--team-mcp",
            "--team-channel",
            "/tmp/t.jsonl",
            "-w",
            "/no/such/directory/anywhere",
        ])
        .is_ok());
    }

    #[test]
    fn the_team_server_appears_in_the_usage() {
        assert!(USAGE.contains("--team-mcp"));
    }

    /// The tool server is its own mode, needs no workspace, and takes no
    /// other flag: one it ignored would be believed.
    #[test]
    fn the_tool_server_is_its_own_mode() {
        assert!(matches!(
            parse(&["--tool-server", "-w", "/no/such/directory/anywhere"]).expect("valid"),
            Parsed::ToolServer
        ));
        assert!(parse(&["--tool-server", "--acp"]).is_err());
        assert!(parse(&["--tool-server", "--team-mcp"]).is_err());
        assert!(USAGE.contains("--tool-server"));
    }

    /// `--install-tools` installs and exits: its own mode, before the
    /// workspace check, and refused beside another mode.
    #[test]
    fn install_tools_is_its_own_mode() {
        assert!(matches!(
            parse(&["--install-tools", "-w", "/no/such/directory/anywhere"]).expect("valid"),
            Parsed::InstallTools
        ));
        assert!(parse(&["--install-tools", "--acp"]).is_err());
        assert!(parse(&["--install-tools", "--tool-server"]).is_err());
        assert!(parse(&["--install-tools", "-t", "x"]).is_err());
        assert!(USAGE.contains("--install-tools"));
    }

    /// `incode mcp …` is a subcommand: what follows is its own, flags too.
    #[test]
    fn mcp_is_a_subcommand_that_keeps_its_arguments() {
        match parse(&["mcp", "add", "-e", "K=V", "fs", "--", "npx", "-y"]).expect("valid") {
            Parsed::Mcp(args) => assert_eq!(args, ["add", "-e", "K=V", "fs", "--", "npx", "-y"]),
            other => panic!("expected Mcp, got {other:?}"),
        }
        assert!(USAGE.contains("incode mcp"));
    }

    /// It must not care about the workspace.
    ///
    /// An MCP client launches this process with whatever cwd it happens to
    /// have. Refusing to start because a directory it never touches is missing
    /// would be a baffling failure at exactly the moment nobody is watching.
    #[test]
    fn desktop_mcp_starts_even_when_the_workspace_does_not_exist() {
        match parse(&["--desktop-mcp", "-w", "/no/such/directory/anywhere"]).expect("valid") {
            Parsed::DesktopMcp { .. } => {}
            other => panic!("got {other:?}"),
        }

        // The contrast that makes the point: every other mode still refuses.
        assert!(
            parse(&["--serve", "-w", "/no/such/directory/anywhere"]).is_err(),
            "--serve must still validate its workspace"
        );
    }

    /// The help text has to mention it, or nobody can find it.
    #[test]
    fn desktop_mcp_appears_in_the_usage() {
        assert!(USAGE.contains("--desktop-mcp"));
        // And warn that stdout is the protocol, because printing to it is the
        // easy mistake and it breaks the client rather than the server.
        assert!(USAGE.contains("stdout is the protocol"));
    }

    fn parse(args: &[&str]) -> anyhow::Result<Parsed> {
        parse_args(args.iter().map(|s| (*s).to_string()))
    }

    /// **THE OPERATOR'S SETTINGS ARE COPIED ONLY BY A MODE THAT READS THEM.**
    /// `--check-findings` is run as a subprocess by checks — and by this
    /// crate's own tests, with the real home directory — so it must never
    /// copy `~/.incord-code`. It did, once, before this was split out.
    #[test]
    fn only_a_mode_that_reads_the_settings_migrates_them() {
        let findings = parse(&["--check-findings", "f.md", "-w", "."]).expect("valid");
        assert!(!findings.reads_data_dir());
        assert!(findings.workspace().is_some(), "its project still migrates");
        let stop = parse(&["--desktop-stop", "-w", "."]).expect("valid");
        assert!(!stop.reads_data_dir());

        let repl = parse(&["-w", "."]).expect("valid");
        assert!(repl.reads_data_dir());
        assert!(repl.workspace().is_none(), "each session migrates its own");
        assert!(parse(&["--install-tools"]).expect("valid").reads_data_dir());
    }

    /// The two things the async work actually needs from the entry point, both
    /// executed rather than described. Before this, neither held: nothing in
    /// the crate built a runtime, so `Handle::try_current()` always failed and
    /// the CLI could never reach the model at all.
    ///
    /// A current-thread runtime would satisfy the first and PANIC on the
    /// second, which is why the flavour is asserted this way round.
    #[test]
    fn the_cli_runs_with_the_runtime_the_provider_requires() {
        let (found_handle, blocked_in_place) = on_a_runtime(|| {
            let found_handle = tokio::runtime::Handle::try_current().is_ok();
            let blocked_in_place = tokio::task::block_in_place(|| "ran");
            (found_handle, blocked_in_place)
        })
        .expect("the runtime must build");

        assert!(
            found_handle,
            "the provider looks up the ambient runtime before streaming and must find one"
        );
        assert_eq!(
            blocked_in_place, "ran",
            "block_in_place must be usable from the thread the CLI runs on"
        );
    }

    /// **THE CHECK MUST PARSE THE WAY THE LEDGER WRITES IT.**
    ///
    /// A research task's check is `incode --check-findings <PATH>`, written
    /// into the ledger by [`incord_code::ledger::Task::delivering_findings`]
    /// and run by [`incord_code::verify`] as an ordinary subprocess. If this
    /// flag stops parsing, every research task fails for a reason that has
    /// nothing to do with the research — and the run still looks orderly,
    /// because a failing check is a normal outcome.
    #[test]
    fn the_findings_check_parses_the_argv_the_ledger_writes() {
        let task = incord_code::ledger::Task::new("r-1.1", "r-1", "look")
            .delivering_findings(".incode/findings/r-1.1.md");
        let (program, args) = task.verify.split_first().expect("a check");
        assert_eq!(program, incord_code::verify::SELF_PROGRAM);

        match parse_args(args.iter().cloned()).expect("the flag parses") {
            Parsed::CheckFindings { path, .. } => {
                assert_eq!(path, ".incode/findings/r-1.1.md");
            }
            other => panic!("expected a findings check, got {other:?}"),
        }
    }

    /// What the CLI returns has to survive the runtime, or a failing run would
    /// report success.
    #[test]
    fn the_result_of_the_work_is_passed_back_out() {
        let out = on_a_runtime(|| 42).expect("the runtime must build");
        assert_eq!(out, 42);
    }

    fn config_of(parsed: Parsed) -> IncordCodeConfig {
        match parsed {
            Parsed::Run(config) => *config,
            Parsed::Exit(_)
            | Parsed::Task { .. }
            | Parsed::Serve { .. }
            | Parsed::DesktopMcp { .. }
            | Parsed::DesktopStop { .. }
            | Parsed::CheckFindings { .. }
            | Parsed::TeamMcp { .. }
            | Parsed::ToolServer
            | Parsed::InstallTools
            | Parsed::Update { .. }
            | Parsed::Mcp(_)
            | Parsed::Acp(_) => {
                panic!("expected a runnable config")
            }
        }
    }

    /// **`--acp` IS ITS OWN MODE, AND IT DOES NOT CARE WHERE IT WAS STARTED.**
    ///
    /// An ACP client launches the agent from whatever directory it has; each
    /// session names its own `cwd`. So a missing `-w` directory must not stop
    /// it, and the flags that apply to every session must survive the parse.
    #[test]
    fn acp_is_its_own_mode_and_carries_the_session_flags() {
        match parse(&[
            "--acp",
            "-p",
            "read-only",
            "-m",
            "opus",
            "-w",
            "/no/such/directory/anywhere",
        ])
        .expect("valid")
        {
            Parsed::Acp(config) => {
                assert_eq!(config.permission_mode, "read-only");
                assert_eq!(config.model_from_flag.as_deref(), Some("opus"));
            }
            other => panic!("--acp must be its own mode, got {other:?}"),
        }
    }

    /// A mode no ACP session can show as current is refused, not mapped.
    #[test]
    fn acp_refuses_a_permission_mode_it_cannot_offer() {
        for mode in ["prompt", "allow"] {
            assert!(
                parse(&["--acp", "-p", mode]).is_err(),
                "`-p {mode}` must be refused under --acp"
            );
        }
    }

    /// Combined with another mode, one of them would be silently dropped.
    #[test]
    fn acp_cannot_be_combined_with_another_mode() {
        assert!(parse(&["--acp", "--task", "do a thing"]).is_err());
        assert!(parse(&["--acp", "--serve"]).is_err());
        assert!(parse(&["--acp", "--resume", "abc"]).is_err());
        assert!(parse(&["--acp", "--add-dir", "."]).is_err());
    }

    #[test]
    fn acp_appears_in_the_usage() {
        assert!(USAGE.contains("--acp"));
    }

    /// **`--serve` names no port, so nothing can collide.**
    ///
    /// The machine this runs on already has a service one port away. A default
    /// number would have been a collision waiting for the day something else
    /// took it; `None` means the OS is asked and the answer published.
    #[test]
    fn serving_without_a_port_asks_for_any_free_one() {
        match parse(&["--serve"]).expect("--serve is valid on its own") {
            Parsed::Serve { port, .. } => assert_eq!(
                port, None,
                "no port must be assumed — see serve::http::ADDRESS_FILE"
            ),
            other => panic!("expected a serve mode, got {other:?}"),
        }
    }

    /// A NAMED port is honoured exactly, because the operator chose it.
    #[test]
    fn a_named_port_is_carried_through_unchanged() {
        match parse(&["--serve", "--port", "9999"]).expect("valid") {
            Parsed::Serve { port, .. } => assert_eq!(port, Some(9999)),
            other => panic!("expected a serve mode, got {other:?}"),
        }
    }

    /// **A mistyped port is refused, never silently defaulted.**
    ///
    /// Falling back would leave an interface pointed confidently at a server
    /// watching some other project.
    #[test]
    fn a_port_that_is_not_a_number_is_an_error() {
        let err = parse(&["--serve", "--port", "nine-thousand"])
            .expect_err("a non-numeric port must not be accepted");
        assert!(
            err.to_string().contains("--port"),
            "the message must name the flag: {err}"
        );
    }

    #[test]
    fn defaults_are_used_when_no_arguments_are_given() {
        let config = config_of(parse(&[]).expect("no arguments is valid"));
        assert_eq!(config.model, "sonnet");
        assert_eq!(config.permission_mode, "workspace-write");
        assert!(config.env_filter_enabled);
    }

    #[test]
    fn flags_are_applied() {
        let config =
            config_of(parse(&["--model", "opus", "--no-env-filter"]).expect("valid flags"));
        assert_eq!(config.model, "opus");
        assert!(!config.env_filter_enabled);
    }

    /// A mistyped security flag must stop the program, not silently pick a
    /// mode. `from_str_lossy` would resolve this to read-only, which is safe
    /// but not what the user asked for — and they would never be told.
    #[test]
    fn a_mistyped_permission_mode_is_rejected() {
        let error = parse(&["--permission-mode", "wrokspace-write"])
            .expect_err("a typo must not be accepted");
        let message = error.to_string();
        assert!(
            message.contains("unknown permission mode"),
            "the error must name the problem; got: {message}"
        );
        assert!(
            message.contains("workspace-write"),
            "the error must list the valid modes; got: {message}"
        );
    }

    #[test]
    fn every_valid_permission_mode_is_accepted() {
        for mode in [
            "read-only",
            "workspace-write",
            "danger-full-access",
            "prompt",
            "allow",
        ] {
            let config = config_of(
                parse(&["--permission-mode", mode]).unwrap_or_else(|e| panic!("{mode}: {e}")),
            );
            assert_eq!(config.permission_mode, mode);
        }
    }

    #[test]
    fn an_unknown_flag_is_rejected_rather_than_ignored() {
        let error = parse(&["--defnitely-not-a-flag"]).expect_err("unknown flags must fail");
        assert!(error.to_string().contains("unknown argument"));
    }

    #[test]
    fn a_flag_missing_its_value_is_rejected() {
        let error = parse(&["--model"]).expect_err("a dangling flag must fail");
        assert!(error.to_string().contains("requires a value"));
    }

    #[test]
    fn a_workspace_that_is_not_a_directory_is_rejected() {
        let error = parse(&["--workspace", "./definitely-not-a-real-directory-xyz"])
            .expect_err("a missing workspace must fail");
        assert!(error.to_string().contains("not a directory"));
    }

    /// **`--task` must not need a credential.** It is the door for a machine
    /// that has an agent installed and no API key, so it has to be answered
    /// during argument parsing, before anything builds a provider client.
    #[test]
    fn a_task_is_parsed_without_touching_a_provider() {
        match parse(&["--task", "write the brief", "-w", "."]).expect("valid") {
            Parsed::Task {
                instruction,
                workspace,
                model,
                format,
                spec_gate,
                permission_mode,
            } => {
                assert_eq!(instruction, "write the brief");
                assert_eq!(permission_mode, None, "no -p, so the run's default");
                assert_eq!(workspace, PathBuf::from("."));
                assert_eq!(model, None);
                assert_eq!(format, incord_code::task_run::OutputFormat::Text);
                assert_eq!(spec_gate, None, "no flag, so the run decides from the env");
            }
            other => panic!("--task must not start a session, got {other:?}"),
        }
    }

    /// **A SCRIPT THAT ASKED FOR JSON GETS JSON, EVEN WHEN THE RUN NEVER
    /// STARTS.** Only for `-t` with a JSON format; the usage text is left
    /// out of the message.
    #[test]
    fn a_task_that_fails_to_start_still_answers_in_json() {
        let args = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let line = json_failure_line(
            args(&["-t", "x", "--output-format", "json", "-w", "/nope"]).into_iter(),
            "workspace `/nope` is not a directory\n\nUSAGE: ...",
        )
        .expect("json asked for");
        let v: serde_json::Value = serde_json::from_str(&line).expect("json");
        assert_eq!(v["type"], "result");
        assert_eq!(v["is_error"], true);
        assert_eq!(v["error"], "workspace `/nope` is not a directory");
        assert!(json_failure_line(
            args(&["-t", "x", "--output-format=stream-json"]).into_iter(),
            "e"
        )
        .is_some());
        assert!(json_failure_line(args(&["-t", "x"]).into_iter(), "e").is_none());
        assert!(json_failure_line(args(&["--output-format", "json"]).into_iter(), "e").is_none());
    }

    /// **`-p` WITH `-t` IS APPLIED, NOT IGNORED.**
    #[test]
    fn a_task_carries_the_permission_mode_it_was_given() {
        match parse(&["-t", "look", "-w", ".", "-p", "read-only"]).expect("valid") {
            Parsed::Task {
                permission_mode, ..
            } => assert_eq!(permission_mode, Some(incord_code::PermissionMode::ReadOnly)),
            other => panic!("-t must run a task, got {other:?}"),
        }
    }

    #[test]
    fn a_task_with_model_flag_carries_model() {
        match parse(&[
            "--task",
            "write the brief",
            "-w",
            ".",
            "-m",
            "gpt-5.6-terra",
        ])
        .expect("valid")
        {
            Parsed::Task {
                instruction,
                workspace,
                model,
                ..
            } => {
                assert_eq!(instruction, "write the brief");
                assert_eq!(workspace, PathBuf::from("."));
                assert_eq!(model.as_deref(), Some("gpt-5.6-terra"));
            }
            other => panic!("--task must not start a session, got {other:?}"),
        }
    }

    /// **A SCRIPT ASKS FOR JSON AND GETS IT, OR IS REFUSED.** The format
    /// rides the task; a name nobody knows, or the flag without `-t`, is an
    /// error rather than text a script would then try to parse.
    #[test]
    fn the_output_format_rides_a_task_and_is_refused_elsewhere() {
        for (name, want) in [
            (
                "stream-json",
                incord_code::task_run::OutputFormat::StreamJson,
            ),
            ("json", incord_code::task_run::OutputFormat::Json),
            ("text", incord_code::task_run::OutputFormat::Text),
        ] {
            match parse(&["-t", "do it", "-w", ".", "--output-format", name]).expect("valid") {
                Parsed::Task { format, .. } => assert_eq!(format, want),
                other => panic!("got {other:?}"),
            }
        }
        let err = parse(&["-t", "x", "--output-format", "yaml"]).expect_err("unknown");
        assert!(err.to_string().contains("stream-json"), "{err}");
        let err = parse(&["--output-format", "json"]).expect_err("no task");
        assert!(err.to_string().contains("--task"), "{err}");
        assert!(USAGE.contains("--output-format"));
    }

    /// **THE SPEC GATE IS OFF ONLY FOR A `-t` RUN THAT SAYS SO, IN EITHER
    /// SPELLING — AND AN UNKNOWN VALUE IS AN ERROR.** A typo that fell
    /// through would decide a law's state by accident, and the flag on a mode
    /// that ignores it would be believed.
    #[test]
    fn the_spec_gate_flag_rides_a_task_and_is_refused_elsewhere() {
        use incord_code::spec::SpecGate;
        for (args, want) in [
            (
                &["-t", "x", "-w", ".", "--spec-gate=off"][..],
                SpecGate::Off,
            ),
            (
                &["-t", "x", "-w", ".", "--spec-gate", "off"][..],
                SpecGate::Off,
            ),
            (&["-t", "x", "-w", ".", "--spec-gate=on"][..], SpecGate::On),
        ] {
            match parse(args).expect("valid") {
                Parsed::Task { spec_gate, .. } => assert_eq!(spec_gate, Some(want), "{args:?}"),
                other => panic!("got {other:?}"),
            }
        }
        for typo in ["--spec-gate=maybe", "--spec-gate=", "--spec-gate=OFF"] {
            let err = parse(&["-t", "x", "-w", ".", typo]).expect_err(typo);
            assert!(err.to_string().contains("Valid: on, off"), "{err}");
        }
        assert!(parse(&["-t", "x", "-w", ".", "--spec-gate"]).is_err());
        for elsewhere in [
            &["--spec-gate=off", "-w", "."][..],
            &["--acp", "--spec-gate=off"][..],
        ] {
            let err = parse(elsewhere).expect_err("no task");
            assert!(err.to_string().contains("only applies with `-t`"), "{err}");
        }
        assert!(USAGE.contains("--spec-gate"));
        assert!(USAGE.contains(SpecGate::ENV));
    }

    /// **THE ENVIRONMENT IN A MODE THAT IGNORES IT IS NAMED, NOT SILENTLY
    /// DROPPED** — and the modes that edit nothing stay quiet, the tool server
    /// above all, which inherits the variable from every `-t` run.
    #[test]
    fn a_spec_gate_the_session_ignores_is_said_on_stderr() {
        let repl = parse(&["-w", "."]).expect("valid");
        let note = ignored_spec_gate(&repl, Some("off")).expect("said");
        assert!(note.contains("only `-t` honours it"), "{note}");
        assert!(note.contains("/run"), "{note}");
        let acp = parse(&["--acp", "-p", "read-only"]).expect("valid");
        assert!(ignored_spec_gate(&acp, Some("off"))
            .expect("said")
            .contains("--acp"));
        assert_eq!(ignored_spec_gate(&repl, None), None);
        assert_eq!(ignored_spec_gate(&repl, Some(" ")), None);
        let task = parse(&["-t", "x", "-w", "."]).expect("valid");
        assert_eq!(ignored_spec_gate(&task, Some("off")), None, "-t honours it");
        assert_eq!(
            ignored_spec_gate(&Parsed::ToolServer, Some("off")),
            None,
            "the tool server edits nothing and inherits it from every -t run"
        );
    }

    /// A task with no text is a mistake worth catching at the boundary.
    #[test]
    fn a_task_flag_without_text_is_rejected() {
        assert!(parse(&["--task"]).is_err());
    }

    #[test]
    fn update_is_a_subcommand_with_one_flag() {
        assert!(matches!(
            parse(&["update"]).expect("valid"),
            Parsed::Update { check_only: false }
        ));
        assert!(matches!(
            parse(&["update", "--check"]).expect("valid"),
            Parsed::Update { check_only: true }
        ));
        assert!(parse(&["update", "--force"]).is_err());
        assert!(parse(&["update", "-t", "x"]).is_err());
        // Only in first place: elsewhere it is not a flag incode knows.
        assert!(parse(&["--admin", "update"]).is_err());
    }

    #[test]
    fn help_and_version_exit_without_running() {
        for flag in ["-h", "--help"] {
            match parse(&[flag]).unwrap() {
                Parsed::Exit(text) => assert!(text.contains("USAGE")),
                other => panic!("{flag} must not start a session, got {other:?}"),
            }
        }
        match parse(&["--version"]).unwrap() {
            Parsed::Exit(text) => assert!(text.contains("incode")),
            other => panic!("--version must not start a session, got {other:?}"),
        }
    }

    // --- completions -------------------------------------------------------

    use std::collections::BTreeSet;

    /// The flags a help text names: words of `-` and a letter, or `--` and a
    /// letter, with the punctuation around them cut off.
    fn flags_named_in(text: &str) -> BTreeSet<String> {
        text.split(|c: char| c.is_whitespace() || c == ',' || c == '`')
            .map(|w| w.trim_matches(|c: char| !(c.is_ascii_alphanumeric() || c == '-')))
            .filter(|w| {
                let rest = w.trim_start_matches('-');
                (1..=2).contains(&(w.len() - rest.len()))
                    && rest.starts_with(|c: char| c.is_ascii_alphabetic())
            })
            .map(str::to_string)
            .collect()
    }

    fn table_flags(command: &completions::Command) -> BTreeSet<String> {
        command
            .flags
            .iter()
            .flat_map(|f| std::iter::once(f.long).chain(f.short))
            .map(str::to_string)
            .collect()
    }

    fn sub(name: &str) -> &'static completions::Command {
        COMPLETION
            .subcommands
            .iter()
            .find(|c| c.name == name)
            .unwrap_or_else(|| panic!("no `{name}` in the completion table"))
    }

    fn options_of(usage: &str) -> &str {
        usage.split_once("OPTIONS:").expect("an OPTIONS section").1
    }

    /// **THE TABLE AND THE HELP NAME THE SAME FLAGS**, both ways: a flag added
    /// to `USAGE` and not to the table fails here, and so does the reverse.
    #[test]
    fn the_completion_table_names_the_flags_the_help_does() {
        assert_eq!(table_flags(&COMPLETION), flags_named_in(options_of(USAGE)));
        assert_eq!(
            table_flags(sub("review")),
            flags_named_in(options_of(incord_code::review::USAGE))
        );
        let subcommands: BTreeSet<&str> = USAGE
            .lines()
            .filter_map(|l| l.trim_start().strip_prefix("incode "))
            .filter_map(|rest| rest.split_whitespace().next())
            .filter(|w| w.starts_with(|c: char| c.is_ascii_lowercase()))
            .collect();
        let table: BTreeSet<&str> = COMPLETION.subcommands.iter().map(|c| c.name).collect();
        assert_eq!(table, subcommands);
    }

    /// The arguments that give `flag` a value the parser takes: one set per
    /// fixed value, else one.
    fn with_values(flag: &completions::Flag, spelling: &'static str) -> Vec<Vec<&'static str>> {
        match flag.value {
            completions::Value::None => vec![vec![spelling]],
            completions::Value::Text => vec![vec![spelling, "1"]],
            completions::Value::Path => vec![vec![spelling, "somewhere"]],
            completions::Value::Choice(values) => {
                values.iter().map(|v| vec![spelling, *v]).collect()
            }
        }
    }

    /// **EVERY FLAG AND VALUE OFFERED IS ONE THE PROGRAM TAKES.** A flag may
    /// still be refused for what it is combined with (`--team-mcp` without
    /// `--team-channel`); never as unknown.
    #[test]
    fn every_completed_flag_and_value_is_accepted_by_its_parser() {
        for flag in COMPLETION.flags {
            for spelling in std::iter::once(flag.long).chain(flag.short) {
                // Taken by `main` before `parse_args`, ahead of every thread.
                if spelling == "--sandbox-exec" {
                    continue;
                }
                for args in with_values(flag, spelling) {
                    if let Err(e) = parse(&args) {
                        assert!(!e.to_string().contains("unknown"), "{args:?}: {e}");
                    }
                }
            }
        }
        for flag in sub("update").flags {
            for spelling in std::iter::once(flag.long).chain(flag.short) {
                assert!(parse(&["update", spelling]).is_ok(), "update {spelling}");
            }
        }
        for flag in sub("review").flags {
            for spelling in std::iter::once(flag.long).chain(flag.short) {
                for args in with_values(flag, spelling) {
                    let args: Vec<String> = args.iter().map(|s| (*s).to_string()).collect();
                    incord_code::review::Args::parse(&args)
                        .unwrap_or_else(|e| panic!("review {args:?}: {e}"));
                }
            }
        }
        let ws = tempfile::tempdir().expect("ws");
        let data = tempfile::tempdir().expect("data");
        for verb in sub("lifecycle").verbs {
            if let Err(e) =
                incord_code::runtime::lifecycle::cli(&[(*verb).to_string()], ws.path(), data.path())
            {
                assert!(!e.starts_with("unknown"), "lifecycle {verb}: {e}");
            }
        }
        // `incode remote`: every verb and every flag (with its value) is read
        // by the parser in full before `--help` answers, so this checks them
        // without reading a token or reaching GitHub.
        let remote = |args: &[&str]| {
            let args: Vec<String> = args.iter().map(|s| (*s).to_string()).collect();
            incord_code::remote::cli(&args, ws.path())
        };
        for verb in sub("remote").verbs {
            let said = remote(&[verb, "--help"]).unwrap_or_else(|e| panic!("remote {verb}: {e}"));
            assert_eq!(said.text, incord_code::remote::USAGE, "remote {verb}");
        }
        for flag in sub("remote").flags {
            for spelling in std::iter::once(flag.long).chain(flag.short) {
                for args in with_values(flag, spelling) {
                    let args = [&["run", "a task"][..], &args, &["--help"]].concat();
                    remote(&args).unwrap_or_else(|e| panic!("remote {args:?}: {e}"));
                }
            }
        }
        assert!(remote(&["launch"])
            .expect_err("an unknown verb")
            .starts_with("unknown"));
        for verb in sub("mcp").verbs {
            if let Err(e) =
                incord_code::mcp_config::command(&[(*verb).to_string()], ws.path(), data.path())
            {
                assert!(!e.starts_with("unknown"), "mcp {verb}: {e}");
            }
        }
        // `plugin update` fetches every installed plugin, and `plugin` answers
        // a wrong verb and a missing argument alike, so its verbs are checked
        // against its help — `help` itself by running it.
        for verb in sub("plugin").verbs {
            if *verb == "help" {
                assert_eq!(
                    incord_code::plugins::cli(&["help".to_string()], ws.path()),
                    Ok(incord_code::plugins::USAGE.to_string())
                );
            } else {
                assert!(incord_code::plugins::USAGE.contains(verb), "plugin {verb}");
            }
        }
    }

    #[test]
    fn completions_prints_a_script_for_each_shell_and_refuses_others() {
        for shell in completions::Shell::NAMES {
            match parse(&["completions", shell]).expect("a shell") {
                Parsed::Exit(script) => {
                    // fish spells it `-l permission-mode`.
                    assert!(script.contains("permission-mode"), "{shell}");
                    assert!(script.contains("completions"), "{shell}");
                }
                other => panic!("{shell}: {other:?}"),
            }
        }
        assert!(matches!(
            parse(&["completions", "--help"]),
            Ok(Parsed::Exit(_))
        ));
        assert!(parse(&["completions"]).is_err());
        assert!(parse(&["completions", "cmd"]).is_err());
        assert!(parse(&["completions", "bash", "zsh"]).is_err());
    }

    /// One completion request and what must come back: `words` ends with the
    /// word being completed (`""` after a space).
    struct Case {
        words: &'static [&'static str],
        exactly: Option<&'static [&'static str]>,
        includes: &'static [&'static str],
        excludes: &'static [&'static str],
    }

    const fn case(
        words: &'static [&'static str],
        exactly: Option<&'static [&'static str]>,
        includes: &'static [&'static str],
        excludes: &'static [&'static str],
    ) -> Case {
        Case {
            words,
            exactly,
            includes,
            excludes,
        }
    }

    /// The same requests for every shell, run in an empty folder so a file
    /// name never stands in for a completion.
    const CASES: &[Case] = &[
        case(
            &["incode", "--perm"],
            Some(&["--permission-mode"]),
            &[],
            &[],
        ),
        case(
            &["incode", "-p", ""],
            Some(&[
                "read-only",
                "workspace-write",
                "danger-full-access",
                "prompt",
                "allow",
            ]),
            &[],
            &[],
        ),
        case(
            &["incode", ""],
            None,
            &["update", "review", "plugin", "mcp", "completions"],
            &[],
        ),
        case(&["incode", "--mo"], None, &["--model"], &[]),
        case(
            &["incode", "mcp", ""],
            None,
            &["login", "logout"],
            &["--model"],
        ),
        case(&["incode", "mcp", "list", ""], None, &[], &["login"]),
        // Prefixes, not a bare `--`: PowerShell reads `--` as its own
        // end-of-parameters token and asks no completer for it.
        case(&["incode", "review", "--b"], Some(&["--base"]), &[], &[]),
        case(&["incode", "review", "--ad"], Some(&[]), &[], &[]),
        case(&["incode", "-w", ""], Some(&[]), &[], &[]),
        case(&["incode", "--admin", "up"], None, &[], &["update"]),
        case(
            &["incode", "completions", ""],
            None,
            &["bash", "zsh", "fish", "powershell"],
            &[],
        ),
        case(
            &["incode", "--output-format", "s"],
            Some(&["stream-json"]),
            &[],
            &[],
        ),
    ];

    fn check(shell: &str, case: &Case, got: &[String]) {
        let got: BTreeSet<&str> = got.iter().map(String::as_str).collect();
        if let Some(exactly) = case.exactly {
            let want: BTreeSet<&str> = exactly.iter().copied().collect();
            assert_eq!(got, want, "{shell} {:?}", case.words);
        }
        for word in case.includes {
            assert!(
                got.contains(word),
                "{shell} {:?} lacks {word}: {got:?}",
                case.words
            );
        }
        for word in case.excludes {
            assert!(
                !got.contains(word),
                "{shell} {:?} offers {word}: {got:?}",
                case.words
            );
        }
    }

    /// Run `program args` in `dir` with `input` on stdin; its stdout lines.
    fn run_lines(
        program: &std::path::Path,
        args: &[&str],
        dir: &std::path::Path,
        input: &str,
    ) -> Vec<String> {
        use std::io::Write as _;
        let mut child = std::process::Command::new(program)
            .args(args)
            .current_dir(dir)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap_or_else(|e| panic!("start {}: {e}", program.display()));
        child
            .stdin
            .take()
            .expect("stdin")
            .write_all(input.as_bytes())
            .expect("write stdin");
        let out = child.wait_with_output().expect("wait");
        assert!(
            out.status.success(),
            "{} {args:?}: {}",
            program.display(),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(|l| l.trim_end().to_string())
            .filter(|l| !l.is_empty())
            .collect()
    }

    /// `name` where it can be run, or `None`. On Windows `bash` is Git for
    /// Windows' (as `shell_choice` finds it): the `bash.exe` in the Windows
    /// directory is the WSL launcher.
    fn shell_program(name: &str) -> Option<std::path::PathBuf> {
        let path = std::env::var_os("PATH")?;
        let exe = if cfg!(windows) {
            format!("{name}.exe")
        } else {
            name.to_string()
        };
        if cfg!(windows) && name == "bash" {
            return std::env::split_paths(&path)
                .filter(|dir| dir.join("git.exe").is_file())
                .flat_map(|dir| [dir.join("../bin/bash.exe"), dir.join("../../bin/bash.exe")])
                .find(|candidate| candidate.is_file());
        }
        std::env::split_paths(&path)
            .map(|dir| dir.join(&exe))
            .find(|candidate| candidate.is_file())
    }

    /// A shell test with no shell to run: skipped, and said — unless
    /// `INCODE_TEST_SHELLS` (CI sets it per runner) lists that shell, when a
    /// skip would hide that the script was never run, so it fails.
    fn skip(test: &str, shell: &str) {
        let required = std::env::var("INCODE_TEST_SHELLS").unwrap_or_default();
        assert!(
            !required.split(',').any(|s| s.trim() == shell),
            "{test}: {shell} is required here (INCODE_TEST_SHELLS={required}) and was not found"
        );
        eprintln!("{test}: SKIPPED (no {shell})");
    }

    fn script_for(shell: completions::Shell) -> String {
        completions::script(shell, &COMPLETION).expect("a script")
    }

    /// **BASH COMPLETES WHAT THE TABLE SAYS**, run by bash itself.
    #[test]
    fn bash_completes_from_the_table() {
        let Some(bash) = shell_program("bash") else {
            skip("bash_completes_from_the_table", "bash");
            return;
        };
        let dir = tempfile::tempdir().expect("empty dir");
        let input = format!(
            "{}\nCOMP_WORDS=(\"$@\"); COMP_CWORD=$(( ${{#COMP_WORDS[@]}} - 1 )); _incode\n\
             printf '%s\\n' \"${{COMPREPLY[@]}}\"\n",
            script_for(completions::Shell::Bash)
        );
        for case in CASES {
            let mut args = vec!["-s", "--"];
            args.extend(case.words);
            check("bash", case, &run_lines(&bash, &args, dir.path(), &input));
        }
    }

    /// PowerShell's own completion engine (`TabExpansion2`) asks the
    /// registered completer, as at a prompt.
    #[test]
    fn powershell_completes_from_the_table() {
        let Some(program) = shell_program("pwsh").or_else(|| shell_program("powershell")) else {
            skip("powershell_completes_from_the_table", "powershell");
            return;
        };
        let dir = tempfile::tempdir().expect("empty dir");
        let file = tempfile::tempdir().expect("script dir");
        for case in CASES {
            let line = case.words.join(" ");
            let script = format!(
                "{}\n$line = '{line}'\n\
                 (TabExpansion2 -inputScript $line -cursorColumn $line.Length).CompletionMatches |\n\
                 \x20   ForEach-Object {{ $_.CompletionText }}\n",
                script_for(completions::Shell::PowerShell)
            );
            let path = file.path().join("case.ps1");
            std::fs::write(&path, script).expect("write script");
            let path = path.to_string_lossy().into_owned();
            let got = run_lines(
                &program,
                &[
                    "-NoProfile",
                    "-NonInteractive",
                    "-ExecutionPolicy",
                    "Bypass",
                    "-File",
                    &path,
                ],
                dir.path(),
                "",
            );
            check("powershell", case, &got);
        }
    }

    /// fish's own engine (`complete -C`), where fish is installed.
    #[test]
    fn fish_completes_from_the_table() {
        let Some(fish) = shell_program("fish") else {
            skip("fish_completes_from_the_table", "fish");
            return;
        };
        let dir = tempfile::tempdir().expect("empty dir");
        for case in CASES {
            let line = case.words.join(" ");
            let input = format!(
                "{}\ncomplete -C '{line}'\n",
                script_for(completions::Shell::Fish)
            );
            let got: Vec<String> = run_lines(&fish, &[], dir.path(), &input)
                .into_iter()
                .map(|l| l.split('\t').next().unwrap_or("").to_string())
                .collect();
            check("fish", case, &got);
        }
    }

    /// The zsh function, where zsh is installed, with zsh's `compadd`,
    /// `_files` and `compdef` stood in for: they belong to the completion
    /// system, which needs a terminal. `compadd` keeps what matches the word,
    /// as the real one does.
    #[test]
    fn zsh_completes_from_the_table() {
        let Some(zsh) = shell_program("zsh") else {
            skip("zsh_completes_from_the_table", "zsh");
            return;
        };
        let dir = tempfile::tempdir().expect("empty dir");
        let input = format!(
            "compdef() {{ : }}\n_files() {{ : }}\n\
             compadd() {{ local w; for w in \"${{(@P)2}}\"; do\n\
             \x20   [[ $w == \"${{words[CURRENT]}}\"* ]] && print -r -- \"$w\"; done }}\n\
             {}\nwords=(\"$@\"); CURRENT=$#; _incode; true\n",
            script_for(completions::Shell::Zsh)
        );
        for case in CASES {
            let mut args = vec!["-s", "--"];
            args.extend(case.words);
            check("zsh", case, &run_lines(&zsh, &args, dir.path(), &input));
        }
    }
}
