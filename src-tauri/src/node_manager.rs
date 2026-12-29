use crate::config::AppConfig;
use crate::error::AppError;
use log::{error, info};
use serde::Serialize;
use std::fs;
#[cfg(windows)]
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalVersion {
    pub version: String,
    pub path: String,
    pub is_active: bool,
    pub is_corrupted: bool,
}

/// Scan the node_root directory for installed versions
pub fn scan_local_versions(config: &AppConfig) -> Vec<LocalVersion> {
    let node_root = Path::new(&config.node_root);
    if !node_root.exists() || !node_root.is_dir() {
        return Vec::new();
    }

    let active_version = get_active_version(config);
    let mut versions = Vec::new();

    if let Ok(entries) = fs::read_dir(node_root) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                if let Some(dir_name) = path.file_name().and_then(|n| n.to_str()) {
                    // Check if directory name matches X.Y.Z pattern
                    if is_version_pattern(dir_name) {
                        let node_exe = path.join("node.exe");
                        let is_corrupted = !node_exe.exists();
                        let is_active = active_version
                            .as_ref()
                            .map(|v| v == dir_name)
                            .unwrap_or(false);

                        versions.push(LocalVersion {
                            version: dir_name.to_string(),
                            path: path.to_string_lossy().to_string(),
                            is_active,
                            is_corrupted,
                        });
                    }
                }
            }
        }
    }

    // Sort by version (newest first)
    versions.sort_by(|a, b| {
        compare_versions(&b.version, &a.version)
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    versions
}

/// Get the currently active version from the symlink
pub fn get_active_version(config: &AppConfig) -> Option<String> {
    let node_root = Path::new(&config.node_root);
    let symlink_path = node_root.join(&config.symlink_name);

    if !symlink_path.exists() {
        return None;
    }

    // Try to read the symlink target
    if let Ok(target) = fs::read_link(&symlink_path) {
        if let Some(dir_name) = target.file_name().and_then(|n| n.to_str()) {
            return Some(dir_name.to_string());
        }
    }

    // On Windows, symlinks may not be readable by fs::read_link for non-admin
    // Try to resolve the path and extract version
    if let Ok(canonical) = symlink_path.canonicalize() {
        if let Some(dir_name) = canonical.file_name().and_then(|n| n.to_str()) {
            if is_version_pattern(dir_name) {
                return Some(dir_name.to_string());
            }
        }
    }

    None
}

/// Check if a string matches X.Y.Z version pattern
fn is_version_pattern(s: &str) -> bool {
    let parts: Vec<&str> = s.split('.').collect();
    if parts.len() != 3 {
        return false;
    }
    parts.iter().all(|p| p.chars().all(|c| c.is_ascii_digit()))
}

/// Compare two version strings
fn compare_versions(a: &str, b: &str) -> Result<std::cmp::Ordering, AppError> {
    let parse = |v: &str| -> Result<(u32, u32, u32), AppError> {
        let parts: Vec<&str> = v.split('.').collect();
        if parts.len() != 3 {
            return Err(AppError::Parse(format!("Invalid version: {}", v)));
        }
        Ok((
            parts[0]
                .parse()
                .map_err(|_| AppError::Parse(format!("Invalid version: {}", v)))?,
            parts[1]
                .parse()
                .map_err(|_| AppError::Parse(format!("Invalid version: {}", v)))?,
            parts[2]
                .parse()
                .map_err(|_| AppError::Parse(format!("Invalid version: {}", v)))?,
        ))
    };

    let a_parts = parse(a)?;
    let b_parts = parse(b)?;
    Ok(a_parts.cmp(&b_parts))
}

/// Switch to a specific version.
///
/// Uses a directory junction (`mklink /J`) which does NOT require admin privileges.
/// PATH is NOT modified during switch — the `current` junction target changes,
/// but the PATH entry (`{nodeRoot}\current`) stays the same.
pub fn switch_version(config: &AppConfig, version: &str) -> Result<(), AppError> {
    let node_root = Path::new(&config.node_root);
    let target_dir = node_root.join(version);
    let node_exe = target_dir.join("node.exe");

    // 1. Verify target exists
    if !node_exe.exists() {
        return Err(AppError::VersionNotFound(format!(
            "Version {} is not installed at {:?}",
            version, target_dir
        )));
    }

    // 2. Check if already active
    if let Some(active) = get_active_version(config) {
        if active == version {
            info!("Version {} is already active, no switch needed", version);
            return Ok(());
        }
    }

    // 3. Remove old junction + create new one (mklink /J, no admin needed)
    perform_switch(config, version)
}

/// Perform junction-based switch.
///
/// Uses `cmd /c rmdir` + `mklink /J` to replace the junction atomically.
/// Neither operation requires admin privileges on Windows.
/// PATH is NOT touched — the caller (setup wizard) should have already
/// ensured `{nodeRoot}\current` is in the system PATH once during init.
fn perform_switch(config: &AppConfig, version: &str) -> Result<(), AppError> {
    let node_root = Path::new(&config.node_root);
    let target_dir = node_root.join(version);
    let link_path = node_root.join(&config.symlink_name);

    info!(
        "Switching to version {} (junction: {:?} -> {:?})",
        version, link_path, target_dir
    );

    // Remove existing junction / symlink / empty directory.
    // Uses `cmd /c rmdir` which is safe for junctions:
    //   - junction → removes the junction ONLY (target untouched)
    //   - empty real dir → removes it
    //   - non-empty real dir → fails (prevents accidental data loss)
    if link_path.exists() {
        let output = Command::new("cmd")
            .args(["/c", "rmdir", &link_path.to_string_lossy()])
            .output()?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            // If rmdir failed because it's a non-empty real directory, bail out
            if link_path.exists() {
                error!("Failed to remove existing link at {:?}: {}", link_path, stderr);
                return Err(AppError::Process(format!(
                    "Failed to remove existing link: {}",
                    stderr.trim()
                )));
            }
        }
    }

    // Create new directory junction using mklink /J (no admin required)
    let output = Command::new("cmd")
        .args([
            "/c",
            "mklink",
            "/J",
            &link_path.to_string_lossy(),
            &target_dir.to_string_lossy(),
        ])
        .output()?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        error!("mklink /J failed: {}", stderr);
        return Err(AppError::Process(format!("Failed to create junction: {}", stderr)));
    }

    // Broadcast WM_SETTINGCHANGE so already-open terminals pick up the change
    #[cfg(windows)]
    {
        broadcast_environment_change();
    }

    info!("Successfully switched to version {}", version);
    Ok(())
}

/// Broadcast WM_SETTINGCHANGE to notify system of environment changes
#[cfg(windows)]
fn broadcast_environment_change() {
    use std::os::windows::ffi::OsStrExt;
    unsafe {

        let env = "Environment";
        let env_wide: Vec<u16> = std::ffi::OsStr::new(env)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();

        // SendMessageTimeoutW(HWND_BROADCAST, WM_SETTINGCHANGE, 0, (LPARAM)L"Environment", ...)
        extern "system" {
            fn SendMessageTimeoutW(
                hWnd: isize,
                Msg: u32,
                wParam: usize,
                lParam: *const u16,
                fuFlags: u32,
                uTimeout: u32,
                lpdwResult: *mut usize,
            ) -> isize;
        }

        let mut result: usize = 0;
        SendMessageTimeoutW(
            -1isize,          // HWND_BROADCAST = 0xFFFF = -1
            0x001A,           // WM_SETTINGCHANGE
            0,
            env_wide.as_ptr(),
            0x0002,           // SMTO_ABORTIFHUNG
            5000,
            &mut result,
        );
    }
}

#[cfg(not(windows))]
fn broadcast_environment_change() {
    // no-op on non-Windows
}

// ── PATH configuration ───────────────────────────────────────────────────────
//
// `{nodeRoot}\current` has to be on PATH for `node` to resolve in a terminal.
// It is written once, here, and never touched again — day-to-day version
// switches only re-point the junction (see `perform_switch`).

/// Which registry scope a PATH value lives in. Machine entries precede user
/// entries in the effective PATH, so only a machine entry can outrank an
/// already-installed Node.js.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PathScope {
    Machine,
    User,
}

impl PathScope {
    fn label(self) -> &'static str {
        match self {
            PathScope::Machine => "machine",
            PathScope::User => "user",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PathStatus {
    /// `{nodeRoot}\current` is present in the machine or user PATH.
    pub configured: bool,
    /// Which PATH it was found in: `"machine"`, `"user"`, or `None`.
    pub scope: Option<String>,
    /// The directory that needs to be on PATH, for display in the UI.
    pub link_path: String,
    /// The machine PATH is writable from this process (i.e. it is elevated).
    pub is_admin: bool,
    /// A `node.exe` outside `nodeRoot` that precedes our entry and would
    /// therefore win. `None` when nothing shadows us.
    pub shadowed_by: Option<String>,
    /// Whether the call that produced this status actually changed the
    /// environment. Always `false` from [`check_path_status`], which only reads;
    /// [`configure_path`] sets it when it had to write.
    pub written: bool,
}

struct RawPathEnvironment {
    machine: String,
    user: String,
    admin: bool,
}

fn current_link_path(config: &AppConfig) -> PathBuf {
    Path::new(&config.node_root).join(&config.symlink_name)
}

/// Windows paths are case-insensitive and tolerate a trailing separator.
fn normalize_path_entry(entry: &str) -> String {
    entry.trim().trim_end_matches('\\').to_lowercase()
}

fn split_path(value: &str) -> Vec<String> {
    value
        .split(';')
        .map(str::trim)
        .filter(|e| !e.is_empty())
        .map(String::from)
        .collect()
}

/// Expand `%NAME%` references in a PATH entry so existence checks work on
/// entries like `%ProgramFiles%\nodejs`. Unknown variables are left as-is.
fn expand_env_vars(entry: &str) -> String {
    let mut out = String::with_capacity(entry.len());
    let mut rest = entry;
    while let Some(start) = rest.find('%') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        match after.find('%') {
            Some(end) => {
                let name = &after[..end];
                match std::env::var(name) {
                    Ok(value) if !name.is_empty() => out.push_str(&value),
                    _ => {
                        out.push('%');
                        out.push_str(name);
                        out.push('%');
                    }
                }
                rest = &after[end + 1..];
            }
            None => {
                out.push_str(&rest[start..]);
                rest = "";
            }
        }
    }
    out.push_str(rest);
    out
}

/// Direct Win32 registry access for the PATH values.
///
/// Reading and writing go through advapi32 rather than `powershell`, for three
/// reasons: a redirected PowerShell stdout comes back in the console code page
/// (CP936/CP932 on CJK Windows), so non-ASCII paths had to be hand-escaped to
/// survive; spawning PowerShell fails outright where it is blocked by policy or
/// missing from PATH; and `RegQueryValueExW` hands back UTF-16 straight from the
/// registry, so there is no code page or expansion to get wrong.
#[cfg(windows)]
mod registry {
    use super::*;
    use log::info;
    use std::ffi::c_void;
    use std::ptr;

    type Hkey = *mut c_void;

    const ERROR_SUCCESS: u32 = 0;
    const ERROR_FILE_NOT_FOUND: u32 = 2;
    const ERROR_ACCESS_DENIED: u32 = 5;
    const ERROR_MORE_DATA: u32 = 234;

    const KEY_QUERY_VALUE: u32 = 0x0001;
    const KEY_SET_VALUE: u32 = 0x0002;

    const REG_SZ: u32 = 1;
    const REG_EXPAND_SZ: u32 = 2;

    const ENV_VALUE: &str = "Path";

    #[link(name = "advapi32")]
    extern "system" {
        fn RegOpenKeyExW(
            hkey: Hkey,
            sub_key: *const u16,
            options: u32,
            sam: u32,
            result: *mut Hkey,
        ) -> u32;
        fn RegCreateKeyExW(
            hkey: Hkey,
            sub_key: *const u16,
            reserved: u32,
            class: *mut u16,
            options: u32,
            sam: u32,
            security_attributes: *mut c_void,
            result: *mut Hkey,
            disposition: *mut u32,
        ) -> u32;
        fn RegQueryValueExW(
            hkey: Hkey,
            value_name: *const u16,
            reserved: *mut u32,
            value_type: *mut u32,
            data: *mut u8,
            data_len: *mut u32,
        ) -> u32;
        fn RegSetValueExW(
            hkey: Hkey,
            value_name: *const u16,
            reserved: u32,
            value_type: u32,
            data: *const u8,
            data_len: u32,
        ) -> u32;
        fn RegCloseKey(hkey: Hkey) -> u32;
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn predefined(id: u32) -> Hkey {
        (id as i32) as isize as Hkey
    }

    fn root_for(scope: PathScope) -> Hkey {
        match scope {
            PathScope::Machine => predefined(0x8000_0002), // HKEY_LOCAL_MACHINE
            PathScope::User => predefined(0x8000_0001),    // HKEY_CURRENT_USER
        }
    }

    fn subkey_for(scope: PathScope) -> &'static str {
        match scope {
            PathScope::Machine => r"SYSTEM\CurrentControlSet\Control\Session Manager\Environment",
            PathScope::User => "Environment",
        }
    }

    fn reg_error(action: &str, scope: PathScope, status: u32) -> AppError {
        AppError::Process(format!(
            "Failed to {} {} PATH: {} (Windows error {})",
            action,
            scope.label(),
            std::io::Error::from_raw_os_error(status as i32),
            status
        ))
    }

    /// Read the raw (unexpanded) `Path` value for a scope. A missing key or
    /// value reads as "".
    pub fn read_path(scope: PathScope) -> Result<String, AppError> {
        let subkey = wide(subkey_for(scope));
        let mut key: Hkey = ptr::null_mut();
        let status =
            unsafe { RegOpenKeyExW(root_for(scope), subkey.as_ptr(), 0, KEY_QUERY_VALUE, &mut key) };
        if status == ERROR_FILE_NOT_FOUND {
            return Ok(String::new());
        }
        if status != ERROR_SUCCESS {
            return Err(reg_error("read", scope, status));
        }

        let name = wide(ENV_VALUE);
        let mut value_type: u32 = 0;
        let mut len: u32 = 0;
        let status = unsafe {
            RegQueryValueExW(
                key,
                name.as_ptr(),
                ptr::null_mut(),
                &mut value_type,
                ptr::null_mut(),
                &mut len,
            )
        };
        if status == ERROR_FILE_NOT_FOUND {
            unsafe { RegCloseKey(key) };
            return Ok(String::new());
        }
        if status != ERROR_SUCCESS && status != ERROR_MORE_DATA {
            unsafe { RegCloseKey(key) };
            return Err(reg_error("read", scope, status));
        }

        let mut buf = vec![0u16; ((len as usize + 1) / 2).max(1)];
        let mut cap = (buf.len() * 2) as u32;
        let status = unsafe {
            RegQueryValueExW(
                key,
                name.as_ptr(),
                ptr::null_mut(),
                &mut value_type,
                buf.as_mut_ptr() as *mut u8,
                &mut cap,
            )
        };
        unsafe { RegCloseKey(key) };
        if status != ERROR_SUCCESS {
            return Err(reg_error("read", scope, status));
        }
        if value_type != REG_SZ && value_type != REG_EXPAND_SZ {
            return Ok(String::new());
        }

        let units = ((cap as usize) / 2).min(buf.len());
        Ok(String::from_utf16_lossy(&buf[..units])
            .trim_end_matches('\0')
            .to_string())
    }

    /// Write `Path` as `REG_EXPAND_SZ`, so `%SystemRoot%`-style references stay
    /// references instead of being frozen into literals.
    pub fn write_path(scope: PathScope, value: &str) -> Result<(), AppError> {
        let subkey = wide(subkey_for(scope));
        let mut key: Hkey = ptr::null_mut();
        let mut disposition: u32 = 0;
        let status = unsafe {
            RegCreateKeyExW(
                root_for(scope),
                subkey.as_ptr(),
                0,
                ptr::null_mut(),
                0,
                KEY_QUERY_VALUE | KEY_SET_VALUE,
                ptr::null_mut(),
                &mut key,
                &mut disposition,
            )
        };
        if status == ERROR_ACCESS_DENIED {
            return Err(AppError::AdminRequired);
        }
        if status != ERROR_SUCCESS {
            return Err(reg_error("write", scope, status));
        }

        let name = wide(ENV_VALUE);
        let data: Vec<u16> = value.encode_utf16().chain(std::iter::once(0)).collect();
        let status = unsafe {
            RegSetValueExW(
                key,
                name.as_ptr(),
                0,
                REG_EXPAND_SZ,
                data.as_ptr() as *const u8,
                (data.len() * 2) as u32,
            )
        };
        unsafe { RegCloseKey(key) };
        if status == ERROR_ACCESS_DENIED {
            return Err(AppError::AdminRequired);
        }
        if status != ERROR_SUCCESS {
            return Err(reg_error("write", scope, status));
        }
        info!("Wrote {} PATH", scope.label());
        Ok(())
    }

    /// Can this process write the machine PATH right now? Probing the key is
    /// more accurate than a role check: it is exactly the access a write needs.
    pub fn machine_writable() -> bool {
        let subkey = wide(subkey_for(PathScope::Machine));
        let mut key: Hkey = ptr::null_mut();
        let status = unsafe {
            RegOpenKeyExW(
                root_for(PathScope::Machine),
                subkey.as_ptr(),
                0,
                KEY_SET_VALUE,
                &mut key,
            )
        };
        if status == ERROR_SUCCESS {
            unsafe { RegCloseKey(key) };
            true
        } else {
            false
        }
    }
}

#[cfg(not(windows))]
mod registry {
    use super::*;

    pub fn read_path(_scope: PathScope) -> Result<String, AppError> {
        Ok(String::new())
    }

    pub fn write_path(_scope: PathScope, _value: &str) -> Result<(), AppError> {
        Err(AppError::Generic(
            "PATH configuration is only supported on Windows".to_string(),
        ))
    }

    pub fn machine_writable() -> bool {
        false
    }
}

/// Read both PATH scopes straight out of the registry.
///
/// The process environment is deliberately not used: it is a snapshot taken at
/// launch, so it goes stale the moment we write, and it cannot say which scope
/// an entry came from.
fn read_path_environment() -> Result<RawPathEnvironment, AppError> {
    Ok(RawPathEnvironment {
        machine: registry::read_path(PathScope::Machine)?,
        user: registry::read_path(PathScope::User)?,
        admin: registry::machine_writable(),
    })
}

fn build_path_status(config: &AppConfig, env: &RawPathEnvironment) -> PathStatus {
    let link_path = current_link_path(config);
    let link_norm = normalize_path_entry(&link_path.to_string_lossy());
    let root_norm = normalize_path_entry(&config.node_root);

    // Entries are expanded for the checks below (the registry value is read raw
    // so it can be written back without freezing `%SystemRoot%`-style refs).
    let machine: Vec<String> = split_path(&env.machine)
        .into_iter()
        .map(|e| expand_env_vars(&e))
        .collect();
    let user: Vec<String> = split_path(&env.user)
        .into_iter()
        .map(|e| expand_env_vars(&e))
        .collect();

    let in_machine = machine.iter().any(|e| normalize_path_entry(e) == link_norm);
    let in_user = user.iter().any(|e| normalize_path_entry(e) == link_norm);
    let scope = if in_machine {
        Some("machine".to_string())
    } else if in_user {
        Some("user".to_string())
    } else {
        None
    };

    // Walk the effective PATH in order and stop at our own entry: any node.exe
    // before that point is what actually runs.
    let mut shadowed_by = None;
    let root_prefix = format!("{}\\", root_norm);
    for entry in machine.iter().chain(user.iter()) {
        let norm = normalize_path_entry(entry);
        if norm == link_norm {
            break;
        }
        if norm == root_norm || norm.starts_with(&root_prefix) {
            continue; // inside our own nodeRoot, not a foreign install
        }
        let candidate = Path::new(entry).join("node.exe");
        if candidate.exists() {
            shadowed_by = Some(candidate.to_string_lossy().to_string());
            break;
        }
    }

    PathStatus {
        configured: scope.is_some(),
        scope,
        link_path: link_path.to_string_lossy().to_string(),
        is_admin: env.admin,
        shadowed_by,
        written: false,
    }
}

/// Report whether `{nodeRoot}\current` is on PATH and whether anything would
/// shadow it. Read-only — never modifies the environment.
pub fn check_path_status(config: &AppConfig) -> Result<PathStatus, AppError> {
    let env = read_path_environment()?;
    let status = build_path_status(config, &env);
    info!(
        "PATH check: configured={} scope={:?} shadowed_by={:?}",
        status.configured, status.scope, status.shadowed_by
    );
    Ok(status)
}

/// Add `{nodeRoot}\current` to PATH, once.
///
/// Prefers the machine PATH so the entry outranks an already-installed Node.js,
/// and falls back to the user PATH (which needs no elevation) when that is
/// refused. Writes nothing if the entry is already there — unless a foreign
/// node.exe outranks it and this process is elevated, in which case it is
/// prepended to the machine PATH so it wins again.
pub fn configure_path(config: &AppConfig) -> Result<PathStatus, AppError> {
    let link_path = current_link_path(config);

    // `{nodeRoot}\current` only exists once a version has been switched to.
    // Adding it to PATH before that reports success for a directory that is not
    // there, and `node` stays unresolved.
    if !link_path.exists() {
        return Err(AppError::Generic(format!(
            "{} does not exist yet — switch to a version first",
            link_path.display()
        )));
    }

    let existing = check_path_status(config)?;
    // An entry already on PATH only settles it when nothing outranks it. When a
    // foreign node.exe does, the fix is a machine entry (which precedes user
    // entries) — a user-scope entry left by an earlier unprivileged run must not
    // short-circuit that, or "restart as administrator" would change nothing.
    let can_repair_shadow = existing.shadowed_by.is_some() && existing.is_admin;
    if existing.configured && !can_repair_shadow {
        info!(
            "{} is already on PATH ({} scope), leaving it alone",
            existing.link_path,
            existing.scope.as_deref().unwrap_or("unknown")
        );
        return Ok(existing);
    }

    let machine_err = match write_path_entry(config, &link_path, PathScope::Machine) {
        Ok(()) => return finish_path_write(config),
        Err(e) => e,
    };
    if existing.configured {
        // Only a machine entry can outrank the shadowing node.exe, so the user
        // fallback cannot repair this.
        error!("Machine PATH write failed: {}", machine_err);
        return Err(machine_err);
    }
    info!(
        "Machine PATH write failed ({}), falling back to the user PATH",
        machine_err
    );

    match write_path_entry(config, &link_path, PathScope::User) {
        Ok(()) => finish_path_write(config),
        Err(user_err) => {
            error!("User PATH write failed too: {}", user_err);
            if matches!(machine_err, AppError::AdminRequired) {
                Err(AppError::AdminRequired)
            } else {
                Err(machine_err)
            }
        }
    }
}

/// Announce the change, then re-read so the caller sees the post-write state.
fn finish_path_write(config: &AppConfig) -> Result<PathStatus, AppError> {
    broadcast_environment_change();
    let mut status = check_path_status(config)?;
    if !status.configured {
        return Err(AppError::Process(format!(
            "PATH was updated but {} is still missing from it",
            status.link_path
        )));
    }
    status.written = true;
    Ok(status)
}

/// Prepend the link to PATH in the given registry scope.
fn write_path_entry(config: &AppConfig, link_path: &Path, scope: PathScope) -> Result<(), AppError> {
    let raw = registry::read_path(scope)?;
    let link = link_path.to_string_lossy().to_string();
    let updated = prepend_path_entry(&raw, &link, &config.node_root);
    registry::write_path(scope, &updated)?;
    info!("Added {} to {} PATH", link, scope.label());
    Ok(())
}

/// Put `link` in front of the entries in `raw`, dropping duplicates of itself
/// and per-version directories left behind by older builds of this app.
fn prepend_path_entry(raw: &str, link: &str, node_root: &str) -> String {
    let link_norm = normalize_path_entry(link);
    // `-notmatch` in the old PowerShell script was case-insensitive too
    let version_pattern = regex::Regex::new(&format!(
        "(?i)^{}\\\\\\d+\\.\\d+\\.\\d+$",
        regex::escape(node_root)
    ))
    .ok();

    let mut entries: Vec<String> = split_path(raw)
        .into_iter()
        .filter(|entry| {
            version_pattern
                .as_ref()
                .map_or(true, |p| !p.is_match(entry.trim_end_matches('\\')))
        })
        .filter(|entry| normalize_path_entry(entry) != link_norm)
        .collect();

    // Prepend: a later entry loses to an earlier node.exe
    entries.insert(0, link.to_string());
    entries.join(";")
}

/// Relaunch this executable elevated, so the machine PATH becomes writable.
///
/// The relaunch cannot happen directly: the single-instance plugin would let the
/// new copy hand its arguments to the still-running original and quit. A
/// detached helper waits for this process to exit first — the same trick
/// `updater.rs` uses for its update batch script.
pub fn relaunch_as_admin() -> Result<(), AppError> {
    const SCRIPT: &str = r#"
$p = Get-Process -Id $env:SWITCH_NODE_PID -ErrorAction SilentlyContinue
if ($p) { $p.WaitForExit() }
try {
    Start-Process -FilePath $env:SWITCH_NODE_EXE -Verb RunAs -ErrorAction Stop
} catch {
    # Elevation was refused or failed (e.g. the UAC prompt was dismissed or no
    # administrator credentials were available). Bring the app back unelevated
    # instead of leaving the user with nothing.
    Start-Process -FilePath $env:SWITCH_NODE_EXE
}
"#;

    let exe = std::env::current_exe()?;

    let mut cmd = Command::new("powershell");
    cmd.env("SWITCH_NODE_PID", std::process::id().to_string())
        .env("SWITCH_NODE_EXE", exe.as_os_str())
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-WindowStyle",
            "Hidden",
            "-Command",
            SCRIPT,
        ]);
    #[cfg(windows)]
    cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW

    cmd.spawn()?;
    info!("Elevation helper launched; waiting for this instance to exit");
    Ok(())
}

/// Remove a version directory
pub fn remove_version(config: &AppConfig, version: &str) -> Result<(), AppError> {
    let node_root = Path::new(&config.node_root);
    let version_dir = node_root.join(version);

    // Don't remove the active version
    if let Some(active) = get_active_version(config) {
        if active == version {
            return Err(AppError::Generic(
                "Cannot remove the currently active version. Please switch to another version first."
                    .to_string(),
            ));
        }
    }

    if !version_dir.exists() {
        return Err(AppError::VersionNotFound(format!(
            "Version {} is not installed",
            version
        )));
    }

    // Check for file locks
    let node_exe = version_dir.join("node.exe");
    if node_exe.exists() {
        // Try to check if node.exe is in use
        let check = Command::new("powershell")
            .args([
                "-NoProfile",
                "-Command",
                &format!(
                    "(Get-Process -Name node -ErrorAction SilentlyContinue | Where-Object {{ $_.Path -eq '{}' }}).Count",
                    node_exe.display()
                ),
            ])
            .output();

        if let Ok(output) = check {
            let count: String = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if count != "0" && !count.is_empty() {
                return Err(AppError::FileInUse(
                    "node.exe is currently running. Please close all Node.js processes first."
                        .to_string(),
                ));
            }
        }
    }

    fs::remove_dir_all(&version_dir)?;
    info!("Removed version {} at {:?}", version, version_dir);
    Ok(())
}

/// Detect system-installed Node.js by checking `where node`
/// Returns (version, path) if a non-managed Node.js is found on the system
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SystemNodeInfo {
    pub version: String,
    pub path: String,
    pub in_managed_dir: bool,
}

/// Try to find Node.js from the system PATH (as a fallback)
pub fn detect_system_node(config: &AppConfig) -> Option<SystemNodeInfo> {
    // Scan PATH in pure Rust (no console window)
    let path_var = std::env::var("PATH").ok()?;
    let node_root = config.node_root.as_str();

    #[cfg(windows)]
    let (exe_name, separator) = ("node.exe", ';');
    #[cfg(not(windows))]
    let (exe_name, separator) = ("node", ':');

    for dir in path_var.split(separator) {
        let candidate = Path::new(dir).join(exe_name);
        if !candidate.exists() {
            continue;
        }

        let path_str = candidate.to_string_lossy().to_string();

        // Check if inside the managed nodeRoot
        let in_managed = candidate
            .ancestors()
            .any(|a| a.to_string_lossy() == node_root);

        // Get version
        #[cfg(windows)]
        let version_cmd = std::process::Command::new(&path_str)
            .arg("-v")
            .creation_flags(0x08000000) // CREATE_NO_WINDOW
            .output();
        #[cfg(not(windows))]
        let version_cmd = std::process::Command::new(&path_str)
            .arg("-v")
            .output();

        if let Ok(version_output) = version_cmd {
            if version_output.status.success() {
                let version = String::from_utf8_lossy(&version_output.stdout)
                    .trim()
                    .trim_start_matches('v')
                    .to_string();
                if !version.is_empty() {
                    return Some(SystemNodeInfo {
                        version,
                        path: path_str,
                        in_managed_dir: in_managed,
                    });
                }
            }
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expand_env_vars_leaves_unknown_refs_alone() {
        assert_eq!(
            expand_env_vars(r"%__SWITCH_NODE_NOPE__%\x"),
            r"%__SWITCH_NODE_NOPE__%\x"
        );
        assert_eq!(expand_env_vars("plain"), "plain");
        assert_eq!(expand_env_vars("100% done"), "100% done");
    }

    #[test]
    fn prepend_dedupes_own_entry_and_drops_old_version_dirs() {
        let raw = [
            r"D:\Program Files\nodejs\22.1.0",
            r"C:\Windows",
            r"d:\program files\nodejs\current\ ",
            r"D:\Program Files\nodejs\20.1.0\",
        ]
        .join(";");
        let out = prepend_path_entry(
            &raw,
            r"D:\Program Files\nodejs\current",
            r"D:\Program Files\nodejs",
        );
        assert_eq!(out, r"D:\Program Files\nodejs\current;C:\Windows");
    }

    #[test]
    fn prepend_keeps_other_entries_and_handles_empty_path() {
        assert_eq!(
            prepend_path_entry("", r"C:\nodejs\current", r"C:\nodejs"),
            r"C:\nodejs\current"
        );
        assert_eq!(
            prepend_path_entry(r"%SystemRoot%\system32;;C:\Tools", r"C:\nodejs\current", r"C:\nodejs"),
            r"C:\nodejs\current;%SystemRoot%\system32;C:\Tools"
        );
    }
}
