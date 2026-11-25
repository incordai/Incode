//! The helper on Windows: build the token, start the command under it in a
//! job object, wait, and pass its exit code on.
//!
//! Why a helper rather than the parent calling `CreateProcessAsUserW`
//! itself: the parent hands its caller a ready `std::process::Command`
//! ([`crate::Sandbox::command`]) whose pipes the caller chooses, and only
//! `std` can spawn that. The helper is that `Command`; it inherits the pipes
//! as its own standard handles and passes them straight to the command, the
//! way incode's `--sandbox-exec` helper does. Windows has no `exec`, so the
//! helper stays, as the command's supervisor: it holds the job's only handle
//! and watches the parent, so when either the helper or the parent goes, the
//! whole tree goes with it.
//!
//! # Network deny: two helpers
//!
//! When the network is denied ([`super::offline`]), the command must run as
//! the offline account, and an unprivileged process can only start a process
//! as another user with `CreateProcessWithLogonW`, which takes a password,
//! not a token. So this helper (the user's, [`Offline::Launch`]) makes the
//! job, starts a second copy of itself as the account, suspended, puts it in
//! the job and lets it run. The second helper ([`Offline::Inner`]) builds the
//! write-restricted token from its own token, as below, starts the command
//! (in the job already, as its child), and passes its exit code back. Its
//! spec and the command travel in an environment variable, not on its
//! command line: `CreateProcessWithLogonW` takes at most 1024 characters
//! there.
//!
//! An `msys` run (`spec.msys`, [`super::offline`]) is the same, with the
//! second helper logged on as the msys account and its token trusting that
//! account's own SID. The first helper checks the spec's SID against the
//! setup record's ([`launch_offline`]); the second against its own token
//! ([`super::token::restricted`]).

use std::ffi::OsString;
use std::os::windows::ffi::OsStrExt;

use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, SetHandleInformation, ERROR_FILE_NOT_FOUND, ERROR_INVALID_PARAMETER,
    ERROR_PATH_NOT_FOUND, HANDLE, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
};
use windows_sys::Win32::Security::Authorization::{SetSecurityInfo, SE_KERNEL_OBJECT};
use windows_sys::Win32::Security::{
    DACL_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION,
};
use windows_sys::Win32::Storage::FileSystem::{WRITE_DAC, WRITE_OWNER};
use windows_sys::Win32::System::Console::{
    GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Thread32First, Thread32Next, TH32CS_SNAPTHREAD, THREADENTRY32,
};
use windows_sys::Win32::System::Environment::{FreeEnvironmentStringsW, GetEnvironmentStringsW};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
    SetInformationJobObject, TerminateJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOB_OBJECT_LIMIT_PROCESS_MEMORY, JOB_OBJECT_LIMIT_PROCESS_TIME,
};
use windows_sys::Win32::System::Threading::{
    CreateProcessAsUserW, CreateProcessW, CreateProcessWithLogonW, GetCurrentProcess,
    GetCurrentProcessId, GetCurrentThread, GetCurrentThreadId, GetExitCodeProcess, OpenProcess,
    OpenThread, ResumeThread, TerminateProcess, WaitForMultipleObjects, WaitForSingleObject,
    CREATE_NO_WINDOW, CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, INFINITE, PROCESS_INFORMATION,
    PROCESS_SYNCHRONIZE, STARTF_USESTDHANDLES, STARTUPINFOW, THREAD_SET_CONTEXT,
    THREAD_SET_INFORMATION, THREAD_SUSPEND_RESUME,
};

use super::job_flags;
use super::offline::{is_sid, HELPER_PROCESS_SDDL, HELPER_THREAD_SDDL};
use super::token::{
    dacl_of, last_error, restricted, security_descriptor, set_own_default_dacl, wide, OwnedHandle,
};
use super::{
    batch_command_line, command_line, is_batch, is_root_sid, is_session_sid, resolve_program,
    JobLimits,
};
use crate::policy::FsMode;
use crate::{EnterSpec, InnerLaunch, Offline, ENTER_ARG, EXIT_SANDBOX, INNER_ARG, INNER_ENV};

/// `dwLogonFlags` for `CreateProcessWithLogonW`: no profile loaded (see
/// [`super::offline`] for why).
const LOGON_FLAGS: u32 = 0;

// The flags are spelled in the pure module for its tests; check them here.
const _: () = {
    assert!(job_flags::KILL_ON_JOB_CLOSE == JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE);
    assert!(job_flags::DIE_ON_UNHANDLED_EXCEPTION == JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION);
    assert!(job_flags::PROCESS_MEMORY == JOB_OBJECT_LIMIT_PROCESS_MEMORY);
    assert!(job_flags::PROCESS_TIME == JOB_OBJECT_LIMIT_PROCESS_TIME);
};

/// An error and the exit code it ends the helper with.
type Failure = (String, i32);

fn sandbox(message: impl Into<String>) -> Failure {
    (message.into(), EXIT_SANDBOX)
}

/// Run `program args` confined as `spec` says; its exit code.
///
/// # Errors
/// When the parent is gone, the token or job cannot be made in strict mode,
/// or the command cannot be found (127) or started (126).
pub(crate) fn enter(
    spec: &EnterSpec,
    program: &OsString,
    args: &[OsString],
) -> Result<i32, Failure> {
    if spec.offline == Offline::Inner {
        return inner(spec, program, args);
    }
    // Watch the parent from before the command starts: if it is already
    // gone, nothing should run unsupervised.
    let parent = match spec.parent_pid {
        Some(pid) => {
            // SAFETY: opening a process by id for SYNCHRONIZE only.
            let h = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
            if h.is_null() {
                return Err(sandbox("the parent exited before the command started"));
            }
            Some(OwnedHandle(h))
        }
        None => None,
    };

    let job = job(&JobLimits::from_limits(&spec.limits)).or_else(|e| {
        if spec.strict {
            return Err(sandbox(format!("job object: {e}")));
        }
        eprintln!("insbx: job object limits not applied (best effort): {e}");
        job(&JobLimits::from_limits(&crate::policy::Limits::default()))
            .map_err(|e| sandbox(format!("job object: {e}")))
    })?;

    // A run-pool run started from Git Bash also has its standard handles relayed ([`super::relay`]).
    let (child, relay) = if spec.offline == Offline::Launch {
        launch_offline(spec, program, args, &job)?
    } else {
        let token = token_for(spec)?;
        let (application, mut line) = command_for(program, args)?;
        (start(token.as_ref(), &application, &mut line, Some(&job))?, None)
    };

    // Wait for the command, or for the parent to disappear.
    let mut handles: Vec<HANDLE> = vec![child.0];
    if let Some(p) = &parent {
        handles.push(p.0);
    }
    // SAFETY: valid handles owned above, alive for the call.
    let waited =
        unsafe { WaitForMultipleObjects(handles.len() as u32, handles.as_ptr(), 0, INFINITE) };
    if waited != WAIT_OBJECT_0 {
        // The parent died (or the wait failed): the tree goes with it.
        // SAFETY: the job handle is ours.
        unsafe { TerminateJobObject(job.0, 1) };
        return Ok(1);
    }
    let mut code = 0u32;
    // SAFETY: the process handle is ours.
    if unsafe { GetExitCodeProcess(child.0, &mut code) } == 0 {
        return Err(sandbox(last_error("GetExitCodeProcess")));
    }
    // Whatever the command left running ends with it, as on Linux when the
    // run has its own process group; closing the job would do the same.
    // SAFETY: the job handle is ours.
    unsafe { TerminateJobObject(job.0, 1) };
    // Everything that could write the relayed output has ended with the job: the last of it reaches the caller first.
    if let Some(r) = relay {
        r.finish();
    }
    Ok(code as i32)
}

/// The write-restricted token the command runs under, from this process's
/// own; `None` when the filesystem is not confined (or, best effort, when
/// the token could not be made).
fn token_for(spec: &EnterSpec) -> Result<Option<OwnedHandle>, Failure> {
    if spec.fs_mode == FsMode::Off {
        return Ok(None);
    }
    // A run-pool run, in the second helper (running as its pool account): the command keeps the account's own,
    // normal token. Its writes are confined by the account's grants alone (the lease granted it the roots and the
    // temp directory for this run), and Windows TLS works in it, which it never does under a write-restricted token.
    if spec.pool_account.is_some() {
        if spec.offline != Offline::Inner {
            return Err(sandbox("a run-pool run must run as its pool account; the command was not run"));
        }
        // A copy of that token with a default DACL of its own, made before this helper locks itself (`inner`): on
        // the helper's own token the command could not query itself.
        let sid = spec
            .sid
            .as_deref()
            .filter(|s| is_session_sid(s))
            .ok_or_else(|| sandbox("the helper was started without the run's SID"))?;
        return super::token::plain(sid).map(Some).map_err(|e| {
            sandbox(format!("the run-pool token could not be made, so the command was not run: {e}"))
        });
    }
    match confining_token(spec) {
        Ok(t) => Ok(Some(t)),
        Err(e) if spec.strict => Err(sandbox(format!(
            "the {} sandbox could not be applied, so the command was not run: {e}",
            spec.fs_mode.as_str()
        ))),
        Err(e) => {
            eprintln!("insbx: restricted token not applied (best effort): {e}");
            Ok(None)
        }
    }
}

/// The second helper, running as the offline account inside the first
/// helper's job: confine and start the command, wait, pass its code on.
/// Nothing to watch: if the first helper goes, its job takes this down.
fn inner(spec: &EnterSpec, program: &OsString, args: &[OsString]) -> Result<i32, Failure> {
    // The command's token is made FIRST, and only then is this process locked:
    // locking sets this process token's default DACL to the thread DACL
    // ([`harden_own_process`]), and a token made after that could take it for
    // its own security descriptor and deny the command `TOKEN_QUERY` on its
    // own token (PowerShell and Git Bash query it). The token already made
    // keeps what it was given; the command does not exist until `start`.
    let token = token_for(spec)?;
    let (application, mut line) = command_for(program, args)?;
    // A run-pool run: the user's credentials it was given are written into this logon session (the command's too,
    // its token being a copy of this one) for the run alone; they end with the logon (`super::cred`).
    if spec.pool_account.is_some() {
        for copied in &spec.inner_credentials {
            super::cred::write_for_session(copied).map_err(|e| sandbox(format!("{e}; the command was not run")))?;
        }
    }
    // The command runs as this same account: keep it from opening this
    // (unrestricted) process to write into it.
    if let Err(e) = harden_own_process() {
        // An msys run (whose token trusts this account's own SID) never goes
        // on unprotected, whatever the mode.
        // A run-pool run neither: its command runs with this same account's own token.
        if hardening_failure_refuses(spec.strict, spec.msys.is_some() || spec.pool_account.is_some()) {
            return Err(sandbox(format!(
                "the helper could not protect itself from the command: {e}"
            )));
        }
        eprintln!("insbx: helper not protected from the command (best effort): {e}");
    }
    let child = start(token.as_ref(), &application, &mut line, None)?;
    // SAFETY: the process handle is ours.
    if unsafe { WaitForSingleObject(child.0, INFINITE) } != WAIT_OBJECT_0 {
        return Err(sandbox(last_error("WaitForSingleObject")));
    }
    let mut code = 0u32;
    // SAFETY: the process handle is ours.
    if unsafe { GetExitCodeProcess(child.0, &mut code) } == 0 {
        return Err(sandbox(last_error("GetExitCodeProcess")));
    }
    Ok(code as i32)
}

/// Whether a helper that could not lock itself against the command refuses the
/// run: strict mode does, and an msys run ALWAYS does (its command carries the
/// account's own SID, so an unlocked helper is an unrestricted one to hijack),
/// best effort or not. The first helper's own locking (the second's thread and
/// process, before it runs) is belt and braces for any other run, and passes
/// `strict = false`.
fn hardening_failure_refuses(strict: bool, msys: bool) -> bool {
    strict || msys
}

/// Give the kernel object `handle` (a process or a thread, with `WRITE_DAC`)
/// the protected DACL `sddl`.
fn harden_handle(handle: HANDLE, sddl: &str) -> Result<(), String> {
    let sd = security_descriptor(sddl)?;
    // SAFETY: the caller's handle is valid for the call; the DACL lives
    // inside `sd` across it.
    let err = unsafe {
        SetSecurityInfo(
            handle,
            SE_KERNEL_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            dacl_of(&sd)?,
            std::ptr::null(),
        )
    };
    if err != 0 {
        return Err(format!("SetSecurityInfo failed with error {err}"));
    }
    Ok(())
}

/// Give this process the DACL [`HELPER_PROCESS_SDDL`] and every thread of it
/// [`HELPER_THREAD_SDDL`]. The process object alone is not enough: the main
/// thread the logon service made has a default DACL that grants the account
/// `GENERIC_ALL`, and an msys command's token carries the account's own SID,
/// so it passes both halves of the check on that thread and could hijack it,
/// then run unrestricted as the account.
///
/// First the process token's default DACL becomes the thread DACL
/// ([`set_own_default_dacl`]), so a thread made AFTER the snapshot below (a
/// loader worker started while the command's process is created) is born
/// locked rather than with the account's default.
fn harden_own_process() -> Result<(), String> {
    set_own_default_dacl(HELPER_THREAD_SDDL)?;
    // SAFETY: the pseudo-handle has every right on this process.
    harden_handle(unsafe { GetCurrentProcess() }, HELPER_PROCESS_SDDL)?;
    harden_own_threads()
}

/// [`HELPER_THREAD_SDDL`] on every thread this process has (found by a
/// Toolhelp snapshot: the ones that exist before the command starts). Every
/// thread is tried; the failures are reported together, never stopping at the
/// first.
fn harden_own_threads() -> Result<(), String> {
    let mut tids = Vec::new();
    // SAFETY: a snapshot handle owned and closed here; the entry is a plain
    // structure with its size set.
    unsafe {
        let pid = GetCurrentProcessId();
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
        if snapshot == INVALID_HANDLE_VALUE {
            return Err(last_error("CreateToolhelp32Snapshot"));
        }
        let snapshot = OwnedHandle(snapshot);
        let mut entry: THREADENTRY32 = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<THREADENTRY32>() as u32;
        let mut more = Thread32First(snapshot.0, &mut entry) != 0;
        while more {
            if entry.th32OwnerProcessID == pid {
                tids.push(entry.th32ThreadID);
            }
            more = Thread32Next(snapshot.0, &mut entry) != 0;
        }
    }
    let failed: Vec<String> = tids
        .into_iter()
        .filter_map(|tid| {
            harden_thread(tid)
                .err()
                .map(|e| format!("thread {tid}: {e}"))
        })
        .collect();
    if failed.is_empty() {
        Ok(())
    } else {
        Err(failed.join("; "))
    }
}

/// [`HELPER_THREAD_SDDL`] on the thread `tid` of this process.
///
/// - The CURRENT thread goes through the `GetCurrentThread` pseudo-handle,
///   which has full access whatever the thread's DACL says: the first helper
///   may have locked this very thread already ([`launch_offline`]), and a
///   locked thread denies even its owner `WRITE_DAC`.
/// - Any other thread is opened for `WRITE_DAC` and locked.
/// - One that cannot be opened for that is fine only if it is ALREADY locked:
///   every write right is denied on it ([`thread_lock_state`]). A thread that
///   is neither lockable nor locked is the failure. A thread that has exited
///   meanwhile (`ERROR_INVALID_PARAMETER`) is gone, not a failure.
fn harden_thread(tid: u32) -> Result<(), String> {
    // SAFETY: the pseudo-handle needs no closing; a thread handle opened here
    // is owned and closed.
    unsafe {
        if tid == GetCurrentThreadId() {
            return harden_handle(GetCurrentThread(), HELPER_THREAD_SDDL);
        }
        let thread = OpenThread(WRITE_DAC, 0, tid);
        if !thread.is_null() {
            let thread = OwnedHandle(thread);
            return harden_handle(thread.0, HELPER_THREAD_SDDL);
        }
        let err = GetLastError();
        if err == ERROR_INVALID_PARAMETER {
            return Ok(());
        }
        match thread_lock_state(tid) {
            ThreadLock::Locked | ThreadLock::Gone => Ok(()),
            ThreadLock::Open(right) => Err(format!(
                "cannot be locked and can still be opened for {right} (OpenThread error {err})"
            )),
        }
    }
}

/// The write rights on a thread whose grant would let a command take it over
/// (redirect it, stop it, change it, rewrite its ACL, take it over), each
/// tried ON ITS OWN: a DACL that grants only one of them is not a locked
/// thread.
const THREAD_WRITE_RIGHTS: [(u32, &str); 5] = [
    (THREAD_SET_CONTEXT, "THREAD_SET_CONTEXT"),
    (THREAD_SUSPEND_RESUME, "THREAD_SUSPEND_RESUME"),
    (THREAD_SET_INFORMATION, "THREAD_SET_INFORMATION"),
    (WRITE_DAC, "WRITE_DAC"),
    (WRITE_OWNER, "WRITE_OWNER"),
];

/// What opening a thread for each of [`THREAD_WRITE_RIGHTS`] says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ThreadLock {
    /// Every one is denied: the thread is locked.
    Locked,
    /// This one opens: the thread is not locked.
    Open(&'static str),
    /// The thread has exited (`ERROR_INVALID_PARAMETER`).
    Gone,
}

/// Whether this process can open the thread `tid` for any of
/// [`THREAD_WRITE_RIGHTS`], each separately.
fn thread_lock_state(tid: u32) -> ThreadLock {
    for (right, name) in THREAD_WRITE_RIGHTS {
        // SAFETY: opens a thread by id; a handle returned is closed at once.
        unsafe {
            let h = OpenThread(right, 0, tid);
            if !h.is_null() {
                CloseHandle(h);
                return ThreadLock::Open(name);
            }
            if GetLastError() == ERROR_INVALID_PARAMETER {
                return ThreadLock::Gone;
            }
        }
    }
    ThreadLock::Locked
}

/// Start the second helper as the offline account, suspended, put it in
/// `job`, and let it run. Its spec and the command go in [`INNER_ENV`].
fn launch_offline(
    spec: &EnterSpec,
    program: &OsString,
    args: &[OsString],
    job: &OwnedHandle,
) -> Result<(OwnedHandle, Option<super::relay::Relay>), Failure> {
    let record = spec
        .offline_record
        .as_ref()
        .ok_or_else(|| sandbox("the helper was started without the offline account's record"))?;
    // An msys run logs on as the msys account, and its token trusts that
    // account's SID: the spec's SID must be the record's, so a spec cannot
    // name any other SID for the token to trust.
    // A run-pool run logs on as its pool account (the lease chose it and holds its lock), and the command keeps that
    // account's own token ([`token_for`]).
    let (account, account_sid, password) = match &spec.pool_account {
        Some(name) => super::setup::pool_password(record, name).map_err(sandbox)?,
        None => super::setup::password(record, spec.msys.is_some()).map_err(sandbox)?,
    };
    if let Some(asked) = &spec.msys {
        if *asked != account_sid {
            return Err(sandbox(format!(
                "{asked} is not the msys account's SID in the setup record; the command was not run"
            )));
        }
    }
    let text = |s: &OsString| {
        s.to_str()
            .map(str::to_string)
            .ok_or_else(|| sandbox("under network deny every argument must be valid Unicode"))
    };
    let mut inner_spec = spec.clone();
    inner_spec.offline = Offline::Inner;
    inner_spec.parent_pid = None;
    inner_spec.offline_record = None;
    // A run-pool run: this helper is still the user, so it reads the user's own credentials the run names
    // (`super::cred`); they travel to the second helper in INNER_ENV only, never on a command line. A run as another
    // account (the offline or msys one) gets none: it was never asked for, and only pool runs carry names.
    inner_spec.inner_credentials = if spec.pool_account.is_some() {
        spec.pass_credentials.iter().map(|t| super::cred::read(t)).collect::<Result<_, _>>().map_err(sandbox)?
    } else {
        Vec::new()
    };
    let launch = InnerLaunch {
        spec: inner_spec,
        program: text(program)?,
        args: args.iter().map(text).collect::<Result<_, _>>()?,
    };
    let json = serde_json::to_string(&launch).map_err(|e| sandbox(e.to_string()))?;
    let exe =
        std::env::current_exe().map_err(|e| sandbox(format!("cannot name the helper: {e}")))?;
    let exe = super::strip_verbatim(&exe.to_string_lossy());
    let mut line = command_line(&[
        exe.encode_utf16().collect(),
        ENTER_ARG.encode_utf16().collect(),
        INNER_ARG.encode_utf16().collect(),
    ]);
    line.push(0);
    // This helper is single-threaded here: set, copy the block, unset.
    std::env::set_var(INNER_ENV, &json);
    let environment = environment_block();
    std::env::remove_var(INNER_ENV);
    let environment = environment.map_err(sandbox)?;
    let cwd = std::env::current_dir().map_err(|e| sandbox(format!("no current folder: {e}")))?;
    let cwd = wide(super::strip_verbatim(&cwd.to_string_lossy()));
    let application = wide(&exe);
    let (user, domain) = (wide(&account), wide("."));

    // SAFETY: Win32 process creation; every pointer passed outlives the
    // call, the password is zeroed when `password` drops just after the last
    // attempt, and every handle returned is owned and closed.
    unsafe {
        // The handle values are copied as they are: they are valid in the
        // second helper because seclogon creates it as this process's child
        // with inheritance, so they must be inheritable here.
        let mut si = startup_info();
        // A run-pool run: a Git Bash (msys) pipe among them is one the pool account may not open by name, which msys
        // programs do; it gets a plain pipe instead, relayed by this helper (`super::relay`).
        let mut relay = None;
        if spec.pool_account.is_some() {
            let (handles, r) = super::relay::interpose([si.hStdInput, si.hStdOutput, si.hStdError]).map_err(sandbox)?;
            (si.hStdInput, si.hStdOutput, si.hStdError) = (handles[0], handles[1], handles[2]);
            relay = r;
        }
        // Made again only when refused because another run's call was still
        // starting seclogon ([`super::SECLOGON_STARTING`]). A fresh copy of
        // the command line each time: the call may write to it.
        let started = super::start_once_seclogon_is_up(
            || {
                let mut pi: PROCESS_INFORMATION = std::mem::zeroed();
                let mut attempt_line = line.clone();
                let ok = CreateProcessWithLogonW(
                    user.as_ptr(),
                    domain.as_ptr(),
                    password.as_ptr(),
                    LOGON_FLAGS,
                    application.as_ptr(),
                    attempt_line.as_mut_ptr(),
                    CREATE_SUSPENDED | CREATE_UNICODE_ENVIRONMENT | CREATE_NO_WINDOW,
                    environment.as_ptr().cast(),
                    cwd.as_ptr(),
                    &si,
                    &mut pi,
                );
                if ok == 0 {
                    Err(GetLastError())
                } else {
                    Ok(pi)
                }
            },
            |_| std::thread::sleep(super::SECLOGON_START_WAIT),
        );
        drop(password);
        let pi = match started {
            Ok(pi) => pi,
            Err(err) => return Err(sandbox(logon_failure(err, &account, &exe))),
        };
        let thread = OwnedHandle(pi.hThread);
        let process = OwnedHandle(pi.hProcess);
        // The second helper holds its own copies of the relayed pipe ends now: this helper's go, so the output pipes
        // end when the command's side does.
        if let Some(r) = relay.as_mut() {
            r.started();
        }
        if AssignProcessToJobObject(job.0, process.0) == 0 {
            let e = last_error("AssignProcessToJobObject");
            TerminateProcess(process.0, 1);
            return Err(sandbox(format!("the command was not run: {e}")));
        }
        // The second helper's thread and process are the account's, with the
        // default DACLs the logon service gave them. Lock them before the
        // thread first runs (the helper locks every thread of its own again,
        // before it starts the command, which is what holds even if this
        // fails: [`harden_own_process`] says why). An msys run, whose command
        // carries the account's own SID, is refused if it fails, in every mode.
        let locked = harden_handle(thread.0, HELPER_THREAD_SDDL)
            .and_then(|()| harden_handle(process.0, HELPER_PROCESS_SDDL));
        if let (Err(e), true) = (
            &locked,
            hardening_failure_refuses(false, spec.msys.is_some()),
        ) {
            TerminateProcess(process.0, 1);
            return Err(sandbox(format!(
                "the second helper could not be locked against the command, so the msys run \
                 was not started: {e}"
            )));
        }
        if ResumeThread(thread.0) == u32::MAX {
            let e = last_error("ResumeThread");
            TerminateProcess(process.0, 1);
            return Err(sandbox(e));
        }
        Ok((process, relay))
    }
}

/// A `STARTUPINFOW` that hands this helper's own standard handles (the
/// pipes or console its caller chose) to the process it starts, made
/// inheritable so they are valid there.
fn startup_info() -> STARTUPINFOW {
    // SAFETY: reads this process's standard handles and marks them
    // inheritable; a zeroed STARTUPINFOW is a valid value.
    unsafe {
        let std_handles = [
            GetStdHandle(STD_INPUT_HANDLE),
            GetStdHandle(STD_OUTPUT_HANDLE),
            GetStdHandle(STD_ERROR_HANDLE),
        ];
        for h in std_handles {
            if !h.is_null() && h != INVALID_HANDLE_VALUE {
                SetHandleInformation(h, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT);
            }
        }
        let mut si: STARTUPINFOW = std::mem::zeroed();
        si.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
        si.dwFlags = STARTF_USESTDHANDLES;
        si.hStdInput = std_handles[0];
        si.hStdOutput = std_handles[1];
        si.hStdError = std_handles[2];
        si
    }
}

/// Why `CreateProcessWithLogonW` failed, and what to do.
fn logon_failure(err: u32, account: &str, exe: &str) -> String {
    let why = match err {
        1326 => format!(
            "{account}'s password no longer matches the one insbx stored; run `insbx setup-windows` \
             as administrator again"
        ),
        1331 => format!("{account} is disabled; run `insbx setup-windows` as administrator again"),
        1385 => format!("a policy denies {account} local logon (\"Allow log on locally\")"),
        267 => format!("{account} cannot use the current folder"),
        5 => format!("access denied (can {account} read {exe}?)"),
        1058 => "the Secondary Logon service (seclogon) is disabled".to_string(),
        _ => format!("Win32 error {err}"),
    };
    format!("the command could not be started as {account}, so it was not run: {why}")
}

/// This process's environment block, as `CreateProcess` takes it.
fn environment_block() -> Result<Vec<u16>, String> {
    // SAFETY: reads the block up to its double NUL, then frees it.
    unsafe {
        let p = GetEnvironmentStringsW();
        if p.is_null() {
            return Err(last_error("GetEnvironmentStringsW"));
        }
        let mut len = 0usize;
        while !(*p.add(len) == 0 && *p.add(len + 1) == 0) {
            len += 1;
        }
        let block = std::slice::from_raw_parts(p, len + 2).to_vec();
        FreeEnvironmentStringsW(p);
        Ok(block)
    }
}

/// The token for a confined run, restricted to the run's SID and its roots'
/// kept SIDs. Any SID not of either shape is refused, so a spec cannot point
/// the token at a SID that is granted somewhere real.
fn confining_token(spec: &EnterSpec) -> Result<OwnedHandle, String> {
    let sid = spec
        .sid
        .as_deref()
        .ok_or("the helper was started without the run's SID")?;
    if !is_session_sid(sid) {
        return Err(format!("{sid} is not an insbx run SID"));
    }
    if let Some(bad) = spec.root_sids.iter().find(|s| !is_root_sid(s)) {
        return Err(format!("{bad} is not an insbx root SID"));
    }
    // The msys account's SID, trusted by the token: only in the second
    // helper, which runs as that account (`restricted` checks it is the
    // token's own user), never in a run as the caller.
    if let Some(msys) = &spec.msys {
        if !is_sid(msys) || spec.offline != Offline::Inner {
            return Err(format!("{msys} cannot be trusted by this token"));
        }
    }
    restricted(sid, &spec.root_sids, spec.msys.as_deref())
}

/// A job that kills everything in it when its last handle closes, with the
/// policy's per-process limits. Not inheritable: the only handle is ours.
fn job(limits: &JobLimits) -> Result<OwnedHandle, String> {
    // SAFETY: no security attributes, no name; the handle is owned.
    let job = OwnedHandle(unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) });
    if job.0.is_null() {
        return Err(last_error("CreateJobObjectW"));
    }
    // SAFETY: a plain-data structure, zero is a valid value for every field.
    let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
    info.BasicLimitInformation.LimitFlags = limits.flags;
    info.BasicLimitInformation.PerProcessUserTimeLimit = limits.process_user_time;
    info.ProcessMemoryLimit = limits.process_memory;
    // SAFETY: `info` is the structure the class names, at its size.
    let ok = unsafe {
        SetInformationJobObject(
            job.0,
            JobObjectExtendedLimitInformation,
            std::ptr::from_ref(&info).cast(),
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    };
    if ok == 0 {
        return Err(last_error("SetInformationJobObject"));
    }
    Ok(job)
}

fn to_wide(s: &OsString) -> Vec<u16> {
    s.encode_wide().collect()
}

/// The program to start and its command line (NUL-terminated), found the way
/// [`resolve_program`] says. A batch file runs through `cmd.exe`.
fn command_for(program: &OsString, args: &[OsString]) -> Result<(Vec<u16>, Vec<u16>), Failure> {
    let name = program.to_string_lossy();
    let path = std::env::var("PATH").ok();
    let pathext = std::env::var("PATHEXT").ok();
    let resolved = resolve_program(&name, path.as_deref(), pathext.as_deref(), &|p| {
        std::path::Path::new(p).is_file()
    })
    .ok_or_else(|| (format!("cannot run {name}: not found"), 127))?;
    let mut argv: Vec<Vec<u16>> = vec![to_wide(program)];
    argv.extend(args.iter().map(to_wide));
    let (application, mut line) = if is_batch(&resolved) {
        let comspec = std::env::var("ComSpec").unwrap_or_else(|_| {
            let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
            format!(r"{root}\System32\cmd.exe")
        });
        argv[0] = resolved.encode_utf16().collect();
        let wide_comspec: Vec<u16> = comspec.encode_utf16().collect();
        (comspec, batch_command_line(&wide_comspec, &argv))
    } else {
        (resolved, command_line(&argv))
    };
    line.push(0);
    let application: Vec<u16> = application.encode_utf16().chain(Some(0)).collect();
    Ok((application, line))
}

/// Start the command suspended (under `token` when given), with this
/// helper's standard handles, put it in `job` (without one it is already in
/// this helper's), then let it run.
fn start(
    token: Option<&OwnedHandle>,
    application: &[u16],
    line: &mut [u16],
    job: Option<&OwnedHandle>,
) -> Result<OwnedHandle, Failure> {
    // SAFETY: Win32 process creation; every pointer passed outlives the call
    // and every handle returned is owned and closed.
    unsafe {
        // The helper's own standard handles are the pipes (or console) its
        // caller chose: hand them straight to the command.
        let si = startup_info();
        let mut pi: PROCESS_INFORMATION = std::mem::zeroed();
        // Suspended, so it is in the job before it runs a single
        // instruction (or starts a single child).
        let ok = match token {
            Some(t) => CreateProcessAsUserW(
                t.0,
                application.as_ptr(),
                line.as_mut_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                1,
                CREATE_SUSPENDED,
                std::ptr::null(),
                std::ptr::null(),
                &si,
                &mut pi,
            ),
            None => CreateProcessW(
                application.as_ptr(),
                line.as_mut_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                1,
                CREATE_SUSPENDED,
                std::ptr::null(),
                std::ptr::null(),
                &si,
                &mut pi,
            ),
        };
        if ok == 0 {
            let err = windows_sys::Win32::Foundation::GetLastError();
            let name = String::from_utf16_lossy(&application[..application.len() - 1]);
            let code = if err == ERROR_FILE_NOT_FOUND || err == ERROR_PATH_NOT_FOUND {
                127
            } else {
                126
            };
            return Err((format!("cannot run {name}: Win32 error {err}"), code));
        }
        let thread = OwnedHandle(pi.hThread);
        let process = OwnedHandle(pi.hProcess);
        if let Some(job) = job {
            if AssignProcessToJobObject(job.0, process.0) == 0 {
                let e = last_error("AssignProcessToJobObject");
                TerminateProcess(process.0, 1);
                return Err(sandbox(format!("the command was not run: {e}")));
            }
        }
        if ResumeThread(thread.0) == u32::MAX {
            let e = last_error("ResumeThread");
            TerminateProcess(process.0, 1);
            return Err(sandbox(e));
        }
        Ok(process)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::windows::token::set_token_default_dacl;
    use windows_sys::Win32::Foundation::ERROR_ACCESS_DENIED;
    use windows_sys::Win32::Security::{
        CreateRestrictedToken, DuplicateTokenEx, SecurityImpersonation, TokenImpersonation,
        TokenPrimary, DISABLE_MAX_PRIVILEGE, TOKEN_ADJUST_DEFAULT, TOKEN_ASSIGN_PRIMARY,
        TOKEN_DUPLICATE, TOKEN_QUERY,
    };
    use windows_sys::Win32::System::Threading::{
        OpenProcessToken, SetThreadToken, PROCESS_CREATE_THREAD, PROCESS_VM_OPERATION,
        PROCESS_VM_WRITE,
    };

    /// Run `body` on this thread AS THE COMMAND WOULD: impersonating this
    /// process's token with every privilege but `SeChangeNotify` removed (the
    /// command's token is made with `DISABLE_MAX_PRIVILEGE`), reverted after.
    ///
    /// Every "can it be opened" probe below is a question about what the
    /// command can do, and an elevated process (the CI runner is an
    /// administrator) holds `SeDebugPrivilege`, which opens any thread or
    /// process whatever its DACL says. Probed with the privileges stripped,
    /// the answer is the command's, on an elevated machine and an ordinary
    /// one alike. If the stripped token cannot be made, the test prints
    /// SKIPPED and says why, rather than passing on a probe that proves
    /// nothing.
    fn as_command(test: &str, body: impl FnOnce()) {
        /// Back to the process's own token when dropped, even on a panic.
        struct Revert;
        impl Drop for Revert {
            fn drop(&mut self) {
                // SAFETY: a null token reverts this thread to the process's.
                unsafe { SetThreadToken(std::ptr::null(), std::ptr::null_mut()) };
            }
        }
        // SAFETY: opens, restricts and duplicates this process's own token;
        // every handle is owned and closed.
        let impersonating = unsafe {
            let mut own: HANDLE = std::ptr::null_mut();
            let access = TOKEN_DUPLICATE | TOKEN_ASSIGN_PRIMARY | TOKEN_QUERY;
            if OpenProcessToken(GetCurrentProcess(), access, &mut own) == 0 {
                Err(last_error("OpenProcessToken"))
            } else {
                let own = OwnedHandle(own);
                let mut stripped: HANDLE = std::ptr::null_mut();
                if CreateRestrictedToken(
                    own.0,
                    DISABLE_MAX_PRIVILEGE,
                    0,
                    std::ptr::null(),
                    0,
                    std::ptr::null(),
                    0,
                    std::ptr::null(),
                    &mut stripped,
                ) == 0
                {
                    Err(last_error("CreateRestrictedToken"))
                } else {
                    let stripped = OwnedHandle(stripped);
                    let mut copy: HANDLE = std::ptr::null_mut();
                    if DuplicateTokenEx(
                        stripped.0,
                        0x000f_01ff,
                        std::ptr::null(),
                        SecurityImpersonation,
                        TokenImpersonation,
                        &mut copy,
                    ) == 0
                    {
                        Err(last_error("DuplicateTokenEx"))
                    } else {
                        let copy = OwnedHandle(copy);
                        if SetThreadToken(std::ptr::null(), copy.0) == 0 {
                            Err(last_error("SetThreadToken"))
                        } else {
                            Ok(())
                        }
                    }
                }
            }
        };
        match impersonating {
            Ok(()) => {
                let _revert = Revert;
                body();
            }
            Err(why) => eprintln!("SKIPPED {test}: cannot probe as the command would: {why}"),
        }
    }

    /// The probe's token really is stripped: at most `SeChangeNotify` is left,
    /// whatever the process itself holds (an elevated one holds many).
    #[test]
    fn the_probe_runs_with_every_privilege_but_change_notify_removed() {
        use windows_sys::Win32::Security::{
            GetTokenInformation, TokenPrivileges, TOKEN_PRIVILEGES,
        };
        use windows_sys::Win32::System::Threading::OpenThreadToken;
        as_command("the_probe_runs_with_every_privilege_removed", || {
            // SAFETY: opens this thread's (impersonation) token for query and
            // reads the privileges into an aligned buffer; handles are owned.
            unsafe {
                let mut token: HANDLE = std::ptr::null_mut();
                assert_ne!(
                    OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, 1, &mut token),
                    0,
                    "{}",
                    last_error("OpenThreadToken")
                );
                let token = OwnedHandle(token);
                let mut len = 0u32;
                GetTokenInformation(token.0, TokenPrivileges, std::ptr::null_mut(), 0, &mut len);
                let mut buf = vec![0u64; (len as usize).div_ceil(8)];
                assert_ne!(
                    GetTokenInformation(
                        token.0,
                        TokenPrivileges,
                        buf.as_mut_ptr().cast(),
                        len,
                        &mut len
                    ),
                    0,
                    "{}",
                    last_error("GetTokenInformation")
                );
                let privileges = &*buf.as_ptr().cast::<TOKEN_PRIVILEGES>();
                assert!(
                    privileges.PrivilegeCount <= 1,
                    "{} privileges left on the probe's token",
                    privileges.PrivilegeCount
                );
            }
        });
    }

    /// A `cmd.exe` of this user's, suspended: its first thread has not run.
    fn suspended_child() -> PROCESS_INFORMATION {
        suspended_child_as(None)
    }

    /// The same, started with `token` (a primary token) when given.
    fn suspended_child_as(token: Option<HANDLE>) -> PROCESS_INFORMATION {
        let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
        let application = wide(format!(r"{root}\System32\cmd.exe"));
        let mut line = wide("cmd.exe /d /c exit 0");
        // SAFETY: Win32 process creation with NUL-terminated strings that
        // outlive the call; a zeroed STARTUPINFOW with its size set is valid.
        unsafe {
            let mut si: STARTUPINFOW = std::mem::zeroed();
            si.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
            let mut pi: PROCESS_INFORMATION = std::mem::zeroed();
            let ok = match token {
                Some(token) => CreateProcessAsUserW(
                    token,
                    application.as_ptr(),
                    line.as_mut_ptr(),
                    std::ptr::null(),
                    std::ptr::null(),
                    0,
                    CREATE_SUSPENDED | CREATE_NO_WINDOW,
                    std::ptr::null(),
                    std::ptr::null(),
                    &si,
                    &mut pi,
                ),
                None => CreateProcessW(
                    application.as_ptr(),
                    line.as_mut_ptr(),
                    std::ptr::null(),
                    std::ptr::null(),
                    0,
                    CREATE_SUSPENDED | CREATE_NO_WINDOW,
                    std::ptr::null(),
                    std::ptr::null(),
                    &si,
                    &mut pi,
                ),
            };
            assert_ne!(ok, 0, "{}", last_error("CreateProcess"));
            pi
        }
    }

    /// A primary-token copy of this process's own, with `sddl` as its default
    /// DACL when given.
    fn own_token_copy(sddl: Option<&str>) -> OwnedHandle {
        // SAFETY: opens and duplicates this process's own token; every
        // handle is owned and closed.
        unsafe {
            let mut own: HANDLE = std::ptr::null_mut();
            let access =
                TOKEN_DUPLICATE | TOKEN_QUERY | TOKEN_ASSIGN_PRIMARY | TOKEN_ADJUST_DEFAULT;
            assert_ne!(
                OpenProcessToken(GetCurrentProcess(), access, &mut own),
                0,
                "{}",
                last_error("OpenProcessToken")
            );
            let own = OwnedHandle(own);
            let mut copy: HANDLE = std::ptr::null_mut();
            assert_ne!(
                DuplicateTokenEx(
                    own.0,
                    0x000f_01ff,
                    std::ptr::null(),
                    SecurityImpersonation,
                    TokenPrimary,
                    &mut copy
                ),
                0,
                "{}",
                last_error("DuplicateTokenEx")
            );
            let copy = OwnedHandle(copy);
            if let Some(sddl) = sddl {
                set_token_default_dacl(copy.0, sddl).expect("default DACL set");
            }
            copy
        }
    }

    /// Run `f(tid)` while a second thread, `tid`, is parked; then let it end.
    fn with_parked_thread<R>(f: impl FnOnce(u32) -> R) -> R {
        let (tid_tx, tid_rx) = std::sync::mpsc::channel();
        let (stop_tx, stop_rx) = std::sync::mpsc::channel::<()>();
        let parked = std::thread::spawn(move || {
            // SAFETY: reads the calling thread's id.
            tid_tx.send(unsafe { GetCurrentThreadId() }).expect("tid");
            let _ = stop_rx.recv();
        });
        let tid = tid_rx.recv().expect("the thread's id");
        let result = f(tid);
        let _ = stop_tx.send(());
        parked.join().expect("the parked thread ends");
        result
    }

    /// Whether this process may open the thread `tid` for what hijacking it
    /// takes (set its context, suspend and resume it); and why not.
    fn can_open_thread(tid: u32) -> (bool, u32) {
        // SAFETY: opens a thread by id; a handle returned is closed at once.
        unsafe {
            let h = OpenThread(THREAD_SET_CONTEXT | THREAD_SUSPEND_RESUME, 0, tid);
            if h.is_null() {
                return (false, GetLastError());
            }
            CloseHandle(h);
            (true, 0)
        }
    }

    fn can_open_process(pid: u32) -> (bool, u32) {
        // SAFETY: opens a process by id; a handle returned is closed at once.
        unsafe {
            let h = OpenProcess(
                PROCESS_VM_WRITE | PROCESS_VM_OPERATION | PROCESS_CREATE_THREAD,
                0,
                pid,
            );
            if h.is_null() {
                return (false, GetLastError());
            }
            CloseHandle(h);
            (true, 0)
        }
    }

    /// **A HARDENED THREAD (AND PROCESS) CANNOT BE OPENED FOR CONTEXT OR
    /// SUSPEND/RESUME, EVEN BY ITS OWN OWNER**, which is who the confined
    /// command is relative to the second helper (the same account). Measured
    /// on a suspended child of this user's: before, the owner opens it; after
    /// [`harden_handle`], `ERROR_ACCESS_DENIED`; the handle the creator holds
    /// keeps working (the creator resumes and ends it).
    #[test]
    fn a_hardened_thread_and_process_cannot_be_opened_even_by_their_owner() {
        as_command(
            "a_hardened_thread_and_process_cannot_be_opened_even_by_their_owner",
            a_hardened_thread_and_process_body,
        );
    }

    fn a_hardened_thread_and_process_body() {
        let pi = suspended_child();
        let (thread, process) = (OwnedHandle(pi.hThread), OwnedHandle(pi.hProcess));
        // The control: nothing locked yet, the owner opens both.
        assert!(can_open_thread(pi.dwThreadId).0, "control: the thread");
        assert!(can_open_process(pi.dwProcessId).0, "control: the process");

        harden_handle(thread.0, HELPER_THREAD_SDDL).expect("thread hardened");
        harden_handle(process.0, HELPER_PROCESS_SDDL).expect("process hardened");
        assert_eq!(
            can_open_thread(pi.dwThreadId),
            (false, ERROR_ACCESS_DENIED),
            "the thread of the second helper must not open for context or suspend"
        );
        assert_eq!(
            can_open_process(pi.dwProcessId),
            (false, ERROR_ACCESS_DENIED),
            "nor the process for memory or threads"
        );
        // The creator's own handles still work.
        // SAFETY: handles owned above.
        unsafe {
            assert_ne!(
                ResumeThread(thread.0),
                u32::MAX,
                "{}",
                last_error("ResumeThread")
            );
            WaitForSingleObject(process.0, 10_000);
            TerminateProcess(process.0, 0);
        }
    }

    /// **A THREAD THE FIRST HELPER ALREADY LOCKED IS NOT AN ERROR** (the
    /// regression: it denied even its owner `WRITE_DAC`, so hardening every
    /// thread by `OpenThread(WRITE_DAC)` refused every account run). An
    /// unlocked other thread is locked; a locked one, other or the current
    /// one, passes; a thread that cannot be locked and is not locked is the
    /// failure.
    #[test]
    fn hardening_a_thread_that_is_already_locked_is_not_an_error() {
        as_command(
            "hardening_a_thread_that_is_already_locked_is_not_an_error",
            hardening_an_already_locked_thread_body,
        );
    }

    fn hardening_an_already_locked_thread_body() {
        // An ordinary other thread: opens before, locked after.
        with_parked_thread(|tid| {
            assert!(
                matches!(thread_lock_state(tid), ThreadLock::Open(_)),
                "control: unlocked opens"
            );
            harden_thread(tid).expect("locks an unlocked thread");
            assert_eq!(thread_lock_state(tid), ThreadLock::Locked, "locked after");
        });
        // Locked by the parent first, as `launch_offline` does: the owner
        // cannot even open it for WRITE_DAC now, and that is fine.
        with_parked_thread(|tid| {
            // SAFETY: opens a thread by id for WRITE_DAC; closed on drop.
            let parent = OwnedHandle(unsafe { OpenThread(WRITE_DAC, 0, tid) });
            assert!(!parent.0.is_null(), "{}", last_error("OpenThread"));
            harden_handle(parent.0, HELPER_THREAD_SDDL).expect("the parent locks it");
            // SAFETY: opens by id; a handle returned is closed at once.
            let again = unsafe { OpenThread(WRITE_DAC, 0, tid) };
            assert!(
                again.is_null(),
                "a locked thread denies its owner WRITE_DAC"
            );
            harden_thread(tid).expect("already locked is not an error");
            assert_eq!(thread_lock_state(tid), ThreadLock::Locked);
        });
        // The CURRENT thread, locked already: the pseudo-handle still works.
        std::thread::spawn(|| {
            // (This thread probes as the command too: see `as_command`.)
            as_command(
                "hardening_a_thread_that_is_already_locked (current thread)",
                || {
                    // SAFETY: reads the calling thread's id.
                    let me = unsafe { GetCurrentThreadId() };
                    harden_handle(unsafe { GetCurrentThread() }, HELPER_THREAD_SDDL)
                        .expect("locked");
                    assert_eq!(thread_lock_state(me), ThreadLock::Locked);
                    harden_thread(me).expect("the current thread, locked, is hardened again");
                },
            );
        })
        .join()
        .expect("the thread");
        // A thread that has exited (here: one that is not there,
        // ERROR_INVALID_PARAMETER) is gone, not a failure.
        assert_eq!(thread_lock_state(0xffff_fff0), ThreadLock::Gone);
        harden_thread(0xffff_fff0).expect("a thread that has exited is not an error");
    }

    /// **EACH WRITE RIGHT IS TRIED ON ITS OWN**: before locking every one of
    /// [`THREAD_WRITE_RIGHTS`] opens (the control, right by right); after,
    /// every one is denied, so a DACL granting just one would be seen.
    #[test]
    fn a_locked_thread_denies_each_write_right_separately() {
        as_command(
            "a_locked_thread_denies_each_write_right_separately",
            a_locked_thread_denies_each_right_body,
        );
    }

    fn a_locked_thread_denies_each_right_body() {
        with_parked_thread(|tid| {
            for (right, name) in THREAD_WRITE_RIGHTS {
                // SAFETY: opens a thread by id; a handle returned is closed.
                let h = unsafe { OpenThread(right, 0, tid) };
                assert!(!h.is_null(), "control: {name} opens an ordinary thread");
                unsafe { CloseHandle(h) };
            }
            harden_thread(tid).expect("locked");
            for (right, name) in THREAD_WRITE_RIGHTS {
                // SAFETY: as above.
                let h = unsafe { OpenThread(right, 0, tid) };
                assert!(h.is_null(), "{name} still opens a locked thread");
                assert_eq!(unsafe { GetLastError() }, ERROR_ACCESS_DENIED, "{name}");
            }
            assert_eq!(thread_lock_state(tid), ThreadLock::Locked);
        });
    }

    /// **LOCKING THE HELPER MUST NOT TAKE THE COMMAND'S OWN TOKEN FROM IT**:
    /// the second helper's token default DACL becomes the thread DACL, and
    /// the command's process (made by that helper) gets a token object. Run in
    /// a copy of this test binary as the "helper": lock its default DACL, make
    /// the restricted token, start a suspended child with it, and open the
    /// CHILD's process token for `TOKEN_QUERY` (what PowerShell and Git Bash
    /// do to their own). Measured, so the ordering in `inner` rests on it.
    #[test]
    fn a_command_started_by_a_locked_helper_can_query_its_own_token() {
        const ROLE: &str = "INSBX_TEST_LOCKED_HELPER";
        if std::env::var_os(ROLE).is_some() {
            set_own_default_dacl(HELPER_THREAD_SDDL).expect("the helper locked");
            let token = restricted(&crate::windows::session_sid(1), &[], None).expect("a token");
            let pi = suspended_child_as(Some(token.0));
            // SAFETY: the child's process handle is ours; a token handle
            // returned is closed.
            unsafe {
                let mut own: HANDLE = std::ptr::null_mut();
                let ok = OpenProcessToken(pi.hProcess, TOKEN_QUERY, &mut own);
                if ok != 0 {
                    CloseHandle(own);
                    println!("TOKEN-QUERY ok");
                } else {
                    println!("TOKEN-QUERY denied {}", GetLastError());
                }
                TerminateProcess(pi.hProcess, 0);
                CloseHandle(pi.hThread);
                CloseHandle(pi.hProcess);
            }
            return;
        }
        let out = std::process::Command::new(std::env::current_exe().expect("this test binary"))
            .args([
                "a_command_started_by_a_locked_helper_can_query_its_own_token",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(ROLE, "1")
            .output()
            .expect("runs");
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(
            text.contains("TOKEN-QUERY ok"),
            "the child's own token must stay queryable: {text}{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// **A THREAD MADE AFTER THE SNAPSHOT IS BORN LOCKED** when the helper's
    /// token default DACL is the thread DACL: a child started with such a
    /// token has a first thread the owner cannot open for context or suspend;
    /// with the ordinary token it can (the control).
    #[test]
    fn a_thread_made_under_the_hardened_default_dacl_is_born_locked() {
        as_command(
            "a_thread_made_under_the_hardened_default_dacl_is_born_locked",
            a_thread_born_under_the_hardened_default_dacl_body,
        );
    }

    fn a_thread_born_under_the_hardened_default_dacl_body() {
        let plain = own_token_copy(None);
        let pi = suspended_child_as(Some(plain.0));
        assert!(
            can_open_thread(pi.dwThreadId).0,
            "control: an ordinary token's thread opens"
        );
        // SAFETY: handles from the creation above, ended and closed here.
        unsafe {
            TerminateProcess(pi.hProcess, 0);
            CloseHandle(pi.hThread);
            CloseHandle(pi.hProcess);
        }

        let locked = own_token_copy(Some(HELPER_THREAD_SDDL));
        let pi = suspended_child_as(Some(locked.0));
        assert_eq!(
            can_open_thread(pi.dwThreadId),
            (false, ERROR_ACCESS_DENIED),
            "a thread born under the hardened default DACL is locked"
        );
        // SAFETY: as above.
        unsafe {
            TerminateProcess(pi.hProcess, 0);
            CloseHandle(pi.hThread);
            CloseHandle(pi.hProcess);
        }
    }

    #[test]
    fn a_helper_that_cannot_lock_itself_refuses_an_msys_run_in_every_mode() {
        assert!(hardening_failure_refuses(true, false), "strict");
        assert!(hardening_failure_refuses(false, true), "msys, best effort");
        assert!(hardening_failure_refuses(true, true));
        assert!(
            !hardening_failure_refuses(false, false),
            "best effort, no msys"
        );
    }

    /// Every thread of a process is found: the snapshot sees this process's.
    #[test]
    fn the_thread_snapshot_finds_this_processs_threads() {
        // SAFETY: a snapshot owned and closed here; a plain entry structure.
        unsafe {
            let snapshot = OwnedHandle(CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0));
            let mut entry: THREADENTRY32 = std::mem::zeroed();
            entry.dwSize = std::mem::size_of::<THREADENTRY32>() as u32;
            let pid = GetCurrentProcessId();
            let mut mine = 0;
            let mut more = Thread32First(snapshot.0, &mut entry) != 0;
            while more {
                mine += usize::from(entry.th32OwnerProcessID == pid);
                more = Thread32Next(snapshot.0, &mut entry) != 0;
            }
            assert!(mine >= 1, "the test's own thread is in it");
        }
    }
}
