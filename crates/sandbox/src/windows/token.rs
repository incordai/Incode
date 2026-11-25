//! The write-restricted token, and the small Win32 helpers the rest of the
//! module shares. Ported from incode's `sandbox::windows::imp`.

use std::os::windows::ffi::OsStrExt;

use windows_sys::Win32::Foundation::{CloseHandle, LocalFree, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
    ConvertStringSidToSidW,
};
use windows_sys::Win32::Security::{
    CreateRestrictedToken, DuplicateTokenEx, GetLengthSid, GetSecurityDescriptorDacl, GetTokenInformation,
    SecurityImpersonation, SetTokenInformation, TokenIntegrityLevel, TokenPrimary,
    TokenDefaultDacl, TokenElevation, TokenLogonSid, TokenUser, ACL, DISABLE_MAX_PRIVILEGE,
    SID_AND_ATTRIBUTES, TOKEN_ACCESS_MASK, TOKEN_ADJUST_DEFAULT, TOKEN_DEFAULT_DACL,
    TOKEN_ELEVATION, TOKEN_GROUPS, TOKEN_INFORMATION_CLASS, TOKEN_MANDATORY_LABEL, TOKEN_QUERY, TOKEN_USER,
    WRITE_RESTRICTED,
};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

/// Everyone, S-1-1-0.
const EVERYONE: &str = "S-1-1-0";
/// `TOKEN_ALL_ACCESS`, spelled numerically (the named constant is in a
/// feature this crate does not enable).
const TOKEN_ALL: TOKEN_ACCESS_MASK = 0x000f_01ff;

/// A wide, NUL-terminated string for a Win32 W-API.
pub(crate) fn wide(s: impl AsRef<std::ffi::OsStr>) -> Vec<u16> {
    s.as_ref().encode_wide().chain(std::iter::once(0)).collect()
}

/// A handle closed once on drop.
pub(crate) struct OwnedHandle(pub(crate) HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
            // SAFETY: owned, closed once.
            unsafe { CloseHandle(self.0) };
        }
    }
}

/// A `LocalAlloc`-owned pointer (a SID, a security descriptor, an ACL) freed
/// once on drop.
pub(crate) struct LocalPtr(pub(crate) *mut core::ffi::c_void);

impl Drop for LocalPtr {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: from a Local* allocator, freed once.
            unsafe { LocalFree(self.0) };
        }
    }
}

/// The last Win32 error, named by the call that produced it.
pub(crate) fn last_error(call: &str) -> String {
    // SAFETY: reads the calling thread's error value; no arguments.
    let code = unsafe { windows_sys::Win32::Foundation::GetLastError() };
    format!("{call} failed with error {code}")
}

/// A SID built from its string form.
pub(crate) fn sid(s: &str) -> Result<LocalPtr, String> {
    let mut out: *mut core::ffi::c_void = std::ptr::null_mut();
    // SAFETY: `wide(s)` is NUL-terminated; `out` receives an owned SID.
    let ok = unsafe { ConvertStringSidToSidW(wide(s).as_ptr(), &mut out) };
    if ok == 0 || out.is_null() {
        return Err(format!("could not build the SID {s}"));
    }
    Ok(LocalPtr(out))
}

/// A write-restricted token for one run: this process's token with every
/// privilege but `SeChangeNotify` removed, restricted to `run_sid` (the
/// run's temp directory), `root_sids` (this run's writable roots' kept
/// grants, `acl::root_sid`), `Everyone` and the logon SID, so it writes only
/// where one of them is granted. Its default DACL lets the command open its
/// own process. Called by `helper::confining_token`, which has checked every
/// SID's shape.
///
/// With `trusted_user` (an `msys` run, see [`super::offline`]) the token's own
/// user SID is a restricting SID too, so the DACLs msys programs build for
/// that user pass the restricted check. Only that SID is accepted: it must be
/// this token's own user, so a spec cannot name any other SID, and the helper
/// that starts this one (`helper::launch_offline`) has checked it against the
/// setup record's msys account.
pub(crate) fn restricted(
    run_sid: &str,
    root_sids: &[String],
    trusted_user: Option<&str>,
) -> Result<OwnedHandle, String> {
    // SAFETY: Win32 handle work; each call is checked and every handle this
    // owns is closed. The SIDs and the array outlive the calls that read
    // them.
    unsafe {
        let mut base: HANDLE = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_ALL, &mut base) == 0 {
            return Err(last_error("OpenProcessToken"));
        }
        let base = OwnedHandle(base);
        let user = token_user_sid(base.0)?;
        let trusted = match trusted_user {
            Some(t) if t == user => Some(sid(t)?),
            Some(t) => return Err(format!("{t} is not the SID this token runs as")),
            None => None,
        };
        let private = sid(run_sid)?;
        let roots = root_sids
            .iter()
            .map(|s| sid(s))
            .collect::<Result<Vec<_>, _>>()?;
        let everyone = sid(EVERYONE)?;
        let logon = logon_sid(base.0)?;
        let restricting: Vec<SID_AND_ATTRIBUTES> = std::iter::once(&private)
            .chain(&roots)
            .chain(&trusted)
            .chain([&everyone, &logon])
            .map(|s| SID_AND_ATTRIBUTES {
                Sid: s.0,
                Attributes: 0,
            })
            .collect();
        let mut token: HANDLE = std::ptr::null_mut();
        if CreateRestrictedToken(
            base.0,
            DISABLE_MAX_PRIVILEGE | WRITE_RESTRICTED,
            0,
            std::ptr::null(),
            0,
            std::ptr::null(),
            restricting.len() as u32,
            restricting.as_ptr(),
            &mut token,
        ) == 0
        {
            return Err(last_error("CreateRestrictedToken"));
        }
        let token = OwnedHandle(token);
        drop(restricting);
        drop((private, roots, trusted, everyone, logon));
        set_default_dacl(token.0, &super::default_dacl_sddl(&user, run_sid))?;
        Ok(token)
    }
}

/// A run-pool run's token (`offline::PoolAccount`): a primary copy of this process's own token (the second helper's,
/// so the pool account's), NOT restricted, at LOW integrity, with a default DACL of its own that lets the command open
/// its own process and token ([`super::default_dacl_sddl`], for the account and the run's SID). Low integrity is what
/// confines its writes to this run's folders, which `super::label` labels Low: the account is an authenticated user,
/// and folders made at a drive root grant those Modify (measured 2026-11-25). Made before the helper locks itself
/// (`helper.rs` `inner`, `harden_own_process`): a command started on the helper's own token after that inherits the
/// locked default DACL and may not query its own token (measured 2026-11-25: Windows `whoami` "Access is denied",
/// Git Bash "couldn't create signal pipe", node crashing, schannel "SEC_E_SECPKG_NOT_FOUND").
pub(crate) fn plain(run_sid: &str) -> Result<OwnedHandle, String> {
    // SAFETY: Win32 handle work; each call is checked and every handle this owns is closed.
    unsafe {
        let mut base: HANDLE = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_ALL, &mut base) == 0 {
            return Err(last_error("OpenProcessToken"));
        }
        let base = OwnedHandle(base);
        let user = token_user_sid(base.0)?;
        let mut token: HANDLE = std::ptr::null_mut();
        if DuplicateTokenEx(base.0, TOKEN_ALL, std::ptr::null(), SecurityImpersonation, TokenPrimary, &mut token) == 0 {
            return Err(last_error("DuplicateTokenEx"));
        }
        let token = OwnedHandle(token);
        set_low_integrity(token.0)?;
        set_default_dacl(token.0, &super::default_dacl_sddl(&user, run_sid))?;
        Ok(token)
    }
}

/// Low Mandatory Level, S-1-16-4096.
const LOW_INTEGRITY: &str = "S-1-16-4096";
/// `SE_GROUP_INTEGRITY`, spelled numerically (its constant is in a feature this crate does not enable).
const GROUP_INTEGRITY: u32 = 0x20;

/// Lower `token` to Low integrity: a process on it may not write any object labelled higher, and an unlabelled one is
/// Medium. A process may lower its own token's copy without any privilege.
fn set_low_integrity(token: HANDLE) -> Result<(), String> {
    let low = sid(LOW_INTEGRITY)?;
    let label = TOKEN_MANDATORY_LABEL {
        Label: SID_AND_ATTRIBUTES {
            Sid: low.0,
            Attributes: GROUP_INTEGRITY,
        },
    };
    // SAFETY: `label` and the SID it points to outlive the call; the size covers the struct and the SID.
    let ok = unsafe {
        SetTokenInformation(
            token,
            TokenIntegrityLevel,
            std::ptr::from_ref(&label).cast(),
            std::mem::size_of::<TOKEN_MANDATORY_LABEL>() as u32 + GetLengthSid(low.0),
        )
    };
    if ok == 0 {
        return Err(last_error("SetTokenInformation(TokenIntegrityLevel)"));
    }
    Ok(())
}

/// A self-relative security descriptor from its SDDL, owned.
pub(crate) fn security_descriptor(sddl: &str) -> Result<LocalPtr, String> {
    let mut sd: *mut core::ffi::c_void = std::ptr::null_mut();
    // SAFETY: a NUL-terminated string in; an owned LocalAlloc'd descriptor out.
    let ok = unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            wide(sddl).as_ptr(),
            1,
            &mut sd,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 || sd.is_null() {
        return Err(last_error(
            "ConvertStringSecurityDescriptorToSecurityDescriptorW",
        ));
    }
    Ok(LocalPtr(sd))
}

/// The DACL inside `sd` (owned by `sd`: valid while it lives).
pub(crate) unsafe fn dacl_of(sd: &LocalPtr) -> Result<*mut ACL, String> {
    let mut present = 0;
    let mut dacl: *mut ACL = std::ptr::null_mut();
    let mut defaulted = 0;
    if GetSecurityDescriptorDacl(sd.0, &mut present, &mut dacl, &mut defaulted) == 0 {
        return Err(last_error("GetSecurityDescriptorDacl"));
    }
    Ok(dacl)
}

/// Give `token` the default DACL `sddl`.
unsafe fn set_default_dacl(token: HANDLE, sddl: &str) -> Result<(), String> {
    let sd = security_descriptor(sddl)?;
    let mut present = 0;
    let mut dacl: *mut ACL = std::ptr::null_mut();
    let mut defaulted = 0;
    if GetSecurityDescriptorDacl(sd.0, &mut present, &mut dacl, &mut defaulted) == 0 {
        return Err(last_error("GetSecurityDescriptorDacl"));
    }
    let info = TOKEN_DEFAULT_DACL { DefaultDacl: dacl };
    if SetTokenInformation(
        token,
        TokenDefaultDacl,
        std::ptr::from_ref(&info).cast(),
        std::mem::size_of::<TOKEN_DEFAULT_DACL>() as u32,
    ) == 0
    {
        return Err(last_error("SetTokenInformation(TokenDefaultDacl)"));
    }
    Ok(())
}

/// Give `token` (opened with `TOKEN_ADJUST_DEFAULT`) the default DACL `sddl`.
pub(crate) fn set_token_default_dacl(token: HANDLE, sddl: &str) -> Result<(), String> {
    // SAFETY: the caller's token handle is valid for the call.
    unsafe { set_default_dacl(token, sddl) }
}

/// Give THIS process's token the default DACL `sddl`: what a thread this
/// process creates from now on, and every other object it makes without a
/// descriptor of its own, starts with. The second helper sets it to the
/// hardened thread DACL, so a thread made after its threads were locked (a
/// loader worker, say) is born locked instead of with the account's default.
/// Not inherited by the command: its token is built with its own.
pub(crate) fn set_own_default_dacl(sddl: &str) -> Result<(), String> {
    // SAFETY: opens this process's token for the one adjustment; the handle
    // is owned and closed.
    unsafe {
        let mut token: HANDLE = std::ptr::null_mut();
        if OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_ADJUST_DEFAULT | TOKEN_QUERY,
            &mut token,
        ) == 0
        {
            return Err(last_error("OpenProcessToken"));
        }
        let token = OwnedHandle(token);
        set_token_default_dacl(token.0, sddl)
    }
}

/// The user SID of `token`, as a string.
unsafe fn token_user_sid(token: HANDLE) -> Result<String, String> {
    let buf = token_information(token, TokenUser)?;
    let user = &*buf.as_ptr().cast::<TOKEN_USER>();
    sid_to_string(user.User.Sid)
}

/// The logon SID of `token`, as an owned copy.
unsafe fn logon_sid(token: HANDLE) -> Result<LocalPtr, String> {
    let buf = token_information(token, TokenLogonSid)?;
    let groups = &*buf.as_ptr().cast::<TOKEN_GROUPS>();
    if groups.GroupCount == 0 {
        return Err("the token has no logon SID".to_string());
    }
    // Round-trip through the string form so the SID outlives `buf`.
    let text = sid_to_string(groups.Groups.as_ptr().read().Sid)?;
    sid(&text)
}

/// One variable-length token information class, in a buffer aligned for the
/// structure read out of it.
unsafe fn token_information(
    token: HANDLE,
    class: TOKEN_INFORMATION_CLASS,
) -> Result<Vec<u64>, String> {
    let mut len = 0u32;
    // The first call sizes the buffer; it "fails" with ERROR_INSUFFICIENT_BUFFER.
    GetTokenInformation(token, class, std::ptr::null_mut(), 0, &mut len);
    if len == 0 {
        return Err(last_error("GetTokenInformation(size)"));
    }
    let mut buf = vec![0u64; (len as usize).div_ceil(8)];
    if GetTokenInformation(token, class, buf.as_mut_ptr().cast(), len, &mut len) == 0 {
        return Err(last_error("GetTokenInformation"));
    }
    Ok(buf)
}

/// The SID of the user this process runs as.
pub(crate) fn current_user_sid() -> Result<String, String> {
    // SAFETY: opens this process's token for query; the handle is owned.
    unsafe {
        let mut token: HANDLE = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return Err(last_error("OpenProcessToken"));
        }
        let token = OwnedHandle(token);
        token_user_sid(token.0)
    }
}

/// Whether this process runs elevated (an administrator's full token).
pub(crate) fn is_elevated() -> bool {
    // SAFETY: opens this process's token for query; reads a fixed-size
    // structure into a value of that type.
    unsafe {
        let mut token: HANDLE = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return false;
        }
        let token = OwnedHandle(token);
        let mut elevation = TOKEN_ELEVATION { TokenIsElevated: 0 };
        let mut len = 0u32;
        GetTokenInformation(
            token.0,
            TokenElevation,
            std::ptr::from_mut(&mut elevation).cast(),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut len,
        ) != 0
            && elevation.TokenIsElevated != 0
    }
}

/// A SID as its string form.
pub(crate) unsafe fn sid_to_string(sid: *mut core::ffi::c_void) -> Result<String, String> {
    let mut out: *mut u16 = std::ptr::null_mut();
    if ConvertSidToStringSidW(sid, &mut out) == 0 || out.is_null() {
        return Err(last_error("ConvertSidToStringSidW"));
    }
    let owned = LocalPtr(out.cast());
    let mut len = 0usize;
    while *out.add(len) != 0 {
        len += 1;
    }
    let text = String::from_utf16_lossy(std::slice::from_raw_parts(out, len));
    drop(owned);
    Ok(text)
}
