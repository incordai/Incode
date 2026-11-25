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
//! # Two runs at once: no run writes another's folders
//!
//! Every pool command is Low, so a Low label alone would let run B write run A's folder wherever the folder's ACL lets
//! B (any authenticated user, under such a drive root): measured 2026-11-25, B wrote a file into A's folder while A ran.
//! So each labelled folder also carries one inheritable DENY entry, for writing, for every pool account that does NOT
//! hold it now ([`set_denies`]): explicit and nearer, it comes before the inherited allow, while each holder keeps the
//! grant its own run gave it. A folder two runs name (agy's own folders, one repository's `.git`) is held by both, so
//! neither is denied. The deny set is the pool minus the live holders' accounts, recomputed under the lock whenever a
//! holder comes or goes, and removed with the label when the last holder ends.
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
    AddAccessDeniedAceEx, AddAce, EqualSid, GetAce, GetLengthSid, GetSecurityDescriptorControl,
    GetSecurityDescriptorSacl, InitializeAcl, ACCESS_DENIED_ACE, ACE_HEADER, ACL, ACL_REVISION,
    CONTAINER_INHERIT_ACE, DACL_SECURITY_INFORMATION, INHERITED_ACE, LABEL_SECURITY_INFORMATION,
    OBJECT_INHERIT_ACE, PROTECTED_DACL_SECURITY_INFORMATION, SE_DACL_PROTECTED,
    UNPROTECTED_DACL_SECURITY_INFORMATION,
};
use windows_sys::Win32::System::Threading::{
    CreateMutexW, OpenMutexW, ReleaseMutex, WaitForSingleObject, SYNCHRONIZATION_SYNCHRONIZE,
};

use super::token::{last_error, security_descriptor, sid, wide, LocalPtr, OwnedHandle};

/// What a deny entry takes from a pool account that does not hold the folder: every right that changes a file or a
/// folder (write and append data, write extended attributes and attributes, delete, delete a child, change the ACL or
/// the owner), none that reads it.
const DENY_WRITE: u32 = 0x000D_0156;
/// `ACCESS_DENIED_ACE_TYPE`, spelled numerically (its constant is in a feature this crate does not enable).
const ACCESS_DENIED: u8 = 1;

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
    /// This run's pool account (its SID), written in its holder file.
    account: String,
    /// Every pool account's SID: the ones that may be denied.
    pool: Vec<String>,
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
    /// Label each of `paths` Low for this run, whose pool account is `account`, and deny writing them to every other
    /// account of `pool` that does not hold them (the sweep of dead runs' labels first).
    ///
    /// # Errors
    /// When a folder's label or access list cannot be read, recorded or set; what this lease already did is given back
    /// as it drops.
    pub(crate) fn acquire(
        paths: &[PathBuf],
        account: &str,
        pool: &[String],
    ) -> Result<Self, String> {
        Self::acquire_in(&labels_dir(), paths, account, pool)
    }

    fn acquire_in(
        dir: &Path,
        paths: &[PathBuf],
        account: &str,
        pool: &[String],
    ) -> Result<Self, String> {
        let _lock = Lock::take()?;
        sweep(dir);
        let (holder, alive) = claim_holder()?;
        let mut lease = Self {
            dir: dir.to_path_buf(),
            holder,
            account: account.to_string(),
            pool: pool.to_vec(),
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
        // Every pool account any holder knew of, so a later release can deny or clear them all.
        let mut pool = read_lines(&key_dir.join("pool"));
        for sid in &self.pool {
            if !pool.contains(sid) {
                pool.push(sid.clone());
            }
        }
        write_atomic(&key_dir.join("pool"), &pool.join("\n"))?;
        write_atomic(
            &key_dir.join(format!("{}.holder", self.holder)),
            &self.account,
        )?;
        // Listed before the change, so a failure part-way is given back as the lease drops.
        self.paths.push(path.to_path_buf());
        if !is_low_inheritable(&current) {
            set_label(path, LOW_LABEL)?;
        }
        reconcile(&key_dir, path)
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

/// Forget the dead holders of one folder's record. With live ones left, deny the accounts that no longer hold it; with
/// none, clear the denies, put its label back and drop the record. What cannot be changed keeps its record for the next
/// sweep.
fn release(key_dir: &Path) {
    let live = live_holders(key_dir);
    let path = std::fs::read_to_string(key_dir.join("path"))
        .ok()
        .map(PathBuf::from)
        .filter(|p| p.exists());
    if !live.is_empty() {
        if let Some(path) = path {
            if let Err(e) = reconcile(key_dir, &path) {
                eprintln!(
                    "insbx: {}: {e}; tried again at the next run",
                    path.display()
                );
            }
        }
        return;
    }
    if let Some(path) = path {
        let previous = std::fs::read_to_string(key_dir.join("previous")).unwrap_or_default();
        let pool = read_lines(&key_dir.join("pool"));
        if set_denies(&path, &pool, &[]).is_err() || set_label(&path, &restored(&previous)).is_err()
        {
            return;
        }
    }
    let _ = std::fs::remove_dir_all(key_dir);
}

/// The accounts of a folder's live holders; a dead holder's file is removed.
fn live_holders(key_dir: &Path) -> Vec<String> {
    let mut live = Vec::new();
    let Ok(entries) = std::fs::read_dir(key_dir) else {
        return live;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(holder) = name.strip_suffix(".holder") else {
            continue;
        };
        if holder_alive(holder) {
            live.push(
                std::fs::read_to_string(entry.path())
                    .unwrap_or_default()
                    .trim()
                    .to_string(),
            );
        } else {
            let _ = std::fs::remove_file(entry.path());
        }
    }
    live
}

/// Deny writing `path` to every recorded pool account that no live holder runs as.
fn reconcile(key_dir: &Path, path: &Path) -> Result<(), String> {
    let holders = live_holders(key_dir);
    let pool = read_lines(&key_dir.join("pool"));
    let deny: Vec<String> = pool
        .iter()
        .filter(|sid| !holders.contains(sid))
        .cloned()
        .collect();
    set_denies(path, &pool, &deny)
}

/// The non-empty lines of a record file (none when it is missing).
fn read_lines(path: &Path) -> Vec<String> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(String::from)
        .collect()
}

/// Make `path`'s own deny entries for the accounts of `pool` exactly `deny` (inheritable, [`DENY_WRITE`]): those this
/// module wrote for other accounts are removed, the folder's other entries are kept as they are and in their order, and
/// nothing is written when the set is already right. Under the ACL lock of `super::acl`, as its grants are.
fn set_denies(path: &Path, pool: &[String], deny: &[String]) -> Result<(), String> {
    let pool_sids = pool.iter().map(|s| sid(s)).collect::<Result<Vec<_>, _>>()?;
    let deny_sids = deny.iter().map(|s| sid(s)).collect::<Result<Vec<_>, _>>()?;
    let _acl = super::acl::AclLock::take()?;
    // SAFETY: Win32 security calls; the descriptor (and so every ACE pointer into its DACL) lives in `sd` until the
    // end; the new ACL lives in `buf` across the call that writes it.
    unsafe {
        let mut dacl: *mut ACL = std::ptr::null_mut();
        let mut raw: *mut core::ffi::c_void = std::ptr::null_mut();
        let err = GetNamedSecurityInfoW(
            wide(path).as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut dacl,
            std::ptr::null_mut(),
            &mut raw,
        );
        if err != 0 {
            return Err(format!("reading its access list failed with error {err}"));
        }
        let sd = LocalPtr(raw);
        if dacl.is_null() {
            return Err(
                "it has no access list at all, so its writes cannot be limited".to_string(),
            );
        }
        let ours = |s: *mut core::ffi::c_void| pool_sids.iter().any(|p| EqualSid(p.0, s) != 0);
        let mut kept: Vec<(*mut core::ffi::c_void, u16)> = Vec::new();
        let mut current: Vec<*mut core::ffi::c_void> = Vec::new();
        for i in 0..u32::from((*dacl).AceCount) {
            let mut ace: *mut core::ffi::c_void = std::ptr::null_mut();
            if GetAce(dacl, i, &mut ace) == 0 {
                return Err(last_error("GetAce"));
            }
            let header = &*(ace as *const ACE_HEADER);
            // Inherited entries are the parent's to give; Windows puts them back below the explicit ones.
            if u32::from(header.AceFlags) & INHERITED_ACE != 0 {
                continue;
            }
            if header.AceType == ACCESS_DENIED {
                let denied = &*(ace as *const ACCESS_DENIED_ACE);
                let who = std::ptr::addr_of!(denied.SidStart) as *mut core::ffi::c_void;
                if denied.Mask == DENY_WRITE && ours(who) {
                    current.push(who);
                    continue;
                }
            }
            kept.push((ace, header.AceSize));
        }
        let same = current.len() == deny_sids.len()
            && deny_sids
                .iter()
                .all(|d| current.iter().any(|c| EqualSid(d.0, *c) != 0));
        if same {
            return Ok(());
        }
        let revision = u32::from((*dacl).AclRevision).max(ACL_REVISION);
        let deny_size: usize = deny_sids
            .iter()
            .map(|d| {
                std::mem::size_of::<ACCESS_DENIED_ACE>() - std::mem::size_of::<u32>()
                    + GetLengthSid(d.0) as usize
            })
            .sum();
        let size = (std::mem::size_of::<ACL>()
            + kept.iter().map(|(_, s)| usize::from(*s)).sum::<usize>()
            + deny_size
            + 3)
            & !3;
        let mut buf = vec![0u32; size / 4];
        let new = buf.as_mut_ptr().cast::<ACL>();
        if InitializeAcl(new, size as u32, revision) == 0 {
            return Err(last_error("InitializeAcl"));
        }
        // The denies first: explicit deny entries come before explicit allow entries.
        for d in &deny_sids {
            if AddAccessDeniedAceEx(
                new,
                revision,
                OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE,
                DENY_WRITE,
                d.0,
            ) == 0
            {
                return Err(last_error("AddAccessDeniedAceEx"));
            }
        }
        for (ace, size) in &kept {
            if AddAce(new, revision, u32::MAX, *ace, u32::from(*size)) == 0 {
                return Err(last_error("AddAce"));
            }
        }
        let mut control: u16 = 0;
        let mut sd_revision = 0u32;
        GetSecurityDescriptorControl(sd.0, &mut control, &mut sd_revision);
        let protection = if control & SE_DACL_PROTECTED != 0 {
            PROTECTED_DACL_SECURITY_INFORMATION
        } else {
            UNPROTECTED_DACL_SECURITY_INFORMATION
        };
        let err = SetNamedSecurityInfoW(
            wide(path).as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | protection,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            new,
            std::ptr::null(),
        );
        if err != 0 {
            return Err(format!("changing its access list failed with error {err}"));
        }
        drop(buf);
    }
    Ok(())
}

/// The accounts of `pool` this module denies on `path` now (the tests read it).
#[cfg(test)]
fn current_denies(path: &Path, pool: &[String]) -> Vec<String> {
    let pool_sids: Vec<LocalPtr> = pool.iter().filter_map(|s| sid(s).ok()).collect();
    let mut out = Vec::new();
    // SAFETY: as in `set_denies`, reading only.
    unsafe {
        let mut dacl: *mut ACL = std::ptr::null_mut();
        let mut raw: *mut core::ffi::c_void = std::ptr::null_mut();
        if GetNamedSecurityInfoW(
            wide(path).as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut dacl,
            std::ptr::null_mut(),
            &mut raw,
        ) != 0
        {
            return out;
        }
        let _sd = LocalPtr(raw);
        for i in 0..u32::from((*dacl).AceCount) {
            let mut ace: *mut core::ffi::c_void = std::ptr::null_mut();
            if GetAce(dacl, i, &mut ace) == 0 {
                continue;
            }
            let header = &*(ace as *const ACE_HEADER);
            if header.AceType != ACCESS_DENIED || u32::from(header.AceFlags) & INHERITED_ACE != 0 {
                continue;
            }
            let denied = &*(ace as *const ACCESS_DENIED_ACE);
            let who = std::ptr::addr_of!(denied.SidStart) as *mut core::ffi::c_void;
            if denied.Mask == DENY_WRITE && pool_sids.iter().any(|p| EqualSid(p.0, who) != 0) {
                if let Ok(text) = super::token::sid_to_string(who) {
                    out.push(text);
                }
            }
        }
    }
    out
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

/// Label a KEPT writable root (`--keep-w`: an agent's own state folder) Low once and leave it so: no record, no holder,
/// no deny entries (every pool run of that agent shares it by design), and a later run only reads its label instead of
/// walking a large tree (agy's 30,000 files cost 40 s a run, measured 2026-11-25). Called by
/// `crate::Sandbox::windows_lease` with `super::acl::keep_pool_write`.
///
/// # Errors
/// When its label cannot be read or set.
pub(crate) fn keep_low(path: &Path) -> Result<(), String> {
    let _lock = Lock::take()?;
    if is_low_inheritable(&label_sddl(path)?) {
        return Ok(());
    }
    set_label(path, LOW_LABEL)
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
