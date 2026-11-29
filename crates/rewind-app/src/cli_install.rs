//! Installs or uninstalls a symlink to the bundled `rewind` CLI in a directory
//! (such as `~/.local/bin`, `/usr/local/bin`, or any user-chosen folder) and
//! ensures that directory is on the user's shell `PATH`, similar to VS Code's
//! "Install 'code' command in PATH".

use std::path::{Component, Path, PathBuf};

/// Trailing marker appended to lines this app writes to a shell rc file so
/// updates are idempotent and uninstall removes only what we added.
const RC_MARKER: &str = "# Added by Rewind VM";

/// Standard macOS system paths already included by `/usr/libexec/path_helper`.
const SYSTEM_PATHS: [&str; 4] = ["/usr/local/bin", "/usr/bin", "/bin", "/usr/sbin"];

/// Preset install destinations offered in the UI.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InstallPreset {
    /// `~/.local/bin` — user-local, no admin prompt; added to shell rc if needed.
    UserLocal,
    /// `/usr/local/bin` — system-wide, already in macOS `/etc/paths` (VS Code default).
    SystemLocal,
}

impl InstallPreset {
    pub fn dir(self) -> PathBuf {
        match self {
            InstallPreset::UserLocal => default_user_bin_dir(),
            InstallPreset::SystemLocal => PathBuf::from("/usr/local/bin"),
        }
    }
}

/// Returns `~/.local/bin` (falling back to `/usr/local/bin` if `HOME` is unset).
pub fn default_user_bin_dir() -> PathBuf {
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(|h| PathBuf::from(h).join(".local/bin"))
        .unwrap_or_else(|| PathBuf::from("/usr/local/bin"))
}

/// Current installation state of `rewind` in a destination directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InstallState {
    /// `<dir>/rewind` is a symlink pointing to `target`.
    Installed {
        link_path: PathBuf,
        target: PathBuf,
        matches_bundled: bool,
        owned_by_rewind: bool,
    },
    /// `<dir>/rewind` does not exist.
    NotInstalled { link_path: PathBuf },
    /// `<dir>/rewind` exists as a non-symlink file or directory.
    Occupied { link_path: PathBuf },
}

/// Result of installing the CLI into a directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstallOutcome {
    pub dir: PathBuf,
    pub link_path: PathBuf,
    pub target: PathBuf,
    /// Shell rc file updated with a PATH entry, or `None` if already on PATH.
    pub updated_rc: Option<PathBuf>,
    /// True when macOS administrator elevation was used.
    pub used_admin: bool,
}

/// Result of uninstalling the CLI from a directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UninstallOutcome {
    pub removed_link: Option<PathBuf>,
    pub cleaned_rc: Option<PathBuf>,
}

/// POSIX single-quote escaping safe for arbitrary filesystem paths (including
/// spaces, apostrophes, `$`, backticks, quotes, and backslashes).
pub fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Fish single-quote escaping (`'` -> `\'`, `\` -> `\\`).
fn fish_quote(s: &str) -> String {
    format!("'{}'", s.replace('\\', "\\\\").replace('\'', "\\'"))
}

/// Returns true when `path` points to a `rewind` binary inside a `Rewind VM.app`
/// or `Rewind.app` macOS application bundle.
pub fn is_rewind_bundle_target(path: &Path) -> bool {
    let mut comps = path.components().rev();
    let Some(Component::Normal(exe)) = comps.next() else {
        return false;
    };
    let Some(Component::Normal(macos)) = comps.next() else {
        return false;
    };
    let Some(Component::Normal(contents)) = comps.next() else {
        return false;
    };
    let Some(Component::Normal(bundle)) = comps.next() else {
        return false;
    };
    exe == "rewind"
        && macos == "MacOS"
        && contents == "Contents"
        && matches!(
            bundle.to_str(),
            Some("Rewind VM.app") | Some("Rewind.app")
        )
}

/// Returns an explanatory message if `bundled_cli` resides inside a mounted
/// disk image (`/Volumes/...` on a read-only mount) or macOS App Translocation
/// path, where creating a CLI symlink would become dangling after eject/quit.
pub fn ephemeral_bundle_reason(bundled_cli: &Path) -> Option<String> {
    let resolved = std::fs::canonicalize(bundled_cli).unwrap_or_else(|_| bundled_cli.to_path_buf());
    let display = resolved.display().to_string();
    if display.contains("/AppTranslocation/") {
        return Some(
            "Rewind VM.app is running from a temporary App Translocation path. Move Rewind VM.app into /Applications, open it from there, and install the CLI again."
                .to_string(),
        );
    }
    #[cfg(target_os = "macos")]
    {
        if is_read_only_mounted_volume(&resolved) {
            return Some(format!(
                "Rewind VM.app is running directly from a mounted disk image ({}). Drag Rewind VM.app into /Applications, open it from there, and install the CLI again.",
                resolved
                    .ancestors()
                    .find(|p| p.extension().and_then(|e| e.to_str()) == Some("app"))
                    .unwrap_or(&resolved)
                    .display()
            ));
        }
    }
    None
}

#[cfg(target_os = "macos")]
fn is_read_only_mounted_volume(path: &Path) -> bool {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt as _;

    if !path.starts_with("/Volumes/") {
        return false;
    }
    let Ok(cpath) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    let mut stat: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: `cpath` is a valid NUL-terminated path and `stat` is a valid
    // mutable `libc::statfs` buffer.
    let rc = unsafe { libc::statfs(cpath.as_ptr(), &mut stat) };
    if rc != 0 {
        return false;
    }
    (stat.f_flags & (libc::MNT_RDONLY as u32)) != 0
}

/// Inspects `<dir>/rewind` relative to `bundled_cli`.
pub fn inspect_install(dir: &Path, bundled_cli: &Path) -> InstallState {
    let link_path = dir.join("rewind");
    let Ok(meta) = std::fs::symlink_metadata(&link_path) else {
        return InstallState::NotInstalled { link_path };
    };
    if !meta.file_type().is_symlink() {
        return InstallState::Occupied { link_path };
    }
    let target = std::fs::read_link(&link_path).unwrap_or_default();
    let matches_bundled = paths_match(&target, bundled_cli);
    let owned_by_rewind = matches_bundled || is_rewind_bundle_target(&target);
    InstallState::Installed {
        link_path,
        target,
        matches_bundled,
        owned_by_rewind,
    }
}

/// Finds an existing Rewind VM–managed symlink across standard locations
/// (`~/.local/bin` and `/usr/local/bin`), preferring an exact match for
/// `bundled_cli` and never matching unrelated package-manager symlinks.
pub fn find_existing_install_dir(bundled_cli: &Path) -> Option<PathBuf> {
    let presets = [InstallPreset::UserLocal.dir(), InstallPreset::SystemLocal.dir()];
    for dir in &presets {
        if matches!(
            inspect_install(dir, bundled_cli),
            InstallState::Installed {
                matches_bundled: true,
                ..
            }
        ) {
            return Some(dir.clone());
        }
    }
    for dir in &presets {
        if matches!(
            inspect_install(dir, bundled_cli),
            InstallState::Installed {
                owned_by_rewind: true,
                ..
            }
        ) {
            return Some(dir.clone());
        }
    }
    None
}

/// Resolves a possibly-relative install directory into a clean absolute path.
fn resolve_install_dir(dir: &Path) -> Result<PathBuf, String> {
    if dir.as_os_str().is_empty() {
        return Err("install directory cannot be empty".into());
    }
    let abs = if dir.is_absolute() {
        dir.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|e| format!("could not resolve current directory: {e}"))?
            .join(dir)
    };
    Ok(normalize_lexical(&abs))
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Installs `<dir>/rewind -> bundled_cli` and ensures `<dir>` is on the user's
/// shell `PATH`.
#[cfg(not(target_family = "wasm"))]
pub fn install_cli(dir: &Path, bundled_cli: &Path) -> Result<InstallOutcome, String> {
    let abs_dir = resolve_install_dir(dir)?;
    if let Some(reason) = ephemeral_bundle_reason(bundled_cli) {
        return Err(reason);
    }

    let target = std::fs::canonicalize(bundled_cli).unwrap_or_else(|_| bundled_cli.to_path_buf());
    if !target.is_file() {
        return Err(format!(
            "bundled rewind binary not found at {}",
            target.display()
        ));
    }

    let link_path = abs_dir.join("rewind");
    if let Ok(meta) = std::fs::symlink_metadata(&link_path)
        && !meta.file_type().is_symlink()
    {
        return Err(format!(
            "{} already exists and is not a symlink; remove or move it first",
            link_path.display()
        ));
    }

    let used_admin = match create_symlink_direct(&abs_dir, &link_path, &target) {
        Ok(()) => false,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            return Err(format!(
                "{} already exists and is not a symlink; remove or move it first",
                link_path.display()
            ));
        }
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            #[cfg(target_os = "macos")]
            {
                create_symlink_macos_admin(&abs_dir, &link_path, &target)?;
                true
            }
            #[cfg(not(target_os = "macos"))]
            {
                return Err(format!(
                    "permission denied writing {}: {e}",
                    link_path.display()
                ));
            }
        }
        Err(e) => {
            return Err(format!("could not create {}: {e}", link_path.display()));
        }
    };

    let updated_rc = ensure_dir_in_shell_path(&abs_dir)?;
    Ok(InstallOutcome {
        dir: abs_dir,
        link_path,
        target,
        updated_rc,
        used_admin,
    })
}

/// Removes `<dir>/rewind` (only if it is a symlink owned by Rewind VM) and
/// strips any matching `# Added by Rewind VM` line for `<dir>` from the user's
/// shell rc file.
#[cfg(not(target_family = "wasm"))]
pub fn uninstall_cli(dir: &Path, bundled_cli: &Path) -> Result<UninstallOutcome, String> {
    let abs_dir = resolve_install_dir(dir)?;
    let link_path = abs_dir.join("rewind");
    let removed_link = match std::fs::symlink_metadata(&link_path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            let target = std::fs::read_link(&link_path).map_err(|e| {
                format!("could not read symlink {}: {e}", link_path.display())
            })?;
            if !paths_match(&target, bundled_cli) && !is_rewind_bundle_target(&target) {
                return Err(format!(
                    "{} points to {} (not managed by Rewind VM); refusing to remove it",
                    link_path.display(),
                    target.display()
                ));
            }
            match std::fs::remove_file(&link_path) {
                Ok(()) => Some(link_path),
                Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                    #[cfg(target_os = "macos")]
                    {
                        remove_symlink_macos_admin(&link_path, &target)?;
                        Some(link_path)
                    }
                    #[cfg(not(target_os = "macos"))]
                    {
                        return Err(format!(
                            "permission denied removing {}: {e}",
                            link_path.display()
                        ));
                    }
                }
                Err(e) => {
                    return Err(format!("could not remove {}: {e}", link_path.display()));
                }
            }
        }
        Ok(_) => {
            return Err(format!(
                "{} is not a symlink; refusing to delete it",
                link_path.display()
            ));
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => {
            return Err(format!("could not inspect {}: {e}", link_path.display()));
        }
    };

    // Only touch the shell profile if we actually removed a managed link in
    // `abs_dir`, and only remove a managed PATH line that belongs to `abs_dir`.
    let cleaned_rc = if removed_link.is_some() {
        remove_dir_from_shell_path(&abs_dir)?
    } else {
        None
    };
    Ok(UninstallOutcome {
        removed_link,
        cleaned_rc,
    })
}

#[cfg(target_family = "wasm")]
pub fn install_cli(_dir: &Path, _bundled_cli: &Path) -> Result<InstallOutcome, String> {
    Err("CLI installation is only available in the desktop app".into())
}

#[cfg(target_family = "wasm")]
pub fn uninstall_cli(_dir: &Path, _bundled_cli: &Path) -> Result<UninstallOutcome, String> {
    Err("CLI uninstallation is only available in the desktop app".into())
}

fn paths_match(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => false,
    }
}

#[cfg(not(target_family = "wasm"))]
fn create_symlink_direct(dir: &Path, link_path: &Path, target: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    match std::os::unix::fs::symlink(target, link_path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            let meta = std::fs::symlink_metadata(link_path)?;
            if !meta.file_type().is_symlink() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    "destination exists and is not a symlink",
                ));
            }
            std::fs::remove_file(link_path)?;
            std::os::unix::fs::symlink(target, link_path)
        }
        Err(e) => Err(e),
    }
}

#[cfg(target_os = "macos")]
fn create_symlink_macos_admin(dir: &Path, link_path: &Path, target: &Path) -> Result<(), String> {
    // Re-check inside the elevated command right before replacing so a regular
    // file created while the authorization prompt was pending is never deleted,
    // and never follow an existing symlink-to-directory.
    let q_dir = shell_quote(&dir.display().to_string());
    let q_link = shell_quote(&link_path.display().to_string());
    let q_target = shell_quote(&target.display().to_string());
    let shell_cmd = format!(
        "mkdir -p {q_dir} && if [ -L {q_link} ]; then rm {q_link}; elif [ -e {q_link} ]; then echo 'destination exists and is not a symlink' >&2; exit 1; fi && ln -s {q_target} {q_link}"
    );
    run_macos_admin_shell(&shell_cmd)
}

#[cfg(target_os = "macos")]
fn remove_symlink_macos_admin(link_path: &Path, expected_target: &Path) -> Result<(), String> {
    let q_link = shell_quote(&link_path.display().to_string());
    let q_target = shell_quote(&expected_target.display().to_string());
    let shell_cmd = format!(
        "if [ ! -L {q_link} ]; then echo 'destination is not a symlink' >&2; exit 1; fi && if [ \"$(readlink {q_link})\" != {q_target} ]; then echo 'symlink target changed during authorization' >&2; exit 1; fi && rm {q_link}"
    );
    run_macos_admin_shell(&shell_cmd)
}

#[cfg(target_os = "macos")]
fn run_macos_admin_shell(shell_cmd: &str) -> Result<(), String> {
    let escaped = applescript_escape(shell_cmd);
    let script = format!("do shell script \"{escaped}\" with administrator privileges");
    let out = std::process::Command::new("osascript")
        .args(["-e", &script])
        .output()
        .map_err(|e| format!("failed to run osascript: {e}"))?;
    if out.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
    if stderr.contains("User canceled") || stderr.contains("-128") {
        return Err("administrator authorization was canceled".into());
    }
    Err(if stderr.is_empty() {
        format!("osascript exited with {}", out.status)
    } else {
        stderr
    })
}

#[cfg(any(target_os = "macos", test))]
fn applescript_escape(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

/// Which shell profile file to update for the user's login shell.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ShellKind {
    Zsh,
    Bash,
    Fish,
    Posix,
}

fn detect_shell(shell_env: Option<&str>, home: &Path) -> (ShellKind, PathBuf) {
    let name = shell_env
        .and_then(|s| Path::new(s).file_name())
        .and_then(|n| n.to_str())
        .unwrap_or("zsh");
    match name {
        "zsh" => (ShellKind::Zsh, home.join(".zshrc")),
        "bash" => {
            // Respect Bash's login-file lookup order so we never create
            // `.bash_profile` and silently shadow an existing `.bash_login` or `.profile`.
            for candidate in [".bash_profile", ".bash_login", ".profile"] {
                let p = home.join(candidate);
                if p.exists() {
                    return (ShellKind::Bash, p);
                }
            }
            if cfg!(target_os = "macos") {
                (ShellKind::Bash, home.join(".bash_profile"))
            } else {
                (ShellKind::Bash, home.join(".bashrc"))
            }
        }
        "fish" => (ShellKind::Fish, home.join(".config/fish/config.fish")),
        _ => (ShellKind::Posix, home.join(".profile")),
    }
}

fn is_system_default_path(dir: &Path) -> bool {
    let s = dir.to_string_lossy();
    let trimmed = s.trim_end_matches('/');
    if SYSTEM_PATHS.contains(&trimmed) {
        return true;
    }
    if let Ok(etc_paths) = std::fs::read_to_string("/etc/paths")
        && etc_paths
            .lines()
            .any(|l| l.trim().trim_end_matches('/') == trimmed)
    {
        return true;
    }
    false
}

/// True when `s` has no characters that carry special meaning inside double quotes.
fn is_safe_in_double_quotes(s: &str) -> bool {
    !s.chars()
        .any(|c| matches!(c, '$' | '`' | '"' | '\\' | '\n' | '\r' | '\0'))
}

fn validate_path_for_shell(kind: ShellKind, dir_str: &str) -> Result<(), String> {
    if dir_str.contains('\n') || dir_str.contains('\r') || dir_str.contains('\0') {
        return Err("install directory path cannot contain newlines or NUL bytes".into());
    }
    if !matches!(kind, ShellKind::Fish) && dir_str.contains(':') {
        return Err(format!(
            "cannot add {dir_str} to POSIX PATH because it contains ':'"
        ));
    }
    Ok(())
}

/// Formats `dir` as a shell-safe PATH expression for `kind`.
fn format_path_line(kind: ShellKind, dir: &Path, home: &Path) -> Result<String, String> {
    let abs = dir.display().to_string();
    validate_path_for_shell(kind, &abs)?;

    let rel_under_home = dir
        .strip_prefix(home)
        .ok()
        .map(|r| r.display().to_string());

    match kind {
        ShellKind::Fish => {
            // `--path` adds to PATH for the shell session without mutating
            // universal `fish_user_paths`, so uninstalling cleanly removes it.
            let arg = match rel_under_home {
                Some(ref rel) if rel.is_empty() => "\"$HOME\"".to_string(),
                Some(ref rel) if is_safe_in_double_quotes(rel) => {
                    format!("\"$HOME/{rel}\"")
                }
                Some(ref rel) => format!("\"$HOME\"{}", fish_quote(&format!("/{rel}"))),
                None => fish_quote(&abs),
            };
            Ok(format!("fish_add_path --path {arg} {RC_MARKER}"))
        }
        ShellKind::Zsh | ShellKind::Bash | ShellKind::Posix => {
            let expr = match rel_under_home {
                Some(ref rel) if rel.is_empty() => "\"$HOME:$PATH\"".to_string(),
                Some(ref rel) if is_safe_in_double_quotes(rel) => {
                    format!("\"$HOME/{rel}:$PATH\"")
                }
                Some(ref rel) => {
                    format!("\"$HOME\"{}: \"$PATH\"", shell_quote(&format!("/{rel}")))
                        .replace(": \"$PATH\"", ":\"$PATH\"")
                }
                None => format!("{}:\"$PATH\"", shell_quote(&abs)),
            };
            Ok(format!("export PATH={expr} {RC_MARKER}"))
        }
    }
}

/// Returns candidate spellings of `dir` as they commonly appear in shell rc files.
fn path_candidates(dir: &Path, home: &Path) -> Vec<String> {
    let abs = dir.display().to_string().trim_end_matches('/').to_string();
    let mut out = vec![abs];
    if let Ok(rel) = dir.strip_prefix(home) {
        let rel_s = rel.display().to_string();
        let rel_s = rel_s.trim_end_matches('/');
        if rel_s.is_empty() {
            out.push("$HOME".into());
            out.push("${HOME}".into());
            out.push("~".into());
        } else {
            out.push(format!("$HOME/{rel_s}"));
            out.push(format!("${{HOME}}/{rel_s}"));
            out.push(format!("~/{rel_s}"));
        }
    }
    out
}

/// Checks whether a single non-comment, non-managed rc line actually exports
/// `dir` onto `PATH` (avoiding false positives like `$HOME/.local/bin-tools` or
/// invoking a binary inside `dir`).
fn line_exports_path_dir(kind: ShellKind, raw_line: &str, dir: &Path, home: &Path) -> bool {
    let trimmed = raw_line.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.contains(RC_MARKER) {
        return false;
    }
    let candidates = path_candidates(dir, home);
    let matches_candidate = |tok: &str| {
        let clean = tok
            .trim()
            .trim_matches(|c| c == '"' || c == '\'' || c == ';')
            .trim_end_matches('/');
        candidates.iter().any(|c| c == clean)
    };

    match kind {
        ShellKind::Fish => {
            let tokens: Vec<&str> = trimmed.split_whitespace().collect();
            let is_path_cmd = match tokens.first().copied() {
                Some("fish_add_path") => true,
                Some("set") => tokens.iter().any(|t| *t == "PATH" || *t == "fish_user_paths"),
                _ => false,
            };
            if !is_path_cmd {
                return false;
            }
            tokens.iter().skip(1).any(|t| matches_candidate(t))
        }
        ShellKind::Zsh | ShellKind::Bash | ShellKind::Posix => {
            // Match `export PATH=...`, `PATH=...`, or zsh `path=(...)`.
            let rest = if let Some(r) = trimmed.strip_prefix("export") {
                let r = r.trim_start();
                r.strip_prefix("PATH=").map(|val| (val, ':'))
            } else if let Some(val) = trimmed.strip_prefix("PATH=") {
                Some((val, ':'))
            } else if matches!(kind, ShellKind::Zsh)
                && let Some(val) = trimmed.strip_prefix("path=(").or_else(|| trimmed.strip_prefix("path+=("))
            {
                Some((val.trim_end_matches(')'), ' '))
            } else {
                None
            };

            let Some((rhs, sep)) = rest else {
                return false;
            };
            // Strip any trailing inline comment separated by whitespace.
            let rhs = rhs.split(" #").next().unwrap_or(rhs).trim();
            if sep == ':' {
                // Unwrap outer quotes around the full PATH assignment value if present.
                let unquoted = rhs
                    .strip_prefix('"')
                    .and_then(|s| s.strip_suffix('"'))
                    .or_else(|| rhs.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))
                    .unwrap_or(rhs);
                unquoted.split(':').any(matches_candidate)
            } else {
                rhs.split_whitespace().any(matches_candidate)
            }
        }
    }
}

/// Ensures `dir` is exported in the user's shell rc file (unless `dir` is a
/// macOS system default path or already exported in the rc file).
#[cfg(not(target_family = "wasm"))]
fn ensure_dir_in_shell_path(dir: &Path) -> Result<Option<PathBuf>, String> {
    if is_system_default_path(dir) {
        return Ok(None);
    }
    let Some(home) = std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
    else {
        return Ok(None);
    };
    let shell_env = std::env::var("SHELL").ok();
    let (kind, rc_path) = detect_shell(shell_env.as_deref(), &home);
    ensure_dir_in_rc_file(kind, &rc_path, dir, &home)
}

fn read_rc_or_empty(rc_path: &Path) -> Result<String, String> {
    match std::fs::read_to_string(rc_path) {
        Ok(s) => Ok(s),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(format!("could not read {}: {e}", rc_path.display())),
    }
}

fn ensure_dir_in_rc_file(
    kind: ShellKind,
    rc_path: &Path,
    dir: &Path,
    home: &Path,
) -> Result<Option<PathBuf>, String> {
    let existing = read_rc_or_empty(rc_path)?;
    let line = format_path_line(kind, dir, home)?;

    // Already managed by us for this exact directory?
    if existing.lines().any(|l| l.trim() == line) {
        return Ok(None);
    }

    let already_present = existing
        .lines()
        .any(|raw| line_exports_path_dir(kind, raw, dir, home));

    // Replace any previous Rewind VM managed PATH line if user moved the CLI.
    let mut kept: Vec<&str> = existing
        .lines()
        .filter(|l| !l.contains(RC_MARKER))
        .collect();
    if !already_present {
        kept.push(&line);
    }

    let mut updated = kept.join("\n");
    if !updated.is_empty() {
        updated.push('\n');
    }

    if updated == existing {
        return Ok(None);
    }

    if let Some(parent) = rc_path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("could not create {}: {e}", parent.display()))?;
    }
    std::fs::write(rc_path, updated)
        .map_err(|e| format!("could not update {}: {e}", rc_path.display()))?;
    Ok(Some(rc_path.to_path_buf()))
}

#[cfg(not(target_family = "wasm"))]
fn remove_dir_from_shell_path(dir: &Path) -> Result<Option<PathBuf>, String> {
    let Some(home) = std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
    else {
        return Ok(None);
    };
    let shell_env = std::env::var("SHELL").ok();
    let (kind, rc_path) = detect_shell(shell_env.as_deref(), &home);
    remove_marker_for_dir_from_rc_file(kind, &rc_path, dir, &home)
}

/// Removes the `# Added by Rewind VM` line from `rc_path` only if it matches
/// `dir`, preserving managed entries for other directories and propagating read
/// errors.
fn remove_marker_for_dir_from_rc_file(
    kind: ShellKind,
    rc_path: &Path,
    dir: &Path,
    home: &Path,
) -> Result<Option<PathBuf>, String> {
    let existing = match std::fs::read_to_string(rc_path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("could not read {}: {e}", rc_path.display())),
    };
    if !existing.contains(RC_MARKER) {
        return Ok(None);
    }
    let expected = format_path_line(kind, dir, home)?;
    // Also recognize the legacy unflagged Fish line so upgrades clean up cleanly.
    let legacy_fish = if kind == ShellKind::Fish {
        expected.replacen("fish_add_path --path ", "fish_add_path ", 1)
    } else {
        String::new()
    };

    let mut removed_any = false;
    let kept: Vec<&str> = existing
        .lines()
        .filter(|l| {
            let t = l.trim();
            if t == expected || (!legacy_fish.is_empty() && t == legacy_fish) {
                removed_any = true;
                false
            } else {
                true
            }
        })
        .collect();
    if !removed_any {
        return Ok(None);
    }
    let mut updated = kept.join("\n");
    if !updated.is_empty() {
        updated.push('\n');
    }
    std::fs::write(rc_path, updated)
        .map_err(|e| format!("could not update {}: {e}", rc_path.display()))?;
    Ok(Some(rc_path.to_path_buf()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_root(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "rewind-cli-install-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn rc_file_update_is_idempotent_and_reversible() {
        let root = temp_root("idempotent");
        let home = root.join("home");
        let bin_dir = home.join(".local/bin");
        let rc = home.join(".zshrc");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(&rc, "export EDITOR=vim\n").unwrap();

        let added = ensure_dir_in_rc_file(ShellKind::Zsh, &rc, &bin_dir, &home).unwrap();
        assert_eq!(added.as_deref(), Some(rc.as_path()));
        let content = std::fs::read_to_string(&rc).unwrap();
        assert!(content.contains("export PATH=\"$HOME/.local/bin:$PATH\" # Added by Rewind VM"));

        let again = ensure_dir_in_rc_file(ShellKind::Zsh, &rc, &bin_dir, &home).unwrap();
        assert_eq!(again, None);

        let custom = home.join("my tools/bin");
        let moved = ensure_dir_in_rc_file(ShellKind::Zsh, &rc, &custom, &home).unwrap();
        assert_eq!(moved.as_deref(), Some(rc.as_path()));
        let content = std::fs::read_to_string(&rc).unwrap();
        assert_eq!(content.matches(RC_MARKER).count(), 1);
        assert!(content.contains("export PATH=\"$HOME/my tools/bin:$PATH\" # Added by Rewind VM"));

        // Removing with a non-matching directory leaves the managed line intact.
        let wrong = remove_marker_for_dir_from_rc_file(ShellKind::Zsh, &rc, &bin_dir, &home).unwrap();
        assert_eq!(wrong, None);
        assert!(std::fs::read_to_string(&rc).unwrap().contains(RC_MARKER));

        // Removing with the matching directory strips only our line.
        let removed = remove_marker_for_dir_from_rc_file(ShellKind::Zsh, &rc, &custom, &home).unwrap();
        assert_eq!(removed.as_deref(), Some(rc.as_path()));
        assert_eq!(std::fs::read_to_string(&rc).unwrap(), "export EDITOR=vim\n");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn non_utf8_profile_is_never_truncated() {
        let root = temp_root("non-utf8");
        let home = root.join("home");
        let rc = home.join(".zshrc");
        std::fs::create_dir_all(&home).unwrap();
        let original = b"export EDITOR=vim\n# \xff invalid utf8\n";
        std::fs::write(&rc, original).unwrap();

        let err = ensure_dir_in_rc_file(ShellKind::Zsh, &rc, &home.join(".local/bin"), &home)
            .unwrap_err();
        assert!(err.contains("could not read"), "unexpected err: {err}");
        assert_eq!(std::fs::read(&rc).unwrap(), original);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn special_chars_in_dir_are_shell_quoted_literally() {
        let home = Path::new("/Users/alice");
        let dollar_dir = home.join("my $dir/bin");
        let line = format_path_line(ShellKind::Zsh, &dollar_dir, home).unwrap();
        assert_eq!(
            line,
            "export PATH=\"$HOME\"'/my $dir/bin':\"$PATH\" # Added by Rewind VM"
        );

        let quote_dir = Path::new("/opt/O'Brien/bin");
        let line = format_path_line(ShellKind::Bash, quote_dir, home).unwrap();
        assert_eq!(
            line,
            "export PATH='/opt/O'\\''Brien/bin':\"$PATH\" # Added by Rewind VM"
        );

        let fish_line = format_path_line(ShellKind::Fish, &dollar_dir, home).unwrap();
        assert_eq!(
            fish_line,
            "fish_add_path --path \"$HOME\"'/my $dir/bin' # Added by Rewind VM"
        );

        // Colons in POSIX PATH entries are rejected.
        assert!(format_path_line(ShellKind::Zsh, Path::new("/tmp/a:b"), home).is_err());
    }

    #[test]
    fn path_detection_ignores_substrings_and_unrelated_commands() {
        let root = temp_root("path-detect");
        let home = root.join("home");
        let bin_dir = home.join(".local/bin");
        let rc = home.join(".zshrc");
        std::fs::create_dir_all(&home).unwrap();

        // Substring prefix and command invocation must NOT suppress PATH update.
        std::fs::write(
            &rc,
            "export PATH=\"$HOME/.local/bin-tools:$PATH\"\n$HOME/.local/bin/some-tool --init\n",
        )
        .unwrap();
        let added = ensure_dir_in_rc_file(ShellKind::Zsh, &rc, &bin_dir, &home).unwrap();
        assert_eq!(added.as_deref(), Some(rc.as_path()));

        // Exact PATH entry IS recognized and not duplicated.
        std::fs::write(&rc, "export PATH=\"$HOME/.local/bin:$PATH\"\n").unwrap();
        let added = ensure_dir_in_rc_file(ShellKind::Zsh, &rc, &bin_dir, &home).unwrap();
        assert_eq!(added, None);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn bash_respects_existing_profile_without_shadowing() {
        let root = temp_root("bash-profile");
        let home = root.join("home");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(home.join(".profile"), "export FOO=1\n").unwrap();

        let (kind, path) = detect_shell(Some("/bin/bash"), &home);
        assert_eq!(kind, ShellKind::Bash);
        assert_eq!(path, home.join(".profile"));

        std::fs::write(home.join(".bash_login"), "export BAR=1\n").unwrap();
        let (_, path) = detect_shell(Some("/bin/bash"), &home);
        assert_eq!(path, home.join(".bash_login"));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn uninstall_refuses_foreign_symlink() {
        let root = temp_root("foreign-link");
        let bin_dir = root.join("bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let foreign = root.join("homebrew/bin/rewind");
        let bundled = root.join("Rewind VM.app/Contents/MacOS/rewind");
        std::fs::create_dir_all(foreign.parent().unwrap()).unwrap();
        std::fs::create_dir_all(bundled.parent().unwrap()).unwrap();
        std::fs::write(&foreign, b"").unwrap();
        std::fs::write(&bundled, b"").unwrap();

        let link = bin_dir.join("rewind");
        std::os::unix::fs::symlink(&foreign, &link).unwrap();

        let err = uninstall_cli(&bin_dir, &bundled).unwrap_err();
        assert!(err.contains("not managed by Rewind VM"), "unexpected: {err}");
        assert!(std::fs::symlink_metadata(&link).is_ok());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn applescript_and_shell_escaping_handles_spaces_and_quotes() {
        assert_eq!(
            shell_quote("/Applications/Rewind VM.app/Contents/MacOS/rewind"),
            "'/Applications/Rewind VM.app/Contents/MacOS/rewind'"
        );
        assert_eq!(
            shell_quote("/Users/O'Brien/rewind.sock"),
            "'/Users/O'\\''Brien/rewind.sock'"
        );
        assert_eq!(
            applescript_escape("ln -sf \"a\\b\""),
            "ln -sf \\\"a\\\\b\\\""
        );
    }
}
