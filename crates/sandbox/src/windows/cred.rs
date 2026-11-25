//! A run-pool run's copies of the user's own generic credentials (policy `env.pass_credentials`; the owner,
//! 2026-11-25). A tool that keeps its sign-in in Credential Manager (agy keeps it under `gemini:antigravity`) cannot
//! see it as another account: Credential Manager is per user. So the first helper, still the user, reads each named
//! entry ([`read`], in `helper.rs` `launch_offline`), hands it to the second helper in the [`crate::InnerLaunch`]
//! (an environment variable of that process alone, removed before the command starts), and the second helper, the
//! pool account, writes it into its own logon session ([`write_for_session`], in `helper.rs` `inner`) before the
//! command starts. The pool account's logon has no profile, so an entry it writes is kept for that logon only
//! (measured: `cmdkey` as `insbx-run-1` says "Saved for this logon only"): it ends with the run, and nothing is left
//! in the account. A value is never printed, logged or put on a command line.

use serde::{Deserialize, Serialize};
use windows_sys::Win32::Security::Credentials::{
    CredFree, CredReadW, CredWriteW, CREDENTIALW, CRED_PERSIST_SESSION, CRED_TYPE_GENERIC,
};

use super::token::{last_error, wide};

/// One generic credential, as the first helper read it: its target, user name and secret (the blob, in base64 so it
/// travels in JSON). Debug never shows the secret.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct Copied {
    pub target: String,
    pub user: String,
    pub blob_b64: String,
}

impl std::fmt::Debug for Copied {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Copied").field("target", &self.target).field("user", &self.user).finish_non_exhaustive()
    }
}

/// The user's generic credential `target`, or why it cannot be read (none by that name is an error: the run asked
/// for it, and without it the tool would ask to sign in).
pub(crate) fn read(target: &str) -> Result<Copied, String> {
    let mut found: *mut CREDENTIALW = std::ptr::null_mut();
    // SAFETY: a NUL-terminated target; on success `found` is an owned buffer freed with CredFree below.
    unsafe {
        if CredReadW(wide(target).as_ptr(), CRED_TYPE_GENERIC, 0, &mut found) == 0 {
            return Err(format!("your credential {target} could not be read: {}", last_error("CredReadW")));
        }
        let c = &*found;
        let blob = std::slice::from_raw_parts(c.CredentialBlob, c.CredentialBlobSize as usize).to_vec();
        let user = if c.UserName.is_null() { String::new() } else { from_wide(c.UserName) };
        CredFree(found.cast());
        Ok(Copied { target: target.to_string(), user, blob_b64: b64_encode(&blob) })
    }
}

/// Write `copied` into this process's logon session (session persistence): the second helper, as the pool account,
/// for the command it is about to start.
pub(crate) fn write_for_session(copied: &Copied) -> Result<(), String> {
    let mut blob = b64_decode(&copied.blob_b64).ok_or_else(|| format!("the credential {} arrived damaged", copied.target))?;
    let mut target = wide(&copied.target);
    let mut user = wide(&copied.user);
    // SAFETY: every pointer outlives the call; the structure is otherwise zeroed, as the API allows.
    let ok = unsafe {
        let mut c: CREDENTIALW = std::mem::zeroed();
        c.Type = CRED_TYPE_GENERIC;
        c.TargetName = target.as_mut_ptr();
        c.UserName = if copied.user.is_empty() { std::ptr::null_mut() } else { user.as_mut_ptr() };
        c.CredentialBlobSize = blob.len() as u32;
        c.CredentialBlob = blob.as_mut_ptr();
        c.Persist = CRED_PERSIST_SESSION;
        CredWriteW(&c, 0)
    };
    blob.iter_mut().for_each(|b| *b = 0);
    if ok == 0 {
        return Err(format!("the credential {} could not be written for the run: {}", copied.target, last_error("CredWriteW")));
    }
    Ok(())
}

/// A NUL-terminated UTF-16 string, read up to its NUL.
unsafe fn from_wide(p: *const u16) -> String {
    let mut len = 0;
    while *p.add(len) != 0 {
        len += 1;
    }
    String::from_utf16_lossy(std::slice::from_raw_parts(p, len))
}

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn b64_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = (u32::from(chunk[0]) << 16) | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8) | u32::from(*chunk.get(2).unwrap_or(&0));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(B64[((n >> (18 - 6 * i)) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

fn b64_decode(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(text.len() / 4 * 3);
    let digits: Vec<u8> = text.bytes().filter(|b| *b != b'=').collect();
    for chunk in digits.chunks(4) {
        let mut n = 0u32;
        for (i, b) in chunk.iter().enumerate() {
            let v = B64.iter().position(|c| c == b)? as u32;
            n |= v << (18 - 6 * i);
        }
        out.push((n >> 16) as u8);
        if chunk.len() > 2 {
            out.push((n >> 8) as u8);
        }
        if chunk.len() > 3 {
            out.push(n as u8);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The blob survives the trip through JSON byte for byte, at every length; Debug never shows it.
    #[test]
    fn a_secret_round_trips_and_is_never_shown() {
        for len in 0..40usize {
            let bytes: Vec<u8> = (0..len).map(|i| (i * 37 + 11) as u8).collect();
            assert_eq!(b64_decode(&b64_encode(&bytes)), Some(bytes), "length {len}");
        }
        let c = Copied { target: "t".into(), user: "u".into(), blob_b64: b64_encode(b"very-secret") };
        assert!(!format!("{c:?}").contains(&c.blob_b64));
        assert_eq!(b64_decode("@@@@"), None, "a damaged value is refused");
    }

    /// Written for the session and read back by this same process's user, then removed: the real Credential Manager,
    /// under a target no one else uses.
    #[test]
    fn a_copy_written_for_the_session_reads_back() {
        let target = format!("insbx-cred-test-{}", std::process::id());
        let c = Copied { target: target.clone(), user: "probe".into(), blob_b64: b64_encode(b"probe-value") };
        write_for_session(&c).expect("written");
        let back = read(&target).expect("read back");
        assert_eq!(back, c);
        // SAFETY: a NUL-terminated target.
        unsafe { windows_sys::Win32::Security::Credentials::CredDeleteW(wide(&target).as_ptr(), CRED_TYPE_GENERIC, 0) };
        assert!(read(&target).is_err(), "gone");
    }
}
