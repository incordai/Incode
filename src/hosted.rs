//! Incode run by Watchman, its host (the owner, 2026-11-26: Incode is Watchman's own coder, and what Watchman already
//! does is not done twice). Watchman starts Incode with `INCODE_HOST=watchman` (watchman `src-tauri/src/harness.rs`
//! `apply_incode_host_env`), and then:
//!
//! - the orchestrator and worktrees are Watchman's and its engine's: `/run`, `/roadmap` and `/worktree` are not offered
//!   ([`command_offered`], read by `acp_agent/commands.rs`);
//! - `/undo` and `/rewind` stay (the owner, 2026-11-26: "undo and rewind are good"): they put the files back as a turn
//!   found them, which Watchman's own rewind (replacing the last message) does not, so both work side by side, with
//!   Incode's checkpoints kept under `.incode/checkpoints` as anywhere;
//! - the browser is Watchman's: with `INCODE_HOST_INBROWSE` naming the web reader Watchman ships, it is started as the
//!   session's `inbrowse` MCP server ([`browser_server`], read by `acp_agent/mod.rs` `server_specs`), and Incode's own
//!   `WebFetch`, `WebSearch`, `Screenshot` and `RenderPdf` are not offered ([`tool_replaced`], read by
//!   `toolbox/mod.rs` `offered`). Without a reader they stay, so Incode is never left without the web.
//!
//! The sandbox is Watchman's too where its run pool is set up: Watchman then sets `INCODE_SANDBOX_ENGINE=insbx`, which
//! `admin.rs` `resolve_sandbox_engine` already reads; nothing here.
//!
//! Each decision is a pure function of the variables' values (the `*_with` forms), so tests never touch the process
//! environment.

use std::path::{Path, PathBuf};

use crate::toolbox::{ServerSpec, Transport};

/// Who runs this Incode; Watchman sets it to [`WATCHMAN`].
pub const HOST_ENV: &str = "INCODE_HOST";
/// [`HOST_ENV`]'s value when Watchman is the host.
pub const WATCHMAN: &str = "watchman";
/// The web reader Watchman ships, to start as the session's browser.
pub const INBROWSE_ENV: &str = "INCODE_HOST_INBROWSE";
/// The engine that reads text in images for the browser; passed on to it as it is.
pub const OCR_URL_ENV: &str = "INBROWSE_OCR_URL";
/// The browser server's name among the session's MCP servers.
pub const BROWSER_SERVER: &str = "inbrowse";

/// The slash commands Watchman's own features replace: its orchestrator runs the work, and it makes the worktrees.
pub const REPLACED_COMMANDS: [&str; 3] = ["run", "roadmap", "worktree"];

/// Whether Watchman runs this Incode.
#[must_use]
pub fn by_watchman() -> bool {
    by_watchman_with(std::env::var(HOST_ENV).ok().as_deref())
}

/// [`by_watchman`] for the value `host` holds.
#[must_use]
pub fn by_watchman_with(host: Option<&str>) -> bool {
    host.is_some_and(|value| value.trim().eq_ignore_ascii_case(WATCHMAN))
}

/// Whether the slash command `name` (no `/`) is offered here.
#[must_use]
pub fn command_offered(name: &str) -> bool {
    command_offered_with(by_watchman(), name)
}

/// [`command_offered`] for a known host.
#[must_use]
pub fn command_offered_with(hosted: bool, name: &str) -> bool {
    !(hosted && REPLACED_COMMANDS.iter().any(|r| r.eq_ignore_ascii_case(name)))
}

/// The browser Watchman hands this session: its web reader as an MCP server, when Watchman is the host and names one
/// that exists.
#[must_use]
pub(crate) fn browser_server() -> Option<ServerSpec> {
    browser_server_with(
        by_watchman(),
        std::env::var_os(INBROWSE_ENV).map(PathBuf::from).as_deref(),
        std::env::var(OCR_URL_ENV).ok().as_deref(),
    )
}

/// [`browser_server`] for known values.
#[must_use]
pub(crate) fn browser_server_with(hosted: bool, reader: Option<&Path>, ocr_url: Option<&str>) -> Option<ServerSpec> {
    let reader = reader.filter(|path| hosted && path.is_absolute() && path.is_file())?;
    let env = ocr_url
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .map(|url| vec![(OCR_URL_ENV.to_string(), url.to_string())])
        .unwrap_or_default();
    Some(ServerSpec {
        name: BROWSER_SERVER.to_string(),
        transport: Transport::Stdio {
            command: reader.to_path_buf(),
            args: vec!["mcp".to_string()],
            env,
        },
    })
}

/// Whether Incode's own tool `name` is not offered because Watchman's browser stands in for it. Asked whenever a
/// tool list is built, so whether there is a browser is read once: the process's environment does not change.
#[must_use]
pub fn tool_replaced(name: &str) -> bool {
    static BROWSER: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    tool_replaced_with(*BROWSER.get_or_init(|| browser_server().is_some()), name)
}

/// [`tool_replaced`] for a known browser.
#[must_use]
pub fn tool_replaced_with(browser: bool, name: &str) -> bool {
    browser
        && [
            crate::web::FETCH_TOOL,
            crate::web::SEARCH_TOOL,
            crate::toolbox::SCREENSHOT,
            crate::toolbox::RENDER_PDF,
        ]
        .contains(&name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn watchman_is_the_host_only_when_it_says_so() {
        assert!(by_watchman_with(Some("watchman")));
        assert!(by_watchman_with(Some(" Watchman ")));
        assert!(!by_watchman_with(Some("someone")));
        assert!(!by_watchman_with(None));
    }

    /// The owner, 2026-11-26: the orchestrator and worktrees are Watchman's; undo and rewind stay, and nothing else goes.
    #[test]
    fn under_watchman_its_own_commands_replace_incodes() {
        for name in REPLACED_COMMANDS {
            assert!(!command_offered_with(true, name), "{name}");
            assert!(command_offered_with(false, name), "{name}");
        }
        for kept in ["undo", "rewind", "plan", "act", "diff", "agent", "roles", "tools", "doctor", "memories"] {
            assert!(command_offered_with(true, kept), "{kept}");
        }
    }

    #[test]
    fn the_browser_is_watchmans_reader_only_when_it_exists() {
        let dir = tempfile::tempdir().expect("dir");
        let reader = dir.path().join("web-reader.exe");
        std::fs::write(&reader, b"x").expect("write");
        let spec = browser_server_with(true, Some(&reader), Some("http://127.0.0.1:9180")).expect("a browser");
        assert_eq!(spec.name, "inbrowse");
        match spec.transport {
            Transport::Stdio { command, args, env } => {
                assert_eq!(command, reader);
                assert_eq!(args, ["mcp"]);
                assert_eq!(env, [("INBROWSE_OCR_URL".to_string(), "http://127.0.0.1:9180".to_string())]);
            }
            Transport::Http { .. } => panic!("a stdio server"),
        }
        assert!(browser_server_with(false, Some(&reader), None).is_none(), "not hosted");
        assert!(browser_server_with(true, Some(&dir.path().join("gone.exe")), None).is_none(), "missing");
        assert!(browser_server_with(true, Some(Path::new("web-reader.exe")), None).is_none(), "relative");
        assert!(browser_server_with(true, None, None).is_none());
    }

    /// Incode's web tools go only when Watchman's browser stands in, so it is never left without the web.
    #[test]
    fn its_web_tools_go_only_when_watchmans_browser_replaces_them() {
        for name in [crate::web::FETCH_TOOL, crate::web::SEARCH_TOOL, crate::toolbox::SCREENSHOT, crate::toolbox::RENDER_PDF] {
            assert!(tool_replaced_with(true, name), "{name}");
            assert!(!tool_replaced_with(false, name), "{name}");
        }
        assert!(!tool_replaced_with(true, crate::toolbox::WRITE));
    }
}
