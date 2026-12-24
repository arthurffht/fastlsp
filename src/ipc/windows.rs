use std::ffi::c_void;
use std::io;
use std::mem::{size_of, zeroed};
use std::ptr;
use std::time::Duration;

use tokio::net::windows::named_pipe::{
    ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions,
};
use tokio::time::sleep;
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, LocalFree, ERROR_PIPE_BUSY, FALSE, HANDLE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows_sys::Win32::Security::{
    GetTokenInformation, TokenUser, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_QUERY,
    TOKEN_USER,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
    SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};
use windows_sys::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
use windows_sys::Win32::System::Threading::{
    CreateMutexW, CreateProcessW, GetCurrentProcess, OpenProcess, OpenProcessToken, ReleaseMutex,
    TerminateProcess, WaitForSingleObject, CREATE_NO_WINDOW, DETACHED_PROCESS, INFINITE,
    PROCESS_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SET_QUOTA, PROCESS_TERMINATE,
    STARTUPINFOW,
};

use crate::error::{FastLspError, Result};
use crate::ipc::{is_sandbox_permission_error, user_scope_hash};

/// Returns the user-scoped Windows Named Pipe path: `\\.\pipe\fastlsp-<user-hash>`.
pub fn pipe_name() -> String {
    format!(r"\\.\pipe\fastlsp-{}", user_scope_hash())
}

/// RAII wrapper holding a Windows `SECURITY_DESCRIPTOR` allocated by `ConvertStringSecurityDescriptorToSecurityDescriptorW`.
struct UserOnlySecurityDescriptor {
    sd: PSECURITY_DESCRIPTOR,
}

impl UserOnlySecurityDescriptor {
    /// Builds a DACL granting full access (`GA`) exclusively to the current user's SID:
    /// `D:P(A;;GA;;;<USER_SID>)`.
    fn current_user_only() -> Result<Self> {
        let sid_str = current_user_sid_string()?;
        let sddl = format!("D:P(A;;GA;;;{sid_str})");
        let wide: Vec<u16> = sddl.encode_utf16().chain(std::iter::once(0)).collect();

        let mut sd: PSECURITY_DESCRIPTOR = ptr::null_mut();
        // SAFETY: `wide` is a valid NUL-terminated UTF-16 string and `sd` is a valid out pointer.
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                wide.as_ptr(),
                SDDL_REVISION_1,
                &mut sd,
                ptr::null_mut(),
            )
        };
        if ok == 0 || sd.is_null() {
            return Err(FastLspError::Io(io::Error::last_os_error()));
        }

        Ok(Self { sd })
    }

    fn security_attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.sd,
            bInheritHandle: FALSE,
        }
    }
}

impl Drop for UserOnlySecurityDescriptor {
    fn drop(&mut self) {
        if !self.sd.is_null() {
            // SAFETY: `self.sd` was allocated by `ConvertStringSecurityDescriptorToSecurityDescriptorW`.
            unsafe {
                LocalFree(self.sd);
            }
            self.sd = ptr::null_mut();
        }
    }
}

fn current_user_sid_string() -> Result<String> {
    let mut token: HANDLE = ptr::null_mut();
    // SAFETY: Queries the current process access token with `TOKEN_QUERY`.
    let opened = unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) };
    if opened == 0 || token.is_null() {
        return Err(FastLspError::Io(io::Error::last_os_error()));
    }

    let result = read_token_user_sid(token);
    // SAFETY: `token` is a valid handle returned by `OpenProcessToken`.
    unsafe {
        CloseHandle(token);
    }
    result
}

fn read_token_user_sid(token: HANDLE) -> Result<String> {
    let mut needed: u32 = 0;
    // SAFETY: First call queries required buffer size.
    unsafe {
        GetTokenInformation(token, TokenUser, ptr::null_mut(), 0, &mut needed);
    }
    if needed == 0 {
        return Err(FastLspError::Io(io::Error::last_os_error()));
    }

    let mut buffer = vec![0u8; needed as usize];
    // SAFETY: `buffer` has size `needed` bytes as requested by Windows.
    let ok = unsafe {
        GetTokenInformation(
            token,
            TokenUser,
            buffer.as_mut_ptr().cast::<c_void>(),
            needed,
            &mut needed,
        )
    };
    if ok == 0 {
        return Err(FastLspError::Io(io::Error::last_os_error()));
    }

    // SAFETY: `buffer` contains a valid `TOKEN_USER` structure populated by `GetTokenInformation`.
    let token_user = unsafe { &*(buffer.as_ptr().cast::<TOKEN_USER>()) };
    let mut sid_wide: *mut u16 = ptr::null_mut();
    // SAFETY: `token_user.User.Sid` is valid while `buffer` is alive.
    let converted = unsafe { ConvertSidToStringSidW(token_user.User.Sid, &mut sid_wide) };
    if converted == 0 || sid_wide.is_null() {
        return Err(FastLspError::Io(io::Error::last_os_error()));
    }

    // SAFETY: `sid_wide` is a NUL-terminated UTF-16 string allocated by Windows.
    let sid_string = unsafe {
        let mut len = 0usize;
        while *sid_wide.add(len) != 0 {
            len += 1;
        }
        let slice = std::slice::from_raw_parts(sid_wide, len);
        let s = String::from_utf16_lossy(slice);
        LocalFree(sid_wide.cast::<c_void>());
        s
    };

    Ok(sid_string)
}

/// Creates a Named Pipe server instance secured by a user-only DACL.
pub fn create_pipe_server(first_instance: bool) -> Result<NamedPipeServer> {
    let sd = UserOnlySecurityDescriptor::current_user_only()?;
    let mut sa = sd.security_attributes();
    let name = pipe_name();

    let mut opts = ServerOptions::new();
    opts.first_pipe_instance(first_instance)
        .reject_remote_clients(true);

    // SAFETY: `sa` points to a valid `SECURITY_ATTRIBUTES` with a live `SECURITY_DESCRIPTOR`
    // for the duration of the synchronous `CreateNamedPipeW` call.
    let server = unsafe {
        opts.create_with_security_attributes_raw(
            &name,
            (&mut sa as *mut SECURITY_ATTRIBUTES).cast(),
        )
    };

    match server {
        Ok(pipe) => Ok(pipe),
        Err(err) if is_sandbox_permission_error(&err) => {
            Err(FastLspError::SandboxFallback(err.to_string()))
        }
        Err(err) => Err(FastLspError::Io(err)),
    }
}

/// Connects a CLI shim client to the user-scoped Named Pipe, retrying briefly on `ERROR_PIPE_BUSY`.
pub async fn connect_pipe_client() -> Result<NamedPipeClient> {
    let name = pipe_name();
    for _ in 0..20 {
        match ClientOptions::new().open(&name) {
            Ok(client) => return Ok(client),
            Err(err) if err.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) => {
                sleep(Duration::from_millis(25)).await;
            }
            Err(err) if is_sandbox_permission_error(&err) => {
                return Err(FastLspError::SandboxFallback(err.to_string()));
            }
            Err(err) => return Err(FastLspError::Io(err)),
        }
    }

    Err(FastLspError::DaemonUnavailable(format!(
        "named pipe '{name}' remained busy"
    )))
}

/// Atomic Win32 named mutex serializing daemon startup across concurrent CLI invocations.
pub struct StartupMutex {
    handle: HANDLE,
}

// SAFETY: Win32 mutex handles can be owned and closed cleanly across threads when released by owner.
unsafe impl Send for StartupMutex {}

impl StartupMutex {
    pub fn acquire() -> Result<Self> {
        let mutex_name = format!("Local\\fastlsp-startup-{}", user_scope_hash());
        let wide: Vec<u16> = mutex_name
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();

        // SAFETY: `wide` is a valid NUL-terminated UTF-16 string.
        let handle = unsafe { CreateMutexW(ptr::null(), FALSE, wide.as_ptr()) };
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            let err = io::Error::last_os_error();
            if is_sandbox_permission_error(&err) {
                return Err(FastLspError::SandboxFallback(err.to_string()));
            }
            return Err(FastLspError::Io(err));
        }

        // SAFETY: `handle` is a valid mutex handle.
        unsafe {
            WaitForSingleObject(handle, INFINITE);
        }

        Ok(Self { handle })
    }
}

impl Drop for StartupMutex {
    fn drop(&mut self) {
        if !self.handle.is_null() && self.handle != INVALID_HANDLE_VALUE {
            // SAFETY: `self.handle` is owned by this RAII guard.
            unsafe {
                ReleaseMutex(self.handle);
                CloseHandle(self.handle);
            }
            self.handle = ptr::null_mut();
        }
    }
}

/// Win32 Job Object configured with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` so every
/// spawned child language server terminates automatically if the daemon exits or crashes.
pub struct ChildJobObject {
    handle: HANDLE,
}

// SAFETY: Job object handles are kernel objects safe to use across threads.
unsafe impl Send for ChildJobObject {}
unsafe impl Sync for ChildJobObject {}

impl ChildJobObject {
    pub fn create() -> Result<Self> {
        // SAFETY: Creates an unnamed Job Object with default security attributes.
        let handle = unsafe { CreateJobObjectW(ptr::null(), ptr::null()) };
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            return Err(FastLspError::Io(io::Error::last_os_error()));
        }

        // SAFETY: Zero-initialized `JOBOBJECT_EXTENDED_LIMIT_INFORMATION` is valid for Win32.
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { zeroed() };
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;

        // SAFETY: `handle` is valid and `info` matches `JobObjectExtendedLimitInformation`.
        let ok = unsafe {
            SetInformationJobObject(
                handle,
                JobObjectExtendedLimitInformation,
                (&info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast::<c_void>(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        };
        if ok == 0 {
            let err = io::Error::last_os_error();
            // SAFETY: Close handle before returning error.
            unsafe {
                CloseHandle(handle);
            }
            return Err(FastLspError::Io(err));
        }

        Ok(Self { handle })
    }

    /// Assigns a spawned child process PID into this Job Object.
    pub fn assign_pid(&self, pid: u32) -> Result<()> {
        // SAFETY: Opens target child process with rights required by `AssignProcessToJobObject`.
        let proc_handle = unsafe { OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, FALSE, pid) };
        if proc_handle.is_null() {
            return Err(FastLspError::Io(io::Error::last_os_error()));
        }

        // SAFETY: Both handles are valid Win32 kernel handles.
        let ok = unsafe { AssignProcessToJobObject(self.handle, proc_handle) };
        let last_err = if ok == 0 {
            // SAFETY: Reads thread-local Win32 error code immediately after failure.
            Some(unsafe { GetLastError() })
        } else {
            None
        };

        // SAFETY: Close temporary process handle.
        unsafe {
            CloseHandle(proc_handle);
        }

        if let Some(code) = last_err {
            return Err(FastLspError::Io(io::Error::from_raw_os_error(code as i32)));
        }
        Ok(())
    }
}

impl Drop for ChildJobObject {
    fn drop(&mut self) {
        if !self.handle.is_null() && self.handle != INVALID_HANDLE_VALUE {
            // SAFETY: Closing the Job Object triggers `KILL_ON_JOB_CLOSE` for all assigned children.
            unsafe {
                CloseHandle(self.handle);
            }
            self.handle = ptr::null_mut();
        }
    }
}

/// Spawns the background daemon completely detached with `bInheritHandles = FALSE`.
///
/// Avoiding handle inheritance guarantees that parent callers capturing `stdout`/`stderr`
/// (such as `fastlsp hook`, editors, or `Command::output()`) never hang waiting for the
/// long-lived background daemon to close inherited pipe descriptors.
pub fn spawn_detached_daemon(exe: &std::path::Path) -> Result<()> {
    let exe_str = exe.to_string_lossy();
    let app_wide: Vec<u16> = exe_str.encode_utf16().chain(std::iter::once(0)).collect();
    let cmdline = format!("\"{exe_str}\" daemon --foreground");
    let mut cmd_wide: Vec<u16> = cmdline.encode_utf16().chain(std::iter::once(0)).collect();

    // SAFETY: Zero-initialized Win32 `STARTUPINFOW` with `cb` populated.
    let mut si: STARTUPINFOW = unsafe { zeroed() };
    si.cb = size_of::<STARTUPINFOW>() as u32;
    // SAFETY: Zero-initialized output `PROCESS_INFORMATION`.
    let mut pi: PROCESS_INFORMATION = unsafe { zeroed() };

    // SAFETY: `app_wide` and `cmd_wide` are NUL-terminated UTF-16 buffers; `bInheritHandles` is `FALSE`.
    let ok = unsafe {
        CreateProcessW(
            app_wide.as_ptr(),
            cmd_wide.as_mut_ptr(),
            ptr::null(),
            ptr::null(),
            FALSE,
            DETACHED_PROCESS | CREATE_NO_WINDOW,
            ptr::null(),
            ptr::null(),
            &si,
            &mut pi,
        )
    };
    if ok == 0 {
        return Err(FastLspError::Io(io::Error::last_os_error()));
    }

    // SAFETY: Handles returned by `CreateProcessW` are owned by the caller and closed immediately.
    unsafe {
        if !pi.hThread.is_null() {
            CloseHandle(pi.hThread);
        }
        if !pi.hProcess.is_null() {
            CloseHandle(pi.hProcess);
        }
    }
    Ok(())
}

/// Queries the working-set memory (RSS equivalent) in bytes for `pid`.
pub fn process_rss_bytes(pid: u32) -> Option<u64> {
    // SAFETY: Opens process with minimal read-only query rights.
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, FALSE, pid) };
    if handle.is_null() {
        return None;
    }

    // SAFETY: Zero-initialized `PROCESS_MEMORY_COUNTERS` with `cb` set to struct size.
    let mut counters: PROCESS_MEMORY_COUNTERS = unsafe { zeroed() };
    counters.cb = size_of::<PROCESS_MEMORY_COUNTERS>() as u32;

    // SAFETY: `handle` is valid and `counters` is properly sized.
    let ok = unsafe { GetProcessMemoryInfo(handle, &mut counters, counters.cb) };
    // SAFETY: Close process handle.
    unsafe {
        CloseHandle(handle);
    }

    if ok != 0 {
        Some(counters.WorkingSetSize as u64)
    } else {
        None
    }
}

/// Computes all transitive descendant PIDs of `root_pid` from `(pid, parent_pid)` pairs,
/// returned in leaves-first order so children are terminated before their parents.
pub fn collect_descendant_pids(root_pid: u32, pairs: &[(u32, u32)]) -> Vec<u32> {
    use std::collections::{HashSet, VecDeque};

    let mut visited = HashSet::new();
    visited.insert(root_pid);

    let mut queue = VecDeque::new();
    queue.push_back(root_pid);

    let mut bfs_order = Vec::new();
    while let Some(current) = queue.pop_front() {
        for &(pid, parent_pid) in pairs {
            if parent_pid == current && pid != 0 && visited.insert(pid) {
                bfs_order.push(pid);
                queue.push_back(pid);
            }
        }
    }

    bfs_order.reverse();
    bfs_order
}

/// Terminates `root_pid` and every transitive child process in its process tree so
/// wrapper shims (`rustup`, `node`, `cmd`) cannot leave orphaned language servers behind.
pub fn terminate_process_tree(root_pid: u32) {
    if root_pid == 0 {
        return;
    }

    let pairs = snapshot_process_parents();
    let descendants = collect_descendant_pids(root_pid, &pairs);

    for pid in descendants {
        terminate_single_pid(pid);
    }
    terminate_single_pid(root_pid);
}

fn snapshot_process_parents() -> Vec<(u32, u32)> {
    // SAFETY: Creates a read-only process snapshot via Win32 ToolHelp API.
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snapshot.is_null() || snapshot == INVALID_HANDLE_VALUE {
        return Vec::new();
    }

    let mut out = Vec::new();
    // SAFETY: Zero-initialized `PROCESSENTRY32W` with `dwSize` set to struct size.
    let mut entry: PROCESSENTRY32W = unsafe { zeroed() };
    entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;

    // SAFETY: `snapshot` is valid and `entry.dwSize` is initialized.
    if unsafe { Process32FirstW(snapshot, &mut entry) } != 0 {
        loop {
            out.push((entry.th32ProcessID, entry.th32ParentProcessID));
            // SAFETY: Advances to next process entry in the snapshot.
            if unsafe { Process32NextW(snapshot, &mut entry) } == 0 {
                break;
            }
        }
    }

    // SAFETY: Closes ToolHelp snapshot handle.
    unsafe {
        CloseHandle(snapshot);
    }
    out
}

fn terminate_single_pid(pid: u32) {
    // SAFETY: Opens process strictly with `PROCESS_TERMINATE` rights.
    let handle = unsafe { OpenProcess(PROCESS_TERMINATE, FALSE, pid) };
    if handle.is_null() {
        return;
    }
    // SAFETY: `handle` is a valid process handle with `PROCESS_TERMINATE`.
    unsafe {
        let _ = TerminateProcess(handle, 1);
        CloseHandle(handle);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_only_dacl_and_job_object_initialize() {
        let sd = UserOnlySecurityDescriptor::current_user_only().unwrap();
        let sa = sd.security_attributes();
        assert!(!sa.lpSecurityDescriptor.is_null());

        let job = ChildJobObject::create().unwrap();
        drop(job);

        let rss = process_rss_bytes(std::process::id()).unwrap();
        assert!(rss > 0);
    }

    #[test]
    fn collects_descendant_pids_leaves_first_and_handles_cycles() {
        let pairs = vec![
            (100, 1),
            (200, 100),
            (201, 100),
            (300, 200),
            (301, 201),
            // Unrelated process
            (999, 1),
            // Synthetic cycle to verify termination safety
            (400, 300),
            (300, 400),
        ];
        let descendants = collect_descendant_pids(100, &pairs);
        assert_eq!(descendants.len(), 5);
        assert!(!descendants.contains(&100));
        assert!(!descendants.contains(&999));
        // Leaf 400 must appear before its parent 300, and 300 before 200.
        let pos = |p: u32| descendants.iter().position(|&x| x == p).unwrap();
        assert!(pos(400) < pos(300));
        assert!(pos(300) < pos(200));
        assert!(pos(301) < pos(201));
    }
}
