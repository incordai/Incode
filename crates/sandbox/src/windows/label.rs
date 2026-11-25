//! Low integrity for a run-pool run (the owner, 2026-11-25).
//!
//! # Why
//!
//! A pool run's command has the pool account's normal token (Windows TLS refuses a write-restricted one, see
//! [`super::offline`]), so the account's own ACEs are not all that limits its writes: it is also an authenticated user,
//! and a folder made at a drive root grants `Authenticated Users` Modify by default. Measured 2026-11-25: a run confined
//! to one folder wrote a file into another project under `D:\Projects`. Windows' integrity levels close that whatever
//! the folder grants: the command runs at Low integrity ([`super::token::plain`]), and a Low process may not write an
//! object labelled higher (every unlabelled object is Medium), so it writes only where this run labelled Low. Measured
//! the same day at Low integrity: writes outside denied, and git, node over TLS, npm, `agy` and reading the user's
//! Credential Manager entry all work.
//!
//! # What is labelled, and given back
//!
//! The run's writable roots and its private temp directory, each with one inheritable Low label (`S:(ML;OICI;NW;;;LW)`),
//! which Windows writes onto everything beneath (a walk, like a grant's). A label belongs to the folder, not to a run, so
//! two runs naming the same folder (two workers on the same agent folders, the same repository's `.git`) share it: each
//! run records itself as a holder, and the label the folder had before is put back only when the last live holder is
//! gone. Recorded BEFORE it is changed, in `%LOCALAPPDATA%\insbx\labels\<key>\` (the folder's path, its label before,
//! one file per holder), and a holder's liveness is its named mutex `Global\insbx-label-<holder>`, so a run that crashed
//! is found dead by the next run's sweep, which puts the label back.
//!
//! Called by `crate::Sandbox::windows_lease` (lib.rs) for a pool run, after its grants ([`super::acl::Lease`] holds the
//! [`LabelLease`] and drops it after taking its grants back). Siblings: [`super::acl`]'s grant records and sweep, which
//! this mirrors for labels.

use std::path::{Path, PathBuf};

use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, LocalFree, ERROR_FILE_NOT_FOUND, HANDLE, WAIT_ABANDONED,
    WAIT_OBJECT_0,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertSecurityDescriptorToStringSecurityDescriptorW, GetNamedSecurityInfoW,
    SetNamedSecurityInfoW, SDDL_REVISION_1, SE_FILE_OBJECT,
};
use windows_sys::Win32::Security::{
    GetSecurityDescriptorSacl, InitializeAcl, ACL, ACL_REVISION, LABEL_SECURITY_INFORMATION,
};
use windows_sys::Win32::System::Threading::{
    CreateMutexW, OpenMutexW, ReleaseMutex, WaitForSingleObject, SYNCHRONIZATION_SYNCHRONIZE,
};

use super::token::{last_error, security_descriptor, wide, OwnedHandle};

/// The label a run's folders get: Low, inherited by files and folders beneath, no write up.
const LOW_LABEL: &str = "S:(ML;OICI;NW;;;LW)";
/// One label change at a time, across runs, so deciding "no holder left" and putting the label back cannot interleave
/// with another run adding itself.
const LOCK_NAME: &str = "Global\\insbx-labels";
/// A label on a large tree is written onto every object beneath (tens of seconds); past this the run is refused.
const LOCK_WAIT_MS: u32 = 120_000;

/// A run's Low labels: put back, when it drops, wherever it was the last live holder.
pub(crate) struct LabelLease {
    dir: PathBuf,
    holder: String,
    /// The folders this lease recorded itself on, so far.
    paths: Vec<PathBuf>,
    /// Tells a later sweep this holder is alive; closed after [`Drop`] has given the labels back.
    _alive: OwnedHandle,
}

impl std::fmt::Debug for LabelLease {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LabelLease")
            .field("paths", &self.paths)
            .finish_non_exhaustive()
    }
}

impl LabelLease {
    /// Label each of `paths` Low for this run (the sweep of dead runs' labels first).
    ///
    /// # Errors
    /// When a folder's label cannot be read, recorded or set; what this lease already did is given back as it drops.
    pub(crate) fn acquire(paths: &[PathBuf]) -> Result<Self, String> {
        Self::acquire_in(&labels_dir(), paths)
    }

    fn acquire_in(dir: &Path, paths: &[PathBuf]) -> Result<Self, String> {
        let _lock = Lock::take()?;
        sweep(dir);
        let (holder, alive) = claim_holder()?;
        let mut lease = Self {
            dir: dir.to_path_buf(),
            holder,
            paths: Vec::new(),
            _alive: alive,
        };
        for path in paths {
            lease.label(path).map_err(|e| {
                format!(
                    "could not mark {} for a Low integrity run: {e}",
                    path.display()
                )
            })?;
        }
        Ok(lease)
    }

    /// Record this holder on `path` (and the label it has now, if no live run recorded it first), then label it Low.
    fn label(&mut self, path: &Path) -> Result<(), String> {
        let key_dir = self.dir.join(key(path));
        std::fs::create_dir_all(&key_dir).map_err(|e| format!("{}: {e}", key_dir.display()))?;
        let named = key_dir.join("path");
        let text = path.to_string_lossy().into_owned();
        match std::fs::read_to_string(&named) {
            Ok(stored) if !stored.eq_ignore_ascii_case(&text) => {
                return Err(format!(
                    "its label record {} names another folder",
                    key_dir.display()
                ))
            }
            Ok(_) => {}
            Err(_) => write_atomic(&named, &text)?,
        }
        let current = label_sddl(path)?;
        let previous = key_dir.join("previous");
        if !previous.exists() {
            write_atomic(&previous, &current)?;
        }
        write_atomic(&key_dir.join(format!("{}.holder", self.holder)), "")?;
        // Listed before the change, so a failure part-way is given back as the lease drops.
        self.paths.push(path.to_path_buf());
        if !is_low_inheritable(&current) {
            set_label(path, LOW_LABEL)?;
        }
        Ok(())
    }
}

impl Drop for LabelLease {
    fn drop(&mut self) {
        // Without the lock nothing is changed now: this holder's mutex closes with the lease, so the next sweep finds
        // it dead and gives its labels back.
        let Ok(_lock) = Lock::take() else { return };
        for path in &self.paths {
            let key_dir = self.dir.join(key(path));
            let _ = std::fs::remove_file(key_dir.join(format!("{}.holder", self.holder)));
            release(&key_dir);
        }
    }
}

/// Put back the labels of every folder whose holders are all dead (a crashed run's).
fn sweep(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if entry.file_type().is_ok_and(|t| t.is_dir()) {
            release(&entry.path());
        }
    }
}

/// Forget the dead holders of one folder's record; with no live one left, put its label back and drop the record.
/// A label that cannot be put back keeps its record for the next sweep.
fn release(key_dir: &Path) {
    let Ok(entries) = std::fs::read_dir(key_dir) else {
        return;
    };
    let mut live = false;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(holder) = name.strip_suffix(".holder") else {
            continue;
        };
        if holder_alive(holder) {
            live = true;
        } else {
            let _ = std::fs::remove_file(entry.path());
        }
    }
    if live {
        return;
    }
    let path = std::fs::read_to_string(key_dir.join("path"))
        .ok()
        .map(PathBuf::from);
    let previous = std::fs::read_to_string(key_dir.join("previous")).unwrap_or_default();
    if let Some(path) = path.filter(|p| p.exists()) {
        if set_label(&path, &restored(&previous)).is_err() {
            return;
        }
    }
    let _ = std::fs::remove_dir_all(key_dir);
}

/// Whether a label (its SDDL, as [`label_sddl`] gives it) already labels the folder and what is created beneath it Low
/// with no write up.
fn is_low_inheritable(sddl: &str) -> bool {
    aces(sddl).any(|ace| {
        let parts: Vec<&str> = ace.split(';').collect();
        parts.len() >= 6
            && parts[0] == "ML"
            && parts[1].contains("OI")
            && parts[1].contains("CI")
            && parts[2].contains("NW")
            && (parts[5] == "LW" || parts[5] == "S-1-16-4096")
    })
}

/// The label to put back from the one recorded before: its own (not inherited, `ID`) label entries and its
/// protection, or an empty label, under which the folder takes its parent's again.
fn restored(previous: &str) -> String {
    let control = previous
        .strip_prefix("S:")
        .map(|rest| &rest[..rest.find('(').unwrap_or(rest.len())])
        .unwrap_or("");
    let own: String = aces(previous)
        .filter(|ace| {
            ace.split(';')
                .nth(1)
                .is_some_and(|flags| !flags.contains("ID"))
        })
        .map(|ace| format!("({ace})"))
        .collect();
    let protected = if control.contains('P') { "P" } else { "" };
    format!("S:{protected}{own}")
}

/// The entries of an SDDL's label part, without their parentheses.
fn aces(sddl: &str) -> impl Iterator<Item = &str> {
    sddl.split('(')
        .skip(1)
        .filter_map(|part| part.split(')').next())
}

/// A folder's label as SDDL (`S:...`, or empty when it has none).
fn label_sddl(path: &Path) -> Result<String, String> {
    // SAFETY: Win32 security calls with a NUL-terminated path; the descriptor and the string they allocate are freed
    // here once.
    unsafe {
        let mut sacl: *mut ACL = std::ptr::null_mut();
        let mut sd: *mut core::ffi::c_void = std::ptr::null_mut();
        let err = GetNamedSecurityInfoW(
            wide(path).as_ptr(),
            SE_FILE_OBJECT,
            LABEL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut sacl,
            &mut sd,
        );
        if err != 0 {
            return Err(format!("reading its label failed with error {err}"));
        }
        let mut text: *mut u16 = std::ptr::null_mut();
        let ok = ConvertSecurityDescriptorToStringSecurityDescriptorW(
            sd,
            SDDL_REVISION_1,
            LABEL_SECURITY_INFORMATION,
            &mut text,
            std::ptr::null_mut(),
        );
        LocalFree(sd);
        if ok == 0 {
            return Err(last_error(
                "ConvertSecurityDescriptorToStringSecurityDescriptorW",
            ));
        }
        let mut len = 0;
        while *text.add(len) != 0 {
            len += 1;
        }
        let sddl = String::from_utf16_lossy(std::slice::from_raw_parts(text, len));
        LocalFree(text.cast());
        Ok(sddl)
    }
}

/// Set a folder's label to `sddl` (`S:` alone removes its own), written onto everything beneath that inherits.
fn set_label(path: &Path, sddl: &str) -> Result<(), String> {
    let sd = security_descriptor(sddl)?;
    // An EMPTY list, never a null one, when no label is kept: SDDL's `S:` converts to a null list, which reads back
    // as `NO_ACCESS_CONTROL` (measured), not as the folder having no label of its own.
    let mut empty = ACL {
        AclRevision: 0,
        Sbz1: 0,
        AclSize: 0,
        AceCount: 0,
        Sbz2: 0,
    };
    // SAFETY: the descriptor is owned by `sd` for the call; the path is NUL-terminated; `empty` outlives the call.
    unsafe {
        let mut present = 0;
        let mut defaulted = 0;
        let mut sacl: *mut ACL = std::ptr::null_mut();
        if GetSecurityDescriptorSacl(sd.0, &mut present, &mut sacl, &mut defaulted) == 0 {
            return Err(last_error("GetSecurityDescriptorSacl"));
        }
        if sacl.is_null() {
            if InitializeAcl(&mut empty, std::mem::size_of::<ACL>() as u32, ACL_REVISION) == 0 {
                return Err(last_error("InitializeAcl"));
            }
            sacl = &mut empty;
        }
        let err = SetNamedSecurityInfoW(
            wide(path).as_ptr(),
            SE_FILE_OBJECT,
            LABEL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null(),
            sacl,
        );
        if err != 0 {
            return Err(format!("setting its label failed with error {err}"));
        }
    }
    Ok(())
}

/// Where label records are kept.
fn labels_dir() -> PathBuf {
    std::env::var_os("LOCALAPPDATA")
        .map(|d| PathBuf::from(d).join("insbx").join("labels"))
        .unwrap_or_else(|| std::env::temp_dir().join("insbx-labels"))
}

/// A folder's record name: FNV-1a of its path, case folded (stable across builds, unlike `std`'s hasher).
fn key(path: &Path) -> String {
    let text = super::path_key(&path.to_string_lossy()).to_lowercase();
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in text.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

/// Write `text` to `path` through a temp file renamed over it, so a record is never half written.
fn write_atomic(path: &Path, text: &str) -> Result<(), String> {
    let staged = path.with_extension("new");
    std::fs::write(&staged, text).map_err(|e| format!("{}: {e}", staged.display()))?;
    std::fs::rename(&staged, path).map_err(|e| format!("{}: {e}", path.display()))
}

fn holder_mutex(holder: &str) -> String {
    format!("Global\\insbx-label-{holder}")
}

/// A new holder name and the mutex that keeps it alive.
fn claim_holder() -> Result<(String, OwnedHandle), String> {
    let seed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    for attempt in 0..64u128 {
        let holder = format!(
            "{:016x}",
            (seed ^ (u128::from(std::process::id()) << 32)).wrapping_add(attempt) as u64
        );
        if holder_alive(&holder) {
            continue;
        }
        // SAFETY: a NUL-terminated name; no security attributes, so the command does not inherit the handle.
        let handle =
            unsafe { CreateMutexW(std::ptr::null(), 0, wide(holder_mutex(&holder)).as_ptr()) };
        if handle.is_null() {
            return Err(last_error("CreateMutexW"));
        }
        return Ok((holder, OwnedHandle(handle)));
    }
    Err("no free label holder name".to_string())
}

/// Whether a holder's run is alive: its mutex exists (any answer but "not found" counts as alive).
fn holder_alive(holder: &str) -> bool {
    // SAFETY: a NUL-terminated name; the handle, if any, is closed at once.
    unsafe {
        let handle = OpenMutexW(
            SYNCHRONIZATION_SYNCHRONIZE,
            0,
            wide(holder_mutex(holder)).as_ptr(),
        );
        if !handle.is_null() {
            CloseHandle(handle);
            return true;
        }
        GetLastError() != ERROR_FILE_NOT_FOUND
    }
}

/// [`LOCK_NAME`], held while this value lives.
struct Lock(HANDLE);

impl Lock {
    fn take() -> Result<Self, String> {
        // SAFETY: a NUL-terminated name; the handle is owned by the returned value or closed here.
        unsafe {
            let handle = CreateMutexW(std::ptr::null(), 0, wide(LOCK_NAME).as_ptr());
            if handle.is_null() {
                return Err(last_error("CreateMutexW"));
            }
            match WaitForSingleObject(handle, LOCK_WAIT_MS) {
                WAIT_OBJECT_0 | WAIT_ABANDONED => Ok(Self(handle)),
                _ => {
                    CloseHandle(handle);
                    Err("another run is changing folder labels; waited two minutes".to_string())
                }
            }
        }
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        // SAFETY: owned and held by this thread.
        unsafe {
            ReleaseMutex(self.0);
            CloseHandle(self.0);
        }
    }
}

#[cfg(test)]
#[path = "label_tests.rs"]
mod tests;
