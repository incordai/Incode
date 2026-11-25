//! `insbx setup-windows`: the offline account and the msys account, their
//! passwords, and the WFP filters that cut both off ([`super::offline`] says
//! why each is so); and, at run time, finding them ([`ready`]) and reading a
//! password ([`password`]).
//!
//! Everything here that changes the machine needs an elevated process and
//! refuses clearly without one. Each step is idempotent: running the setup
//! again resets the password, re-adds each filter by its fixed key, and
//! keeps the folders granted for reading.

use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use windows_sys::Win32::Foundation::{
    LocalFree, ERROR_ALREADY_EXISTS, ERROR_FILE_NOT_FOUND, FWP_E_ALREADY_EXISTS,
    FWP_E_FILTER_NOT_FOUND, FWP_E_NOT_FOUND, FWP_E_PROVIDER_NOT_FOUND, FWP_E_SUBLAYER_NOT_FOUND,
    HANDLE,
};
use windows_sys::Win32::NetworkManagement::NetManagement::{
    NetLocalGroupAddMembers, NetLocalGroupDelMembers, NetUserAdd, NetUserDel, NetUserSetInfo,
    LOCALGROUP_MEMBERS_INFO_0, UF_DONT_EXPIRE_PASSWD, UF_NORMAL_ACCOUNT, UF_PASSWD_CANT_CHANGE,
    UF_SCRIPT, USER_INFO_1, USER_INFO_1003, USER_INFO_1008, USER_PRIV_USER,
};
use windows_sys::Win32::NetworkManagement::WindowsFilteringPlatform::{
    FwpmEngineClose0, FwpmEngineOpen0, FwpmFilterAdd0, FwpmFilterDeleteByKey0, FwpmFilterGetByKey0,
    FwpmFreeMemory0, FwpmProviderAdd0, FwpmProviderDeleteByKey0, FwpmSubLayerAdd0,
    FwpmSubLayerDeleteByKey0, FwpmTransactionAbort0, FwpmTransactionBegin0, FwpmTransactionCommit0,
    FWPM_ACTION0, FWPM_ACTION0_0, FWPM_CONDITION_ALE_USER_ID, FWPM_CONDITION_IP_PROTOCOL,
    FWPM_CONDITION_IP_REMOTE_ADDRESS, FWPM_CONDITION_IP_REMOTE_PORT, FWPM_DISPLAY_DATA0,
    FWPM_FILTER0, FWPM_FILTER0_0, FWPM_FILTER_CONDITION0, FWPM_FILTER_FLAG_PERSISTENT,
    FWPM_LAYER_ALE_AUTH_CONNECT_V4, FWPM_LAYER_ALE_AUTH_CONNECT_V6,
    FWPM_LAYER_ALE_AUTH_RECV_ACCEPT_V4, FWPM_LAYER_ALE_AUTH_RECV_ACCEPT_V6,
    FWPM_LAYER_ALE_RESOURCE_ASSIGNMENT_V4, FWPM_LAYER_ALE_RESOURCE_ASSIGNMENT_V6, FWPM_PROVIDER0,
    FWPM_PROVIDER_FLAG_PERSISTENT, FWPM_SESSION0, FWPM_SUBLAYER0, FWPM_SUBLAYER_FLAG_PERSISTENT,
    FWP_ACTION_BLOCK, FWP_ACTION_PERMIT, FWP_BYTE_BLOB, FWP_CONDITION_VALUE0,
    FWP_CONDITION_VALUE0_0, FWP_MATCH_EQUAL, FWP_MATCH_RANGE, FWP_RANGE0, FWP_RANGE_TYPE,
    FWP_SECURITY_DESCRIPTOR_TYPE, FWP_UINT16, FWP_UINT32, FWP_UINT8, FWP_VALUE0, FWP_VALUE0_0,
};
use windows_sys::Win32::Security::Authorization::{SetNamedSecurityInfoW, SE_FILE_OBJECT};
use windows_sys::Win32::Security::Cryptography::{
    BCryptGenRandom, CryptProtectData, CryptUnprotectData, BCRYPT_USE_SYSTEM_PREFERRED_RNG,
    CRYPTPROTECT_LOCAL_MACHINE, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
};
use windows_sys::Win32::Security::{
    GetSecurityDescriptorLength, LogonUserW, LookupAccountNameW, LookupAccountSidW,
    DACL_SECURITY_INFORMATION, LOGON32_LOGON_INTERACTIVE, LOGON32_PROVIDER_DEFAULT,
    PROTECTED_DACL_SECURITY_INFORMATION, SECURITY_ATTRIBUTES, SID_NAME_USE,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateDirectoryW, GetDriveTypeW, GetLogicalDrives, FILE_ATTRIBUTE_REPARSE_POINT,
};
use windows_sys::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteKeyValueW, RegSetValueExW, HKEY, HKEY_LOCAL_MACHINE,
    KEY_SET_VALUE, REG_DWORD, REG_OPTION_NON_VOLATILE,
};
use windows_sys::Win32::System::WindowsProgramming::GetComputerNameW;

use super::offline::{
    self, password_from, Cond, FilterSpec, Layer, MsysAccount, Ready, Record, SetupArgs, ACCOUNT,
    ACCOUNT_COMMENT, DEFAULT_PROXY_PORTS, DPAPI_ENTROPY, FILTERS, MAIN_FILTER, MSYS_ACCOUNT,
    MSYS_ACCOUNT_COMMENT, PROVIDER_KEY, RECORD_FILE, STATE_DIR, SUBLAYER_KEY, SUBLAYER_WEIGHT,
};
use super::token::{
    current_user_sid, dacl_of, is_elevated, last_error, security_descriptor, sid, sid_to_string,
    wide, LocalPtr, OwnedHandle,
};
use super::{acl, refuse_broad};

use windows_sys::core::GUID as Guid;

/// `NERR_UserExists` / `NERR_UserNotFound` (lmerr.h).
const NERR_USER_EXISTS: u32 = 2224;
const NERR_USER_NOT_FOUND: u32 = 2221;
/// `ERROR_MEMBER_NOT_IN_ALIAS` / `ERROR_MEMBER_IN_ALIAS`.
const ERROR_MEMBER_NOT_IN_ALIAS: u32 = 1377;
const ERROR_MEMBER_IN_ALIAS: u32 = 1378;
/// `RPC_C_AUTHN_DEFAULT`, as Codex opens the engine.
const RPC_C_AUTHN_DEFAULT: u32 = 0xFFFF_FFFF;
/// The local groups, by well-known SID (their names are localised).
const USERS: &str = "S-1-5-32-545";
const ADMINISTRATORS: &str = "S-1-5-32-544";
const SYSTEM: &str = "S-1-5-18";
/// Where Windows keeps accounts hidden from the sign-in screen.
const USERLIST_KEY: &str =
    r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\Winlogon\SpecialAccounts\UserList";

const NEEDS_ELEVATION: &str = "insbx setup-windows changes the machine (a local account and \
     firewall filters) and needs administrator rights: run it from an elevated prompt \
     (right-click your terminal, Run as administrator)";

// ---- Secrets. ----

/// A password as a NUL-terminated wide string, zeroed when dropped.
pub(crate) struct Secret(Vec<u16>);

impl Secret {
    /// Take `text`, zeroing it.
    fn from_string(text: String) -> Self {
        let wide: Vec<u16> = text.encode_utf16().chain(Some(0)).collect();
        zero(&mut text.into_bytes());
        Self(wide)
    }

    pub(crate) fn as_ptr(&self) -> *const u16 {
        self.0.as_ptr()
    }

    /// Its UTF-8 bytes (zero them after use).
    fn utf8(&self) -> Vec<u8> {
        String::from_utf16_lossy(&self.0[..self.0.len() - 1]).into_bytes()
    }
}

impl Drop for Secret {
    fn drop(&mut self) {
        zero(&mut self.0);
    }
}

/// Overwrite `buf` with zeros in a way the compiler may not skip.
fn zero<T: Copy + Default>(buf: &mut [T]) {
    for x in buf.iter_mut() {
        // SAFETY: a valid, aligned element of a live slice.
        unsafe { std::ptr::write_volatile(x, T::default()) };
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
}

fn random_bytes() -> Result<[u8; 32], String> {
    let mut buf = [0u8; 32];
    // SAFETY: a buffer of the length passed; the system RNG needs no handle.
    let status = unsafe {
        BCryptGenRandom(
            std::ptr::null_mut(),
            buf.as_mut_ptr(),
            buf.len() as u32,
            BCRYPT_USE_SYSTEM_PREFERRED_RNG,
        )
    };
    if status != 0 {
        return Err(format!("BCryptGenRandom failed with status {status:#x}"));
    }
    Ok(buf)
}

/// DPAPI, machine scope: any process on this machine that can read the blob
/// can decrypt it, so the record's ACL is what protects it; the blob is
/// useless anywhere else (a backup, a copied disk). Chosen over user scope
/// because setup may run elevated as a different administrator than the
/// user who runs sandboxes (then a user-scoped blob would be that admin's),
/// and over LSA private data, which only administrators can read back, and
/// runs are not elevated. Codex makes the same choice (`dpapi.rs`).
fn protect(plain: &[u8]) -> Result<Vec<u8>, String> {
    let input = blob(plain);
    let entropy = blob(DPAPI_ENTROPY);
    let mut out = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: std::ptr::null_mut(),
    };
    // SAFETY: the input blobs point at live slices; the output is
    // LocalAlloc'd by the call and freed below.
    unsafe {
        if CryptProtectData(
            &input,
            std::ptr::null(),
            &entropy,
            std::ptr::null(),
            std::ptr::null(),
            CRYPTPROTECT_UI_FORBIDDEN | CRYPTPROTECT_LOCAL_MACHINE,
            &mut out,
        ) == 0
        {
            return Err(last_error("CryptProtectData"));
        }
        let owned = LocalPtr(out.pbData.cast());
        let bytes = std::slice::from_raw_parts(out.pbData, out.cbData as usize).to_vec();
        drop(owned);
        Ok(bytes)
    }
}

fn unprotect(sealed: &[u8]) -> Result<Vec<u8>, String> {
    let input = blob(sealed);
    let entropy = blob(DPAPI_ENTROPY);
    let mut out = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: std::ptr::null_mut(),
    };
    // SAFETY: as in `protect`; the plaintext is zeroed before it is freed.
    unsafe {
        if CryptUnprotectData(
            &input,
            std::ptr::null_mut(),
            &entropy,
            std::ptr::null(),
            std::ptr::null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut out,
        ) == 0
        {
            return Err(last_error("CryptUnprotectData"));
        }
        let plain = std::slice::from_raw_parts_mut(out.pbData, out.cbData as usize);
        let bytes = plain.to_vec();
        zero(plain);
        LocalFree(out.pbData.cast());
        Ok(bytes)
    }
}

fn blob(bytes: &[u8]) -> CRYPT_INTEGER_BLOB {
    CRYPT_INTEGER_BLOB {
        cbData: bytes.len() as u32,
        // The API takes a mutable pointer but only reads an input blob.
        pbData: bytes.as_ptr().cast_mut(),
    }
}

// ---- Where things are. ----

/// `%ProgramData%\insbx`. From the environment the parent was started with
/// (a user who points it elsewhere only misleads their own runs).
pub(crate) fn state_dir() -> PathBuf {
    let base = std::env::var_os("ProgramData")
        .or_else(|| std::env::var_os("ALLUSERSPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"));
    base.join(STATE_DIR)
}

pub(crate) fn record_path() -> PathBuf {
    state_dir().join(RECORD_FILE)
}

/// `COMPUTER\name`: a local account, never a domain one of the same name.
fn qualified(name: &str) -> String {
    let mut buf = [0u16; 64];
    let mut len = buf.len() as u32;
    // SAFETY: a buffer and its length in characters.
    if unsafe { GetComputerNameW(buf.as_mut_ptr(), &mut len) } != 0 {
        format!("{}\\{name}", String::from_utf16_lossy(&buf[..len as usize]))
    } else {
        name.to_string()
    }
}

/// The SID of the local account `name` ([`ACCOUNT`] or [`MSYS_ACCOUNT`]), if
/// it exists.
pub(crate) fn account_sid(name: &str) -> Option<String> {
    lookup_sid(&qualified(name)).ok()
}

/// The SIDs of the accounts that exist (the offline account's, the msys
/// account's): the only ones a sweep may revoke ACEs of.
pub(crate) fn account_sids() -> Vec<String> {
    [ACCOUNT, MSYS_ACCOUNT]
        .into_iter()
        .filter_map(account_sid)
        .collect()
}

fn lookup_sid(name: &str) -> Result<String, String> {
    let name_w = wide(name);
    let mut sid_buf = vec![0u64; 16]; // 128 bytes, aligned: room for any SID
    let mut sid_len = (sid_buf.len() * 8) as u32;
    let mut domain = vec![0u16; 256];
    let mut domain_len = domain.len() as u32;
    let mut use_: SID_NAME_USE = 0;
    // SAFETY: buffers with their sizes; the SID is read while `sid_buf` lives.
    unsafe {
        if LookupAccountNameW(
            std::ptr::null(),
            name_w.as_ptr(),
            sid_buf.as_mut_ptr().cast(),
            &mut sid_len,
            domain.as_mut_ptr(),
            &mut domain_len,
            &mut use_,
        ) == 0
        {
            return Err(last_error("LookupAccountNameW"));
        }
        sid_to_string(sid_buf.as_mut_ptr().cast())
    }
}

/// A local group's (localised) name, from its well-known SID.
fn group_name(sid_text: &str) -> Result<Vec<u16>, String> {
    let group = sid(sid_text)?;
    let mut name = vec![0u16; 256];
    let mut name_len = name.len() as u32;
    let mut domain = vec![0u16; 256];
    let mut domain_len = domain.len() as u32;
    let mut use_: SID_NAME_USE = 0;
    // SAFETY: buffers with their sizes; `group` lives across the call.
    let ok = unsafe {
        LookupAccountSidW(
            std::ptr::null(),
            group.0,
            name.as_mut_ptr(),
            &mut name_len,
            domain.as_mut_ptr(),
            &mut domain_len,
            &mut use_,
        )
    };
    if ok == 0 {
        return Err(last_error("LookupAccountSidW"));
    }
    name.truncate(name_len as usize);
    name.push(0);
    Ok(name)
}

// ---- Run time: is it set up, and the password. ----

/// The setup, if it is in place and this user can use it. Checked once per
/// process: reading the record, looking the account up, and (where this
/// user may) asking WFP for the main filter.
pub(crate) fn ready() -> &'static Result<Ready, String> {
    static READY: OnceLock<Result<Ready, String>> = OnceLock::new();
    READY.get_or_init(probe)
}

fn probe() -> Result<Ready, String> {
    let path = record_path();
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err("the offline account is not set up".to_string())
        }
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            return Err(format!(
                "the offline account was set up for another user ({} is not readable by this one)",
                path.display()
            ))
        }
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let record = Record::parse(&text)
        .map_err(|e| format!("{} is damaged ({e}); set it up again", path.display()))?;
    for (name, recorded) in [(ACCOUNT, &record.sid), (MSYS_ACCOUNT, &record.msys.sid)] {
        match account_sid(name) {
            Some(sid) if sid == *recorded => {}
            Some(_) => {
                return Err(format!(
                    "the account {name} is not the one the setup made; set it up again"
                ))
            }
            None => {
                return Err(format!(
                    "the account {name} no longer exists; set it up again"
                ))
            }
        }
    }
    if filter_missing(MAIN_FILTER) {
        return Err("its firewall filters are gone; set it up again".to_string());
    }
    // The run pool: every account the record names must still be the one setup made.
    for p in &record.pool {
        if account_sid(&p.account).as_deref() != Some(p.sid.as_str()) {
            return Err(format!(
                "the run account {} is missing or not the one the setup made; set it up again",
                p.account
            ));
        }
    }
    Ok(Ready {
        sid: record.sid,
        msys_sid: record.msys.sid,
        proxy_ports: record.proxy_ports,
        record: path,
        shared_closed: !record.closed.is_empty(),
        pool: record.pool.into_iter().map(|p| (p.account, p.sid)).collect(),
    })
}

/// Whether WFP says, for certain, that `spec` is not installed. Any other
/// answer (this user may not open the engine or read the filter) is not
/// certainty, and the record, which setup writes only after the filters are
/// in, is trusted.
fn filter_missing(spec: &FilterSpec) -> bool {
    let Ok(engine) = Engine::open(1_000) else {
        return false;
    };
    let key = guid(spec.key);
    let mut filter: *mut FWPM_FILTER0 = std::ptr::null_mut();
    // SAFETY: an open engine, a key that lives across the call; the result,
    // if any, is freed with FwpmFreeMemory0.
    let err = unsafe { FwpmFilterGetByKey0(engine.0, &key, &mut filter) };
    if !filter.is_null() {
        // SAFETY: memory WFP allocated for this call.
        unsafe { FwpmFreeMemory0(std::ptr::from_mut(&mut filter).cast()) };
    }
    err == FWP_E_FILTER_NOT_FOUND as u32
}

/// The folders `insbx setup-windows --read` granted both accounts, from the
/// record (none when it cannot be read: only the user who ran the setup can).
pub(crate) fn read_folders() -> Vec<PathBuf> {
    std::fs::read_to_string(record_path())
        .ok()
        .and_then(|t| Record::parse(&t).ok())
        .map(|r| r.reads)
        .unwrap_or_default()
}

/// The account name, SID and password of the offline account, or with `msys`
/// of the msys account, from the record at `path`.
///
/// # Errors
/// When the record cannot be read or decrypted.
pub(crate) fn password(path: &Path, msys: bool) -> Result<(String, String, Secret), String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let record = Record::parse(&text).map_err(|e| format!("{}: {e}", path.display()))?;
    // The account to log on as is the constant name, never the one the
    // record says: the record is only trusted for the SID and the password.
    let (account, sid, sealed) = if msys {
        (
            MSYS_ACCOUNT.to_string(),
            record.msys.sid,
            record.msys.password,
        )
    } else {
        (ACCOUNT.to_string(), record.sid, record.password)
    };
    let mut plain = unprotect(&sealed)
        .map_err(|e| format!("the account {account}'s password cannot be read: {e}"))?;
    let text = String::from_utf8(plain.clone());
    zero(&mut plain);
    let text = text.map_err(|_| format!("the account {account}'s password is damaged"))?;
    Ok((account, sid, Secret::from_string(text)))
}

/// The run-pool account `account`'s name, SID and password, from the record at `path`, for the helper's logon
/// (helper.rs `launch_offline`). Only a name of the pool's own shape (`offline::POOL_PREFIX` and a number up to
/// `offline::MAX_POOL`) that the record lists is accepted, and the account must still carry the recorded SID, so a
/// spec cannot have the helper log on as any other account.
pub(crate) fn pool_password(path: &Path, account: &str) -> Result<(String, String, Secret), String> {
    let number = account
        .strip_prefix(offline::POOL_PREFIX)
        .and_then(|n| n.parse::<u32>().ok())
        .filter(|n| (1..=offline::MAX_POOL).contains(n));
    if number.is_none() {
        return Err(format!("{account} is not a run-pool account"));
    }
    let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let record = Record::parse(&text).map_err(|e| format!("{}: {e}", path.display()))?;
    let entry = record
        .pool
        .into_iter()
        .find(|p| p.account == account)
        .ok_or_else(|| format!("{account} is not in the setup record's run pool"))?;
    if account_sid(account).as_deref() != Some(entry.sid.as_str()) {
        return Err(format!("{account} is not the account the setup made; set it up again"));
    }
    let mut plain = unprotect(&entry.password)
        .map_err(|e| format!("the account {account}'s password cannot be read: {e}"))?;
    let text = String::from_utf8(plain.clone());
    zero(&mut plain);
    let text = text.map_err(|_| format!("the account {account}'s password is damaged"))?;
    Ok((account.to_string(), entry.sid, Secret::from_string(text)))
}

// ---- Setup. ----

/// Run `insbx setup-windows` (or `--remove`): what it did, line by line.
///
/// # Errors
/// When not elevated, or a step fails (said which).
pub fn run(args: &SetupArgs) -> Result<Vec<String>, String> {
    if !is_elevated() {
        return Err(NEEDS_ELEVATION.to_string());
    }
    if args.remove {
        remove()
    } else {
        install(args)
    }
}

fn install(args: &SetupArgs) -> Result<Vec<String>, String> {
    let mut report = Vec::new();
    let owner = current_user_sid()?;
    let text = std::fs::read_to_string(record_path()).ok();
    let previous = text.as_deref().and_then(|t| Record::parse(t).ok());
    // A version-1 record (from before the msys account) cannot be read whole,
    // but its read folders and the offline account's SID can: those folders
    // are carried over, so `--remove` still takes their grants back and the
    // msys account gets them too.
    let legacy = text.as_deref().and_then(Record::legacy_reads);
    // The password is about to change: an old record would name the wrong
    // one if a step below failed. Without a record, runs say "not set up".
    match std::fs::remove_file(record_path()) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("{}: {e}", record_path().display())),
    }

    // 1. The accounts, each with a fresh password nobody sees.
    let (account, sealed) = install_account(ACCOUNT, ACCOUNT_COMMENT, &mut report)?;
    let (msys_account, msys_sealed) =
        install_account(MSYS_ACCOUNT, MSYS_ACCOUNT_COMMENT, &mut report)?;
    // 1b. The run pool (`offline::PoolAccount`): one account per concurrent confined run with the network allowed,
    // each started with its own normal token, so Windows TLS works in it. Not named by the filters below. Accounts
    // beyond a smaller `--pool` than before are removed.
    let wanted = args.pool.unwrap_or(offline::DEFAULT_POOL);
    let mut pool = Vec::new();
    for n in 1..=wanted {
        let name = format!("{}{n}", offline::POOL_PREFIX);
        let (sid, password) = install_account(&name, offline::POOL_COMMENT, &mut report)?;
        pool.push(offline::PoolAccount { account: name, sid, password });
    }
    for old in previous.iter().flat_map(|p| p.pool.iter()) {
        if !pool.iter().any(|p| p.account == old.account) {
            remove_account(&old.account)?;
            report.push(format!("removed {} (the pool is now {wanted})", old.account));
        }
    }

    // 2. Folders they may read (toolchains): the earlier ones kept.
    let profile = std::env::var("USERPROFILE").ok();
    let mut reads: Vec<PathBuf> = previous
        .as_ref()
        .filter(|p| p.sid == account && p.msys.sid == msys_account)
        .map(|p| p.reads.clone())
        .unwrap_or_default();
    if let Some((_, old)) = legacy.filter(|(sid, _)| *sid == account) {
        // The same care `--read` takes; a folder that is missing or too broad
        // stays in the record all the same, so `--remove` can still revoke the
        // offline account's grant on it.
        let resolve = |d: &Path| {
            std::fs::canonicalize(d)
                .ok()
                .map(|c| PathBuf::from(super::strip_verbatim(&c.to_string_lossy())))
                .filter(|c| c.is_dir())
        };
        let broad = |d: &Path| refuse_broad(&d.to_string_lossy(), profile.as_deref());
        for carried in offline::carry_over(&old, &resolve, &broad) {
            let dir = match carried {
                offline::Carried::Grant(dir) => {
                    match acl::grant_read(&dir, &msys_account) {
                        Ok(()) => report.push(format!(
                            "{MSYS_ACCOUNT} may read {} (carried over from the earlier setup)",
                            dir.display()
                        )),
                        Err(e) => report.push(format!(
                            "{MSYS_ACCOUNT} could not be given {}: {e}",
                            dir.display()
                        )),
                    }
                    dir
                }
                offline::Carried::KeepOnly(dir, why) => {
                    report.push(format!("{}: {why}", dir.display()));
                    dir
                }
            };
            if !reads.iter().any(|r| {
                super::path_key(&r.to_string_lossy()) == super::path_key(&dir.to_string_lossy())
            }) {
                reads.push(dir);
            }
        }
    }
    for dir in &args.reads {
        let dir = std::fs::canonicalize(dir)
            .map(|d| PathBuf::from(super::strip_verbatim(&d.to_string_lossy())))
            .map_err(|e| format!("--read {}: {e}", dir.display()))?;
        if !dir.is_dir() {
            return Err(format!("--read {}: not a folder", dir.display()));
        }
        refuse_broad(&dir.to_string_lossy(), profile.as_deref())
            .map_err(|e| format!("--read {e}"))?;
        let readers = [(ACCOUNT, account.as_str()), (MSYS_ACCOUNT, msys_account.as_str())]
            .into_iter()
            .chain(pool.iter().map(|p| (p.account.as_str(), p.sid.as_str())));
        for (name, sid) in readers {
            acl::grant_read(&dir, sid)?;
            report.push(format!("{name} may read {}", dir.display()));
        }
        if !reads.iter().any(|r| {
            super::path_key(&r.to_string_lossy()) == super::path_key(&dir.to_string_lossy())
        }) {
            reads.push(dir);
        }
    }

    // 3. The filters.
    let ports = args
        .proxy_ports
        .or(previous.as_ref().map(|p| p.proxy_ports))
        .unwrap_or(DEFAULT_PROXY_PORTS);
    install_filters(&[&account, &msys_account], ports)?;
    report.push(format!(
        "Windows Filtering Platform: {} filters block every connection {ACCOUNT} and \
         {MSYS_ACCOUNT} make or accept, except TCP to 127.0.0.1 ports {}-{} (the proxy)",
        FILTERS.len(),
        ports.0,
        ports.1
    ));

    // 3b. The places every user may write, closed to the run pool (its token has Authenticated Users off, but not
    // Users or Everyone). The old pool's entries are replaced, so a smaller pool leaves none behind.
    let closed = if pool.is_empty() {
        Vec::new()
    } else {
        let deny: Vec<String> = pool.iter().map(|p| p.sid.clone()).collect();
        let mut known = deny.clone();
        for old in previous.iter().flat_map(|p| p.pool.iter()) {
            if !known.contains(&old.sid) {
                known.push(old.sid.clone());
            }
        }
        let before = previous.as_ref().map(|p| p.closed.clone()).unwrap_or_default();
        close_shared_places(&deny, &known, &before, &mut report)?
    };

    // 4. The record, last: its presence says everything above is in place.
    let record = Record {
        account: ACCOUNT.to_string(),
        sid: account,
        owner,
        proxy_ports: ports,
        reads,
        password: sealed,
        msys: MsysAccount {
            account: MSYS_ACCOUNT.to_string(),
            sid: msys_account,
            password: msys_sealed,
        },
        pool,
        closed,
    };
    write_record(&record)?;
    report.push(format!(
        "record {} (DPAPI, readable by SYSTEM, Administrators and {} only)",
        record_path().display(),
        account_name(&record.owner)
    ));
    Ok(report)
}

/// Make the account `name` with a fresh random password nobody sees: in
/// `Users`, checked to log on, hidden from the sign-in screen. Its SID and
/// its password, DPAPI-protected for the record. What it did goes on `report`.
fn install_account(
    name: &str,
    comment: &str,
    report: &mut Vec<String>,
) -> Result<(String, Vec<u8>), String> {
    let mut random = random_bytes()?;
    let password = Secret::from_string(password_from(&random));
    zero(&mut random);
    let created = ensure_account(name, comment, &password)?;
    report.push(format!(
        "account {name}: {} (in Users, not Administrators; password random, not shown)",
        if created {
            "created"
        } else {
            "exists, password reset"
        }
    ));
    let sid = lookup_sid(&qualified(name))?;
    check_logon(name, &password)?;
    match hide_from_sign_in(name, true) {
        Ok(()) => report.push(format!("{name} hidden from the sign-in screen")),
        Err(e) => report.push(format!("{name} not hidden from the sign-in screen ({e})")),
    }
    let mut plain = password.utf8();
    let sealed = protect(&plain);
    zero(&mut plain);
    Ok((sid, sealed?))
}

/// A SID's `DOMAIN\name`, or the SID itself.
fn account_name(sid_text: &str) -> String {
    let Ok(s) = sid(sid_text) else {
        return sid_text.to_string();
    };
    let mut name = vec![0u16; 256];
    let mut name_len = name.len() as u32;
    let mut domain = vec![0u16; 256];
    let mut domain_len = domain.len() as u32;
    let mut use_: SID_NAME_USE = 0;
    // SAFETY: buffers with their sizes; `s` lives across the call.
    let ok = unsafe {
        LookupAccountSidW(
            std::ptr::null(),
            s.0,
            name.as_mut_ptr(),
            &mut name_len,
            domain.as_mut_ptr(),
            &mut domain_len,
            &mut use_,
        )
    };
    if ok == 0 {
        return sid_text.to_string();
    }
    format!(
        "{}\\{}",
        String::from_utf16_lossy(&domain[..domain_len as usize]),
        String::from_utf16_lossy(&name[..name_len as usize])
    )
}

/// Create the account `account`, or reset an existing one's password; `Users`
/// only. Whether it was created.
fn ensure_account(account: &str, comment: &str, password: &Secret) -> Result<bool, String> {
    let name = wide(account);
    let comment = wide(comment);
    let flags = UF_SCRIPT | UF_NORMAL_ACCOUNT | UF_DONT_EXPIRE_PASSWD | UF_PASSWD_CANT_CHANGE;
    let info = USER_INFO_1 {
        usri1_name: name.as_ptr().cast_mut(),
        usri1_password: password.as_ptr().cast_mut(),
        usri1_password_age: 0,
        usri1_priv: USER_PRIV_USER,
        usri1_home_dir: std::ptr::null_mut(),
        usri1_comment: comment.as_ptr().cast_mut(),
        usri1_flags: flags,
        usri1_script_path: std::ptr::null_mut(),
    };
    let mut parm = 0u32;
    // SAFETY: a USER_INFO_1 whose strings outlive the call (level 1).
    let status = unsafe {
        NetUserAdd(
            std::ptr::null(),
            1,
            std::ptr::from_ref(&info).cast(),
            &mut parm,
        )
    };
    let created = match status {
        0 => true,
        NERR_USER_EXISTS => {
            let pw = USER_INFO_1003 {
                usri1003_password: password.as_ptr().cast_mut(),
            };
            // SAFETY: as above, level 1003 (the password).
            let status = unsafe {
                NetUserSetInfo(
                    std::ptr::null(),
                    name.as_ptr(),
                    1003,
                    std::ptr::from_ref(&pw).cast(),
                    &mut parm,
                )
            };
            if status != 0 {
                return Err(format!(
                    "resetting {account}'s password failed with error {status}"
                ));
            }
            // Enabled again if someone disabled it, and the flags as made.
            let f = USER_INFO_1008 {
                usri1008_flags: flags,
            };
            // SAFETY: as above, level 1008 (the flags).
            let status = unsafe {
                NetUserSetInfo(
                    std::ptr::null(),
                    name.as_ptr(),
                    1008,
                    std::ptr::from_ref(&f).cast(),
                    &mut parm,
                )
            };
            if status != 0 {
                return Err(format!(
                    "setting {account}'s flags failed with error {status}"
                ));
            }
            false
        }
        e => {
            return Err(format!(
                "creating the account {account} failed with error {e} (parameter {parm})"
            ))
        }
    };
    // `Users` (needed to log on and to read the system folders), and never
    // `Administrators`, even if someone added it there.
    let member_sid = sid(&lookup_sid(&qualified(account))?)?;
    let member = LOCALGROUP_MEMBERS_INFO_0 {
        lgrmi0_sid: member_sid.0,
    };
    for (group, add) in [(USERS, true), (ADMINISTRATORS, false)] {
        let group_w = group_name(group)?;
        // SAFETY: one LOCALGROUP_MEMBERS_INFO_0 whose SID outlives the call.
        let status = unsafe {
            if add {
                NetLocalGroupAddMembers(
                    std::ptr::null(),
                    group_w.as_ptr(),
                    0,
                    std::ptr::from_ref(&member).cast(),
                    1,
                )
            } else {
                NetLocalGroupDelMembers(
                    std::ptr::null(),
                    group_w.as_ptr(),
                    0,
                    std::ptr::from_ref(&member).cast(),
                    1,
                )
            }
        };
        let fine = status == 0
            || (add && status == ERROR_MEMBER_IN_ALIAS)
            || (!add && status == ERROR_MEMBER_NOT_IN_ALIAS);
        if !fine {
            return Err(format!(
                "{} {account} {} {} failed with error {status}",
                if add { "adding" } else { "removing" },
                if add { "to" } else { "from" },
                String::from_utf16_lossy(&group_w[..group_w.len() - 1])
            ));
        }
    }
    Ok(created)
}

/// Log the account on once, as a run will: a policy that denies it local
/// logon would otherwise only show up at the first run.
fn check_logon(account: &str, password: &Secret) -> Result<(), String> {
    let mut token: HANDLE = std::ptr::null_mut();
    // SAFETY: NUL-terminated strings; the token, if any, is owned and closed.
    let ok = unsafe {
        LogonUserW(
            wide(account).as_ptr(),
            wide(".").as_ptr(),
            password.as_ptr(),
            LOGON32_LOGON_INTERACTIVE,
            LOGON32_PROVIDER_DEFAULT,
            &mut token,
        )
    };
    if ok == 0 {
        return Err(format!(
            "{account} cannot log on ({}); a group policy may deny it \"Allow log on locally\"",
            last_error("LogonUserW")
        ));
    }
    drop(OwnedHandle(token));
    Ok(())
}

/// Hide (or show again) the account `account` on the sign-in screen.
fn hide_from_sign_in(account: &str, hide: bool) -> Result<(), String> {
    let name = wide(account);
    // SAFETY: registry calls with NUL-terminated strings; the key is closed.
    unsafe {
        if !hide {
            let status = RegDeleteKeyValueW(
                HKEY_LOCAL_MACHINE,
                wide(USERLIST_KEY).as_ptr(),
                name.as_ptr(),
            );
            return match status {
                0 => Ok(()),
                e if e == ERROR_FILE_NOT_FOUND => Ok(()),
                e => Err(format!("registry error {e}")),
            };
        }
        let mut key: HKEY = std::ptr::null_mut();
        let status = RegCreateKeyExW(
            HKEY_LOCAL_MACHINE,
            wide(USERLIST_KEY).as_ptr(),
            0,
            std::ptr::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            std::ptr::null(),
            &mut key,
            std::ptr::null_mut(),
        );
        if status != 0 {
            return Err(format!("registry error {status}"));
        }
        let zero_dword = 0u32.to_ne_bytes();
        let status = RegSetValueExW(
            key,
            name.as_ptr(),
            0,
            REG_DWORD,
            zero_dword.as_ptr(),
            zero_dword.len() as u32,
        );
        RegCloseKey(key);
        if status != 0 {
            return Err(format!("registry error {status}"));
        }
    }
    Ok(())
}

/// `%ProgramData%\insbx` with the record's ACL, then the record in it,
/// replacing any old one.
fn write_record(record: &Record) -> Result<(), String> {
    let dir = state_dir();
    let sddl = offline::state_dir_sddl(&record.owner);
    let sd = security_descriptor(&sddl)?;
    let attrs = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: sd.0,
        bInheritHandle: 0,
    };
    let dir_w = wide(&dir);
    // SAFETY: a NUL-terminated path and attributes whose descriptor lives.
    if unsafe { CreateDirectoryW(dir_w.as_ptr(), &attrs) } == 0 {
        // SAFETY: reads the calling thread's error value.
        let err = unsafe { windows_sys::Win32::Foundation::GetLastError() };
        if err != ERROR_ALREADY_EXISTS {
            return Err(format!(
                "creating {} failed with error {err}",
                dir.display()
            ));
        }
        // It was there: `%ProgramData%` lets any user create a folder, so
        // trust it only if an administrator (or SYSTEM) owns it and it is a
        // real folder, then put the ACL back.
        let meta =
            std::fs::symlink_metadata(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        if !meta.is_dir() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(format!(
                "{} is not a plain folder (a link?); remove it and run setup again",
                dir.display()
            ));
        }
        let owner = acl::owner_of(&dir)?;
        if owner != ADMINISTRATORS && owner != SYSTEM {
            return Err(format!(
                "{} is owned by {}, not by Administrators; remove it and run setup again",
                dir.display(),
                account_name(&owner)
            ));
        }
        // SAFETY: the DACL lives inside `sd`, alive across the call.
        let err = unsafe {
            SetNamedSecurityInfoW(
                dir_w.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                dacl_of(&sd)?,
                std::ptr::null(),
            )
        };
        if err != 0 {
            return Err(format!(
                "setting the ACL of {} failed with error {err}",
                dir.display()
            ));
        }
    }
    let file = record_path();
    match std::fs::remove_file(&file) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("{}: {e}", file.display())),
    }
    // A new file (never written through whatever was there), which takes
    // the folder's ACL.
    use std::io::Write;
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&file)
        .and_then(|mut f| f.write_all(record.to_text().as_bytes()))
        .map_err(|e| format!("{}: {e}", file.display()))
}

/// The groups every account holds (beside `Authenticated Users`, which a pool command's token has switched off,
/// `super::token::plain`) that a folder may let write: `Users`, `Everyone`, `INTERACTIVE`.
const EVERY_USER: &[&str] = &["S-1-5-32-545", "S-1-1-0", "S-1-5-4"];

/// `DRIVE_FIXED`, spelled numerically.
const DRIVE_FIXED: u32 = 3;

/// The places every user may write, which the run pool must not (the owner, 2026-11-26: "close the gaps"), each with
/// whether its deny reaches everything beneath: `C:\Users\Public` (inherited: it is user data), each fixed drive's
/// root, `ProgramData` and `Windows\Temp` (the folder alone: no new file or folder in it, no walk through the system's
/// folders), and each folder directly in `ProgramData` whose ACL lets every user write (inherited: an app's shared
/// data).
fn shared_places() -> Vec<offline::ClosedPlace> {
    use offline::ClosedPlace;
    let env_dir = |name: &str, fallback: &str| {
        std::env::var_os(name).map_or_else(|| PathBuf::from(fallback), PathBuf::from)
    };
    let mut out = vec![ClosedPlace { path: env_dir("PUBLIC", r"C:\Users\Public"), inherited: true }];
    // SAFETY: no arguments; a bit mask of the drive letters.
    let drives = unsafe { GetLogicalDrives() };
    for n in 0..26u32 {
        if drives & (1 << n) == 0 {
            continue;
        }
        let root = format!("{}:\\", char::from(b'A' + n as u8));
        // SAFETY: a NUL-terminated root path.
        if unsafe { GetDriveTypeW(wide(&root).as_ptr()) } == DRIVE_FIXED {
            out.push(ClosedPlace { path: PathBuf::from(root), inherited: false });
        }
    }
    let program_data = env_dir("ProgramData", r"C:\ProgramData");
    out.push(ClosedPlace { path: program_data.clone(), inherited: false });
    out.push(ClosedPlace { path: env_dir("SystemRoot", r"C:\Windows").join("Temp"), inherited: false });
    let every_user: Vec<_> = EVERY_USER.iter().filter_map(|s| sid(s).ok()).collect();
    if let Ok(entries) = std::fs::read_dir(&program_data) {
        for entry in entries.flatten() {
            let path = entry.path();
            let plain_dir = std::fs::symlink_metadata(&path)
                .is_ok_and(|m| m.is_dir() && m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0);
            if plain_dir && every_user.iter().any(|who| acl::allows_more_than_read(&path, who)) {
                out.push(ClosedPlace { path, inherited: true });
            }
        }
    }
    out.retain(|p| p.path.is_dir());
    out
}

/// Close the places every user may write ([`shared_places`]) to the pool accounts `deny` (one deny entry each,
/// `super::deny`), taking off what an earlier setup wrote for any account of `known` (the old pool's too) on a place
/// it no longer closes. A drive root, `Public`, `ProgramData` or `Windows\Temp` that cannot be closed fails the setup;
/// an app folder that cannot is said and left out. Returns what is closed now, for the record. Called by [`install`].
fn close_shared_places(
    deny: &[String],
    known: &[String],
    previous: &[offline::ClosedPlace],
    report: &mut Vec<String>,
) -> Result<Vec<offline::ClosedPlace>, String> {
    let places = shared_places();
    for old in previous.iter().filter(|o| o.path.exists() && !places.iter().any(|p| p.path == o.path)) {
        if let Err(e) = super::deny::set_denies(&old.path, known, &[], old.inherited) {
            report.push(format!("{} could not be reopened as it was: {e}", old.path.display()));
        }
    }
    let program_data = std::env::var_os("ProgramData").map_or_else(|| PathBuf::from(r"C:\ProgramData"), PathBuf::from);
    let mut closed = Vec::new();
    for place in places {
        match super::deny::set_denies(&place.path, known, deny, place.inherited) {
            Ok(()) => {
                report.push(format!(
                    "the run pool may not write {}{}",
                    place.path.display(),
                    if place.inherited { " or anything in it" } else { " (no new file or folder in it)" }
                ));
                closed.push(place);
            }
            Err(e) if place.inherited && place.path.parent() == Some(program_data.as_path()) => {
                report.push(format!("{} could not be closed to the run pool, left as it is: {e}", place.path.display()));
            }
            Err(e) => return Err(format!("{} could not be closed to the run pool: {e}", place.path.display())),
        }
    }
    Ok(closed)
}

/// Take the run pool's deny entries off every place an earlier setup closed ([`close_shared_places`]), for `--remove`.
fn reopen_shared_places(record: &offline::Record, report: &mut Vec<String>, failed: &mut Vec<String>) {
    let known: Vec<String> = record.pool.iter().map(|p| p.sid.clone()).collect();
    for place in record.closed.iter().filter(|p| p.path.exists()) {
        match super::deny::set_denies(&place.path, &known, &[], place.inherited) {
            Ok(()) => report.push(format!("the run pool's deny on {} removed", place.path.display())),
            Err(e) => failed.push(format!("{}: {e}", place.path.display())),
        }
    }
}

/// Delete the local account `name` and its sign-in screen entry. Called by [`install`] for a pool account beyond a
/// smaller `--pool`, and by [`remove`] for every account.
fn remove_account(name: &str) -> Result<(), String> {
    // SAFETY: a NUL-terminated name.
    match unsafe { NetUserDel(std::ptr::null(), wide(name).as_ptr()) } {
        0 | NERR_USER_NOT_FOUND => {}
        e => return Err(format!("deleting {name} failed with error {e}")),
    }
    hide_from_sign_in(name, false).map_err(|e| format!("{name}'s sign-in screen entry: {e}"))
}

/// Every account insbx may have made: the offline and msys accounts, and each run-pool account that exists, whether or
/// not a record still names it (a pool account a lost record forgot is still removed).
fn insbx_accounts() -> Vec<String> {
    let mut names = vec![ACCOUNT.to_string(), MSYS_ACCOUNT.to_string()];
    for n in 1..=offline::MAX_POOL {
        let name = format!("{}{n}", offline::POOL_PREFIX);
        if account_sid(&name).is_some() {
            names.push(name);
        }
    }
    names
}

fn remove() -> Result<Vec<String>, String> {
    let mut report = Vec::new();
    let mut failed = Vec::new();
    let text = std::fs::read_to_string(record_path()).ok();
    let record = text.as_deref().and_then(|t| Record::parse(t).ok());
    // The read folders of a version-1 record (the offline account's alone).
    let legacy = text.as_deref().and_then(Record::legacy_reads);
    // The shared places first, while the pool accounts (and so their SIDs) still exist.
    if let Some(record) = &record {
        reopen_shared_places(record, &mut report, &mut failed);
    }
    let accounts = insbx_accounts();
    for name in accounts.iter().map(String::as_str) {
        let Some(account) = account_sid(name) else {
            continue;
        };
        let reads: Vec<PathBuf> = match (&record, &legacy) {
            (Some(record), _) => record.reads.clone(),
            (None, Some((_, old))) if name == ACCOUNT => old.clone(),
            _ => Vec::new(),
        };
        for dir in reads.iter().filter(|d| d.exists()) {
            match acl::revoke(dir, &account) {
                Ok(()) => report.push(format!("{name} may no longer read {}", dir.display())),
                Err(e) => failed.push(format!("{}: {e}", dir.display())),
            }
        }
    }
    match remove_filters() {
        Ok(()) => report.push("Windows Filtering Platform filters removed".to_string()),
        Err(e) => failed.push(format!("filters: {e}")),
    }
    for name in &accounts {
        match remove_account(name) {
            Ok(()) => report.push(format!("account {name} deleted (or not there)")),
            Err(e) => failed.push(e),
        }
    }
    let dir = state_dir();
    let plain_dir = std::fs::symlink_metadata(&dir)
        .is_ok_and(|m| m.is_dir() && m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0);
    if plain_dir {
        match std::fs::remove_dir_all(&dir) {
            Ok(()) => report.push(format!("{} removed", dir.display())),
            Err(e) => failed.push(format!("{}: {e}", dir.display())),
        }
    }
    if failed.is_empty() {
        Ok(report)
    } else {
        Err(format!(
            "{}\nsome of it could not be undone:\n  {}",
            report.join("\n"),
            failed.join("\n  ")
        ))
    }
}

// ---- WFP. ----

/// An open WFP engine, closed on drop.
struct Engine(HANDLE);

impl Engine {
    fn open(wait_ms: u32) -> Result<Self, String> {
        // SAFETY: a zeroed session is the documented default; a
        // NUL-terminated name that lives across the call.
        unsafe {
            let name = wide("insbx setup-windows");
            let mut session: FWPM_SESSION0 = std::mem::zeroed();
            session.displayData.name = name.as_ptr().cast_mut();
            session.txnWaitTimeoutInMSec = wait_ms;
            let mut handle: HANDLE = std::ptr::null_mut();
            let err = FwpmEngineOpen0(
                std::ptr::null(),
                RPC_C_AUTHN_DEFAULT,
                std::ptr::null(),
                &session,
                &mut handle,
            );
            if err != 0 {
                return Err(format!("FwpmEngineOpen0 failed with error {err:#x}"));
            }
            Ok(Self(handle))
        }
    }

    /// Run `body` in one transaction: all of it, or (on error) none.
    fn transaction(&self, body: impl FnOnce() -> Result<(), String>) -> Result<(), String> {
        // SAFETY: an open engine; the transaction is committed or aborted.
        unsafe {
            let err = FwpmTransactionBegin0(self.0, 0);
            if err != 0 {
                return Err(format!("FwpmTransactionBegin0 failed with error {err:#x}"));
            }
            if let Err(e) = body() {
                FwpmTransactionAbort0(self.0);
                return Err(e);
            }
            let err = FwpmTransactionCommit0(self.0);
            if err != 0 {
                FwpmTransactionAbort0(self.0);
                return Err(format!("FwpmTransactionCommit0 failed with error {err:#x}"));
            }
        }
        Ok(())
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        // SAFETY: owned, closed once.
        unsafe { FwpmEngineClose0(self.0) };
    }
}

fn guid(value: u128) -> Guid {
    Guid::from_u128(value)
}

fn fwp_ok(err: u32, call: &str, tolerated: &[i32]) -> Result<(), String> {
    if err == 0 || tolerated.iter().any(|t| *t as u32 == err) {
        Ok(())
    } else {
        Err(format!("{call} failed with error {err:#x}"))
    }
}

fn layer_key(layer: Layer) -> Guid {
    match layer {
        Layer::ConnectV4 => FWPM_LAYER_ALE_AUTH_CONNECT_V4,
        Layer::ConnectV6 => FWPM_LAYER_ALE_AUTH_CONNECT_V6,
        Layer::AcceptV4 => FWPM_LAYER_ALE_AUTH_RECV_ACCEPT_V4,
        Layer::AcceptV6 => FWPM_LAYER_ALE_AUTH_RECV_ACCEPT_V6,
        Layer::AssignV4 => FWPM_LAYER_ALE_RESOURCE_ASSIGNMENT_V4,
        Layer::AssignV6 => FWPM_LAYER_ALE_RESOURCE_ASSIGNMENT_V6,
    }
}

/// Add every filter, each matching the sockets of any of `account_sids` (the
/// offline account and the msys account).
fn install_filters(account_sids: &[&str], ports: (u16, u16)) -> Result<(), String> {
    let engine = Engine::open(30_000)?;
    let user_sd = security_descriptor(&offline::user_condition_sddl(account_sids))?;
    // SAFETY: a valid self-relative descriptor.
    let user_sd_len = unsafe { GetSecurityDescriptorLength(user_sd.0) };
    let provider_key = guid(PROVIDER_KEY);
    let sublayer_key = guid(SUBLAYER_KEY);
    let name = wide("insbx offline and msys accounts");
    let description =
        wide("insbx setup-windows: the insbx-offline and insbx-msys accounts have no network");
    engine.transaction(|| {
        // SAFETY: every structure passed points at locals that outlive the
        // calls (names, keys, the descriptor blob, the range); WFP copies
        // what it keeps.
        unsafe {
            let mut provider: FWPM_PROVIDER0 = std::mem::zeroed();
            provider.providerKey = provider_key;
            provider.displayData = FWPM_DISPLAY_DATA0 {
                name: name.as_ptr().cast_mut(),
                description: description.as_ptr().cast_mut(),
            };
            provider.flags = FWPM_PROVIDER_FLAG_PERSISTENT;
            fwp_ok(
                FwpmProviderAdd0(engine.0, &provider, std::ptr::null_mut()),
                "FwpmProviderAdd0",
                &[FWP_E_ALREADY_EXISTS],
            )?;
            let mut sublayer: FWPM_SUBLAYER0 = std::mem::zeroed();
            sublayer.subLayerKey = sublayer_key;
            sublayer.displayData = provider.displayData;
            sublayer.flags = FWPM_SUBLAYER_FLAG_PERSISTENT;
            sublayer.providerKey = std::ptr::from_ref(&provider_key).cast_mut();
            sublayer.weight = SUBLAYER_WEIGHT;
            fwp_ok(
                FwpmSubLayerAdd0(engine.0, &sublayer, std::ptr::null_mut()),
                "FwpmSubLayerAdd0",
                &[FWP_E_ALREADY_EXISTS],
            )?;
            let mut user_blob = FWP_BYTE_BLOB {
                size: user_sd_len,
                data: user_sd.0.cast(),
            };
            let mut range = FWP_RANGE0 {
                valueLow: FWP_VALUE0 {
                    r#type: FWP_UINT16,
                    Anonymous: FWP_VALUE0_0 { uint16: ports.0 },
                },
                valueHigh: FWP_VALUE0 {
                    r#type: FWP_UINT16,
                    Anonymous: FWP_VALUE0_0 { uint16: ports.1 },
                },
            };
            for spec in FILTERS {
                let key = guid(spec.key);
                fwp_ok(
                    FwpmFilterDeleteByKey0(engine.0, &key),
                    "FwpmFilterDeleteByKey0",
                    &[FWP_E_FILTER_NOT_FOUND, FWP_E_NOT_FOUND],
                )?;
                let mut conditions: Vec<FWPM_FILTER_CONDITION0> = spec
                    .conditions
                    .iter()
                    .map(|c| condition(*c, &mut user_blob, &mut range))
                    .collect();
                let filter_name = wide(spec.name);
                let mut filter: FWPM_FILTER0 = std::mem::zeroed();
                filter.filterKey = key;
                filter.displayData = FWPM_DISPLAY_DATA0 {
                    name: filter_name.as_ptr().cast_mut(),
                    description: description.as_ptr().cast_mut(),
                };
                filter.flags = FWPM_FILTER_FLAG_PERSISTENT;
                filter.providerKey = std::ptr::from_ref(&provider_key).cast_mut();
                filter.layerKey = layer_key(spec.layer);
                filter.subLayerKey = sublayer_key;
                filter.weight = FWP_VALUE0 {
                    r#type: FWP_UINT8,
                    Anonymous: FWP_VALUE0_0 { uint8: spec.weight },
                };
                filter.numFilterConditions = conditions.len() as u32;
                filter.filterCondition = conditions.as_mut_ptr();
                filter.action = FWPM_ACTION0 {
                    r#type: if spec.permit {
                        FWP_ACTION_PERMIT
                    } else {
                        FWP_ACTION_BLOCK
                    },
                    Anonymous: FWPM_ACTION0_0 {
                        filterType: guid(0),
                    },
                };
                filter.Anonymous = FWPM_FILTER0_0 { rawContext: 0 };
                let mut id = 0u64;
                fwp_ok(
                    FwpmFilterAdd0(engine.0, &filter, std::ptr::null_mut(), &mut id),
                    &format!("FwpmFilterAdd0({})", spec.name),
                    &[],
                )?;
            }
        }
        Ok(())
    })
}

/// One filter condition. `user` and `range` must outlive the filter's add.
fn condition(c: Cond, user: &mut FWP_BYTE_BLOB, range: &mut FWP_RANGE0) -> FWPM_FILTER_CONDITION0 {
    let (field, match_type, value) = match c {
        Cond::User => (
            FWPM_CONDITION_ALE_USER_ID,
            FWP_MATCH_EQUAL,
            FWP_CONDITION_VALUE0 {
                r#type: FWP_SECURITY_DESCRIPTOR_TYPE,
                Anonymous: FWP_CONDITION_VALUE0_0 {
                    sd: std::ptr::from_mut(user),
                },
            },
        ),
        Cond::Protocol(p) => (
            FWPM_CONDITION_IP_PROTOCOL,
            FWP_MATCH_EQUAL,
            FWP_CONDITION_VALUE0 {
                r#type: FWP_UINT8,
                Anonymous: FWP_CONDITION_VALUE0_0 { uint8: p },
            },
        ),
        // WFP compares IPv4 addresses in host byte order.
        Cond::RemoteLoopbackV4 => (
            FWPM_CONDITION_IP_REMOTE_ADDRESS,
            FWP_MATCH_EQUAL,
            FWP_CONDITION_VALUE0 {
                r#type: FWP_UINT32,
                Anonymous: FWP_CONDITION_VALUE0_0 {
                    uint32: u32::from(std::net::Ipv4Addr::LOCALHOST),
                },
            },
        ),
        Cond::ProxyPorts => (
            FWPM_CONDITION_IP_REMOTE_PORT,
            FWP_MATCH_RANGE,
            FWP_CONDITION_VALUE0 {
                r#type: FWP_RANGE_TYPE,
                Anonymous: FWP_CONDITION_VALUE0_0 {
                    rangeValue: std::ptr::from_mut(range),
                },
            },
        ),
    };
    FWPM_FILTER_CONDITION0 {
        fieldKey: field,
        matchType: match_type,
        conditionValue: value,
    }
}

fn remove_filters() -> Result<(), String> {
    let engine = Engine::open(30_000)?;
    engine.transaction(|| {
        // SAFETY: an open engine; keys that live across each call.
        unsafe {
            for spec in FILTERS {
                fwp_ok(
                    FwpmFilterDeleteByKey0(engine.0, &guid(spec.key)),
                    "FwpmFilterDeleteByKey0",
                    &[FWP_E_FILTER_NOT_FOUND, FWP_E_NOT_FOUND],
                )?;
            }
            fwp_ok(
                FwpmSubLayerDeleteByKey0(engine.0, &guid(SUBLAYER_KEY)),
                "FwpmSubLayerDeleteByKey0",
                &[FWP_E_SUBLAYER_NOT_FOUND, FWP_E_NOT_FOUND],
            )?;
            fwp_ok(
                FwpmProviderDeleteByKey0(engine.0, &guid(PROVIDER_KEY)),
                "FwpmProviderDeleteByKey0",
                &[FWP_E_PROVIDER_NOT_FOUND, FWP_E_NOT_FOUND],
            )?;
        }
        Ok(())
    })
}
