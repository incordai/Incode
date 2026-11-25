//! A run-pool run's standard handles, when they are Git Bash's (the owner, 2026-11-25). Git Bash and every msys or
//! Cygwin program make their pipes as NAMED pipes (`\msys-<key>-…`, `\cygwin-<key>-…`) whose DACL is their user's
//! alone, and an msys program that inherits one recognises it by its name and opens it by name. As a pool account
//! (another user) that open is refused, and the program dies at start: "open_setup failed, Win32 error 5" (measured:
//! `insbx run … bash -c …` piped through Git Bash failed, the same run writing to a file or started from PowerShell
//! worked). So the first helper, still the user, gives the command plain anonymous pipes in place of each such handle
//! ([`interpose`]) and copies the bytes across on a thread per handle; any other handle (a file, a console, a non-msys
//! pipe such as Watchman's) is passed on as it is. The output threads are joined after the command's job has ended
//! ([`Relay::finish`]), so nothing it wrote is lost. Called by `helper.rs` `launch_offline` and `enter`.

use std::thread::JoinHandle;

use windows_sys::Win32::Foundation::{CloseHandle, SetHandleInformation, HANDLE, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::{
    FileNameInfo, GetFileInformationByHandleEx, GetFileType, ReadFile, WriteFile, FILE_TYPE_PIPE,
};
use windows_sys::Win32::System::Pipes::CreatePipe;

use super::token::last_error;

/// A handle moved to a relay thread (a raw handle is not `Send`; each is used by one thread only).
struct Sent(usize);

/// The threads copying a pool run's standard handles, and the command's ends of their pipes until it has started.
pub(crate) struct Relay {
    outputs: Vec<JoinHandle<()>>,
    child_ends: Vec<HANDLE>,
}

impl Relay {
    /// Close this process's copies of the command's pipe ends, once the command (the second helper) has started with
    /// its own: otherwise an output pipe would never reach its end.
    pub(crate) fn started(&mut self) {
        for h in self.child_ends.drain(..) {
            // SAFETY: each was made by `interpose` and is closed once.
            unsafe { CloseHandle(h) };
        }
    }

    /// Wait for every output copy to end, after the command's job has ended (its pipes then all close).
    pub(crate) fn finish(mut self) {
        self.started();
        for t in self.outputs.drain(..) {
            let _ = t.join();
        }
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        self.started();
    }
}

/// Whether `h` is a named pipe made by msys or Cygwin (Git Bash), by its name.
pub(crate) fn is_msys_pipe(h: HANDLE) -> bool {
    if h.is_null() || h == INVALID_HANDLE_VALUE {
        return false;
    }
    // SAFETY: a handle this process holds; the buffer is large enough for FILE_NAME_INFO and a pipe name.
    unsafe {
        if GetFileType(h) != FILE_TYPE_PIPE {
            return false;
        }
        let mut buf = [0u8; 1024];
        if GetFileInformationByHandleEx(h, FileNameInfo, buf.as_mut_ptr().cast(), buf.len() as u32) == 0 {
            return false;
        }
        let len = u32::from_ne_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize / 2;
        let name: Vec<u16> = buf[4..]
            .as_chunks::<2>()
            .0
            .iter()
            .take(len)
            .map(|c| u16::from_ne_bytes(*c))
            .collect();
        looks_like_msys_pipe(&String::from_utf16_lossy(&name))
    }
}

/// Whether a pipe's name (as Windows gives it) is one msys or Cygwin made: `<16 hex digits of the installation
/// key>-<pid>-pipe-…`, measured from Git for Windows as `\1888ae32e00d56aa-23640-pipe-nt-0x3`, with or without an
/// `msys-` or `cygwin-` prefix (MSYS2 and Cygwin builds).
pub(crate) fn looks_like_msys_pipe(name: &str) -> bool {
    let name = name.trim_start_matches('\\').to_ascii_lowercase();
    let rest = name.strip_prefix("msys-").or_else(|| name.strip_prefix("cygwin-")).unwrap_or(&name);
    let Some((key, tail)) = rest.split_once('-') else {
        return false;
    };
    let Some((pid, kind)) = tail.split_once('-') else {
        return false;
    };
    key.len() == 16
        && key.bytes().all(|b| b.is_ascii_hexdigit())
        && !pid.is_empty()
        && pid.bytes().all(|b| b.is_ascii_digit())
        && (kind.starts_with("pipe-") || kind.starts_with("pty"))
}

/// The standard handles to give the command: each of `std` (input, output, error) that is an msys pipe replaced by
/// an anonymous pipe end (inheritable), with a thread copying across, and the others as they are.
pub(crate) fn interpose(std: [HANDLE; 3]) -> Result<([HANDLE; 3], Option<Relay>), String> {
    if !std.iter().any(|h| is_msys_pipe(*h)) {
        return Ok((std, None));
    }
    let mut relay = Relay { outputs: Vec::new(), child_ends: Vec::new() };
    let mut out = std;
    for (i, &orig) in std.iter().enumerate() {
        if !is_msys_pipe(orig) {
            continue;
        }
        let (mut read, mut write): (HANDLE, HANDLE) = (std::ptr::null_mut(), std::ptr::null_mut());
        // SAFETY: two out-pointers; no security attributes, so neither end is inheritable until marked below.
        if unsafe { CreatePipe(&mut read, &mut write, std::ptr::null(), 0) } == 0 {
            return Err(last_error("CreatePipe"));
        }
        // Input: the command reads `read`, the thread feeds `write` from the original. Output: the command writes
        // `write`, the thread copies `read` to the original.
        let (child, ours) = if i == 0 { (read, write) } else { (write, read) };
        // SAFETY: a handle made above.
        unsafe { SetHandleInformation(child, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) };
        relay.child_ends.push(child);
        out[i] = child;
        let (from, to) = if i == 0 { (Sent(orig as usize), Sent(ours as usize)) } else { (Sent(ours as usize), Sent(orig as usize)) };
        let thread = std::thread::spawn(move || copy(from, to, i == 0));
        if i != 0 {
            relay.outputs.push(thread);
        }
    }
    Ok((out, Some(relay)))
}

/// Copy `from` to `to` until `from` ends; `close_to`: close `to` then (the command's input pipe, so it sees the end).
fn copy(from: Sent, to: Sent, close_to: bool) {
    let (from, to) = (from.0 as HANDLE, to.0 as HANDLE);
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let mut n = 0u32;
        // SAFETY: handles held for this thread's life; the buffer outlives each call.
        let ok = unsafe { ReadFile(from, buf.as_mut_ptr(), buf.len() as u32, &mut n, std::ptr::null_mut()) };
        if ok == 0 || n == 0 {
            break;
        }
        let mut done = 0usize;
        while done < n as usize {
            let mut w = 0u32;
            // SAFETY: as above.
            let ok = unsafe { WriteFile(to, buf[done..].as_ptr(), (n as usize - done) as u32, &mut w, std::ptr::null_mut()) };
            if ok == 0 || w == 0 {
                return;
            }
            done += w as usize;
        }
    }
    // SAFETY: this thread's own pipe end, closed once; the original handle is the process's and stays open.
    unsafe {
        if close_to {
            CloseHandle(to);
        } else {
            CloseHandle(from);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Git Bash's and Cygwin's pipe names are recognised, anything else is passed on untouched.
    #[test]
    fn msys_pipes_are_told_apart_by_name() {
        // As Git for Windows names them (measured from its bash, 2026-11-25), and with the MSYS2 / Cygwin prefixes.
        assert!(looks_like_msys_pipe(r"\1888ae32e00d56aa-23640-pipe-nt-0x3"));
        assert!(looks_like_msys_pipe(r"\msys-1888ae32e00d56aa-15612-pipe-0x2"));
        assert!(looks_like_msys_pipe(r"\cygwin-c5e39b7a9d22bafb-4410-pipe-nt-0x1"));
        // Anything else is passed on untouched: Rust's, Win32's, the uv one Git Bash's own stdin came from.
        assert!(!looks_like_msys_pipe(r"\__rust_anonymous_pipe1__.1234.5678"));
        assert!(!looks_like_msys_pipe(r"\Win32Pipes.00001234.00000002"));
        assert!(!looks_like_msys_pipe(r"\uv\18446744073709551615-20508"));
        assert!(!looks_like_msys_pipe(r"\1888ae32e00d56aa-pipe-nt-0x3"));
        assert!(!looks_like_msys_pipe(""));
    }
}
