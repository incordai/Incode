//! "No write" entries for the run-pool accounts on the places every user may write (the owner, 2026-11-26).
//!
//! A pool command's token has the `Authenticated Users` group switched off (`super::token::plain`), so a folder that
//! grants only that group (any folder made at a drive root, such as a projects folder) is closed to it. `Users` stays on
//! (Windows' own folders are read through it), so what every user may write is still open: `C:\Users\Public`, new files
//! and folders at a drive root, in `C:\ProgramData` or `C:\Windows\Temp`, and an app's own folder under `ProgramData`
//! that grants every user write. The setup (`super::setup::close_shared_places`) closes those with one deny entry per
//! pool account, written here; `insbx setup-windows --remove` takes them off again. Only this module's own entries are
//! touched: the folder's other explicit entries are kept as they are and in their order, inherited ones are left to
//! Windows, its protection is kept, and nothing is written when the entries are already right. Under the ACL lock of
//! `super::acl`, so it never interleaves with a grant.

use std::path::Path;

use windows_sys::Win32::Security::Authorization::{
    GetNamedSecurityInfoW, SetNamedSecurityInfoW, SE_FILE_OBJECT,
};
use windows_sys::Win32::Security::{
    AddAccessDeniedAceEx, AddAce, EqualSid, GetAce, GetLengthSid, GetSecurityDescriptorControl,
    InitializeAcl, InitializeSecurityDescriptor, SetKernelObjectSecurity, SetSecurityDescriptorControl,
    SetSecurityDescriptorDacl, ACCESS_DENIED_ACE, ACE_HEADER, ACL, ACL_REVISION, CONTAINER_INHERIT_ACE,
    DACL_SECURITY_INFORMATION, INHERITED_ACE, OBJECT_INHERIT_ACE, PROTECTED_DACL_SECURITY_INFORMATION,
    SECURITY_DESCRIPTOR, SE_DACL_AUTO_INHERITED, SE_DACL_PROTECTED, UNPROTECTED_DACL_SECURITY_INFORMATION,
};
use windows_sys::Win32::Storage::FileSystem::{READ_CONTROL, WRITE_DAC};

use super::token::{last_error, sid, wide, LocalPtr};

/// What a deny entry takes from a pool account: every right that changes a file or a folder (write and append data,
/// which on a folder are creating a file and a subfolder in it, write extended attributes and attributes, delete,
/// delete a child, change the ACL or the owner), none that reads it.
pub(crate) const DENY_WRITE: u32 = 0x000D_0156;
/// `ACCESS_DENIED_ACE_TYPE`, spelled numerically (its constant is in a feature this crate does not enable).
const ACCESS_DENIED: u8 = 1;

/// Make `path`'s own deny entries for the accounts of `pool` exactly `deny`: [`DENY_WRITE`], inherited by everything
/// beneath when `inherit` (written onto the whole tree), else on the folder alone. Entries this module wrote for other
/// pool accounts are removed.
///
/// # Errors
/// When the folder's access list cannot be read or written, or it has none at all (everyone may write it).
pub(crate) fn set_denies(path: &Path, pool: &[String], deny: &[String], inherit: bool) -> Result<(), String> {
    let pool_sids = pool.iter().map(|s| sid(s)).collect::<Result<Vec<_>, _>>()?;
    let deny_sids = deny.iter().map(|s| sid(s)).collect::<Result<Vec<_>, _>>()?;
    let flags = if inherit { OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE } else { 0 };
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
            return Err("it has no access list at all, so its writes cannot be limited".to_string());
        }
        let ours = |s: *mut core::ffi::c_void| pool_sids.iter().any(|p| EqualSid(p.0, s) != 0);
        let mut kept: Vec<(*mut core::ffi::c_void, u16)> = Vec::new();
        let mut current: Vec<(*mut core::ffi::c_void, u8)> = Vec::new();
        for i in 0..u32::from((*dacl).AceCount) {
            let mut ace: *mut core::ffi::c_void = std::ptr::null_mut();
            if GetAce(dacl, i, &mut ace) == 0 {
                return Err(last_error("GetAce"));
            }
            let header = &*(ace as *const ACE_HEADER);
            // Inherited entries: written with an inherited deny, Windows recomputes them from the parent as it writes
            // the tree; written on the folder alone (no walk), they are kept as they are, in their place.
            if u32::from(header.AceFlags) & INHERITED_ACE != 0 {
                if !inherit {
                    kept.push((ace, header.AceSize));
                }
                continue;
            }
            if header.AceType == ACCESS_DENIED {
                let denied = &*(ace as *const ACCESS_DENIED_ACE);
                let who = std::ptr::addr_of!(denied.SidStart) as *mut core::ffi::c_void;
                if denied.Mask == DENY_WRITE && ours(who) {
                    current.push((who, header.AceFlags));
                    continue;
                }
            }
            kept.push((ace, header.AceSize));
        }
        let same = current.len() == deny_sids.len()
            && current.iter().all(|(_, f)| u32::from(*f) == flags)
            && deny_sids.iter().all(|d| current.iter().any(|(c, _)| EqualSid(d.0, *c) != 0));
        if same {
            return Ok(());
        }
        let revision = u32::from((*dacl).AclRevision).max(ACL_REVISION);
        let deny_size: usize = deny_sids
            .iter()
            .map(|d| std::mem::size_of::<ACCESS_DENIED_ACE>() - std::mem::size_of::<u32>() + GetLengthSid(d.0) as usize)
            .sum();
        let size =
            (std::mem::size_of::<ACL>() + kept.iter().map(|(_, s)| usize::from(*s)).sum::<usize>() + deny_size + 3) & !3;
        let mut buf = vec![0u32; size / 4];
        let new = buf.as_mut_ptr().cast::<ACL>();
        if InitializeAcl(new, size as u32, revision) == 0 {
            return Err(last_error("InitializeAcl"));
        }
        // The denies first: explicit deny entries come before explicit allow entries.
        for d in &deny_sids {
            if AddAccessDeniedAceEx(new, revision, flags, DENY_WRITE, d.0) == 0 {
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
        if !inherit {
            // The folder alone, through its own handle: `SetKernelObjectSecurity` stores the list on this object and,
            // unlike `SetNamedSecurityInfoW`, never walks what is beneath (measured 2026-11-26: on a drive root the
            // setup walked the whole drive). Its protection and auto-inherit bits are written back as they were.
            return write_folder_only(path, new, control);
        }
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

/// Write `dacl` on `path` alone, through a handle (no walk beneath it), keeping `control`'s protection and auto-inherit
/// bits. The same way `super::acl` lists a parent folder.
///
/// # Safety
/// `dacl` must be a valid ACL for the duration of the call.
unsafe fn write_folder_only(path: &Path, dacl: *mut ACL, control: u16) -> Result<(), String> {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const SECURITY_DESCRIPTOR_REVISION: u32 = 1;
    let folder = std::fs::OpenOptions::new()
        .access_mode(READ_CONTROL | WRITE_DAC)
        .share_mode(7)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
        .map_err(|e| format!("opening it to change its access list: {e}"))?;
    let mut sd: SECURITY_DESCRIPTOR = std::mem::zeroed();
    let psd: *mut core::ffi::c_void = (&raw mut sd).cast();
    if InitializeSecurityDescriptor(psd, SECURITY_DESCRIPTOR_REVISION) == 0 {
        return Err(last_error("InitializeSecurityDescriptor"));
    }
    if SetSecurityDescriptorDacl(psd, 1, dacl, 0) == 0 {
        return Err(last_error("SetSecurityDescriptorDacl"));
    }
    let kept = SE_DACL_AUTO_INHERITED | SE_DACL_PROTECTED;
    if SetSecurityDescriptorControl(psd, kept, control & kept) == 0 {
        return Err(last_error("SetSecurityDescriptorControl"));
    }
    if SetKernelObjectSecurity(folder.as_raw_handle(), DACL_SECURITY_INFORMATION, psd) == 0 {
        return Err(last_error("SetKernelObjectSecurity"));
    }
    Ok(())
}

/// The accounts of `pool` this module denies on `path` now, by their own (not inherited) entries (the tests read it).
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
        if dacl.is_null() {
            return out;
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    const RUN_1: &str = "S-1-5-21-4000000001-4000000002-4000000003-1001";
    const RUN_2: &str = "S-1-5-21-4000000001-4000000002-4000000003-1002";

    fn pool() -> Vec<String> {
        vec![RUN_1.to_string(), RUN_2.to_string()]
    }

    fn scratch(name: &str) -> std::path::PathBuf {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let path = std::env::temp_dir().join(format!("insbx-deny-{name}-{}-{stamp}", std::process::id()));
        std::fs::create_dir_all(&path).expect("scratch");
        path
    }

    /// Live: a folder's deny entries become exactly the pool accounts asked for, inherited by a new file or not, and
    /// come off again; nothing else on the folder changes.
    #[test]
    fn the_pool_is_denied_and_given_back_exactly() {
        let dir = scratch("set");
        set_denies(&dir, &pool(), &pool(), true).expect("deny both");
        let mut got = current_denies(&dir, &pool());
        got.sort();
        assert_eq!(got, [RUN_1, RUN_2]);
        std::fs::write(dir.join("f.txt"), "x").expect("file");
        // A new file under an inheriting deny carries it (as an inherited entry, so not one of its own).
        assert!(current_denies(&dir.join("f.txt"), &pool()).is_empty());
        set_denies(&dir, &pool(), &[RUN_2.to_string()], false).expect("only run 2, this folder only");
        assert_eq!(current_denies(&dir, &pool()), [RUN_2]);
        set_denies(&dir, &pool(), &[], false).expect("clear");
        assert!(current_denies(&dir, &pool()).is_empty());
        // The user, who made the folder, still writes it.
        std::fs::write(dir.join("g.txt"), "y").expect("still writable by the user");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Live: a deny on the folder alone is written without walking beneath it (a drive root was walked whole, measured
    /// 2026-11-26): a file already inside carries no entry for the account, and the folder keeps its inherited ones.
    #[test]
    fn a_folder_only_deny_never_reaches_what_is_inside() {
        let dir = scratch("folder-only");
        std::fs::write(dir.join("inside.txt"), "x").expect("file");
        let acl_of = |p: &std::path::Path| {
            String::from_utf8_lossy(&std::process::Command::new("icacls").arg(p).output().expect("icacls").stdout)
                .into_owned()
        };
        let inherited_before = acl_of(&dir).matches("(I)").count();
        set_denies(&dir, &pool(), &[RUN_2.to_string()], false).expect("deny");
        assert_eq!(current_denies(&dir, &pool()), [RUN_2]);
        assert!(!acl_of(&dir.join("inside.txt")).contains("1002"), "the file inside was not touched");
        assert_eq!(acl_of(&dir).matches("(I)").count(), inherited_before, "the folder's inherited entries are kept");
        set_denies(&dir, &pool(), &[], false).expect("clear");
        assert!(current_denies(&dir, &pool()).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
