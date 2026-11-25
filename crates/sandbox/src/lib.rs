//! Run any command under one policy: what it may write, what it may reach on
//! the network, which environment it gets, and how much it may use.
//!
//! Built for coding agents and the harnesses around them: an agent CLI, a
//! test suite a worker runs, a tool call. The policy is one file
//! ([`policy`]); the same file means the same thing on every platform, and
//! where a platform cannot enforce part of it, [`Sandbox::enforcement`] says
//! so before anything runs. In strict mode (the default) a policy that cannot
//! be enforced in full is refused rather than run with less.
//!
//! # How a command is confined
//!
//! ```text
//! parent (insbx, or your program)          helper (same binary, re-executed)
//!   private temp dir                       setrlimit
//!   allowlisting proxy (network=proxy)     Landlock restrict_self (Linux)
//!   environment computed                   seccomp socket filter (Linux, network)
//!   wall-clock timer, process group        exec(command)  ── confined from here on
//! ```
//!
//! On macOS the helper runs under `sandbox-exec` with a generated Seatbelt
//! profile instead of Landlock. On Windows, which has no `exec`, the parent
//! makes sure each writable root carries its own kept grant and grants the
//! temp directory to a private per-run SID first, and the helper
//! starts the command under a write-restricted token, in a job object, and
//! stays to supervise it (see [`windows`]). The helper is the calling binary
//! re-executed with a private first argument, so a program that embeds this
//! library must call [`enter_if_requested`] first thing in `main`.
//!
//! # Platforms
//!
//! | | filesystem | network | limits |
//! |---|---|---|---|
//! | Linux | Landlock (5.13+) | Landlock TCP (6.7+) + seccomp | setrlimit + wall |
//! | macOS | Seatbelt | Seatbelt | setrlimit + wall |
//! | Windows | write-restricted token + ACL grant (writes only; no `deny_read`) | after `insbx setup-windows`: an offline account WFP cuts off ([`windows::offline`]); else WSL2 (see [`backend`]) | job object + wall |

pub mod backend;
pub mod env;
pub mod limits;
pub mod policy;
pub mod protect;
pub mod proxy;
pub mod seatbelt;
pub mod server;
pub mod wslpath;

pub mod windows;

mod helper;
mod status;
pub use helper::enter_if_requested;
pub use status::{enforcement, Enforcement, Status};

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
mod seccomp;
#[cfg(target_os = "linux")]
pub mod wsl;

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

pub use policy::{FsMode, Inherit, Limits, NetMode, Policy};

/// The first argument that turns the binary into the helper.
pub const ENTER_ARG: &str = "__insbx-enter";

/// Exit code for "the sandbox refused or failed", as `docker run` uses it.
pub const EXIT_SANDBOX: i32 = 125;
/// Exit code when the wall-clock limit killed the command, as `timeout` uses it.
pub const EXIT_TIMEOUT: i32 = 124;

/// What the parent hands the helper, as JSON in one argument.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnterSpec {
    pub fs_mode: FsMode,
    pub roots: Vec<PathBuf>,
    #[serde(default)]
    pub deny_read: Vec<PathBuf>,
    /// Paths whose writes Seatbelt refuses (macOS); on Linux they are
    /// restored after the run instead ([`protect`]).
    #[serde(default)]
    pub protected: Vec<PathBuf>,
    pub temp: PathBuf,
    pub net_mode: NetMode,
    pub proxy_port: Option<u16>,
    pub limits: Limits,
    pub strict: bool,
    /// The command has its own process group: the helper stays as its
    /// supervisor instead of exec'ing it, so that if the parent dies (even by
    /// SIGKILL, which nothing can forward) the whole group dies with it.
    #[serde(default)]
    pub supervise: bool,
    /// Windows: the run's private SID, granted on its temp directory; the
    /// helper restricts the command's token to it and [`Self::root_sids`].
    #[serde(default)]
    pub sid: Option<String>,
    /// Windows: the kept SIDs of this run's writable roots
    /// (`windows::acl::root_sid`), the token's other restricting SIDs. Only
    /// these roots' kept grants are writable to the command.
    #[serde(default)]
    pub root_sids: Vec<String>,
    /// Windows: the parent's process id. The helper watches it and ends the
    /// command's job if the parent dies (there is no parent-death signal).
    #[serde(default)]
    pub parent_pid: Option<u32>,
    /// Windows, network deny: whether this helper starts a second one as the
    /// offline account ([`windows::offline`]), or is that second one.
    #[serde(default)]
    pub offline: Offline,
    /// Windows, network deny: the setup's record, where the first helper
    /// reads the account's password.
    #[serde(default)]
    pub offline_record: Option<PathBuf>,
    /// Windows, `fs.msys`: the SID of the msys account
    /// ([`windows::offline::MSYS_ACCOUNT`]). The command runs as that account
    /// instead of the offline one, and its token trusts that SID. The helper
    /// accepts it only when it is the setup record's.
    #[serde(default)]
    pub msys: Option<String>,
    /// Windows, writes confined with the network allowed: the run-pool account the command runs as, with its own
    /// normal token (`windows::offline::PoolAccount`). The helper accepts it only when the setup record names it.
    #[serde(default)]
    pub pool_account: Option<String>,
    /// Windows, a run-pool run: the user's generic credentials (targets only, never values) the first helper copies
    /// into the run account's logon session (`policy::Env::pass_credentials`, `windows::cred`).
    #[serde(default)]
    pub pass_credentials: Vec<String>,
    /// Windows, the second helper's spec only: the copies the first helper read of `pass_credentials`, written into
    /// this logon session before the command starts (`windows::cred`). Set by the first helper in the spec that
    /// travels in [`INNER_ENV`] (never on a command line); always empty in a spec passed as an argument.
    #[cfg(windows)]
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) inner_credentials: Vec<windows::cred::Copied>,
}

/// Who a run's command runs as, for its [`EnterSpec`]: the run's private SID
/// and, under network deny or proxy on Windows, the offline account (or, for
/// an `msys` run, the msys account), or, with the network allowed and a run pool, a pool account.
struct RunIdentity {
    sid: Option<String>,
    root_sids: Vec<String>,
    offline: Offline,
    offline_record: Option<PathBuf>,
    msys: Option<String>,
    pool_account: Option<String>,
}

impl RunIdentity {
    /// The caller's own user, unrestricted by a SID: every run off Windows.
    #[cfg(not(windows))]
    fn caller() -> Self {
        Self {
            sid: None,
            root_sids: Vec::new(),
            offline: Offline::No,
            offline_record: None,
            msys: None,
            pool_account: None,
        }
    }

    /// Windows: the lease's SID when there is one, and the offline account
    /// when the setup is ready for this run (the msys account instead, with
    /// `msys`; the run-pool account `pool_account` when the lease took one).
    #[cfg(windows)]
    fn of(
        lease: Option<&windows::acl::Lease>,
        offline: Option<&windows::offline::Ready>,
        msys: bool,
        pool_account: Option<String>,
    ) -> Self {
        Self {
            sid: lease.map(|l| l.sid().to_string()),
            root_sids: lease.map(|l| l.root_sids().to_vec()).unwrap_or_default(),
            offline: if offline.is_some() {
                Offline::Launch
            } else {
                Offline::No
            },
            offline_record: offline.map(|r| r.record.clone()),
            msys: offline.filter(|_| msys && pool_account.is_none()).map(|ready| ready.msys_sid.clone()),
            pool_account,
        }
    }
}

/// The helper's part in running a command as the offline account (Windows,
/// network deny).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Offline {
    /// The command runs as the caller's user.
    #[default]
    No,
    /// This helper starts the second helper as the offline account.
    Launch,
    /// This helper is that second helper, running as the account.
    Inner,
}

/// What the first helper hands the second, in [`INNER_ENV`]
/// (`CreateProcessWithLogonW` takes at most 1024 characters of command line).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) struct InnerLaunch {
    pub spec: EnterSpec,
    pub program: String,
    pub args: Vec<String>,
}

/// The variable [`InnerLaunch`] travels in; removed before the command
/// starts.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) const INNER_ENV: &str = "INSBX_INNER_LAUNCH";
/// The helper's argument that says its spec is in [`INNER_ENV`].
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) const INNER_ARG: &str = "@env";

/// A policy ready to run commands.
#[derive(Debug, Clone)]
pub struct Sandbox {
    policy: Policy,
    helper: Option<PathBuf>,
    strict: bool,
    /// The environment the policy's `[env]` rules start from. Default: this
    /// process's own.
    base_env: Option<Vec<(OsString, OsString)>>,
}

/// Everything a running command needs kept alive: the proxy and the private
/// temp directory. Dropped after the command exits.
///
/// **Keep it until the command has ended.** On Windows it holds the run's ACL
/// grants and, for an `msys` run, the lock that keeps msys runs one at a time
/// (`Global\insbx-msys`); dropping it while the helper still runs takes the
/// grants back and releases the lock under a command that is still the msys
/// account, which a second msys run could then share. [`Sandbox::run`] and
/// [`Sandbox::run_captured`] do this: they hold it past the wait, and kill the
/// command if the wait itself fails. A caller that spawns the [`Command`]
/// itself must do the same.
pub struct Guard {
    proxy: Option<proxy::Proxy>,
    /// Windows: the run's ACL grant on its roots and temp directory, revoked
    /// when dropped. Declared before `temp` so it drops first, while the
    /// temp directory still exists to be revoked.
    #[cfg(windows)]
    _lease: Option<windows::acl::Lease>,
    temp: TempDir,
    pub enforcement: Enforcement,
    protected: Option<protect::Snapshot>,
    /// Whether the command runs in its own process group (only with a
    /// wall-clock limit and a non-terminal stdin); kill `-pid` to stop it all.
    pub own_group: bool,
}

impl Guard {
    /// The proxy's decisions so far (empty without a proxy).
    #[must_use]
    pub fn decisions(&self) -> Vec<proxy::Decision> {
        self.proxy
            .as_ref()
            .map(proxy::Proxy::decisions)
            .unwrap_or_default()
    }

    /// Put back whatever the command changed under the protected paths
    /// (`fs.protect_git`), and say what. Call once the command has exited.
    #[must_use]
    pub fn restore_protected(&self) -> Vec<String> {
        self.protected
            .as_ref()
            .map(protect::Snapshot::restore)
            .unwrap_or_default()
    }

    /// The command's private temp directory.
    #[must_use]
    pub fn temp_dir(&self) -> &Path {
        &self.temp.path
    }
}

/// How a command ended.
#[derive(Debug)]
pub struct Outcome {
    pub status: ExitStatus,
    pub timed_out: bool,
    pub decisions: Vec<proxy::Decision>,
    /// Protected paths the command changed, which were put back.
    pub restored: Vec<String>,
}

impl Outcome {
    /// The exit code a shell would report: the command's, 128 + signal, or
    /// [`EXIT_TIMEOUT`].
    #[must_use]
    pub fn code(&self) -> i32 {
        if self.timed_out {
            return EXIT_TIMEOUT;
        }
        if let Some(c) = self.status.code() {
            return c;
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            if let Some(sig) = self.status.signal() {
                return 128 + sig;
            }
        }
        1
    }
}

/// Whether a Windows grant that could not be made refuses the run. Strict
/// always does; best effort normally runs the command with the writes
/// unconfined and the network open (and says so), but NEVER an `msys` run: it
/// is a request for a particular confinement, and falling back to none after
/// a lock timeout or a failed mutex would run Git Bash with no sandbox at all.
#[cfg_attr(not(windows), allow(dead_code))]
fn lease_failure_refuses(strict: bool, msys: bool) -> bool {
    strict || msys
}

impl Sandbox {
    #[must_use]
    pub fn new(policy: Policy) -> Self {
        Self {
            policy,
            helper: None,
            strict: true,
            base_env: None,
        }
    }

    /// Start the command's environment from `vars` instead of this process's
    /// own, for a caller that filters it first. The policy's `[env]` rules
    /// still apply on top, and the run's own variables (the temp directory,
    /// the proxy) are still added.
    #[must_use]
    pub fn inherit_from(mut self, vars: Vec<(OsString, OsString)>) -> Self {
        self.base_env = Some(vars);
        self
    }

    /// The binary re-executed as the helper. Default: the current executable,
    /// which must then call [`enter_if_requested`].
    #[must_use]
    pub fn helper(mut self, exe: impl Into<PathBuf>) -> Self {
        self.helper = Some(exe.into());
        self
    }

    /// Strict (the default): refuse to run when any part of the policy cannot
    /// be enforced. Off: run with what can be, and say what could not.
    #[must_use]
    pub fn strict(mut self, strict: bool) -> Self {
        self.strict = strict;
        self
    }

    #[must_use]
    pub fn policy(&self) -> &Policy {
        &self.policy
    }

    /// What this machine will enforce of the policy.
    #[must_use]
    pub fn enforcement(&self) -> Enforcement {
        enforcement(&self.policy)
    }

    /// The confined [`Command`] for `program args`, started in `cwd`, and the
    /// guard to keep alive until it exits. The caller sets the pipes and
    /// spawns it; [`Self::spawn`] does all of that.
    ///
    /// # Errors
    /// In strict mode when part of the policy cannot be enforced; when a
    /// writable root is missing; when the proxy or temp dir cannot be made.
    pub fn command(
        &self,
        program: impl AsRef<std::ffi::OsStr>,
        args: &[OsString],
        cwd: &Path,
    ) -> Result<(Command, Guard), String> {
        let enforcement = self.enforcement();
        let gaps = enforcement.gaps();
        if self.strict && !gaps.is_empty() {
            return Err(format!(
                "this policy cannot be fully enforced here (run with --best-effort to accept):\n  {}",
                gaps.join("\n  ")
            ));
        }
        // The kept roots (`--keep-w`) are writable roots like the others everywhere; only a Windows pool run treats
        // them apart (`windows_lease`).
        let kept_roots = self.policy.resolved_kept_roots(cwd)?;
        let mut roots = self.policy.resolved_roots(cwd)?;
        roots.extend(kept_roots.iter().cloned());
        let (deny_read, block_interop) = self.hidden_paths(cwd, &roots)?;
        let protected = (self.policy.fs.mode == FsMode::WorkspaceWrite
            && self.policy.fs.protect_git)
            .then(|| protect::Snapshot::take(protect::git_paths(&roots)));
        let temp = TempDir::new()?;
        // Windows has no process groups: the helper's job object does that.
        let own_group =
            cfg!(unix) && self.policy.limits.wall_secs.is_some() && !stdin_is_terminal();
        let helper = match &self.helper {
            Some(h) => h.clone(),
            None => std::env::current_exe().map_err(|e| format!("cannot name the helper: {e}"))?,
        };
        // Windows, network deny or proxy: the command runs as the offline
        // account, when `insbx setup-windows` has made it (otherwise the gap
        // was refused above, or accepted with --best-effort).
        // Network allowed with the writes confined: a run-pool account when the setup made a pool, so the command
        // runs with that account's normal token, which Windows TLS accepts (it refuses every write-restricted
        // token; the owner, 2026-11-25). Without a pool, the write-restricted token as before.
        #[cfg(windows)]
        let mut offline = if self.policy.network.mode == NetMode::Allow {
            if self.policy.fs.mode == FsMode::Off {
                None
            } else {
                windows::setup::ready().as_ref().ok().filter(|r| !r.pool.is_empty()).cloned()
            }
        } else {
            windows::setup::ready().as_ref().ok().cloned()
        };
        // The program as the helper will find it (the parent's PATH, which
        // the command's environment starts from), so the offline account
        // may read it: see `windows::offline_reads`.
        #[cfg(windows)]
        let program_path = program.as_ref().to_str().and_then(|p| {
            let path = std::env::var("PATH").ok();
            let pathext = std::env::var("PATHEXT").ok();
            let exists = |c: &str| cwd.join(c).is_file();
            windows::resolve_program(p, path.as_deref(), pathext.as_deref(), &exists)
                .map(|found| cwd.join(found))
        });
        // The lease, and the run-pool account the run took (if any).
        #[cfg(windows)]
        let (lease, pool_account) =
            self.windows_lease(&roots, &temp, cwd, &helper, program_path.as_deref(), &mut offline)?;
        // As the offline account, the command may only reach the loopback
        // ports the setup's filter permits: the proxy listens on one.
        #[cfg(windows)]
        let proxy_ports = offline.as_ref().map(|r| r.proxy_ports);
        #[cfg(not(windows))]
        let proxy_ports: Option<(u16, u16)> = None;
        let proxy = self.start_proxy(proxy_ports)?;
        #[allow(unused_mut)]
        let mut environment = self.environment(&temp, proxy.as_ref(), block_interop);
        // A run-pool run is another account than the repository's owner: git refuses such a repository ("dubious
        // ownership") unless it is a safe.directory, which git takes from command-line config, and the
        // GIT_CONFIG_COUNT variables are that (measured as insbx-run-1, 2026-11-25). Only this run's roots and folder.
        #[cfg(windows)]
        if pool_account.is_some() {
            let mut dirs: Vec<PathBuf> = roots.clone();
            dirs.push(cwd.to_path_buf());
            git_safe_directories(&mut environment, &dirs);
        }
        // Windows: who the command runs as. Elsewhere the caller, always.
        #[cfg(windows)]
        let identity = RunIdentity::of(lease.as_ref(), offline.as_ref(), self.policy.fs.msys, pool_account);
        #[cfg(not(windows))]
        let identity = RunIdentity::caller();

        let spec = EnterSpec {
            fs_mode: self.policy.fs.mode,
            roots: roots.clone(),
            deny_read,
            protected: protected
                .as_ref()
                .map(|s| s.paths().to_vec())
                .unwrap_or_default(),
            temp: temp.path.clone(),
            net_mode: self.policy.network.mode,
            proxy_port: proxy.as_ref().map(proxy::Proxy::port),
            limits: self.policy.limits.clone(),
            strict: self.strict,
            supervise: own_group,
            sid: identity.sid,
            root_sids: identity.root_sids,
            parent_pid: Some(std::process::id()),
            offline: identity.offline,
            offline_record: identity.offline_record,
            msys: identity.msys,
            // Only a run as another account needs the user's credentials copied; a run as the user has them.
            pass_credentials: if identity.pool_account.is_some() {
                self.policy.env.pass_credentials.clone()
            } else {
                Vec::new()
            },
            pool_account: identity.pool_account,
            #[cfg(windows)]
            inner_credentials: Vec::new(),
        };
        let spec_json = serde_json::to_string(&spec).map_err(|e| e.to_string())?;

        let mut cmd = wrap_platform(&helper, &spec, &roots);
        cmd.arg(ENTER_ARG)
            .arg(spec_json)
            .arg("--")
            .arg(program)
            .args(args)
            .current_dir(cwd)
            .env_clear()
            .envs(environment);
        if own_group {
            set_own_process_group(&mut cmd);
        }

        Ok((
            cmd,
            Guard {
                proxy,
                #[cfg(windows)]
                _lease: lease,
                temp,
                enforcement,
                protected,
                own_group,
            },
        ))
    }

    /// The paths the command may not read (`deny_read`, resolved), and
    /// whether WSL interop is blocked. Inside WSL2 a Windows program started
    /// from the sandbox would run outside it altogether, so the interop
    /// interpreter and sockets are hidden too, unless a writable root holds
    /// them.
    fn hidden_paths(&self, cwd: &Path, roots: &[PathBuf]) -> Result<(Vec<PathBuf>, bool), String> {
        #[allow(unused_mut)]
        let mut deny_read = self.policy.resolved_deny_read(cwd, roots)?;
        #[cfg(target_os = "linux")]
        let block_interop = self.policy.fs.mode != FsMode::Off
            && self.policy.fs.block_wsl_interop
            && wsl::detected();
        #[cfg(not(target_os = "linux"))]
        let block_interop = false;
        #[cfg(target_os = "linux")]
        if block_interop {
            for p in wsl::interop_paths() {
                if !deny_read.contains(&p) && !roots.iter().any(|r| p.starts_with(r)) {
                    deny_read.push(p);
                }
            }
        }
        Ok((deny_read, block_interop))
    }

    /// Windows: grant the writable roots and the temp directory to a private
    /// SID for this run, before the helper restricts the command's token to
    /// it; under network deny to the offline account as well, with the
    /// current folder and the helper program to read (an `msys` run: to the
    /// msys account instead, all of it for this run alone, and holding the
    /// one-at-a-time lock of `Global\insbx-msys`). A grant that fails
    /// refuses the run in strict mode; best effort runs it with the writes
    /// unconfined and the network open (`offline` is cleared), and says so.
    /// Returns the lease and, for a run-pool run, the name of the account it took.
    #[cfg(windows)]
    fn windows_lease(
        &self,
        roots: &[PathBuf],
        temp: &TempDir,
        cwd: &Path,
        helper: &Path,
        program: Option<&Path>,
        offline: &mut Option<windows::offline::Ready>,
    ) -> Result<(Option<windows::acl::Lease>, Option<String>), String> {
        if self.policy.fs.mode == FsMode::Off && offline.is_none() {
            return Ok((None, None));
        }
        let real = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        // Network allowed (so `offline` is here only for its pool): this run takes a free pool account of its own,
        // its lock held by the lease, granted per run like the msys account (no kept ACE, no shared grant).
        let pool_run = self.policy.network.mode == NetMode::Allow && offline.is_some();
        // A pool run's kept roots (`--keep-w`) are granted and labelled once and kept, after the lease; the rest are
        // this run's.
        let kept = if pool_run { self.policy.resolved_kept_roots(cwd)? } else { Vec::new() };
        let mut grant: Vec<PathBuf> = roots.iter().filter(|r| !kept.contains(r)).cloned().collect();
        if self.policy.fs.mode == FsMode::Off {
            // Not confined, but another account: give it the folder it was
            // started in, so it can work there at all.
            grant.push(real(cwd));
        }
        // The account's reads are what neither a root nor the temp directory
        // already gives it.
        let mut granted = grant.clone();
        granted.push(temp.path.clone());
        let pool = match offline.as_ref().filter(|_| pool_run) {
            Some(ready) => Some(windows::acl::take_pool_account(&ready.pool)?),
            None => None,
        };
        // The account this run took, and every pool account: the others are denied this run's folders (`windows::label`).
        let pool_sid = pool.as_ref().map(|(_, _, sid)| sid.clone()).unwrap_or_default();
        let pool_sids: Vec<String> = offline
            .as_ref()
            .map(|ready| ready.pool.iter().map(|(_, sid)| sid.clone()).collect())
            .unwrap_or_default();
        let account = offline.as_ref().map(|ready| {
            let mut reads = windows::offline_reads(
                &granted,
                &real(cwd),
                &real(helper),
                program.map(real).as_deref(),
            );
            // A pool run commits as the user: git reads the user's own config, which a run account may not read
            // otherwise (and git stops on a global config it cannot read). Granted for this run alone.
            if pool.is_some() {
                reads.extend(windows::user_git_config_files());
            }
            // A pool run also reads the user's own tools (npm, cargo...), kept; each tool folder's parents are listed
            // for the run so a tool can find its own path (node resolves every folder above it).
            let tools = if pool.is_some() {
                let profile = std::env::var_os("USERPROFILE").map(PathBuf::from);
                windows::user_tool_dirs(
                    std::env::var_os("PATH").as_deref(),
                    profile.as_deref(),
                    std::env::var_os("RUSTUP_HOME").map(PathBuf::from),
                )
            } else {
                Vec::new()
            };
            // An msys run uses the msys account, granted for this run alone
            // (`per_run`), and needs no parent listed: Git Bash does not
            // look the current folder up in its parent.
            let msys = self.policy.fs.msys && pool.is_none();
            let profiles = windows::profiles_dir();
            windows::acl::OfflineGrant {
                user: match &pool {
                    Some((_, _, sid)) => sid.clone(),
                    None if msys => ready.msys_sid.clone(),
                    None => ready.sid.clone(),
                },
                // PowerShell lists the current folder's parent to start in
                // it at all.
                parents: if msys {
                    Vec::new()
                } else {
                    let mut parents = windows::offline_parents(&granted, &reads, &real(cwd), profiles.as_deref());
                    for tool in &tools {
                        for parent in windows::offline_parents(&granted, &tools, tool, profiles.as_deref()) {
                            if !windows::is_listed(&parent, &parents) {
                                parents.push(parent);
                            }
                        }
                    }
                    parents
                },
                tools,
                reads,
                per_run: msys || pool.is_some(),
                held: pool.as_ref().map(|(lock, _, _)| lock.clone()),
            }
        });
        let pool_account = pool.map(|(_, name, _)| name);
        let msys = account.as_ref().is_some_and(|a| a.per_run);
        match windows::acl::Lease::acquire(&grant, &temp.path, account) {
            // A run-pool command runs at Low integrity (`windows::token::plain`): the folders it is granted, and only
            // those, are labelled Low for the run, so it can write nowhere else whatever a folder grants, and every
            // other pool account is denied writing them while it runs, so two runs never write each other's folders
            // (the owner, 2026-11-25). Never best effort: a run whose folders cannot be prepared is refused.
            Ok(mut lease) if pool_account.is_some() => {
                let labels = windows::label::LabelLease::acquire(&granted, &pool_sid, &pool_sids)
                    .map_err(|e| format!("the run's folders could not be prepared for it, so it was not run: {e}"))?;
                lease.hold_labels(labels);
                // The kept roots: granted to this account and labelled Low once, then only checked (no walk).
                for root in &kept {
                    windows::acl::keep_pool_write(root, &pool_sid)
                        .and_then(|()| windows::label::keep_low(root))
                        .map_err(|e| format!("the kept folder {} could not be prepared, so the run was not run: {e}", root.display()))?;
                }
                Ok((Some(lease), pool_account))
            }
            Ok(lease) => Ok((Some(lease), pool_account)),
            Err(e) if lease_failure_refuses(self.strict, msys) => Err(if self.strict {
                e
            } else {
                format!("an msys run is never run unconfined, best effort or not: {e}")
            }),
            Err(e) => {
                eprintln!("insbx: writes not confined and network not denied (best effort): {e}");
                *offline = None;
                // No lease, so no pool account is held either: the command runs as the caller.
                Ok((None, None))
            }
        }
    }

    /// Under `proxy`: the allowlisting proxy for this run, listening in
    /// `ports` when the offline account may reach only those, otherwise on
    /// any loopback port. `None` for every other network mode.
    fn start_proxy(&self, ports: Option<(u16, u16)>) -> Result<Option<proxy::Proxy>, String> {
        if self.policy.network.mode != NetMode::Proxy {
            return Ok(None);
        }
        let allowlist = proxy::Allowlist::new(
            &self.policy.network.allow,
            self.policy.network.allow_private,
        )?
        .with_loopback_ports(&self.policy.network.loopback_ports);
        let upstream = proxy::Upstream::from_env(|k| std::env::var(k).ok());
        let started = match ports {
            Some(range) => proxy::Proxy::start_in(allowlist, upstream, range),
            None => proxy::Proxy::start(allowlist, upstream),
        };
        started.map(Some).map_err(|e| format!("proxy: {e}"))
    }

    /// The command's environment: the policy's filter over the caller's (or
    /// the given base) environment, with the private temp directory as
    /// `TMPDIR`/`TMP`/`TEMP`, the proxy's variables, and no `WSL_INTEROP`
    /// when interop is blocked.
    fn environment(
        &self,
        temp: &TempDir,
        proxy: Option<&proxy::Proxy>,
        block_interop: bool,
    ) -> Vec<(OsString, OsString)> {
        let mut extra: Vec<(String, String)> = Vec::new();
        let temp_str = temp.path.to_string_lossy().into_owned();
        for k in ["TMPDIR", "TMP", "TEMP"] {
            extra.push((k.into(), temp_str.clone()));
        }
        // PRIVATE CACHES PER RUN (the owner, 2026-11-25): with the writes confined, the package managers' caches live
        // in this run's private temp directory, never in the user's shared ones, which a run could poison for every
        // other project (and cannot write anyway). The policy's own `set` still wins (it is applied after these).
        if self.policy.fs.mode != FsMode::Off {
            extra.extend(private_caches(&temp.path));
        }
        if let Some(p) = proxy {
            extra.extend(p.client_env());
        }
        let inherited = match &self.base_env {
            Some(vars) => vars.clone(),
            None => std::env::vars_os().collect(),
        };
        let mut environment = env::compute(&self.policy.env, inherited, &extra);
        if block_interop {
            environment.retain(|(k, _)| k != "WSL_INTEROP");
        }
        environment
    }

    /// Run `program args` in `cwd` with the caller's stdio, enforcing the
    /// wall-clock limit, and wait for it.
    ///
    /// # Errors
    /// As [`Self::command`], or when the command cannot be started.
    pub fn run(
        &self,
        program: impl AsRef<std::ffi::OsStr>,
        args: &[OsString],
        cwd: &Path,
    ) -> Result<Outcome, String> {
        let (mut cmd, guard) = self.command(program, args, cwd)?;
        let wall = self.policy.limits.wall_secs.map(Duration::from_secs);
        let own_group = guard.own_group;
        let child = cmd
            .spawn()
            .map_err(|e| format!("cannot start the helper: {e}"))?;
        if own_group {
            forward_signals_to_group(child.id());
        }
        let (status, timed_out) = wait(child, wall, own_group)?;
        Ok(Outcome {
            status,
            timed_out,
            decisions: guard.decisions(),
            restored: guard.restore_protected(),
        })
    }
}

/// A command's result with what it printed, kept up to a limit.
#[derive(Debug)]
pub struct Captured {
    pub outcome: Outcome,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    /// Bytes printed in all, including what was cut.
    pub stdout_total: u64,
    pub stderr_total: u64,
}

impl Sandbox {
    /// Run `program args` in `cwd` with `stdin` fed in, keep the first
    /// `max_output` bytes of each output stream, and wait for it.
    ///
    /// For a server running commands on someone else's behalf: no signal is
    /// forwarded (the server's own signals are its own), and when the command
    /// has its own process group (a wall-clock limit is set) the whole group
    /// is killed once the command ends, so nothing it left running in the
    /// background outlives the run.
    ///
    /// # Errors
    /// As [`Self::command`], or when the command cannot be started.
    pub fn run_captured(
        &self,
        program: impl AsRef<std::ffi::OsStr>,
        args: &[OsString],
        cwd: &Path,
        stdin: Option<&[u8]>,
        max_output: usize,
    ) -> Result<Captured, String> {
        use std::process::Stdio;
        let (mut cmd, guard) = self.command(program, args, cwd)?;
        cmd.stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
        let wall = self.policy.limits.wall_secs.map(Duration::from_secs);
        let own_group = guard.own_group;
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("cannot start the helper: {e}"))?;
        let out = child.stdout.take().map(|s| drain(s, max_output));
        let err = child.stderr.take().map(|s| drain(s, max_output));
        if let (Some(input), Some(mut pipe)) = (stdin, child.stdin.take()) {
            let input = input.to_vec();
            std::thread::spawn(move || {
                use std::io::Write;
                let _ = pipe.write_all(&input);
            });
        }
        let pid = child.id();
        let (status, timed_out) = wait(child, wall, own_group)?;
        if own_group {
            kill_group(pid);
        }
        let collect = |h: Option<std::thread::JoinHandle<(Vec<u8>, u64)>>| {
            h.and_then(|h| h.join().ok()).unwrap_or_default()
        };
        let (stdout, stdout_total) = collect(out);
        let (stderr, stderr_total) = collect(err);
        Ok(Captured {
            outcome: Outcome {
                status,
                timed_out,
                decisions: guard.decisions(),
                restored: guard.restore_protected(),
            },
            stdout,
            stderr,
            stdout_total,
            stderr_total,
        })
    }
}

/// Read a stream to its end on its own thread, keeping the first `max` bytes
/// and counting the rest.
fn drain(
    mut stream: impl std::io::Read + Send + 'static,
    max: usize,
) -> std::thread::JoinHandle<(Vec<u8>, u64)> {
    std::thread::spawn(move || {
        let mut kept = Vec::new();
        let mut total = 0u64;
        let mut buf = [0u8; 8192];
        while let Ok(n) = stream.read(&mut buf) {
            if n == 0 {
                break;
            }
            total += n as u64;
            let room = max.saturating_sub(kept.len());
            kept.extend_from_slice(&buf[..n.min(room)]);
        }
        (kept, total)
    })
}

/// Kill a process group the sandbox created, whatever is left in it.
fn kill_group(pid: u32) {
    #[cfg(unix)]
    if let Ok(pid) = i32::try_from(pid) {
        // SAFETY: signalling a process group this crate created.
        unsafe {
            libc::kill(-pid, libc::SIGKILL);
        }
    }
    #[cfg(not(unix))]
    let _ = pid;
}

/// `path` as commands expect to see it. On Windows `canonicalize` returns
/// `\\?\C:\...`, which `cmd.exe` refuses as a working folder and which
/// does not accept `/`; this gives back `C:\...`. Elsewhere, unchanged.
#[must_use]
pub fn plain_path(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        PathBuf::from(windows::strip_verbatim(&path.to_string_lossy()))
    }
    #[cfg(not(windows))]
    {
        path
    }
}

/// The helper invocation, under `sandbox-exec` on macOS.
#[cfg(target_os = "macos")]
fn wrap_platform(helper: &Path, spec: &EnterSpec, roots: &[PathBuf]) -> Command {
    if spec.fs_mode == FsMode::Off && spec.net_mode == NetMode::Allow {
        return Command::new(helper);
    }
    let mut cmd = Command::new(seatbelt::SANDBOX_EXEC);
    let real = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    cmd.arg("-D")
        .arg(format!("TMP={}", real(&spec.temp).display()));
    for (i, root) in roots.iter().enumerate() {
        cmd.arg("-D").arg(format!("WS{i}={}", real(root).display()));
    }
    for (i, hidden) in spec.deny_read.iter().enumerate() {
        cmd.arg("-D")
            .arg(format!("DR{i}={}", real(hidden).display()));
    }
    for (i, kept) in spec.protected.iter().enumerate() {
        cmd.arg("-D").arg(format!("PR{i}={}", real(kept).display()));
    }
    cmd.arg("-p").arg(seatbelt::profile(
        spec.fs_mode,
        roots.len(),
        spec.deny_read.len(),
        spec.protected.len(),
        spec.net_mode,
        spec.proxy_port,
    ));
    cmd.arg(helper);
    cmd
}

#[cfg(not(target_os = "macos"))]
fn wrap_platform(helper: &Path, _spec: &EnterSpec, _roots: &[PathBuf]) -> Command {
    Command::new(helper)
}

/// A command gets its own process group only when it has a wall-clock limit,
/// so the limit can kill everything it started; [`Sandbox::run`] then
/// forwards the termination signals it receives, and the supervisor in the
/// helper kills the group if the parent dies. Skipped when stdin is a
/// terminal: a background process group cannot read the terminal, so an
/// interactive command keeps the caller's group (the limit then kills the
/// command itself).
fn stdin_is_terminal() -> bool {
    #[cfg(unix)]
    {
        // SAFETY: isatty only inspects the descriptor.
        unsafe { libc::isatty(0) == 1 }
    }
    #[cfg(not(unix))]
    {
        false
    }
}

fn set_own_process_group(cmd: &mut Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    #[cfg(not(unix))]
    let _ = cmd;
}

#[cfg(unix)]
static FORWARD_TO: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);

#[cfg(unix)]
extern "C" fn forward(sig: libc::c_int) {
    let pgid = FORWARD_TO.load(std::sync::atomic::Ordering::Relaxed);
    if pgid > 0 {
        // SAFETY: kill is async-signal-safe.
        unsafe {
            libc::kill(-pgid, sig);
        }
    }
}

/// Pass SIGINT, SIGTERM, SIGHUP and SIGQUIT on to the command's process
/// group, so a caller that stops insbx stops what insbx started.
fn forward_signals_to_group(pid: u32) {
    #[cfg(unix)]
    {
        let Ok(pid) = i32::try_from(pid) else { return };
        FORWARD_TO.store(pid, std::sync::atomic::Ordering::Relaxed);
        for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP, libc::SIGQUIT] {
            // SAFETY: installing a handler that only calls kill.
            unsafe {
                libc::signal(
                    sig,
                    forward as extern "C" fn(libc::c_int) as libc::sighandler_t,
                );
            }
        }
    }
    #[cfg(not(unix))]
    let _ = pid;
}

/// Wait for the command, enforcing the wall-clock limit. When the wait itself
/// fails the command is killed before the error is returned: the caller drops
/// the [`Guard`] (the run's grants, the msys lock) on that error, and nothing
/// those guard may be left running.
fn wait(
    mut child: Child,
    wall: Option<Duration>,
    own_group: bool,
) -> Result<(ExitStatus, bool), String> {
    let result = wait_for(&mut child, wall, own_group);
    if result.is_err() {
        kill(&mut child, own_group);
        let _ = child.wait();
    }
    result
}

fn wait_for(
    child: &mut Child,
    wall: Option<Duration>,
    own_group: bool,
) -> Result<(ExitStatus, bool), String> {
    let Some(wall) = wall else {
        return child.wait().map(|s| (s, false)).map_err(|e| e.to_string());
    };
    let deadline = Instant::now() + wall;
    loop {
        if let Some(status) = child.try_wait().map_err(|e| e.to_string())? {
            return Ok((status, false));
        }
        if Instant::now() >= deadline {
            kill(child, own_group);
            let status = child.wait().map_err(|e| e.to_string())?;
            return Ok((status, true));
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn kill(child: &mut Child, own_group: bool) {
    #[cfg(unix)]
    if own_group {
        if let Ok(pid) = i32::try_from(child.id()) {
            // SAFETY: signalling a process group we created.
            unsafe {
                libc::kill(-pid, libc::SIGKILL);
            }
            return;
        }
    }
    let _ = own_group;
    let _ = child.kill();
}

/// Add `safe.directory = <dir>` for each of `dirs` to `environment` as git command-line config (`GIT_CONFIG_COUNT`,
/// `GIT_CONFIG_KEY_n`, `GIT_CONFIG_VALUE_n`), after any entries the environment already carries. Paths are written
/// with forward slashes, as git compares them. For a run-pool run (`Sandbox::command`).
#[cfg_attr(not(windows), allow(dead_code))]
fn git_safe_directories(environment: &mut Vec<(OsString, OsString)>, dirs: &[PathBuf]) {
    let get = |env: &Vec<(OsString, OsString)>, k: &str| {
        env.iter().find(|(key, _)| key.eq_ignore_ascii_case(k)).map(|(_, v)| v.to_string_lossy().into_owned())
    };
    let mut n: usize = get(environment, "GIT_CONFIG_COUNT").and_then(|c| c.trim().parse().ok()).unwrap_or(0);
    for dir in dirs {
        let value = dir.to_string_lossy().replace('\\', "/");
        let value = value.strip_prefix("//?/").unwrap_or(&value).to_string();
        environment.push((format!("GIT_CONFIG_KEY_{n}").into(), "safe.directory".into()));
        environment.push((format!("GIT_CONFIG_VALUE_{n}").into(), value.into()));
        n += 1;
    }
    environment.retain(|(k, _)| !k.eq_ignore_ascii_case("GIT_CONFIG_COUNT"));
    environment.push(("GIT_CONFIG_COUNT".into(), n.to_string().into()));
}

/// The cache variables a confined run gets, each a folder of `temp` (the run's private temp directory), for
/// `Sandbox::environment`: npm, Yarn, pnpm, pip, Cargo and Go. Each tool makes its folder when it first needs it.
fn private_caches(temp: &Path) -> Vec<(String, String)> {
    let at = |name: &str| temp.join("cache").join(name).to_string_lossy().into_owned();
    vec![
        ("npm_config_cache".into(), at("npm")),
        ("YARN_CACHE_FOLDER".into(), at("yarn")),
        // pnpm's own prefix: npm reads every npm_config_* and warned about this one ("Unknown env config store-dir").
        ("pnpm_config_store_dir".into(), at("pnpm-store")),
        ("PIP_CACHE_DIR".into(), at("pip")),
        ("CARGO_HOME".into(), at("cargo")),
        ("GOCACHE".into(), at("go-build")),
        ("GOMODCACHE".into(), at("go-mod")),
    ]
}

/// A private temp directory, removed when dropped.
struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new() -> Result<Self, String> {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let base = std::env::temp_dir();
        for _ in 0..16 {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.subsec_nanos())
                .unwrap_or(0);
            let name = format!(
                "insbx-{}-{}-{nanos:x}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            );
            let path = base.join(name);
            match create_private_dir(&path) {
                Ok(()) => {
                    // Plain, not `\\?\C:\...`: many tools cannot use that as TEMP.
                    let path = plain_path(std::fs::canonicalize(&path).unwrap_or(path));
                    return Ok(Self { path });
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(format!("cannot make a temp directory: {e}")),
            }
        }
        Err("cannot make a unique temp directory".into())
    }
}

#[cfg(unix)]
fn create_private_dir(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new().mode(0o700).create(path)
}

#[cfg(not(unix))]
fn create_private_dir(path: &Path) -> std::io::Result<()> {
    std::fs::create_dir(path)
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A pool run's roots become git safe directories, after the caller's own command-line config entries, with forward
    /// slashes; the count is set once.
    #[test]
    fn a_pool_runs_roots_are_git_safe_directories() {
        let mut env: Vec<(OsString, OsString)> = vec![
            ("GIT_CONFIG_COUNT".into(), "1".into()),
            ("GIT_CONFIG_KEY_0".into(), "core.autocrlf".into()),
            ("GIT_CONFIG_VALUE_0".into(), "false".into()),
        ];
        git_safe_directories(&mut env, &[PathBuf::from(r"C:\w\wt"), PathBuf::from(r"\\?\C:\w\main\.git")]);
        let get = |k: &str| env.iter().filter(|(key, _)| key == k).map(|(_, v)| v.to_string_lossy().into_owned()).collect::<Vec<_>>();
        assert_eq!(get("GIT_CONFIG_COUNT"), ["3"]);
        assert_eq!(get("GIT_CONFIG_KEY_0"), ["core.autocrlf"]);
        assert_eq!((get("GIT_CONFIG_KEY_1"), get("GIT_CONFIG_VALUE_1")), (vec!["safe.directory".into()], vec!["C:/w/wt".into()]));
        assert_eq!(get("GIT_CONFIG_VALUE_2"), ["C:/w/main/.git"]);
        let mut empty: Vec<(OsString, OsString)> = Vec::new();
        git_safe_directories(&mut empty, &[PathBuf::from("/w")]);
        assert_eq!(empty.iter().find(|(k, _)| k == "GIT_CONFIG_COUNT").map(|(_, v)| v.clone()), Some("1".into()));
    }

    /// Every cache a confined run gets is a folder of its own private temp directory (the owner, 2026-11-25: never the
    /// user's shared caches).
    #[test]
    fn a_confined_runs_caches_are_its_own() {
        let temp = Path::new("/tmp/insbx-run-1");
        let caches = private_caches(temp);
        for name in ["npm_config_cache", "YARN_CACHE_FOLDER", "pnpm_config_store_dir", "PIP_CACHE_DIR", "CARGO_HOME", "GOCACHE", "GOMODCACHE"] {
            let (_, value) = caches.iter().find(|(k, _)| k == name).unwrap_or_else(|| panic!("{name} is set"));
            assert!(Path::new(value).starts_with(temp.join("cache")), "{name} = {value}");
        }
        let mut values: Vec<&String> = caches.iter().map(|(_, v)| v).collect();
        values.sort();
        values.dedup();
        assert_eq!(values.len(), caches.len(), "each cache its own folder");
    }

    fn spec() -> EnterSpec {
        EnterSpec {
            fs_mode: FsMode::WorkspaceWrite,
            roots: vec![PathBuf::from("/w")],
            deny_read: Vec::new(),
            protected: Vec::new(),
            temp: PathBuf::from("/t"),
            net_mode: NetMode::Deny,
            proxy_port: None,
            limits: Limits::default(),
            strict: true,
            supervise: false,
            sid: None,
            root_sids: Vec::new(),
            parent_pid: Some(7),
            offline: Offline::Launch,
            offline_record: Some(PathBuf::from(r"C:\ProgramData\insbx\offline.conf")),
            msys: None,
            pool_account: None,
            pass_credentials: Vec::new(),
            #[cfg(windows)]
            inner_credentials: Vec::new(),
        }
    }

    #[test]
    fn a_spec_without_the_offline_fields_still_parses() {
        let mut json: serde_json::Value = serde_json::to_value(spec()).expect("json");
        assert_eq!(json["offline"], "launch");
        let map = json.as_object_mut().expect("object");
        map.remove("offline");
        map.remove("offline_record");
        map.remove("msys");
        let back: EnterSpec = serde_json::from_value(json).expect("parses");
        assert_eq!(back.offline, Offline::No);
        assert_eq!(back.offline_record, None);
        assert_eq!(back.msys, None);
    }

    /// **A FAILED LEASE ALWAYS REFUSES AN MSYS RUN**: best effort may fall back
    /// to no confinement for any other, never for msys.
    #[test]
    fn a_lease_failure_refuses_an_msys_run_even_in_best_effort() {
        assert!(lease_failure_refuses(true, false), "strict refuses");
        assert!(lease_failure_refuses(true, true));
        assert!(lease_failure_refuses(false, true), "msys never falls back");
        assert!(
            !lease_failure_refuses(false, false),
            "best effort otherwise"
        );
    }

    /// `wait` kills the command when the wait itself fails, so the `Guard` the
    /// caller then drops is not released under a running msys command; and
    /// otherwise returns the command's own status.
    #[test]
    fn wait_returns_the_commands_status() {
        #[cfg(windows)]
        let (program, args) = ("cmd", ["/d", "/c", "exit 3"]);
        #[cfg(not(windows))]
        let (program, args) = ("sh", ["-c", "exit 3", ""]);
        let child = Command::new(program).args(args).spawn().expect("spawns");
        let (status, timed_out) = wait(child, Some(Duration::from_secs(30)), false).expect("waits");
        assert_eq!(status.code(), Some(3));
        assert!(!timed_out);
    }

    /// The msys account's SID travels in the spec, to the second helper too.
    #[test]
    fn an_msys_spec_carries_the_accounts_sid() {
        let mut msys = spec();
        msys.msys = Some("S-1-5-21-1-2-3-1010".into());
        let json = serde_json::to_string(&msys).expect("json");
        let back: EnterSpec = serde_json::from_str(&json).expect("parses");
        assert_eq!(back.msys.as_deref(), Some("S-1-5-21-1-2-3-1010"));
    }

    #[test]
    fn the_second_helper_gets_its_spec_and_command_whole() {
        let mut inner = spec();
        inner.offline = Offline::Inner;
        let launch = InnerLaunch {
            spec: inner,
            program: "cmd".into(),
            args: vec!["/c".into(), "echo \"a b\" & exit 3".into(), String::new()],
        };
        let json = serde_json::to_string(&launch).expect("json");
        let back: InnerLaunch = serde_json::from_str(&json).expect("parses");
        assert_eq!(back.spec.offline, Offline::Inner);
        assert_eq!(back.program, "cmd");
        assert_eq!(back.args, launch.args);
        assert_eq!(back.spec.parent_pid, Some(7));
        assert_eq!(INNER_ARG, "@env");
        assert!(!INNER_ENV.is_empty());
    }
}
