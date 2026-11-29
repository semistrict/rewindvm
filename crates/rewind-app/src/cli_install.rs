//! Installs or uninstalls a symlink to the bundled `rewind` CLI in a directory
//! (such as `~/.local/bin`, `/usr/local/bin`, or any user-chosen folder) and
//! ensures that directory is on the user's shell `PATH`, similar to VS Code's
//! "Install 'code' command in PATH".

use std::fs::OpenOptions;
use std::io::Write as _;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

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

/// Resolves a symlink target returned by `read_link` relative to `link_path`'s
/// parent directory when the stored target is relative.
fn resolve_link_target(link_path: &Path, raw_target: &Path) -> PathBuf {
    if raw_target.is_absolute() {
        raw_target.to_path_buf()
    } else {
        link_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
            .join(raw_target)
    }
}

/// Returns true when `path` points to a `rewind` binary inside a `Rewind VM.app`
/// or `Rewind.app` macOS application bundle.
pub fn is_rewind_bundle_target(path: &Path) -> bool {
    let check = |p: &Path| {
        let mut comps = p.components().rev();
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
            && matches!(bundle.to_str(), Some("Rewind VM.app") | Some("Rewind.app"))
    };
    if check(path) {
        return true;
    }
    std::fs::canonicalize(path).is_ok_and(|c| check(&c))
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
    let raw_target = std::fs::read_link(&link_path).unwrap_or_default();
    let resolved_target = resolve_link_target(&link_path, &raw_target);
    let matches_bundled = paths_match(&resolved_target, bundled_cli);
    let owned_by_rewind = matches_bundled || is_rewind_bundle_target(&resolved_target);
    InstallState::Installed {
        link_path,
        target: resolved_target,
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

/// Resolves a possibly-relative install directory into an absolute path while
/// preserving OS symlink traversal semantics for `..` components.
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
    Ok(resolve_preserving_symlinks(&abs))
}

/// Walks `abs` component by component, canonicalizing existing prefixes before
/// applying `..` so `symlink/../bin` resolves relative to the symlink's target
/// directory just like the OS filesystem does.
fn resolve_preserving_symlinks(abs: &Path) -> PathBuf {
    let mut cur = PathBuf::new();
    for comp in abs.components() {
        match comp {
            Component::Prefix(p) => cur.push(p.as_os_str()),
            Component::RootDir => cur.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if let Ok(canon) = std::fs::canonicalize(&cur) {
                    cur = canon;
                }
                cur.pop();
            }
            Component::Normal(seg) => {
                cur.push(seg);
            }
        }
    }
    cur
}

/// Installs `<dir>/rewind -> bundled_cli` and ensures `<dir>` is on the user's
/// shell `PATH`. Preflights profile validation before mutating the symlink so
/// profile errors cannot leave the symlink and shell rc out of sync.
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

    // Preflight the shell profile read/format before touching the filesystem
    // symlink so unreadable/invalid profiles fail cleanly with no side effects.
    let rc_plan = plan_shell_path_add(&abs_dir)?;

    let link_path = abs_dir.join("rewind");
    let existing_raw_target = match std::fs::symlink_metadata(&link_path) {
        Ok(meta) if !meta.file_type().is_symlink() => {
            return Err(format!(
                "{} already exists and is not a symlink; remove or move it first",
                link_path.display()
            ));
        }
        Ok(_) => Some(
            std::fs::read_link(&link_path)
                .map_err(|e| format!("could not read {}: {e}", link_path.display()))?,
        ),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => {
            return Err(format!("could not inspect {}: {e}", link_path.display()));
        }
    };

    let used_admin = match create_symlink_direct(
        &abs_dir,
        &link_path,
        &target,
        existing_raw_target.as_deref(),
    ) {
        Ok(()) => false,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            return Err(format!(
                "{} already exists and changed or is not a symlink; remove or move it first",
                link_path.display()
            ));
        }
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            #[cfg(target_os = "macos")]
            {
                create_symlink_macos_admin(
                    &abs_dir,
                    &link_path,
                    &target,
                    existing_raw_target.as_deref(),
                )?;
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

    let updated_rc = match apply_shell_path_plan(rc_plan) {
        Ok(rc) => rc,
        Err(err) => {
            // Roll back a newly-created symlink if writing the profile failed.
            if existing_raw_target.is_none() && !used_admin {
                let _ = std::fs::remove_file(&link_path);
            }
            return Err(err);
        }
    };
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

    // Preflight profile removal BEFORE removing the symlink so a profile read
    // error never leaves the link removed while keeping the stale PATH line.
    let rc_plan = plan_shell_path_remove(&abs_dir)?;

    let removed_link = match std::fs::symlink_metadata(&link_path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            let raw_target = std::fs::read_link(&link_path).map_err(|e| {
                format!("could not read symlink {}: {e}", link_path.display())
            })?;
            let resolved_target = resolve_link_target(&link_path, &raw_target);
            if !paths_match(&resolved_target, bundled_cli)
                && !is_rewind_bundle_target(&resolved_target)
            {
                return Err(format!(
                    "{} points to {} (not managed by Rewind VM); refusing to remove it",
                    link_path.display(),
                    resolved_target.display()
                ));
            }
            match remove_symlink_direct(&link_path, &raw_target) {
                Ok(()) => Some(link_path),
                Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                    #[cfg(target_os = "macos")]
                    {
                        remove_symlink_macos_admin(&link_path, &raw_target)?;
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

    // Only apply the exact-directory managed PATH cleanup when we removed our
    // symlink OR when no symlink exists at `abs_dir` (allowing clean retries of
    // a previously interrupted uninstall without touching any other directory's
    // PATH entry).
    let cleaned_rc = apply_shell_path_plan(rc_plan)?;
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
fn create_symlink_direct(
    dir: &Path,
    link_path: &Path,
    target: &Path,
    expected_existing_raw: Option<&Path>,
) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    match std::os::unix::fs::symlink(target, link_path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            let Some(expected_raw) = expected_existing_raw else {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    "destination appeared while installing",
                ));
            };
            let meta = std::fs::symlink_metadata(link_path)?;
            if !meta.file_type().is_symlink() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    "destination exists and is not a symlink",
                ));
            }
            let current_raw = std::fs::read_link(link_path)?;
            if current_raw != expected_raw {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    "destination symlink changed while installing",
                ));
            }
            // Atomically replace via a unique staging symlink in `dir`.
            static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
            let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let tmp_link = dir.join(format!(".rewind.link.{}.{seq}", std::process::id()));
            std::os::unix::fs::symlink(target, &tmp_link)?;
            if let Err(err) = std::fs::rename(&tmp_link, link_path) {
                let _ = std::fs::remove_file(&tmp_link);
                return Err(err);
            }
            Ok(())
        }
        Err(e) => Err(e),
    }
}

#[cfg(not(target_family = "wasm"))]
fn remove_symlink_direct(link_path: &Path, expected_raw: &Path) -> std::io::Result<()> {
    let meta = std::fs::symlink_metadata(link_path)?;
    if !meta.file_type().is_symlink() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "destination is no longer a symlink",
        ));
    }
    let current_raw = std::fs::read_link(link_path)?;
    if current_raw != expected_raw {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "symlink target changed before removal",
        ));
    }
    std::fs::remove_file(link_path)
}

#[cfg(target_os = "macos")]
fn create_symlink_macos_admin(
    dir: &Path,
    link_path: &Path,
    target: &Path,
    expected_existing_raw: Option<&Path>,
) -> Result<(), String> {
    let q_dir = shell_quote(&dir.display().to_string());
    let q_link = shell_quote(&link_path.display().to_string());
    let q_target = shell_quote(&target.display().to_string());
    let shell_cmd = match expected_existing_raw {
        None => {
            // Fresh install: strictly refuse if anything appeared while waiting
            // for admin authorization (no rm, no ln -f).
            format!(
                "mkdir -p {q_dir} && if [ -e {q_link} ] || [ -L {q_link} ]; then echo 'destination appeared during authorization' >&2; exit 1; fi && ln -s {q_target} {q_link}"
            )
        }
        Some(expected_raw) => {
            // Replacement: re-verify the exact pre-validated symlink target
            // right before atomic rename, refusing if it changed to a real file
            // or a different symlink.
            let q_expected = shell_quote(&expected_raw.display().to_string());
            let tmp_name = format!(
                "{}/.rewind.link.{}",
                dir.display(),
                std::process::id()
            );
            let q_tmp = shell_quote(&tmp_name);
            format!(
                "mkdir -p {q_dir} && if [ ! -L {q_link} ]; then echo 'destination is no longer a symlink' >&2; exit 1; fi && if [ \"$(readlink {q_link})\" != {q_expected} ]; then echo 'symlink target changed during authorization' >&2; exit 1; fi && rm -f {q_tmp} && ln -s {q_target} {q_tmp} && mv -f {q_tmp} {q_link}"
            )
        }
    };
    run_macos_admin_shell(&shell_cmd)
}

#[cfg(target_os = "macos")]
fn remove_symlink_macos_admin(link_path: &Path, expected_raw: &Path) -> Result<(), String> {
    let q_link = shell_quote(&link_path.display().to_string());
    let q_expected = shell_quote(&expected_raw.display().to_string());
    let shell_cmd = format!(
        "if [ ! -L {q_link} ]; then echo 'destination is not a symlink' >&2; exit 1; fi && if [ \"$(readlink {q_link})\" != {q_expected} ]; then echo 'symlink target changed during authorization' >&2; exit 1; fi && rm {q_link}"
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

fn detect_shell(
    shell_env: Option<&str>,
    home: &Path,
    zdotdir: Option<&Path>,
    xdg_config_home: Option<&Path>,
) -> (ShellKind, PathBuf) {
    let name = shell_env
        .and_then(|s| Path::new(s).file_name())
        .and_then(|n| n.to_str())
        .unwrap_or("zsh");
    match name {
        "zsh" => (ShellKind::Zsh, zdotdir.unwrap_or(home).join(".zshrc")),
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
        "fish" => {
            let base = xdg_config_home
                .map(Path::to_path_buf)
                .unwrap_or_else(|| home.join(".config"));
            (ShellKind::Fish, base.join("fish/config.fish"))
        }
        _ => (ShellKind::Posix, home.join(".profile")),
    }
}

fn detect_shell_from_env(home: &Path) -> (ShellKind, PathBuf) {
    let shell_env = std::env::var("SHELL").ok();
    let zdotdir = std::env::var_os("ZDOTDIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    let xdg_config = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    detect_shell(
        shell_env.as_deref(),
        home,
        zdotdir.as_deref(),
        xdg_config.as_deref(),
    )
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

/// Returns true only for complete PATH statements written by Rewind VM, never
/// for user comments or unrelated commands mentioning `# Added by Rewind VM`.
fn is_managed_path_line(line: &str) -> bool {
    let t = line.trim();
    t.ends_with(RC_MARKER) && (t.starts_with("export PATH=") || t.starts_with("fish_add_path "))
}

/// Strips a trailing `# ...` shell comment outside single or double quotes.
fn strip_shell_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    for (i, &b) in bytes.iter().enumerate() {
        if escaped {
            escaped = false;
            continue;
        }
        if !in_single && b == b'\\' {
            escaped = true;
            continue;
        }
        if !in_double && b == b'\'' {
            in_single = !in_single;
            continue;
        }
        if !in_single && b == b'"' {
            in_double = !in_double;
            continue;
        }
        if !in_single && !in_double && b == b'#' && (i == 0 || bytes[i - 1].is_ascii_whitespace()) {
            return &line[..i];
        }
    }
    line
}

/// Evaluates a single shell token's path value taking quote expansion rules
/// into account (`'$HOME'` stays literal; `"$HOME"` and unquoted `$HOME` expand;
/// unquoted `~` expands).
fn expand_shell_path_token(raw_tok: &str, home_str: &str) -> Option<String> {
    let tok = raw_tok.trim().trim_end_matches(';');
    if tok.is_empty() {
        return None;
    }
    let (body, allow_var, allow_tilde) = if let Some(inner) = tok.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')) {
        (inner, false, false)
    } else if let Some(inner) = tok.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        (inner, true, false)
    } else {
        (tok, true, true)
    };
    let mut s = body.to_string();
    if allow_tilde {
        if s == "~" {
            s = home_str.to_string();
        } else if let Some(rest) = s.strip_prefix("~/") {
            s = format!("{home_str}/{rest}");
        }
    }
    if allow_var {
        s = s
            .replace("${HOME}", home_str)
            .replace("$HOME", home_str);
    }
    Some(s.trim_end_matches('/').to_string())
}

/// Checks whether a single non-comment, non-managed rc line actually exports
/// `dir` onto `PATH`, honoring shell comments and single- vs double-quote
/// expansion rules.
fn line_exports_path_dir(kind: ShellKind, raw_line: &str, dir: &Path, home: &Path) -> bool {
    let trimmed = raw_line.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') || is_managed_path_line(trimmed) {
        return false;
    }
    let code = strip_shell_comment(trimmed).trim();
    if code.is_empty() {
        return false;
    }
    let target_abs = dir.display().to_string().trim_end_matches('/').to_string();
    let home_str = home.display().to_string().trim_end_matches('/').to_string();

    match kind {
        ShellKind::Fish => {
            let tokens: Vec<&str> = code.split_whitespace().collect();
            let args: &[&str] = match tokens.first().copied() {
                Some("fish_add_path") => &tokens[1..],
                Some("set") => {
                    // Find the first non-flag token; it must be `PATH` or `fish_user_paths`.
                    let Some(var_idx) = tokens
                        .iter()
                        .enumerate()
                        .skip(1)
                        .find(|(_, t)| !t.starts_with('-'))
                        .map(|(i, _)| i)
                    else {
                        return false;
                    };
                    if !matches!(tokens[var_idx], "PATH" | "fish_user_paths") {
                        return false;
                    }
                    &tokens[var_idx + 1..]
                }
                _ => return false,
            };
            args.iter()
                .filter(|t| !t.starts_with('-'))
                .filter_map(|t| expand_shell_path_token(t, &home_str))
                .any(|expanded| expanded == target_abs)
        }
        ShellKind::Zsh | ShellKind::Bash | ShellKind::Posix => {
            let rest = if let Some(r) = code.strip_prefix("export") {
                let r = r.trim_start();
                r.strip_prefix("PATH=").map(|val| (val, ':'))
            } else if let Some(val) = code.strip_prefix("PATH=") {
                Some((val, ':'))
            } else if matches!(kind, ShellKind::Zsh)
                && let Some(val) = code
                    .strip_prefix("path=(")
                    .or_else(|| code.strip_prefix("path+=("))
            {
                Some((val.trim_end_matches(')'), ' '))
            } else {
                None
            };

            let Some((rhs, sep)) = rest else {
                return false;
            };
            let rhs = rhs.trim();
            if sep == ':' {
                // Determine quote mode wrapping the whole PATH value, if any.
                let (inner, whole_single, whole_double) =
                    if let Some(s) = rhs.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')) {
                        (s, true, false)
                    } else if let Some(s) = rhs.strip_prefix('"').and_then(|s| s.strip_suffix('"'))
                    {
                        (s, false, true)
                    } else {
                        (rhs, false, false)
                    };
                inner.split(':').any(|seg| {
                    let evaluated = if whole_single {
                        Some(seg.trim_end_matches('/').to_string())
                    } else if whole_double {
                        Some(
                            seg.replace("${HOME}", &home_str)
                                .replace("$HOME", &home_str)
                                .trim_end_matches('/')
                                .to_string(),
                        )
                    } else {
                        expand_shell_path_token(seg, &home_str)
                    };
                    evaluated.as_deref() == Some(target_abs.as_str())
                })
            } else {
                rhs.split_whitespace()
                    .filter_map(|t| expand_shell_path_token(t, &home_str))
                    .any(|expanded| expanded == target_abs)
            }
        }
    }
}

/// Pre-validated shell rc file update ready to be written atomically.
struct RcUpdatePlan {
    rc_path: PathBuf,
    expected_original: Option<String>,
    updated: String,
}

fn read_rc_opt(rc_path: &Path) -> Result<Option<String>, String> {
    match std::fs::read_to_string(rc_path) {
        Ok(s) => Ok(Some(s)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("could not read {}: {e}", rc_path.display())),
    }
}

#[cfg(not(target_family = "wasm"))]
fn plan_shell_path_add(dir: &Path) -> Result<Option<RcUpdatePlan>, String> {
    if is_system_default_path(dir) {
        return Ok(None);
    }
    let Some(home) = std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
    else {
        return Ok(None);
    };
    let (kind, rc_path) = detect_shell_from_env(&home);
    plan_add_in_rc_file(kind, &rc_path, dir, &home)
}

fn plan_add_in_rc_file(
    kind: ShellKind,
    rc_path: &Path,
    dir: &Path,
    home: &Path,
) -> Result<Option<RcUpdatePlan>, String> {
    let original_opt = read_rc_opt(rc_path)?;
    let existing = original_opt.as_deref().unwrap_or("");
    let line = format_path_line(kind, dir, home)?;

    if existing.lines().any(|l| l.trim() == line) {
        return Ok(None);
    }

    let already_present = existing
        .lines()
        .any(|raw| line_exports_path_dir(kind, raw, dir, home));

    // Replace only complete Rewind VM managed PATH statements (never arbitrary
    // comments or commands that merely mention the marker text).
    let mut kept: Vec<&str> = existing
        .lines()
        .filter(|l| !is_managed_path_line(l))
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

    Ok(Some(RcUpdatePlan {
        rc_path: rc_path.to_path_buf(),
        expected_original: original_opt,
        updated,
    }))
}

#[cfg(not(target_family = "wasm"))]
fn plan_shell_path_remove(dir: &Path) -> Result<Option<RcUpdatePlan>, String> {
    let Some(home) = std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
    else {
        return Ok(None);
    };
    let (kind, rc_path) = detect_shell_from_env(&home);
    plan_remove_in_rc_file(kind, &rc_path, dir, &home)
}

fn plan_remove_in_rc_file(
    kind: ShellKind,
    rc_path: &Path,
    dir: &Path,
    home: &Path,
) -> Result<Option<RcUpdatePlan>, String> {
    let Some(existing) = read_rc_opt(rc_path)? else {
        return Ok(None);
    };
    if !existing.contains(RC_MARKER) {
        return Ok(None);
    }
    let expected = format_path_line(kind, dir, home)?;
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

    Ok(Some(RcUpdatePlan {
        rc_path: rc_path.to_path_buf(),
        expected_original: Some(existing),
        updated,
    }))
}

/// Atomically writes `plan` to disk: preserves existing symlinks (by staging in
/// the symlink target's directory) and file mode, serializes concurrent edits
/// via an advisory lock, detects concurrent external edits, syncs the temp file,
/// and renames into place without ever truncating in place.
fn apply_shell_path_plan(plan: Option<RcUpdatePlan>) -> Result<Option<PathBuf>, String> {
    let Some(plan) = plan else {
        return Ok(None);
    };

    // If `rc_path` is a symlink (e.g. dotfiles repo), write atomically to its
    // resolved target so we preserve the symlink instead of replacing it.
    let target_path = match std::fs::symlink_metadata(&plan.rc_path) {
        Ok(meta) if meta.file_type().is_symlink() => std::fs::canonicalize(&plan.rc_path)
            .unwrap_or_else(|_| {
                std::fs::read_link(&plan.rc_path)
                    .map(|t| resolve_link_target(&plan.rc_path, &t))
                    .unwrap_or_else(|_| plan.rc_path.clone())
            }),
        _ => plan.rc_path.clone(),
    };

    let parent = target_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)
        .map_err(|e| format!("could not create {}: {e}", parent.display()))?;

    #[cfg(unix)]
    let _lock = {
        use std::os::unix::fs::OpenOptionsExt as _;
        let lock_path = parent.join(".rewind-rc.lock");
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&lock_path)
            .map_err(|e| format!("could not lock {}: {e}", lock_path.display()))?;
        file.lock()
            .map_err(|e| format!("could not acquire lock {}: {e}", lock_path.display()))?;
        file
    };

    // Re-read under lock to ensure no concurrent edit happened since preflight.
    let current_opt = read_rc_opt(&target_path)?;
    if current_opt != plan.expected_original {
        return Err(format!(
            "{} changed concurrently while updating PATH; please retry",
            plan.rc_path.display()
        ));
    }

    let existing_perms = std::fs::metadata(&target_path).ok().map(|m| m.permissions());

    static RC_TMP_SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = RC_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(
        ".rewind-rc.{}.{seq}.tmp",
        std::process::id()
    ));

    #[cfg(unix)]
    let mut tmp_file = {
        use std::os::unix::fs::OpenOptionsExt as _;
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o644)
            .open(&tmp_path)
            .map_err(|e| format!("could not create temp file {}: {e}", tmp_path.display()))?
    };
    #[cfg(not(unix))]
    let mut tmp_file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp_path)
        .map_err(|e| format!("could not create temp file {}: {e}", tmp_path.display()))?;

    let write_res = (|| -> Result<(), String> {
        tmp_file
            .write_all(plan.updated.as_bytes())
            .map_err(|e| format!("could not write {}: {e}", tmp_path.display()))?;
        tmp_file
            .sync_all()
            .map_err(|e| format!("could not sync {}: {e}", tmp_path.display()))?;
        if let Some(perms) = existing_perms {
            std::fs::set_permissions(&tmp_path, perms)
                .map_err(|e| format!("could not preserve permissions on {}: {e}", tmp_path.display()))?;
        }
        std::fs::rename(&tmp_path, &target_path)
            .map_err(|e| format!("could not update {}: {e}", target_path.display()))?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }

    Ok(Some(plan.rc_path))
}

#[cfg(test)]
fn ensure_dir_in_rc_file(
    kind: ShellKind,
    rc_path: &Path,
    dir: &Path,
    home: &Path,
) -> Result<Option<PathBuf>, String> {
    apply_shell_path_plan(plan_add_in_rc_file(kind, rc_path, dir, home)?)
}

#[cfg(test)]
fn remove_marker_for_dir_from_rc_file(
    kind: ShellKind,
    rc_path: &Path,
    dir: &Path,
    home: &Path,
) -> Result<Option<PathBuf>, String> {
    apply_shell_path_plan(plan_remove_in_rc_file(kind, rc_path, dir, home)?)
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
        std::fs::write(&rc, "export EDITOR=vim\n# note mentioning # Added by Rewind VM\n").unwrap();

        let added = ensure_dir_in_rc_file(ShellKind::Zsh, &rc, &bin_dir, &home).unwrap();
        assert_eq!(added.as_deref(), Some(rc.as_path()));
        let content = std::fs::read_to_string(&rc).unwrap();
        assert!(content.contains("export PATH=\"$HOME/.local/bin:$PATH\" # Added by Rewind VM"));
        assert!(content.contains("# note mentioning # Added by Rewind VM"));

        let again = ensure_dir_in_rc_file(ShellKind::Zsh, &rc, &bin_dir, &home).unwrap();
        assert_eq!(again, None);

        let custom = home.join("my tools/bin");
        let moved = ensure_dir_in_rc_file(ShellKind::Zsh, &rc, &custom, &home).unwrap();
        assert_eq!(moved.as_deref(), Some(rc.as_path()));
        let content = std::fs::read_to_string(&rc).unwrap();
        // User comment mentioning the marker MUST survive move!
        assert!(content.contains("# note mentioning # Added by Rewind VM"));
        assert!(content.contains("export PATH=\"$HOME/my tools/bin:$PATH\" # Added by Rewind VM"));
        assert!(!content.contains("export PATH=\"$HOME/.local/bin:$PATH\" # Added by Rewind VM"));

        // Removing with a non-matching directory leaves the managed line intact.
        let wrong =
            remove_marker_for_dir_from_rc_file(ShellKind::Zsh, &rc, &bin_dir, &home).unwrap();
        assert_eq!(wrong, None);

        // Removing with the matching directory strips only our line.
        let removed =
            remove_marker_for_dir_from_rc_file(ShellKind::Zsh, &rc, &custom, &home).unwrap();
        assert_eq!(removed.as_deref(), Some(rc.as_path()));
        assert_eq!(
            std::fs::read_to_string(&rc).unwrap(),
            "export EDITOR=vim\n# note mentioning # Added by Rewind VM\n"
        );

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
    fn path_detection_ignores_substrings_comments_and_single_quoted_vars() {
        let root = temp_root("path-detect");
        let home = root.join("home");
        let bin_dir = home.join(".local/bin");
        let rc = home.join(".zshrc");
        std::fs::create_dir_all(&home).unwrap();

        // Substring prefix, command invocation, and single-quoted literal '$HOME'
        // must NOT suppress PATH update.
        std::fs::write(
            &rc,
            "export PATH=\"$HOME/.local/bin-tools:$PATH\"\n\
             export PATH='$HOME/.local/bin:$PATH'\n\
             $HOME/.local/bin/some-tool --init\n",
        )
        .unwrap();
        let added = ensure_dir_in_rc_file(ShellKind::Zsh, &rc, &bin_dir, &home).unwrap();
        assert_eq!(added.as_deref(), Some(rc.as_path()));

        // Fish comment containing the path must NOT suppress PATH update.
        let fish_rc = home.join("config.fish");
        std::fs::write(&fish_rc, "fish_add_path /opt/tools # ~/.local/bin\n").unwrap();
        let added = ensure_dir_in_rc_file(ShellKind::Fish, &fish_rc, &bin_dir, &home).unwrap();
        assert_eq!(added.as_deref(), Some(fish_rc.as_path()));

        // Exact PATH entry IS recognized and not duplicated.
        std::fs::write(&rc, "export PATH=\"$HOME/.local/bin:$PATH\"\n").unwrap();
        let added = ensure_dir_in_rc_file(ShellKind::Zsh, &rc, &bin_dir, &home).unwrap();
        assert_eq!(added, None);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn shell_detection_respects_zdotdir_xdg_and_bash_login_order() {
        let root = temp_root("shell-detect");
        let home = root.join("home");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(home.join(".profile"), "export FOO=1\n").unwrap();

        let (kind, path) = detect_shell(Some("/bin/bash"), &home, None, None);
        assert_eq!(kind, ShellKind::Bash);
        assert_eq!(path, home.join(".profile"));

        std::fs::write(home.join(".bash_login"), "export BAR=1\n").unwrap();
        let (_, path) = detect_shell(Some("/bin/bash"), &home, None, None);
        assert_eq!(path, home.join(".bash_login"));

        let zdot = root.join("custom-zsh");
        let (_, zpath) = detect_shell(Some("/bin/zsh"), &home, Some(&zdot), None);
        assert_eq!(zpath, zdot.join(".zshrc"));

        let xdg = root.join("custom-xdg");
        let (_, fpath) = detect_shell(Some("/usr/local/bin/fish"), &home, None, Some(&xdg));
        assert_eq!(fpath, xdg.join("fish/config.fish"));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn symlink_parent_traversal_and_relative_cli_symlink_resolution() {
        let root = temp_root("symlink-resolve");
        let real_work = root.join("work/project");
        let link_dir = root.join("entry/link");
        std::fs::create_dir_all(&real_work).unwrap();
        std::fs::create_dir_all(link_dir.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&real_work, &link_dir).unwrap();

        let resolved = resolve_preserving_symlinks(&link_dir.join("../bin"));
        assert_eq!(
            resolved,
            std::fs::canonicalize(root.join("work")).unwrap().join("bin")
        );

        // Relative symlink from bin/rewind -> ../app/rewind resolves relative to bin/.
        let bin_dir = root.join("bin");
        let app_dir = root.join("app");
        std::fs::create_dir_all(&bin_dir).unwrap();
        std::fs::create_dir_all(&app_dir).unwrap();
        let cli = app_dir.join("rewind");
        std::fs::write(&cli, b"").unwrap();
        std::os::unix::fs::symlink("../app/rewind", bin_dir.join("rewind")).unwrap();
        assert!(matches!(
            inspect_install(&bin_dir, &cli),
            InstallState::Installed {
                matches_bundled: true,
                owned_by_rewind: true,
                ..
            }
        ));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn uninstall_refuses_foreign_symlink_and_preserves_profile_symlink() {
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

        // Symlinked dotfiles rc preserves symlink rather than replacing it.
        let home = root.join("home");
        let dotfiles = root.join("dotfiles");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&dotfiles).unwrap();
        let real_rc = dotfiles.join("zshrc");
        let link_rc = home.join(".zshrc");
        std::fs::write(&real_rc, "export EDITOR=vim\n").unwrap();
        std::os::unix::fs::symlink(&real_rc, &link_rc).unwrap();

        ensure_dir_in_rc_file(ShellKind::Zsh, &link_rc, &home.join(".local/bin"), &home).unwrap();
        assert!(
            std::fs::symlink_metadata(&link_rc)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(std::fs::read_to_string(&real_rc).unwrap().contains(RC_MARKER));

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
