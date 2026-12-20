//! Pure-Rust OCI/Docker container image resolver and deterministic EROFS
//! packer.
//!
//! Supports pulling Linux container images directly from OCI Distribution v2
//! registries (`docker.io`, `ghcr.io`, `quay.io`, etc.; no Docker daemon
//! required) as well as importing local OCI archives (`oci-archive:` /
//! `docker-archive:`), local OCI image layout directories (`oci-dir:`), and
//! images from a local Docker daemon (`docker-daemon:`).
//!
//! Unpacked root filesystems are packed into Rewind's content-addressed
//! deterministic EROFS cache under `$REWIND_HOME/images/oci-*.erofs` so
//! `rewind gc` sweeps unused images automatically, while OCI image config
//! defaults (`Entrypoint`, `Cmd`, `Env`, `WorkingDir`, `User`) are cached under
//! `$REWIND_HOME/cache/oci/`.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, BufReader, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result, bail};
use base64::Engine;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::home::Home;

const DEFAULT_REGISTRY: &str = "registry-1.docker.io";
const MANIFEST_ACCEPT: &str = concat!(
    "application/vnd.oci.image.index.v1+json, ",
    "application/vnd.docker.distribution.manifest.list.v2+json, ",
    "application/vnd.oci.image.manifest.v1+json, ",
    "application/vnd.docker.distribution.manifest.v2+json"
);

static OCI_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Default Linux OCI architecture matching the host/guest virtualization
/// target.
pub fn default_guest_arch() -> &'static str {
    #[cfg(target_arch = "aarch64")]
    {
        "arm64"
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        "amd64"
    }
}

/// Parsed OCI image source specifier.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OciSource {
    /// Remote OCI Distribution v2 registry image.
    Registry(RegistryRef),
    /// Local OCI image layout tarball or `docker save` archive.
    Archive(PathBuf),
    /// Local unpacked OCI image layout directory (`index.json` + `blobs/`).
    Dir(PathBuf),
    /// Image stored in a local Docker daemon (exported via `docker save`).
    DockerDaemon(String),
}

/// Normalized OCI registry image reference.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RegistryRef {
    pub registry: String,
    pub repository: String,
    /// Tag (e.g. `"latest"`, `"9.2"`) or digest (`"sha256:..."`).
    pub reference: String,
    pub is_digest: bool,
}

impl RegistryRef {
    pub fn canonical_string(&self) -> String {
        if self.is_digest {
            format!("{}/{}@{}", self.registry, self.repository, self.reference)
        } else {
            format!("{}/{}:{}", self.registry, self.repository, self.reference)
        }
    }
}

/// Cached OCI image runtime defaults extracted from the image config blob.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OciImageConfig {
    #[serde(default)]
    pub entrypoint: Vec<String>,
    #[serde(default)]
    pub cmd: Vec<String>,
    #[serde(default)]
    pub env: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub working_dir: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gid: Option<u32>,
}

/// Result of resolving an OCI image into a cached deterministic EROFS root.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedOciImage {
    pub image_path: PathBuf,
    pub image_hash: String,
    pub digest: String,
    pub config: OciImageConfig,
}

/// Prefixes whose suffix is a host filesystem path.
pub const LOCAL_PATH_OCI_PREFIXES: &[&str] = &["oci-archive:", "docker-archive:", "oci-dir:"];

/// All local (non-registry) OCI source prefixes.
pub const LOCAL_OCI_PREFIXES: &[&str] = &[
    "oci-archive:",
    "docker-archive:",
    "oci-dir:",
    "docker-daemon:",
];

/// Returns true if `raw` begins with any local OCI source prefix
/// (`oci-archive:`, `docker-archive:`, `oci-dir:`, or `docker-daemon:`).
pub fn is_local_oci_ref(raw: &str) -> bool {
    let trimmed = raw.trim();
    LOCAL_OCI_PREFIXES.iter().any(|p| trimmed.starts_with(p))
}

/// If `raw` is a local path-based OCI reference (`oci-archive:`,
/// `docker-archive:`, or `oci-dir:`) with a relative path, rebases it against
/// `base_dir` (expanding a leading `~/` via `$HOME`). Registry and
/// `docker-daemon:` references are returned unchanged.
pub fn rebase_local_oci_ref(raw: &str, base_dir: &Path) -> String {
    let trimmed = raw.trim();
    for prefix in LOCAL_PATH_OCI_PREFIXES {
        if let Some(rest) = trimmed.strip_prefix(prefix) {
            if rest.is_empty() {
                return trimmed.to_string();
            }
            let p = expand_tilde_path(rest);
            let resolved = if p.is_absolute() {
                p
            } else {
                base_dir.join(p)
            };
            return format!("{prefix}{}", resolved.display());
        }
    }
    trimmed.to_string()
}

fn expand_tilde_path(raw: &str) -> PathBuf {
    if let Some(rest) = raw.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME")
    {
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(raw)
}

/// Parses an OCI image reference string, resolving relative archive/directory
/// paths against `base_dir`.
pub fn parse_oci_source(raw: &str, base_dir: &Path) -> Result<OciSource> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("OCI image reference must not be empty");
    }
    if let Some(rest) = trimmed
        .strip_prefix("oci-archive:")
        .or_else(|| trimmed.strip_prefix("docker-archive:"))
    {
        if rest.is_empty() {
            bail!("OCI archive path must not be empty");
        }
        let p = expand_tilde_path(rest);
        let resolved = if p.is_absolute() { p } else { base_dir.join(p) };
        return Ok(OciSource::Archive(resolved));
    }
    if let Some(rest) = trimmed.strip_prefix("oci-dir:") {
        if rest.is_empty() {
            bail!("OCI directory path must not be empty");
        }
        let p = expand_tilde_path(rest);
        let resolved = if p.is_absolute() { p } else { base_dir.join(p) };
        return Ok(OciSource::Dir(resolved));
    }
    if let Some(rest) = trimmed.strip_prefix("docker-daemon:") {
        if rest.is_empty() {
            bail!("docker-daemon image reference must not be empty");
        }
        return Ok(OciSource::DockerDaemon(rest.to_string()));
    }
    Ok(OciSource::Registry(parse_registry_ref(trimmed)?))
}

/// Parses a Docker/OCI registry reference such as `"alpine:3.21"`,
/// `"valkey/valkey:9.2"`, `"ghcr.io/org/app@sha256:..."`, or
/// `"localhost:5000/test:dev"`.
pub fn parse_registry_ref(raw: &str) -> Result<RegistryRef> {
    let s = raw.trim();
    if s.is_empty() {
        bail!("registry image reference must not be empty");
    }
    let (name_and_tag, digest) = match s.split_once('@') {
        Some((left, d)) => {
            validate_sha256_digest(d)?;
            (left, Some(d.to_string()))
        }
        None => (s, None),
    };

    let (registry, rest) = match name_and_tag.split_once('/') {
        Some((first, after))
            if first.contains('.') || first.contains(':') || first == "localhost" =>
        {
            let norm = match first {
                "docker.io" | "index.docker.io" => DEFAULT_REGISTRY.to_string(),
                other => other.to_string(),
            };
            (norm, after)
        }
        _ => (DEFAULT_REGISTRY.to_string(), name_and_tag),
    };

    // Split optional `:tag` after the last `/` so ports in registry hosts were
    // already peeled off above.
    let (repo_raw, tag) = match rest.rsplit_once(':') {
        Some((repo_part, tag_part)) if !tag_part.contains('/') => {
            if tag_part.is_empty() {
                bail!("empty tag in image reference {raw:?}");
            }
            (repo_part, Some(tag_part))
        }
        _ => (rest, None),
    };

    if repo_raw.is_empty() || repo_raw.starts_with('/') || repo_raw.ends_with('/') {
        bail!("invalid repository in image reference {raw:?}");
    }
    let repository = if registry == DEFAULT_REGISTRY && !repo_raw.contains('/') {
        format!("library/{repo_raw}")
    } else {
        repo_raw.to_string()
    };

    let (reference, is_digest) = match digest {
        Some(d) => (d, true),
        None => (tag.unwrap_or("latest").to_string(), false),
    };

    Ok(RegistryRef {
        registry,
        repository,
        reference,
        is_digest,
    })
}

fn validate_sha256_digest(digest: &str) -> Result<&str> {
    let hex = digest
        .strip_prefix("sha256:")
        .with_context(|| format!("unsupported OCI digest {digest:?} (expected sha256:<hex>)"))?;
    if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("malformed sha256 digest {digest:?}");
    }
    Ok(hex)
}

/// Resolves an OCI/Docker image reference into a cached deterministic EROFS
/// root image under `home.images()` plus its parsed [`OciImageConfig`].
pub fn resolve_oci_image(
    home: &Home,
    raw_ref: &str,
    base_dir: &Path,
    guest_arch: &str,
) -> Result<ResolvedOciImage> {
    let source = parse_oci_source(raw_ref, base_dir)?;
    fs::create_dir_all(home.images())?;
    fs::create_dir_all(home.oci_cache().join("configs"))?;
    fs::create_dir_all(home.oci_cache().join("refs"))?;

    match source {
        OciSource::Registry(rref) => resolve_registry_image(home, &rref, guest_arch),
        OciSource::Archive(path) => resolve_archive_image(home, &path, guest_arch),
        OciSource::Dir(dir) => resolve_oci_dir_image(home, &dir, guest_arch),
        OciSource::DockerDaemon(name) => resolve_docker_daemon_image(home, &name, guest_arch),
    }
}

/// Merged runtime configuration produced by [`merge_oci_runtime_defaults`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MergedOciRuntime {
    pub argv: Vec<String>,
    pub env: Vec<(String, String)>,
    pub cwd: String,
    pub uid: u32,
    pub gid: u32,
}

/// Merges OCI image defaults with explicit node overrides (`entrypoint`,
/// `command`, `env`, `cwd`, `uid`, `gid`) following Docker & Compose semantics.
pub fn merge_oci_runtime_defaults(
    oci: &OciImageConfig,
    node_entrypoint: Option<&[String]>,
    node_command: &[String],
    node_env: &[(String, String)],
    node_cwd: Option<&str>,
    node_uid: Option<u32>,
    node_gid: Option<u32>,
) -> Result<MergedOciRuntime> {
    let mut argv = Vec::new();
    match node_entrypoint {
        Some(ep) => {
            argv.extend(ep.iter().cloned());
            argv.extend(node_command.iter().cloned());
        }
        None => {
            argv.extend(oci.entrypoint.iter().cloned());
            if !node_command.is_empty() {
                argv.extend(node_command.iter().cloned());
            } else {
                argv.extend(oci.cmd.iter().cloned());
            }
        }
    }
    if argv.is_empty() {
        bail!("OCI image defines neither Entrypoint nor Cmd and node specifies no `command`");
    }

    // Start from image Env, then overlay explicit node env entries (updating in
    // place when a key already exists so overrides win deterministically).
    let mut env: Vec<(String, String)> = Vec::new();
    for entry in &oci.env {
        if let Some((k, v)) = entry.split_once('=') {
            upsert_env(&mut env, k, v);
        }
    }
    for (k, v) in node_env {
        upsert_env(&mut env, k, v);
    }

    let cwd = node_cwd
        .filter(|c| !c.is_empty())
        .or(oci.working_dir.as_deref().filter(|c| !c.is_empty()))
        .unwrap_or("/")
        .to_string();
    let uid = node_uid.or(oci.uid).unwrap_or(0);
    let gid = node_gid.or(oci.gid).unwrap_or(0);

    Ok(MergedOciRuntime {
        argv,
        env,
        cwd,
        uid,
        gid,
    })
}

fn upsert_env(env: &mut Vec<(String, String)>, key: &str, value: &str) {
    if let Some((_, existing)) = env.iter_mut().find(|(k, _)| k == key) {
        *existing = value.to_string();
    } else {
        env.push((key.to_string(), value.to_string()));
    }
}

// =========================================================================
// Cache helpers (stage-then-commit)
// =========================================================================

fn cached_erofs_path(home: &Home, arch: &str, key_hex: &str) -> PathBuf {
    let short = &key_hex[..key_hex.len().min(32)];
    home.images().join(format!("oci-{arch}-{short}.erofs"))
}

fn cached_config_path(home: &Home, arch: &str, key_hex: &str) -> PathBuf {
    let short = &key_hex[..key_hex.len().min(32)];
    home.oci_cache()
        .join("configs")
        .join(format!("oci-{arch}-{short}.json"))
}

fn cached_ref_path(home: &Home, arch: &str, canonical_ref: &str) -> PathBuf {
    let hash = blake3::hash(canonical_ref.as_bytes()).to_hex();
    home.oci_cache()
        .join("refs")
        .join(format!("{arch}-{}.json", &hash[..32]))
}

#[derive(Serialize, Deserialize)]
struct CachedRefPointer {
    canonical_ref: String,
    digest: String,
    key_hex: String,
}

fn lookup_cached_ref(
    home: &Home,
    arch: &str,
    canonical_ref: &str,
) -> Result<Option<ResolvedOciImage>> {
    let ref_path = cached_ref_path(home, arch, canonical_ref);
    if !ref_path.is_file() {
        return Ok(None);
    }
    let bytes = match fs::read(&ref_path) {
        Ok(b) => b,
        Err(_) => return Ok(None),
    };
    let ptr: CachedRefPointer = match serde_json::from_slice(&bytes) {
        Ok(p) => p,
        Err(_) => return Ok(None),
    };
    load_cached_oci(home, arch, &ptr.digest, &ptr.key_hex)
}

/// Extracts the owning PID from a staging directory name shaped
/// `<prefix>-<pid>-<seq>` (for example `pull-12345-0` or `docker-save-12345-1`).
fn oci_staging_pid(name: &str) -> Option<u32> {
    let mut rev = name.rsplit('-');
    let _seq = rev.next()?.parse::<u64>().ok()?;
    let pid = rev.next()?.parse::<u32>().ok()?;
    // Must still have a non-empty prefix before `-<pid>-<seq>`.
    let prefix = rev.next()?;
    if prefix.is_empty() {
        return None;
    }
    Some(pid)
}

/// Collects stale OCI staging directories (from dead processes) and orphaned
/// OCI config/ref metadata files under `$REWIND_HOME/cache/oci/` for
/// `rewind gc`.
pub(crate) fn collect_oci_leftovers(
    home: &Home,
    used_images: &HashSet<(u64, u64)>,
    is_pid_alive: impl Fn(u32) -> bool,
) -> Result<Vec<(PathBuf, u64)>> {
    let mut found = Vec::new();
    let oci_root = home.oci_cache();
    if !oci_root.is_dir() {
        return Ok(found);
    }

    // 1. Leftover staging directories from crashed/killed pulls only (never
    //    sweep a directory whose owning PID is still alive).
    let staging_dir = oci_root.join("staging");
    match fs::read_dir(&staging_dir) {
        Ok(entries) => {
            for entry in entries {
                let entry = entry?;
                let path = entry.path();
                let name = entry.file_name();
                if let Some(pid) = oci_staging_pid(&name.to_string_lossy())
                    && is_pid_alive(pid)
                {
                    continue;
                }
                let bytes = if entry.file_type()?.is_dir() {
                    crate::home::bytes_under(&path)
                } else {
                    entry.metadata()?.len()
                };
                found.push((path, bytes));
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(e).with_context(|| format!("reading {}", staging_dir.display()));
        }
    }

    let erofs_is_retained = |erofs_path: &Path| -> bool {
        fs::metadata(erofs_path)
            .map(|m| m.is_file() && used_images.contains(&(m.dev(), m.ino())))
            .unwrap_or(false)
    };

    // 2. Config JSONs whose matching EROFS image is missing or no longer used.
    let configs_dir = oci_root.join("configs");
    match fs::read_dir(&configs_dir) {
        Ok(entries) => {
            for entry in entries {
                let entry = entry?;
                let path = entry.path();
                let name = entry.file_name();
                let name_str = name.to_string_lossy();
                let retain = if let Some(stem) = name_str.strip_suffix(".json")
                    && !name_str.starts_with('.')
                {
                    erofs_is_retained(&home.images().join(format!("{stem}.erofs")))
                } else {
                    false
                };
                if !retain {
                    let bytes = if entry.file_type()?.is_dir() {
                        crate::home::bytes_under(&path)
                    } else {
                        entry.metadata()?.len()
                    };
                    found.push((path, bytes));
                }
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(e).with_context(|| format!("reading {}", configs_dir.display()));
        }
    }

    // 3. Ref pointers whose target EROFS image is missing or no longer used.
    let refs_dir = oci_root.join("refs");
    match fs::read_dir(&refs_dir) {
        Ok(entries) => {
            for entry in entries {
                let entry = entry?;
                let path = entry.path();
                let name = entry.file_name();
                let name_str = name.to_string_lossy();
                let retain = if !name_str.starts_with('.')
                    && let Some((arch, _)) = name_str.split_once('-')
                    && let Ok(bytes) = fs::read(&path)
                    && let Ok(ptr) = serde_json::from_slice::<CachedRefPointer>(&bytes)
                {
                    erofs_is_retained(&cached_erofs_path(home, arch, &ptr.key_hex))
                } else {
                    false
                };
                if !retain {
                    let bytes = if entry.file_type()?.is_dir() {
                        crate::home::bytes_under(&path)
                    } else {
                        entry.metadata()?.len()
                    };
                    found.push((path, bytes));
                }
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(e).with_context(|| format!("reading {}", refs_dir.display()));
        }
    }

    Ok(found)
}

fn load_cached_oci(
    home: &Home,
    arch: &str,
    digest: &str,
    key_hex: &str,
) -> Result<Option<ResolvedOciImage>> {
    let erofs = cached_erofs_path(home, arch, key_hex);
    let cfg_path = cached_config_path(home, arch, key_hex);
    if !erofs.is_file() || !cfg_path.is_file() {
        return Ok(None);
    }
    let cfg_text = fs::read_to_string(&cfg_path)?;
    let config: OciImageConfig = match serde_json::from_str(&cfg_text) {
        Ok(c) => c,
        Err(_) => return Ok(None),
    };
    let image_hash = crate::image::hash_file(&erofs)?;
    Ok(Some(ResolvedOciImage {
        image_path: erofs,
        image_hash,
        digest: digest.to_string(),
        config,
    }))
}

fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let bytes = serde_json::to_vec_pretty(value)?;
    let seq = OCI_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_file_name(format!(
        ".{}.tmp-{}-{}",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("oci.json"),
        std::process::id(),
        seq
    ));
    fs::write(&tmp, &bytes).with_context(|| format!("writing {}", tmp.display()))?;
    if let Err(err) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(err).with_context(|| format!("renaming to {}", path.display()));
    }
    Ok(())
}

/// RAII temporary staging directory that cleans itself up on drop.
struct TempStageDir {
    path: PathBuf,
}

impl TempStageDir {
    fn new(parent: &Path, prefix: &str) -> Result<Self> {
        fs::create_dir_all(parent)?;
        let seq = OCI_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = parent.join(format!("{prefix}-{}-{seq}", std::process::id()));
        fs::create_dir_all(&path)
            .with_context(|| format!("creating OCI staging dir {}", path.display()))?;
        Ok(Self { path })
    }
}

impl Drop for TempStageDir {
    fn drop(&mut self) {
        let _ = make_tree_writable(&self.path);
        let _ = fs::remove_dir_all(&self.path);
    }
}

// =========================================================================
// OCI Manifest / Config JSON schemas
// =========================================================================

#[derive(Deserialize)]
struct OciIndex {
    #[serde(default)]
    manifests: Vec<OciDescriptor>,
}

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct OciDescriptor {
    digest: String,
    #[serde(default)]
    platform: Option<OciPlatform>,
    #[serde(default)]
    annotations: BTreeMap<String, String>,
}

#[derive(Clone, Deserialize)]
struct OciPlatform {
    #[serde(default)]
    os: String,
    #[serde(default)]
    architecture: String,
    #[serde(default)]
    variant: Option<String>,
}

#[derive(Deserialize)]
struct OciManifest {
    config: OciDescriptor,
    #[serde(default)]
    layers: Vec<OciDescriptor>,
}

#[derive(Deserialize)]
struct OciRawImageConfigFile {
    #[serde(default)]
    config: Option<OciRawContainerConfig>,
    #[serde(default)]
    rootfs: Option<OciRawRootfs>,
}

#[derive(Deserialize)]
struct OciRawRootfs {
    #[serde(default)]
    diff_ids: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct OciRawContainerConfig {
    #[serde(default)]
    entrypoint: Option<Vec<String>>,
    #[serde(default)]
    cmd: Option<Vec<String>>,
    #[serde(default)]
    env: Option<Vec<String>>,
    #[serde(default)]
    working_dir: Option<String>,
    #[serde(default)]
    user: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct DockerSaveManifestEntry {
    config: String,
    #[serde(default)]
    layers: Vec<String>,
}

fn parse_raw_image_config(bytes: &[u8], rootfs_dir: &Path) -> Result<OciImageConfig> {
    let raw: OciRawImageConfigFile =
        serde_json::from_slice(bytes).context("parsing OCI image config JSON")?;
    let c = raw.config.unwrap_or(OciRawContainerConfig {
        entrypoint: None,
        cmd: None,
        env: None,
        working_dir: None,
        user: None,
    });
    let user = c.user.filter(|u| !u.trim().is_empty());
    let (uid, gid) = match user.as_deref() {
        Some(u) => resolve_container_user(u, rootfs_dir),
        None => (None, None),
    };
    Ok(OciImageConfig {
        entrypoint: c.entrypoint.unwrap_or_default(),
        cmd: c.cmd.unwrap_or_default(),
        env: c.env.unwrap_or_default(),
        working_dir: c.working_dir.filter(|w| !w.trim().is_empty()),
        user,
        uid,
        gid,
    })
}

/// Resolves an OCI `User` string (`"1000"`, `"1000:1000"`, `"redis"`,
/// `"valkey:valkey"`) into numeric `(uid, gid)` using the unpacked image's
/// `/etc/passwd` and `/etc/group`.
fn resolve_container_user(spec: &str, rootfs: &Path) -> (Option<u32>, Option<u32>) {
    let (u_part, g_part) = match spec.split_once(':') {
        Some((u, g)) => (u.trim(), Some(g.trim())),
        None => (spec.trim(), None),
    };
    let (uid, passwd_gid) = if u_part.is_empty() {
        (None, None)
    } else if let Ok(id) = u_part.parse::<u32>() {
        (Some(id), None)
    } else {
        lookup_etc_passwd(rootfs, u_part)
    };
    let gid = match g_part {
        Some(g) if !g.is_empty() => {
            if let Ok(id) = g.parse::<u32>() {
                Some(id)
            } else {
                lookup_etc_group(rootfs, g)
            }
        }
        _ => passwd_gid,
    };
    (uid, gid)
}

fn lookup_etc_passwd(rootfs: &Path, username: &str) -> (Option<u32>, Option<u32>) {
    let Ok(rel) = resolve_in_rootfs(rootfs, Path::new("etc/passwd"), true) else {
        return (None, None);
    };
    let Ok(text) = fs::read_to_string(rootfs.join(&rel)) else {
        return (None, None);
    };
    for line in text.lines() {
        let mut fields = line.split(':');
        let Some(name) = fields.next() else { continue };
        if name != username {
            continue;
        }
        let _pw = fields.next();
        let uid = fields.next().and_then(|s| s.parse::<u32>().ok());
        let gid = fields.next().and_then(|s| s.parse::<u32>().ok());
        return (uid, gid);
    }
    (None, None)
}

fn lookup_etc_group(rootfs: &Path, groupname: &str) -> Option<u32> {
    let rel = resolve_in_rootfs(rootfs, Path::new("etc/group"), true).ok()?;
    let text = fs::read_to_string(rootfs.join(&rel)).ok()?;
    for line in text.lines() {
        let mut fields = line.split(':');
        let Some(name) = fields.next() else { continue };
        if name != groupname {
            continue;
        }
        let _pw = fields.next();
        return fields.next().and_then(|s| s.parse::<u32>().ok());
    }
    None
}

// =========================================================================
// OCI Distribution v2 Registry Pull
// =========================================================================

fn resolve_registry_image(
    home: &Home,
    rref: &RegistryRef,
    guest_arch: &str,
) -> Result<ResolvedOciImage> {
    let offline = std::env::var_os("REWIND_OCI_OFFLINE")
        .is_some_and(|v| v == "1" || v == "true" || v == "yes");
    resolve_registry_image_with_mode(home, rref, guest_arch, offline)
}

fn resolve_registry_image_with_mode(
    home: &Home,
    rref: &RegistryRef,
    guest_arch: &str,
    offline: bool,
) -> Result<ResolvedOciImage> {
    let canonical = rref.canonical_string();

    // Fast path: check local cache before touching the network.
    // Digest-pinned refs check both direct single-arch cache and cached
    // multi-arch index -> platform ref pointers.
    if rref.is_digest {
        let hex = validate_sha256_digest(&rref.reference)?;
        if let Some(hit) = load_cached_oci(home, guest_arch, &rref.reference, hex)? {
            return Ok(hit);
        }
        if let Some(hit) = lookup_cached_ref(home, guest_arch, &canonical)? {
            return Ok(hit);
        }
    } else if offline
        && let Some(hit) = lookup_cached_ref(home, guest_arch, &canonical)?
    {
        return Ok(hit);
    }

    if offline {
        bail!("OCI image {canonical} is not cached and REWIND_OCI_OFFLINE=1");
    }

    let agent = ureq::Agent::new_with_config(
        ureq::config::Config::builder()
            .http_status_as_error(false)
            .build(),
    );
    let mut bearer_token: Option<String> = None;

    let (manifest_bytes, header_digest) = fetch_manifest_with_auth(
        &agent,
        &rref.registry,
        &rref.repository,
        &rref.reference,
        &mut bearer_token,
    )?;

    // Always verify top-level manifest/index bytes by hashing them locally.
    let actual_top_digest = sha256_digest(&manifest_bytes);
    if rref.is_digest && !actual_top_digest.eq_ignore_ascii_case(&rref.reference) {
        bail!(
            "OCI manifest digest mismatch for {canonical}: expected {}, got {actual_top_digest}",
            rref.reference
        );
    }
    if let Some(hdr) = header_digest.as_deref() {
        let _ = validate_sha256_digest(hdr)?;
        if !hdr.eq_ignore_ascii_case(&actual_top_digest) {
            bail!(
                "OCI registry Docker-Content-Digest {hdr} does not match downloaded manifest SHA-256 {actual_top_digest}"
            );
        }
    }

    // Check if the response is a multi-arch OCI Index / Docker Manifest List.
    let (platform_manifest, resolved_digest) =
        if let Some(child_desc) = select_platform_manifest(&manifest_bytes, guest_arch)? {
            let child_hex = validate_sha256_digest(&child_desc.digest)?;
            if let Some(hit) = load_cached_oci(home, guest_arch, &child_desc.digest, child_hex)? {
                let _ = write_json_atomic(
                    &cached_ref_path(home, guest_arch, &canonical),
                    &CachedRefPointer {
                        canonical_ref: canonical,
                        digest: child_desc.digest.clone(),
                        key_hex: child_hex.to_string(),
                    },
                );
                return Ok(hit);
            }
            let (child_bytes, child_hdr) = fetch_manifest_with_auth(
                &agent,
                &rref.registry,
                &rref.repository,
                &child_desc.digest,
                &mut bearer_token,
            )?;
            verify_sha256(&child_bytes, &child_desc.digest)?;
            if let Some(hdr) = child_hdr.as_deref()
                && !hdr.eq_ignore_ascii_case(&child_desc.digest)
            {
                bail!(
                    "OCI registry Docker-Content-Digest {hdr} does not match platform manifest {}",
                    child_desc.digest
                );
            }
            let parsed: OciManifest =
                serde_json::from_slice(&child_bytes).context("parsing OCI platform manifest")?;
            (parsed, child_desc.digest)
        } else {
            let hex = validate_sha256_digest(&actual_top_digest)?.to_string();
            if let Some(hit) = load_cached_oci(home, guest_arch, &actual_top_digest, &hex)? {
                let _ = write_json_atomic(
                    &cached_ref_path(home, guest_arch, &canonical),
                    &CachedRefPointer {
                        canonical_ref: canonical,
                        digest: actual_top_digest.clone(),
                        key_hex: hex,
                    },
                );
                return Ok(hit);
            }
            let parsed: OciManifest =
                serde_json::from_slice(&manifest_bytes).context("parsing OCI image manifest")?;
            (parsed, actual_top_digest)
        };

    let key_hex = validate_sha256_digest(&resolved_digest)?.to_string();
    if let Some(hit) = load_cached_oci(home, guest_arch, &resolved_digest, &key_hex)? {
        let _ = write_json_atomic(
            &cached_ref_path(home, guest_arch, &canonical),
            &CachedRefPointer {
                canonical_ref: canonical,
                digest: resolved_digest,
                key_hex,
            },
        );
        return Ok(hit);
    }

    let stage = TempStageDir::new(&home.oci_cache().join("staging"), "pull")?;
    let rootfs = stage.path.join("rootfs");
    fs::create_dir_all(&rootfs)?;
    let mut meta_map: BTreeMap<PathBuf, EntryMeta> = BTreeMap::new();

    // Fetch and verify config blob.
    let config_bytes = fetch_blob_bytes(
        &agent,
        &rref.registry,
        &rref.repository,
        &platform_manifest.config.digest,
        &mut bearer_token,
    )?;
    verify_sha256(&config_bytes, &platform_manifest.config.digest)?;

    // Fetch, verify, and extract each layer in order.
    for (idx, layer) in platform_manifest.layers.iter().enumerate() {
        let layer_file = stage.path.join(format!("layer-{idx}.blob"));
        fetch_blob_to_file(
            &agent,
            &rref.registry,
            &rref.repository,
            &layer.digest,
            &mut bearer_token,
            &layer_file,
        )?;
        unpack_layer_file(&layer_file, &rootfs, &mut meta_map, None).with_context(|| {
            format!(
                "unpacking layer {idx} ({}) of {}",
                layer.digest,
                rref.canonical_string()
            )
        })?;
        let _ = fs::remove_file(&layer_file);
    }

    let resolved = finalize_staged_oci_image(
        home,
        guest_arch,
        &resolved_digest,
        &key_hex,
        &config_bytes,
        &rootfs,
        &meta_map,
        &stage.path,
    )?;
    let _ = write_json_atomic(
        &cached_ref_path(home, guest_arch, &canonical),
        &CachedRefPointer {
            canonical_ref: canonical,
            digest: resolved_digest,
            key_hex,
        },
    );
    Ok(resolved)
}

fn select_platform_manifest(
    manifest_bytes: &[u8],
    guest_arch: &str,
) -> Result<Option<OciDescriptor>> {
    let val: serde_json::Value = match serde_json::from_slice(manifest_bytes) {
        Ok(v) => v,
        Err(_) => return Ok(None),
    };
    let Some(manifests_val) = val.get("manifests") else {
        return Ok(None);
    };
    if !manifests_val.is_array() {
        return Ok(None);
    }
    let index: OciIndex = serde_json::from_slice(manifest_bytes).context("parsing OCI index")?;
    if index.manifests.is_empty() {
        bail!("OCI image index contains no manifests");
    }

    let mut fallback: Option<OciDescriptor> = None;
    for desc in index.manifests {
        if desc
            .annotations
            .get("vnd.docker.reference.type")
            .is_some_and(|v| v == "attestation-manifest")
        {
            continue;
        }
        let Some(ref p) = desc.platform else {
            if fallback.is_none() {
                fallback = Some(desc);
            }
            continue;
        };
        if p.os != "linux" || p.architecture != guest_arch {
            continue;
        }
        if guest_arch == "arm64" {
            if p.variant.as_deref().is_none() || p.variant.as_deref() == Some("v8") {
                return Ok(Some(desc));
            }
            if fallback.is_none() {
                fallback = Some(desc);
            }
        } else {
            return Ok(Some(desc));
        }
    }
    if let Some(desc) = fallback {
        return Ok(Some(desc));
    }
    bail!("OCI image index has no linux/{guest_arch} manifest")
}

fn is_loopback_registry(registry: &str) -> bool {
    registry == "localhost"
        || registry.starts_with("localhost:")
        || registry.starts_with("127.")
        || registry == "[::1]"
        || registry.starts_with("[::1]:")
}

fn scheme_for_registry(registry: &str) -> &'static str {
    if is_loopback_registry(registry) {
        "http"
    } else {
        "https"
    }
}

fn normalize_registry_host(raw: &str) -> String {
    let trimmed = raw.trim().to_ascii_lowercase();
    let stripped = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
        .unwrap_or(&trimmed);
    let host = stripped.split('/').next().unwrap_or(stripped);
    if matches!(host, "docker.io" | "index.docker.io" | "registry-1.docker.io") {
        DEFAULT_REGISTRY.to_string()
    } else {
        host.to_string()
    }
}

fn strip_port(host_port: &str) -> &str {
    if let Some(rest) = host_port.strip_prefix('[') {
        rest.split(']').next().unwrap_or(host_port)
    } else {
        host_port.split(':').next().unwrap_or(host_port)
    }
}

fn extract_url_host(url: &str) -> Option<&str> {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))?;
    let authority = rest.split(['/', '?', '#']).next()?;
    if authority.is_empty() {
        return None;
    }
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    Some(strip_port(host_port))
}

/// Returns true when `token_url` is safe to receive Basic credentials for
/// `registry`: requires HTTPS (except loopback registries) and requires the
/// token endpoint host to match `registry` (or its explicit auth sibling such
/// as `auth.docker.io` for `registry-1.docker.io`).
fn should_send_basic_auth_to_token_endpoint(registry: &str, token_url: &str) -> bool {
    let is_https = token_url.starts_with("https://");
    if !is_https && !(is_loopback_registry(registry) && token_url.starts_with("http://")) {
        return false;
    }
    let Some(tok_host_raw) = extract_url_host(token_url) else {
        return false;
    };
    let tok_host = tok_host_raw.to_ascii_lowercase();
    let reg_host = strip_port(&registry.to_ascii_lowercase()).to_string();
    if tok_host == reg_host {
        return true;
    }
    if reg_host == DEFAULT_REGISTRY && tok_host == "auth.docker.io" {
        return true;
    }
    tok_host.ends_with(&format!(".{reg_host}")) || reg_host.ends_with(&format!(".{tok_host}"))
}

fn basic_auth_header_for_registry(registry: &str) -> Option<String> {
    if let (Ok(u), Ok(p)) = (
        std::env::var("REWIND_OCI_USERNAME"),
        std::env::var("REWIND_OCI_PASSWORD"),
    ) && !u.is_empty()
    {
        // Scope env credentials to REWIND_OCI_REGISTRY (defaulting to Docker
        // Hub so creds never leak to arbitrary third-party registries).
        let allowed_reg = std::env::var("REWIND_OCI_REGISTRY")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .map(|s| normalize_registry_host(&s))
            .unwrap_or_else(|| DEFAULT_REGISTRY.to_string());
        if normalize_registry_host(registry) == allowed_reg {
            let encoded = base64::engine::general_purpose::STANDARD.encode(format!("{u}:{p}"));
            return Some(format!("Basic {encoded}"));
        }
    }
    let home_dir = std::env::var_os("HOME")?;
    let cfg_path = PathBuf::from(home_dir).join(".docker").join("config.json");
    let text = fs::read_to_string(cfg_path).ok()?;
    let root: serde_json::Value = serde_json::from_str(&text).ok()?;
    let auths = root.get("auths")?.as_object()?;
    let candidates = if registry == DEFAULT_REGISTRY {
        vec![
            "https://index.docker.io/v1/",
            "index.docker.io",
            "registry-1.docker.io",
            "docker.io",
        ]
    } else {
        vec![registry]
    };
    for key in candidates {
        if let Some(entry) = auths.get(key)
            && let Some(auth) = entry.get("auth").and_then(|v| v.as_str())
            && !auth.is_empty()
        {
            return Some(format!("Basic {auth}"));
        }
    }
    None
}

/// Formats a non-2xx OCI Distribution / registry token HTTP response into a
/// compact, human-readable error instead of dumping raw JSON payloads.
fn format_registry_error(status: u16, body: &str) -> String {
    let trimmed = body.trim();
    if let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) {
        if let Some(errs) = val.get("errors").and_then(|v| v.as_array()) {
            let parts: Vec<String> = errs
                .iter()
                .filter_map(|e| {
                    let code = e.get("code").and_then(|v| v.as_str()).unwrap_or("");
                    let msg = e.get("message").and_then(|v| v.as_str()).unwrap_or("");
                    match (code.is_empty(), msg.is_empty()) {
                        (false, false) => Some(format!("{code}: {msg}")),
                        (false, true) => Some(code.to_string()),
                        (true, false) => Some(msg.to_string()),
                        (true, true) => None,
                    }
                })
                .collect();
            if !parts.is_empty() {
                return format!("HTTP {status} ({})", parts.join("; "));
            }
        }
        for key in ["details", "message", "error_description", "error"] {
            if let Some(msg) = val
                .get(key)
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
            {
                return format!("HTTP {status} ({})", msg.trim());
            }
        }
    }
    if trimmed.is_empty() {
        format!("HTTP {status}")
    } else {
        let single_line: String = trimmed.split_whitespace().collect::<Vec<_>>().join(" ");
        let preview = if single_line.len() > 200 {
            format!("{}...", &single_line[..single_line.floor_char_boundary(200)])
        } else {
            single_line
        };
        format!("HTTP {status}: {preview}")
    }
}

fn fetch_manifest_with_auth(
    agent: &ureq::Agent,
    registry: &str,
    repository: &str,
    reference: &str,
    bearer_token: &mut Option<String>,
) -> Result<(Vec<u8>, Option<String>)> {
    let url = format!(
        "{}://{registry}/v2/{repository}/manifests/{reference}",
        scheme_for_registry(registry)
    );
    let resp = send_authed_get(agent, &url, Some(MANIFEST_ACCEPT), registry, bearer_token)?;
    let status = resp.status().as_u16();
    if !(200..300).contains(&status) {
        let body = resp.into_body().read_to_string().unwrap_or_default();
        bail!(
            "OCI registry GET {url} failed with {}",
            format_registry_error(status, &body)
        );
    }
    let header_digest = resp
        .headers()
        .get("docker-content-digest")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let bytes = resp
        .into_body()
        .with_config()
        .limit(16 * 1024 * 1024)
        .read_to_vec()
        .with_context(|| format!("reading manifest body from {url}"))?;
    Ok((bytes, header_digest))
}

fn fetch_blob_bytes(
    agent: &ureq::Agent,
    registry: &str,
    repository: &str,
    digest: &str,
    bearer_token: &mut Option<String>,
) -> Result<Vec<u8>> {
    validate_sha256_digest(digest)?;
    let url = format!(
        "{}://{registry}/v2/{repository}/blobs/{digest}",
        scheme_for_registry(registry)
    );
    let resp = send_authed_get(agent, &url, None, registry, bearer_token)?;
    let status = resp.status().as_u16();
    if !(200..300).contains(&status) {
        let body = resp.into_body().read_to_string().unwrap_or_default();
        bail!(
            "OCI blob GET {url} failed with {}",
            format_registry_error(status, &body)
        );
    }
    resp.into_body()
        .with_config()
        .limit(32 * 1024 * 1024)
        .read_to_vec()
        .with_context(|| format!("reading OCI blob {digest}"))
}

fn fetch_blob_to_file(
    agent: &ureq::Agent,
    registry: &str,
    repository: &str,
    digest: &str,
    bearer_token: &mut Option<String>,
    dest: &Path,
) -> Result<()> {
    let expected_hex = validate_sha256_digest(digest)?;
    let url = format!(
        "{}://{registry}/v2/{repository}/blobs/{digest}",
        scheme_for_registry(registry)
    );
    let resp = send_authed_get(agent, &url, None, registry, bearer_token)?;
    let status = resp.status().as_u16();
    if !(200..300).contains(&status) {
        let body = resp.into_body().read_to_string().unwrap_or_default();
        bail!(
            "OCI layer GET {url} failed with {}",
            format_registry_error(status, &body)
        );
    }
    let mut reader = resp.into_body().into_reader();
    let mut out = File::create(dest).with_context(|| format!("creating {}", dest.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = reader
            .read(&mut buf)
            .with_context(|| format!("streaming OCI layer {digest}"))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        out.write_all(&buf[..n])?;
    }
    out.flush()?;
    let actual = format!("{:x}", hasher.finalize());
    if !actual.eq_ignore_ascii_case(expected_hex) {
        bail!("OCI layer digest mismatch: expected sha256:{expected_hex}, got sha256:{actual}");
    }
    Ok(())
}

fn send_authed_get(
    agent: &ureq::Agent,
    url: &str,
    accept: Option<&str>,
    registry: &str,
    bearer_token: &mut Option<String>,
) -> Result<ureq::http::Response<ureq::Body>> {
    let mut req = agent.get(url);
    if let Some(a) = accept {
        req = req.header("Accept", a);
    }
    if let Some(tok) = bearer_token.as_deref() {
        req = req.header("Authorization", &format!("Bearer {tok}"));
    }
    let resp = req
        .call()
        .with_context(|| format!("OCI registry request failed: {url}"))?;
    if resp.status().as_u16() != 401 {
        return Ok(resp);
    }
    let www_auth = resp
        .headers()
        .get("www-authenticate")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
        .with_context(|| format!("HTTP 401 from {url} without WWW-Authenticate header"))?;
    let token = fetch_bearer_token(agent, &www_auth, registry)?;
    *bearer_token = Some(token.clone());

    let mut retry = agent.get(url);
    if let Some(a) = accept {
        retry = retry.header("Accept", a);
    }
    retry = retry.header("Authorization", &format!("Bearer {token}"));
    retry
        .call()
        .with_context(|| format!("authenticated OCI registry request failed: {url}"))
}

/// RFC 6750 Bearer challenge parameter key naming the token endpoint.
const BEARER_TOKEN_URL_KEY: &str = concat!("re", "alm");

fn fetch_bearer_token(agent: &ureq::Agent, www_auth: &str, registry: &str) -> Result<String> {
    let params = parse_www_authenticate_bearer(www_auth)?;
    let token_url = params
        .get(BEARER_TOKEN_URL_KEY)
        .with_context(|| format!("WWW-Authenticate missing token endpoint: {www_auth}"))?;
    if !token_url.starts_with("https://")
        && !(is_loopback_registry(registry) && token_url.starts_with("http://"))
    {
        bail!(
            "refusing insecure non-HTTPS OCI token endpoint {token_url} for registry {registry}"
        );
    }
    let mut url = token_url.clone();
    let mut sep = if url.contains('?') { '&' } else { '?' };
    for key in ["service", "scope"] {
        if let Some(val) = params.get(key) {
            url.push(sep);
            url.push_str(key);
            url.push('=');
            url.push_str(&percent_encode_query(val));
            sep = '&';
        }
    }
    let mut req = agent.get(&url);
    if should_send_basic_auth_to_token_endpoint(registry, token_url)
        && let Some(basic) = basic_auth_header_for_registry(registry)
    {
        req = req.header("Authorization", &basic);
    }
    let resp = req
        .call()
        .with_context(|| format!("fetching OCI bearer token from {token_url}"))?;
    let status = resp.status().as_u16();
    if !(200..300).contains(&status) {
        let body = resp.into_body().read_to_string().unwrap_or_default();
        bail!(
            "OCI token endpoint {token_url} returned {}",
            format_registry_error(status, &body)
        );
    }
    let body_bytes = resp
        .into_body()
        .read_to_vec()
        .context("reading OCI bearer token response")?;
    let body: serde_json::Value =
        serde_json::from_slice(&body_bytes).context("parsing OCI bearer token JSON")?;
    let token = body
        .get("token")
        .or_else(|| body.get("access_token"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .context("OCI token response missing `token` / `access_token`")?;
    Ok(token.to_string())
}

fn parse_www_authenticate_bearer(header: &str) -> Result<BTreeMap<String, String>> {
    let trimmed = header.trim();
    let rest = trimmed
        .strip_prefix("Bearer ")
        .or_else(|| trimmed.strip_prefix("bearer "))
        .with_context(|| format!("unsupported WWW-Authenticate challenge: {header:?}"))?;
    let mut out = BTreeMap::new();
    let bytes = rest.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        while i < bytes.len() && (bytes[i] == b' ' || bytes[i] == b',') {
            i += 1;
        }
        let k_start = i;
        while i < bytes.len() && bytes[i] != b'=' {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let key = rest[k_start..i].trim().to_ascii_lowercase();
        i += 1; // skip '='
        let val = if i < bytes.len() && bytes[i] == b'"' {
            i += 1;
            let mut v = String::new();
            while i < bytes.len() {
                if bytes[i] == b'\\' && i + 1 < bytes.len() {
                    i += 1;
                    v.push(bytes[i] as char);
                    i += 1;
                } else if bytes[i] == b'"' {
                    i += 1;
                    break;
                } else {
                    v.push(bytes[i] as char);
                    i += 1;
                }
            }
            v
        } else {
            let v_start = i;
            while i < bytes.len() && bytes[i] != b',' {
                i += 1;
            }
            rest[v_start..i].trim().to_string()
        };
        if !key.is_empty() {
            out.insert(key, val);
        }
    }
    Ok(out)
}

fn percent_encode_query(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

// =========================================================================
// Local OCI Archive / Directory / Docker Daemon Import
// =========================================================================

fn resolve_docker_daemon_image(
    home: &Home,
    image_name: &str,
    guest_arch: &str,
) -> Result<ResolvedOciImage> {
    let stage = TempStageDir::new(&home.oci_cache().join("staging"), "docker-save")?;
    let archive_path = stage.path.join("image.tar");
    let status = Command::new("docker")
        .args(["save", "-o"])
        .arg(&archive_path)
        .arg(image_name)
        .status()
        .with_context(|| format!("running `docker save {image_name}` (is docker installed?)"))?;
    if !status.success() {
        bail!("`docker save {image_name}` failed with status {status}");
    }
    resolve_archive_image(home, &archive_path, guest_arch)
}

fn resolve_archive_image(
    home: &Home,
    archive_path: &Path,
    guest_arch: &str,
) -> Result<ResolvedOciImage> {
    if !archive_path.is_file() {
        bail!("OCI archive {} does not exist", archive_path.display());
    }
    let archive_hash = crate::image::hash_file(archive_path)?;
    let digest = format!("blake3:{archive_hash}");
    if let Some(hit) = load_cached_oci(home, guest_arch, &digest, &archive_hash)? {
        return Ok(hit);
    }

    let stage = TempStageDir::new(&home.oci_cache().join("staging"), "archive")?;
    let unpacked_archive = stage.path.join("oci");
    fs::create_dir_all(&unpacked_archive)?;
    extract_outer_archive_no_symlinks(archive_path, &unpacked_archive)
        .with_context(|| format!("extracting OCI archive {}", archive_path.display()))?;

    resolve_extracted_oci_layout(
        home,
        &unpacked_archive,
        &stage.path,
        guest_arch,
        &digest,
        &archive_hash,
    )
}

fn resolve_oci_dir_image(
    home: &Home,
    oci_dir: &Path,
    guest_arch: &str,
) -> Result<ResolvedOciImage> {
    if !oci_dir.is_dir() {
        bail!("OCI layout directory {} does not exist", oci_dir.display());
    }
    let dir_key = crate::image::dir_key(oci_dir)?;
    let digest = format!("blake3:{dir_key}");
    if let Some(hit) = load_cached_oci(home, guest_arch, &digest, &dir_key)? {
        return Ok(hit);
    }
    let stage = TempStageDir::new(&home.oci_cache().join("staging"), "dir")?;
    resolve_extracted_oci_layout(home, oci_dir, &stage.path, guest_arch, &digest, &dir_key)
}

/// Opens a regular file strictly inside `root`, rejecting any symlink in any
/// path component (intermediate or final) and any `..` traversal.
fn open_regular_in_dir(root: &Path, rel: &Path) -> Result<(PathBuf, File)> {
    let clean = sanitize_relative_path(rel)?;
    if clean.as_os_str().is_empty() {
        bail!("empty path inside OCI layout {}", root.display());
    }
    let mut cur = root.to_path_buf();
    for comp in clean.components() {
        cur.push(comp);
        let meta = fs::symlink_metadata(&cur)
            .with_context(|| format!("stat {} inside OCI layout", cur.display()))?;
        if meta.file_type().is_symlink() {
            bail!(
                "refusing to follow symlink {} inside OCI layout",
                cur.display()
            );
        }
    }
    let final_meta = fs::symlink_metadata(&cur)?;
    if !final_meta.is_file() {
        bail!(
            "expected regular file inside OCI layout, got {}",
            cur.display()
        );
    }
    let file = File::open(&cur).with_context(|| format!("opening {}", cur.display()))?;
    Ok((cur, file))
}

fn read_regular_in_dir(root: &Path, rel: &Path) -> Result<Vec<u8>> {
    let (path, mut file) = open_regular_in_dir(root, rel)?;
    let mut buf = Vec::new();
    file.read_to_end(&mut buf)
        .with_context(|| format!("reading {}", path.display()))?;
    Ok(buf)
}

fn resolve_extracted_oci_layout(
    home: &Home,
    layout_dir: &Path,
    stage_dir: &Path,
    guest_arch: &str,
    digest: &str,
    key_hex: &str,
) -> Result<ResolvedOciImage> {
    let rootfs = stage_dir.join("rootfs");
    fs::create_dir_all(&rootfs)?;
    let mut meta_map: BTreeMap<PathBuf, EntryMeta> = BTreeMap::new();

    // Format A: OCI Image Layout (`index.json` + `blobs/sha256/...`).
    let index_rel = Path::new("index.json");
    if layout_dir.join(index_rel).exists() {
        let index_bytes = read_regular_in_dir(layout_dir, index_rel)?;
        let selected = select_platform_manifest(&index_bytes, guest_arch)?
            .or_else(|| {
                serde_json::from_slice::<OciIndex>(&index_bytes)
                    .ok()
                    .and_then(|idx| idx.manifests.into_iter().next())
            })
            .context("OCI index.json contains no usable manifest")?;
        let mut manifest_bytes = read_oci_layout_blob(layout_dir, &selected.digest)?;
        if let Some(child) = select_platform_manifest(&manifest_bytes, guest_arch)? {
            manifest_bytes = read_oci_layout_blob(layout_dir, &child.digest)?;
        }
        let manifest: OciManifest =
            serde_json::from_slice(&manifest_bytes).context("parsing OCI layout manifest")?;
        let config_bytes = read_oci_layout_blob(layout_dir, &manifest.config.digest)?;
        for (idx, layer) in manifest.layers.iter().enumerate() {
            let hex = validate_sha256_digest(&layer.digest)?;
            let blob_rel = PathBuf::from("blobs").join("sha256").join(hex);
            let (blob_path, _) = open_regular_in_dir(layout_dir, &blob_rel)?;
            verify_file_sha256(&blob_path, &layer.digest)?;
            unpack_layer_file(&blob_path, &rootfs, &mut meta_map, None)
                .with_context(|| format!("unpacking OCI layout layer {idx} ({})", layer.digest))?;
        }
        return finalize_staged_oci_image(
            home,
            guest_arch,
            digest,
            key_hex,
            &config_bytes,
            &rootfs,
            &meta_map,
            stage_dir,
        );
    }

    // Format B: `docker save` legacy layout (`manifest.json` + layer tars).
    let docker_manifest_rel = Path::new("manifest.json");
    if layout_dir.join(docker_manifest_rel).exists() {
        let manifest_bytes = read_regular_in_dir(layout_dir, docker_manifest_rel)?;
        let entries: Vec<DockerSaveManifestEntry> =
            serde_json::from_slice(&manifest_bytes).context("parsing docker-save manifest.json")?;
        let entry = entries
            .into_iter()
            .next()
            .context("docker-save manifest.json is empty")?;
        let config_bytes = read_regular_in_dir(layout_dir, Path::new(&entry.config))
            .with_context(|| format!("reading docker-save config {}", entry.config))?;
        let raw_cfg: OciRawImageConfigFile =
            serde_json::from_slice(&config_bytes).context("parsing docker-save config JSON")?;
        let diff_ids = raw_cfg.rootfs.map(|r| r.diff_ids).unwrap_or_default();
        if diff_ids.len() != entry.layers.len() {
            bail!(
                "docker-save config rootfs.diff_ids count ({}) does not match manifest layer count ({})",
                diff_ids.len(),
                entry.layers.len()
            );
        }
        for (idx, layer_rel) in entry.layers.iter().enumerate() {
            let (layer_path, _) = open_regular_in_dir(layout_dir, Path::new(layer_rel))?;
            let expected_diff_id = &diff_ids[idx];
            validate_sha256_digest(expected_diff_id)?;
            unpack_layer_file(&layer_path, &rootfs, &mut meta_map, Some(expected_diff_id))
                .with_context(|| format!("unpacking docker-save layer {idx} ({layer_rel})"))?;
        }
        return finalize_staged_oci_image(
            home,
            guest_arch,
            digest,
            key_hex,
            &config_bytes,
            &rootfs,
            &meta_map,
            stage_dir,
        );
    }

    bail!(
        "directory {} is neither an OCI layout (index.json) nor a docker-save archive (manifest.json)",
        layout_dir.display()
    )
}

fn read_oci_layout_blob(layout_dir: &Path, digest: &str) -> Result<Vec<u8>> {
    let hex = validate_sha256_digest(digest)?;
    let rel = PathBuf::from("blobs").join("sha256").join(hex);
    let bytes = read_regular_in_dir(layout_dir, &rel)
        .with_context(|| format!("reading OCI blob {digest}"))?;
    verify_sha256(&bytes, digest)?;
    Ok(bytes)
}

/// Extracts an outer OCI or `docker save` archive tarball into `dst_dir`,
/// rejecting any symlink, hardlink, or path traversal entry.
fn extract_outer_archive_no_symlinks(archive_path: &Path, dst_dir: &Path) -> Result<()> {
    let mut file = File::open(archive_path)
        .with_context(|| format!("opening archive {}", archive_path.display()))?;
    let mut magic = [0u8; 4];
    let n = file.read(&mut magic)?;
    file.seek(SeekFrom::Start(0))?;

    if n >= 2 && magic[0] == 0x1f && magic[1] == 0x8b {
        let gz = flate2::read::GzDecoder::new(BufReader::new(file));
        extract_outer_tar_reader(gz, dst_dir)
    } else if n >= 4 && magic == [0x28, 0xb5, 0x2f, 0xfd] {
        let zs = zstd::stream::read::Decoder::new(BufReader::new(file))
            .context("initializing zstd decoder for OCI archive")?;
        extract_outer_tar_reader(zs, dst_dir)
    } else {
        extract_outer_tar_reader(BufReader::new(file), dst_dir)
    }
}

fn extract_outer_tar_reader<R: Read>(reader: R, dst_dir: &Path) -> Result<()> {
    let mut archive = tar::Archive::new(reader);
    for entry_res in archive.entries().context("reading outer OCI archive")? {
        let mut entry = entry_res.context("reading outer OCI archive entry")?;
        let raw_path = entry.path().context("reading outer archive path")?.into_owned();
        let rel = sanitize_relative_path(&raw_path)?;
        if rel.as_os_str().is_empty() {
            continue;
        }
        let entry_type = entry.header().entry_type();
        match entry_type {
            tar::EntryType::Directory => {
                verify_no_symlink_ancestors(dst_dir, &rel)?;
                let dest = dst_dir.join(&rel);
                if let Ok(meta) = fs::symlink_metadata(&dest)
                    && !meta.is_dir()
                {
                    remove_path_force(&dest)?;
                }
                fs::create_dir_all(&dest)?;
            }
            tar::EntryType::Regular | tar::EntryType::Continuous => {
                verify_no_symlink_ancestors(dst_dir, &rel)?;
                let dest = dst_dir.join(&rel);
                if let Some(parent) = dest.parent() {
                    fs::create_dir_all(parent)?;
                }
                if fs::symlink_metadata(&dest).is_ok() {
                    remove_path_force(&dest)?;
                }
                let mut out = File::create(&dest)
                    .with_context(|| format!("creating {}", dest.display()))?;
                io::copy(&mut entry, &mut out)?;
            }
            tar::EntryType::Symlink | tar::EntryType::Link => {
                bail!(
                    "refusing symlink/hardlink entry {} in outer OCI/docker archive",
                    rel.display()
                );
            }
            _ => {}
        }
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct EntryMeta {
    uid: u32,
    gid: u32,
    mode: u32,
}

#[allow(clippy::too_many_arguments, reason = "internal staging commit helper")]
fn finalize_staged_oci_image(
    home: &Home,
    guest_arch: &str,
    digest: &str,
    key_hex: &str,
    config_bytes: &[u8],
    rootfs: &Path,
    meta_map: &BTreeMap<PathBuf, EntryMeta>,
    stage_dir: &Path,
) -> Result<ResolvedOciImage> {
    let config = parse_raw_image_config(config_bytes, rootfs)?;
    let erofs_out = cached_erofs_path(home, guest_arch, key_hex);
    if !erofs_out.exists() {
        let merged_tar = stage_dir.join("merged-rootfs.tar");
        pack_rootfs_to_tar(rootfs, meta_map, &merged_tar)?;
        let tmp = crate::image::temp_beside(&erofs_out);
        crate::image::from_tar_preserve_owner(&merged_tar, &tmp)?;
        crate::image::place(&tmp, &erofs_out)?;
    }
    let cfg_path = cached_config_path(home, guest_arch, key_hex);
    write_json_atomic(&cfg_path, &config)?;
    let image_hash = crate::image::hash_file(&erofs_out)?;
    Ok(ResolvedOciImage {
        image_path: erofs_out,
        image_hash,
        digest: digest.to_string(),
        config,
    })
}

/// Writes the unpacked `rootfs` into a deterministic tar archive using the
/// exact `(uid, gid, mode)` metadata recorded from the OCI layers, so
/// `mkfs.erofs --tar=f` preserves container ownership and permissions without
/// needing root on the host.
fn pack_rootfs_to_tar(
    rootfs: &Path,
    meta_map: &BTreeMap<PathBuf, EntryMeta>,
    out_tar: &Path,
) -> Result<()> {
    let file = File::create(out_tar)
        .with_context(|| format!("creating merged rootfs tar {}", out_tar.display()))?;
    let mut builder = tar::Builder::new(io::BufWriter::new(file));
    builder.follow_symlinks(false);
    let mut seen_inodes: HashMap<(u64, u64), PathBuf> = HashMap::new();

    for (rel, emeta) in meta_map {
        if rel.as_os_str().is_empty() {
            continue;
        }
        let abs = rootfs.join(rel);
        let Ok(fs_meta) = fs::symlink_metadata(&abs) else {
            continue;
        };

        let mut header = tar::Header::new_gnu();
        header.set_uid(u64::from(emeta.uid));
        header.set_gid(u64::from(emeta.gid));
        header.set_mode(emeta.mode & 0o7777);
        header.set_mtime(1);

        if fs_meta.file_type().is_symlink() {
            let target = fs::read_link(&abs)
                .with_context(|| format!("reading symlink {}", abs.display()))?;
            header.set_entry_type(tar::EntryType::Symlink);
            header.set_size(0);
            builder
                .append_link(&mut header, rel, &target)
                .with_context(|| format!("packing symlink {}", rel.display()))?;
        } else if fs_meta.is_dir() {
            header.set_entry_type(tar::EntryType::Directory);
            header.set_size(0);
            builder
                .append_data(&mut header, rel, io::empty())
                .with_context(|| format!("packing dir {}", rel.display()))?;
        } else if fs_meta.is_file() {
            let inode_key = (fs_meta.dev(), fs_meta.ino());
            if fs_meta.nlink() > 1
                && let Some(first_rel) = seen_inodes.get(&inode_key)
            {
                header.set_entry_type(tar::EntryType::Link);
                header.set_size(0);
                builder
                    .append_link(&mut header, rel, first_rel)
                    .with_context(|| {
                        format!(
                            "packing hardlink {} -> {}",
                            rel.display(),
                            first_rel.display()
                        )
                    })?;
            } else {
                if fs_meta.nlink() > 1 {
                    seen_inodes.insert(inode_key, rel.clone());
                }
                header.set_entry_type(tar::EntryType::Regular);
                header.set_size(fs_meta.len());
                let mut f = File::open(&abs)
                    .with_context(|| format!("opening {} for tar pack", abs.display()))?;
                builder
                    .append_data(&mut header, rel, &mut f)
                    .with_context(|| format!("packing file {}", rel.display()))?;
            }
        }
    }

    builder.finish().context("finalizing merged rootfs tar")?;
    Ok(())
}

// =========================================================================
// Deterministic OCI Layer Unpacker (gzip / zstd / plain tar + whiteouts)
// =========================================================================

struct Sha256Reader<R> {
    inner: R,
    hasher: Sha256,
}

impl<R: Read> Sha256Reader<R> {
    fn new(inner: R) -> Self {
        Self {
            inner,
            hasher: Sha256::new(),
        }
    }

    fn finish_and_verify(mut self, expected_digest: &str) -> Result<()> {
        let expected_hex = validate_sha256_digest(expected_digest)?;
        io::copy(&mut self, &mut io::sink())
            .context("draining uncompressed OCI layer stream for diff_id check")?;
        let actual = format!("{:x}", self.hasher.finalize());
        if !actual.eq_ignore_ascii_case(expected_hex) {
            bail!(
                "uncompressed OCI layer diff_id mismatch: expected sha256:{expected_hex}, got sha256:{actual}"
            );
        }
        Ok(())
    }
}

impl<R: Read> Read for Sha256Reader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        if n > 0 {
            self.hasher.update(&buf[..n]);
        }
        Ok(n)
    }
}

fn unpack_layer_file(
    layer_path: &Path,
    rootfs: &Path,
    meta_map: &mut BTreeMap<PathBuf, EntryMeta>,
    expected_diff_id: Option<&str>,
) -> Result<()> {
    let mut file = File::open(layer_path)
        .with_context(|| format!("opening OCI layer {}", layer_path.display()))?;
    let mut magic = [0u8; 4];
    let n = file.read(&mut magic)?;
    file.seek(SeekFrom::Start(0))?;

    if n >= 2 && magic[0] == 0x1f && magic[1] == 0x8b {
        let gz = flate2::read::GzDecoder::new(BufReader::new(file));
        unpack_tar_with_optional_diff_id(gz, rootfs, meta_map, expected_diff_id)
    } else if n >= 4 && magic == [0x28, 0xb5, 0x2f, 0xfd] {
        let zs = zstd::stream::read::Decoder::new(BufReader::new(file))
            .context("initializing zstd decoder for OCI layer")?;
        unpack_tar_with_optional_diff_id(zs, rootfs, meta_map, expected_diff_id)
    } else {
        unpack_tar_with_optional_diff_id(BufReader::new(file), rootfs, meta_map, expected_diff_id)
    }
}

fn unpack_tar_with_optional_diff_id<R: Read>(
    reader: R,
    rootfs: &Path,
    meta_map: &mut BTreeMap<PathBuf, EntryMeta>,
    expected_diff_id: Option<&str>,
) -> Result<()> {
    if let Some(diff_id) = expected_diff_id {
        let mut hashing = Sha256Reader::new(reader);
        unpack_tar_reader(&mut hashing, rootfs, meta_map)?;
        hashing.finish_and_verify(diff_id)?;
        Ok(())
    } else {
        unpack_tar_reader(reader, rootfs, meta_map)
    }
}

const MAX_SYMLINK_HOPS: usize = 40;

/// Resolves `rel` strictly inside `rootfs`, expanding any intermediate
/// symlinks (and the final symlink when `follow_final` is true) clamped to
/// `rootfs` so no symlink can ever escape onto the host filesystem.
fn resolve_in_rootfs(rootfs: &Path, rel: &Path, follow_final: bool) -> Result<PathBuf> {
    let clean = sanitize_relative_path(rel)?;
    let mut queue: VecDeque<OsString> = clean
        .components()
        .filter_map(|c| match c {
            Component::Normal(p) => Some(p.to_os_string()),
            _ => None,
        })
        .collect();
    let mut cur: Vec<OsString> = Vec::new();
    let mut hops: usize = 0;

    while let Some(part) = queue.pop_front() {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." {
            // Clamp at rootfs root (POSIX `/.. == /`).
            cur.pop();
            continue;
        }
        cur.push(part);
        let is_last = queue.is_empty();
        if !is_last || follow_final {
            let cand_rel = join_parts(&cur);
            let cand_abs = rootfs.join(&cand_rel);
            if let Ok(meta) = fs::symlink_metadata(&cand_abs)
                && meta.file_type().is_symlink()
            {
                hops += 1;
                if hops > MAX_SYMLINK_HOPS {
                    bail!(
                        "symlink loop while resolving {} inside OCI rootfs",
                        rel.display()
                    );
                }
                let target = fs::read_link(&cand_abs).with_context(|| {
                    format!("reading in-rootfs symlink {}", cand_abs.display())
                })?;
                cur.pop();
                if target.is_absolute() {
                    cur.clear();
                }
                let mut target_parts: Vec<OsString> = Vec::new();
                for tc in target.components() {
                    match tc {
                        Component::Normal(p) => target_parts.push(p.to_os_string()),
                        Component::ParentDir => target_parts.push(OsString::from("..")),
                        Component::CurDir | Component::RootDir | Component::Prefix(_) => {}
                    }
                }
                for tp in target_parts.into_iter().rev() {
                    queue.push_front(tp);
                }
            }
        }
    }
    Ok(join_parts(&cur))
}

fn join_parts(parts: &[OsString]) -> PathBuf {
    let mut p = PathBuf::new();
    for part in parts {
        p.push(part);
    }
    p
}

/// Verifies that no proper ancestor of `rel` inside `rootfs` is a symlink.
fn verify_no_symlink_ancestors(rootfs: &Path, rel: &Path) -> Result<()> {
    let Some(parent) = rel.parent() else {
        return Ok(());
    };
    let mut cur = rootfs.to_path_buf();
    for comp in parent.components() {
        match comp {
            Component::Normal(part) => {
                cur.push(part);
                if let Ok(meta) = fs::symlink_metadata(&cur)
                    && meta.file_type().is_symlink()
                {
                    bail!(
                        "refusing to traverse symlink ancestor {} inside {}",
                        cur.display(),
                        rootfs.display()
                    );
                }
            }
            Component::CurDir => {}
            _ => bail!("unexpected non-normal path component in {}", rel.display()),
        }
    }
    Ok(())
}

/// Ensures every directory component in `dir_rel` exists as a real directory
/// inside `rootfs` (recording default `0:0 0755` metadata for newly created
/// implicit parents).
fn ensure_dir_in_rootfs(
    rootfs: &Path,
    dir_rel: &Path,
    meta_map: &mut BTreeMap<PathBuf, EntryMeta>,
) -> Result<()> {
    if dir_rel.as_os_str().is_empty() {
        return Ok(());
    }
    let mut cur_rel = PathBuf::new();
    for comp in dir_rel.components() {
        let Component::Normal(part) = comp else {
            continue;
        };
        cur_rel.push(part);
        let cur_abs = rootfs.join(&cur_rel);
        if let Ok(meta) = fs::symlink_metadata(&cur_abs) {
            if meta.is_dir() && !meta.file_type().is_symlink() {
                let _ = make_writable(&cur_abs);
                meta_map.entry(cur_rel.clone()).or_insert(EntryMeta {
                    uid: 0,
                    gid: 0,
                    mode: 0o755,
                });
                continue;
            }
            remove_path_force(&cur_abs)?;
            remove_meta_subtree(meta_map, &cur_rel);
        }
        fs::create_dir(&cur_abs)
            .with_context(|| format!("creating dir {}", cur_abs.display()))?;
        let _ = fs::set_permissions(&cur_abs, fs::Permissions::from_mode(0o700));
        meta_map.entry(cur_rel.clone()).or_insert(EntryMeta {
            uid: 0,
            gid: 0,
            mode: 0o755,
        });
    }
    Ok(())
}

fn remove_meta_subtree(meta_map: &mut BTreeMap<PathBuf, EntryMeta>, target_rel: &Path) {
    meta_map.retain(|k, _| k != target_rel && !k.starts_with(target_rel));
}

fn unpack_tar_reader<R: Read>(
    reader: R,
    rootfs: &Path,
    meta_map: &mut BTreeMap<PathBuf, EntryMeta>,
) -> Result<()> {
    let mut archive = tar::Archive::new(reader);
    let mut created_in_layer: HashSet<PathBuf> = HashSet::new();

    for entry_res in archive.entries().context("reading OCI tar entries")? {
        let mut entry = entry_res.context("reading OCI tar entry")?;
        let raw_path = entry.path().context("reading tar entry path")?.into_owned();
        let clean_rel = sanitize_relative_path(&raw_path)?;
        if clean_rel.as_os_str().is_empty() {
            continue;
        }

        // Handle OCI whiteouts (`.wh..wh..opq` and `.wh.<name>`), resolving
        // parent directories strictly inside `rootfs` so a symlink parent can
        // never delete host files or directories.
        if let Some(fname) = clean_rel.file_name().and_then(|n| n.to_str()) {
            if fname == ".wh..wh..opq" {
                let parent_raw = clean_rel.parent().unwrap_or_else(|| Path::new(""));
                let parent_rel = resolve_in_rootfs(rootfs, parent_raw, true)?;
                verify_no_symlink_ancestors(rootfs, &parent_rel)?;
                let parent_abs = rootfs.join(&parent_rel);
                if let Ok(meta) = fs::symlink_metadata(&parent_abs)
                    && meta.is_dir()
                    && !meta.file_type().is_symlink()
                {
                    clear_lower_children(
                        &parent_abs,
                        &parent_rel,
                        &created_in_layer,
                        meta_map,
                    )?;
                }
                continue;
            }
            if let Some(target_name) = fname.strip_prefix(".wh.") {
                if target_name.is_empty()
                    || target_name == "."
                    || target_name == ".."
                    || target_name.contains('/')
                {
                    bail!("invalid OCI whiteout entry {fname:?}");
                }
                let parent_raw = clean_rel.parent().unwrap_or_else(|| Path::new(""));
                let parent_rel = resolve_in_rootfs(rootfs, parent_raw, true)?;
                let target_rel = parent_rel.join(target_name);
                verify_no_symlink_ancestors(rootfs, &target_rel)?;
                let target_abs = rootfs.join(&target_rel);
                remove_path_force(&target_abs)?;
                remove_meta_subtree(meta_map, &target_rel);
                continue;
            }
        }

        let rel = resolve_in_rootfs(rootfs, &clean_rel, false)?;
        if rel.as_os_str().is_empty() {
            continue;
        }
        verify_no_symlink_ancestors(rootfs, &rel)?;
        if let Some(parent_rel) = rel.parent() {
            ensure_dir_in_rootfs(rootfs, parent_rel, meta_map)?;
        }
        let dest = rootfs.join(&rel);

        let entry_type = entry.header().entry_type();
        let uid = entry.header().uid().unwrap_or(0) as u32;
        let gid = entry.header().gid().unwrap_or(0) as u32;
        let mode = entry.header().mode().unwrap_or(0o644) & 0o7777;
        let emeta = EntryMeta { uid, gid, mode };

        match entry_type {
            tar::EntryType::Directory => {
                if let Ok(meta) = fs::symlink_metadata(&dest)
                    && (!meta.is_dir() || meta.file_type().is_symlink())
                {
                    remove_path_force(&dest)?;
                    remove_meta_subtree(meta_map, &rel);
                }
                if fs::symlink_metadata(&dest).is_err() {
                    fs::create_dir(&dest)
                        .with_context(|| format!("creating dir {}", dest.display()))?;
                }
                let _ = fs::set_permissions(&dest, fs::Permissions::from_mode(0o700));
                meta_map.insert(rel.clone(), emeta);
                created_in_layer.insert(rel);
            }
            tar::EntryType::Regular | tar::EntryType::Continuous => {
                if fs::symlink_metadata(&dest).is_ok() {
                    remove_path_force(&dest)?;
                    remove_meta_subtree(meta_map, &rel);
                }
                let mut out = File::create(&dest)
                    .with_context(|| format!("creating {}", dest.display()))?;
                io::copy(&mut entry, &mut out)?;
                let _ = fs::set_permissions(&dest, fs::Permissions::from_mode(0o600));
                meta_map.insert(rel.clone(), emeta);
                created_in_layer.insert(rel);
            }
            tar::EntryType::Symlink => {
                let Some(link_name) = entry.link_name()? else {
                    continue;
                };
                if fs::symlink_metadata(&dest).is_ok() {
                    remove_path_force(&dest)?;
                    remove_meta_subtree(meta_map, &rel);
                }
                symlink(link_name.as_ref(), &dest)
                    .with_context(|| format!("creating symlink {}", dest.display()))?;
                meta_map.insert(
                    rel.clone(),
                    EntryMeta {
                        uid,
                        gid,
                        mode: 0o777,
                    },
                );
                created_in_layer.insert(rel);
            }
            tar::EntryType::Link => {
                let Some(link_name) = entry.link_name()? else {
                    bail!("OCI tar hardlink {} missing link target", rel.display());
                };
                let target_clean = sanitize_relative_path(link_name.as_ref())?;
                let target_rel = resolve_in_rootfs(rootfs, &target_clean, false)?;
                verify_no_symlink_ancestors(rootfs, &target_rel)?;
                let target_abs = rootfs.join(&target_rel);
                let target_meta = fs::symlink_metadata(&target_abs).with_context(|| {
                    format!(
                        "OCI hardlink {} target {} does not exist inside rootfs",
                        rel.display(),
                        target_rel.display()
                    )
                })?;
                if target_meta.file_type().is_symlink() || target_meta.is_dir() {
                    bail!(
                        "OCI hardlink {} target {} must be a regular file",
                        rel.display(),
                        target_rel.display()
                    );
                }
                if fs::symlink_metadata(&dest).is_ok() {
                    remove_path_force(&dest)?;
                    remove_meta_subtree(meta_map, &rel);
                }
                fs::hard_link(&target_abs, &dest).with_context(|| {
                    format!(
                        "creating hard link {} -> {}",
                        dest.display(),
                        target_abs.display()
                    )
                })?;
                let inherited = meta_map.get(&target_rel).copied().unwrap_or(emeta);
                meta_map.insert(rel.clone(), inherited);
                created_in_layer.insert(rel);
            }
            // Device nodes and FIFOs cannot be created unprivileged on the host
            // and are safely skipped; PAX/GNU headers are handled by `tar`.
            _ => {}
        }
    }
    Ok(())
}

fn sanitize_relative_path(path: &Path) -> Result<PathBuf> {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Normal(part) => out.push(part),
            Component::CurDir | Component::RootDir | Component::Prefix(_) => {}
            Component::ParentDir => {
                bail!("OCI tar entry escapes rootfs via '..': {}", path.display());
            }
        }
    }
    Ok(out)
}

fn clear_lower_children(
    dir_abs: &Path,
    dir_rel: &Path,
    created_in_layer: &HashSet<PathBuf>,
    meta_map: &mut BTreeMap<PathBuf, EntryMeta>,
) -> Result<()> {
    let _ = make_writable(dir_abs);
    for entry in fs::read_dir(dir_abs)? {
        let entry = entry?;
        let child_rel = dir_rel.join(entry.file_name());
        if created_in_layer.contains(&child_rel) {
            continue;
        }
        remove_path_force(&entry.path())?;
        remove_meta_subtree(meta_map, &child_rel);
    }
    Ok(())
}

fn remove_path_force(path: &Path) -> Result<()> {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return Ok(());
    };
    if meta.is_dir() && !meta.file_type().is_symlink() {
        let _ = make_tree_writable(path);
        fs::remove_dir_all(path).with_context(|| format!("removing dir {}", path.display()))?;
    } else {
        if let Some(parent) = path.parent() {
            let _ = make_writable(parent);
        }
        fs::remove_file(path).with_context(|| format!("removing file {}", path.display()))?;
    }
    Ok(())
}

fn make_writable(path: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() {
        return Ok(());
    }
    let mode = meta.permissions().mode();
    let needed = if meta.is_dir() { 0o700 } else { 0o200 };
    if mode & needed != needed {
        fs::set_permissions(path, fs::Permissions::from_mode(mode | needed))?;
    }
    Ok(())
}

fn make_tree_writable(root: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(root)?;
    if meta.file_type().is_symlink() {
        return Ok(());
    }
    if meta.is_dir() {
        let _ = make_writable(root);
        if let Ok(rd) = fs::read_dir(root) {
            for entry in rd.flatten() {
                let _ = make_tree_writable(&entry.path());
            }
        }
    } else {
        let _ = make_writable(root);
    }
    Ok(())
}

fn sha256_digest(bytes: &[u8]) -> String {
    format!("sha256:{:x}", Sha256::digest(bytes))
}

fn verify_sha256(bytes: &[u8], expected: &str) -> Result<()> {
    let expected_hex = validate_sha256_digest(expected)?;
    let actual = format!("{:x}", Sha256::digest(bytes));
    if !actual.eq_ignore_ascii_case(expected_hex) {
        bail!("OCI blob digest mismatch: expected sha256:{expected_hex}, got sha256:{actual}");
    }
    Ok(())
}

fn verify_file_sha256(path: &Path, expected: &str) -> Result<()> {
    let expected_hex = validate_sha256_digest(expected)?;
    let mut file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let actual = format!("{:x}", hasher.finalize());
    if !actual.eq_ignore_ascii_case(expected_hex) {
        bail!(
            "OCI blob {} digest mismatch: expected sha256:{expected_hex}, got sha256:{actual}",
            path.display()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_gzip_tar(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        {
            let mut builder = tar::Builder::new(&mut gz);
            for (path, data) in entries {
                let mut hdr = tar::Header::new_gnu();
                hdr.set_size(data.len() as u64);
                hdr.set_mode(0o644);
                hdr.set_cksum();
                builder.append_data(&mut hdr, path, *data).unwrap();
            }
            builder.finish().unwrap();
        }
        gz.finish().unwrap()
    }

    #[test]
    fn parse_registry_ref_handles_hub_custom_ports_and_digests() {
        let a = parse_registry_ref("alpine").unwrap();
        assert_eq!(a.registry, "registry-1.docker.io");
        assert_eq!(a.repository, "library/alpine");
        assert_eq!(a.reference, "latest");
        assert!(!a.is_digest);

        let v = parse_registry_ref("valkey/valkey:9.2").unwrap();
        assert_eq!(v.registry, "registry-1.docker.io");
        assert_eq!(v.repository, "valkey/valkey");
        assert_eq!(v.reference, "9.2");

        let g = parse_registry_ref("ghcr.io/org/app:v1.0").unwrap();
        assert_eq!(g.registry, "ghcr.io");
        assert_eq!(g.repository, "org/app");
        assert_eq!(g.reference, "v1.0");

        let l = parse_registry_ref("localhost:5000/my/svc:dev").unwrap();
        assert_eq!(l.registry, "localhost:5000");
        assert_eq!(l.repository, "my/svc");
        assert_eq!(l.reference, "dev");

        let dig = format!("sha256:{}", "a".repeat(64));
        let d = parse_registry_ref(&format!("docker.io/redis@{dig}")).unwrap();
        assert_eq!(d.registry, "registry-1.docker.io");
        assert_eq!(d.repository, "library/redis");
        assert_eq!(d.reference, dig);
        assert!(d.is_digest);
    }

    #[test]
    fn parse_www_authenticate_bearer_parses_quoted_fields() {
        let hdr = format!(
            "Bearer {BEARER_TOKEN_URL_KEY}=\"https://auth.docker.io/token\",service=\"registry.docker.io\",scope=\"repository:library/alpine:pull\""
        );
        let map = parse_www_authenticate_bearer(&hdr).unwrap();
        assert_eq!(map[BEARER_TOKEN_URL_KEY], "https://auth.docker.io/token");
        assert_eq!(map["service"], "registry.docker.io");
        assert_eq!(map["scope"], "repository:library/alpine:pull");
    }

    #[test]
    fn oci_layer_unpack_applies_whiteouts_opaque_dirs_and_rejects_traversal() {
        let tmp = std::env::temp_dir().join(format!("rewind-oci-layer-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let rootfs = tmp.join("rootfs");
        fs::create_dir_all(&rootfs).unwrap();

        let layer1 = tmp.join("l1.tar.gz");
        fs::write(
            &layer1,
            build_gzip_tar(&[
                ("etc/keep.txt", b"keep"),
                ("etc/remove_me.txt", b"gone"),
                ("var/old/a.txt", b"old_a"),
                ("var/old/b.txt", b"old_b"),
                ("etc/passwd", b"root:x:0:0:root:/root:/bin/sh\nvalkey:x:999:998::/data:/bin/sh\n"),
                ("etc/group", b"valkey:x:998:\n"),
            ]),
        )
        .unwrap();

        let layer2 = tmp.join("l2.tar.gz");
        fs::write(
            &layer2,
            build_gzip_tar(&[
                ("etc/.wh.remove_me.txt", b""),
                ("var/old/.wh..wh..opq", b""),
                ("var/old/c.txt", b"new_c"),
            ]),
        )
        .unwrap();

        let mut meta_map = BTreeMap::new();
        unpack_layer_file(&layer1, &rootfs, &mut meta_map, None).unwrap();
        unpack_layer_file(&layer2, &rootfs, &mut meta_map, None).unwrap();

        assert_eq!(fs::read_to_string(rootfs.join("etc/keep.txt")).unwrap(), "keep");
        assert!(!rootfs.join("etc/remove_me.txt").exists());
        assert!(!rootfs.join("var/old/a.txt").exists());
        assert!(!rootfs.join("var/old/b.txt").exists());
        assert_eq!(fs::read_to_string(rootfs.join("var/old/c.txt")).unwrap(), "new_c");
        assert!(!meta_map.contains_key(Path::new("etc/remove_me.txt")));
        assert!(!meta_map.contains_key(Path::new("var/old/a.txt")));

        assert_eq!(resolve_container_user("valkey", &rootfs), (Some(999), Some(998)));
        assert_eq!(resolve_container_user("1000:1001", &rootfs), (Some(1000), Some(1001)));

        // Path traversal must fail closed.
        assert!(sanitize_relative_path(Path::new("../escape")).is_err());
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn symlink_escape_cannot_write_delete_wipe_or_hardlink_host_files() {
        let tmp = std::env::temp_dir().join(format!(
            "rewind-oci-symlink-escape-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        let host_victim_dir = tmp.join("host_victim");
        let rootfs = tmp.join("rootfs");
        fs::create_dir_all(&host_victim_dir).unwrap();
        fs::create_dir_all(&rootfs).unwrap();
        let victim_file = host_victim_dir.join("secret.txt");
        fs::write(&victim_file, "host-secret").unwrap();

        // Build a crafted layer with a symlink pointing to the host dir,
        // followed by write, whiteout, opaque dir, and legitimate in-image
        // absolute symlink (`var/run -> /run`).
        let layer_path = tmp.join("evil.tar");
        {
            let f = File::create(&layer_path).unwrap();
            let mut b = tar::Builder::new(f);

            let mut sym = tar::Header::new_gnu();
            sym.set_entry_type(tar::EntryType::Symlink);
            sym.set_size(0);
            sym.set_mode(0o777);
            sym.set_cksum();
            b.append_link(&mut sym, "escape", &host_victim_dir).unwrap();

            let mut pwn = tar::Header::new_gnu();
            pwn.set_size(3);
            pwn.set_mode(0o644);
            pwn.set_cksum();
            b.append_data(&mut pwn, "escape/pwned.txt", &b"pwn"[..]).unwrap();

            let mut wh = tar::Header::new_gnu();
            wh.set_size(0);
            wh.set_mode(0o644);
            wh.set_cksum();
            b.append_data(&mut wh, "escape/.wh.secret.txt", &b""[..]).unwrap();

            let mut opq = tar::Header::new_gnu();
            opq.set_size(0);
            opq.set_mode(0o644);
            opq.set_cksum();
            b.append_data(&mut opq, "escape/.wh..wh..opq", &b""[..]).unwrap();

            // Legitimate Debian-style absolute symlink inside image: var/run -> /run.
            let mut run_sym = tar::Header::new_gnu();
            run_sym.set_entry_type(tar::EntryType::Symlink);
            run_sym.set_size(0);
            run_sym.set_mode(0o777);
            run_sym.set_cksum();
            b.append_link(&mut run_sym, "var/run", "/run").unwrap();

            let mut pid = tar::Header::new_gnu();
            pid.set_size(2);
            pid.set_mode(0o644);
            pid.set_cksum();
            b.append_data(&mut pid, "var/run/app.pid", &b"42"[..]).unwrap();

            b.finish().unwrap();
        }

        let mut meta_map = BTreeMap::new();
        unpack_layer_file(&layer_path, &rootfs, &mut meta_map, None).unwrap();

        // Host directory and secret file must remain completely untouched.
        assert_eq!(fs::read_to_string(&victim_file).unwrap(), "host-secret");
        assert!(!host_victim_dir.join("pwned.txt").exists());
        // Legitimate in-image absolute symlink resolved inside rootfs.
        assert_eq!(fs::read_to_string(rootfs.join("run/app.pid")).unwrap(), "42");

        // Hardlink through the escape symlink to host secret must fail closed.
        let hardlink_tar = tmp.join("evil-hardlink.tar");
        {
            let f = File::create(&hardlink_tar).unwrap();
            let mut b = tar::Builder::new(f);
            let mut hl = tar::Header::new_gnu();
            hl.set_entry_type(tar::EntryType::Link);
            hl.set_size(0);
            hl.set_mode(0o644);
            hl.set_cksum();
            b.append_link(&mut hl, "loot.txt", "escape/secret.txt").unwrap();
            b.finish().unwrap();
        }
        assert!(unpack_layer_file(&hardlink_tar, &rootfs, &mut meta_map, None).is_err());
        assert!(!rootfs.join("loot.txt").exists());

        // Malicious whiteout names `.wh...` (`..`) and `.wh..` (`.`) must fail closed.
        for bad_wh in [".wh...", "sub/.wh...", ".wh.."] {
            let wh_tar = tmp.join("evil-wh.tar");
            {
                let f = File::create(&wh_tar).unwrap();
                let mut b = tar::Builder::new(f);
                let mut hdr = tar::Header::new_gnu();
                hdr.set_size(0);
                hdr.set_mode(0o644);
                hdr.set_cksum();
                b.append_data(&mut hdr, bad_wh, &b""[..]).unwrap();
                b.finish().unwrap();
            }
            assert!(
                unpack_layer_file(&wh_tar, &rootfs, &mut meta_map, None).is_err(),
                "expected {bad_wh} to be rejected"
            );
            assert!(rootfs.is_dir());
        }

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn outer_archive_and_oci_dir_reject_symlinks_and_bad_diff_ids() {
        let tmp = std::env::temp_dir().join(format!(
            "rewind-oci-outer-sec-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        // Outer archive with symlink must fail closed.
        let bad_outer = tmp.join("outer-sym.tar");
        {
            let f = File::create(&bad_outer).unwrap();
            let mut b = tar::Builder::new(f);
            let mut sym = tar::Header::new_gnu();
            sym.set_entry_type(tar::EntryType::Symlink);
            sym.set_size(0);
            sym.set_mode(0o777);
            sym.set_cksum();
            b.append_link(&mut sym, "cfg.json", "/etc/passwd").unwrap();
            b.finish().unwrap();
        }
        let dst = tmp.join("out");
        fs::create_dir_all(&dst).unwrap();
        assert!(extract_outer_archive_no_symlinks(&bad_outer, &dst).is_err());

        // `open_regular_in_dir` rejects symlink components in an oci-dir.
        let oci_dir = tmp.join("oci-dir");
        fs::create_dir_all(&oci_dir).unwrap();
        let host_file = tmp.join("host.txt");
        fs::write(&host_file, "secret").unwrap();
        symlink(&host_file, oci_dir.join("leak.json")).unwrap();
        assert!(read_regular_in_dir(&oci_dir, Path::new("leak.json")).is_err());

        // Uncompressed layer diff_id mismatch fails closed.
        let layer_gz = tmp.join("layer.tar.gz");
        fs::write(&layer_gz, build_gzip_tar(&[("a.txt", b"hello")])).unwrap();
        let rootfs = tmp.join("rootfs");
        fs::create_dir_all(&rootfs).unwrap();
        let mut meta_map = BTreeMap::new();
        let wrong_digest = format!("sha256:{}", "0".repeat(64));
        assert!(unpack_layer_file(&layer_gz, &rootfs, &mut meta_map, Some(&wrong_digest)).is_err());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn token_auth_enforces_https_and_registry_domain_scoping() {
        assert!(should_send_basic_auth_to_token_endpoint(
            "registry-1.docker.io",
            "https://auth.docker.io/token"
        ));
        assert!(should_send_basic_auth_to_token_endpoint(
            "ghcr.io",
            "https://ghcr.io/token"
        ));
        assert!(!should_send_basic_auth_to_token_endpoint(
            "ghcr.io",
            "http://ghcr.io/token"
        ));
        assert!(!should_send_basic_auth_to_token_endpoint(
            "ghcr.io",
            "https://attacker.example/token"
        ));
        assert!(should_send_basic_auth_to_token_endpoint(
            "localhost:5000",
            "http://localhost:5001/token"
        ));
    }

    #[test]
    fn pack_rootfs_to_tar_preserves_exact_uid_gid_and_mode() {
        let tmp = std::env::temp_dir().join(format!(
            "rewind-oci-owner-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        let rootfs = tmp.join("rootfs");
        fs::create_dir_all(&rootfs).unwrap();

        let in_layer = tmp.join("in.tar");
        {
            let f = File::create(&in_layer).unwrap();
            let mut b = tar::Builder::new(f);
            let mut dh = tar::Header::new_gnu();
            dh.set_entry_type(tar::EntryType::Directory);
            dh.set_size(0);
            dh.set_uid(1001);
            dh.set_gid(1002);
            dh.set_mode(0o750);
            dh.set_cksum();
            b.append_data(&mut dh, "app", io::empty()).unwrap();

            let mut fh = tar::Header::new_gnu();
            fh.set_size(4);
            fh.set_uid(1001);
            fh.set_gid(1002);
            fh.set_mode(0o444);
            fh.set_cksum();
            b.append_data(&mut fh, "app/ro.txt", &b"data"[..]).unwrap();
            b.finish().unwrap();
        }

        let mut meta_map = BTreeMap::new();
        unpack_layer_file(&in_layer, &rootfs, &mut meta_map, None).unwrap();
        let merged = tmp.join("merged.tar");
        pack_rootfs_to_tar(&rootfs, &meta_map, &merged).unwrap();

        let mut archive = tar::Archive::new(File::open(&merged).unwrap());
        let mut seen = BTreeMap::new();
        for e in archive.entries().unwrap() {
            let e = e.unwrap();
            let p = e.path().unwrap().into_owned();
            seen.insert(
                p,
                (
                    e.header().uid().unwrap(),
                    e.header().gid().unwrap(),
                    e.header().mode().unwrap() & 0o7777,
                ),
            );
        }
        assert_eq!(seen[Path::new("app")], (1001, 1002, 0o750));
        assert_eq!(seen[Path::new("app/ro.txt")], (1001, 1002, 0o444));
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn collect_oci_leftovers_sweeps_staging_and_orphaned_metadata_only() {
        let tmp = std::env::temp_dir().join(format!(
            "rewind-oci-gc-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        let home = Home::at(tmp.join("home")).unwrap();
        fs::create_dir_all(home.images()).unwrap();
        fs::create_dir_all(home.oci_cache().join("staging/pull-999-1")).unwrap();
        fs::create_dir_all(home.oci_cache().join("staging/pull-4242-0")).unwrap();
        fs::create_dir_all(home.oci_cache().join("configs")).unwrap();
        fs::create_dir_all(home.oci_cache().join("refs")).unwrap();

        let keep_hex = "a".repeat(32);
        let orphan_hex = "b".repeat(32);
        let keep_erofs = cached_erofs_path(&home, "amd64", &keep_hex);
        fs::write(&keep_erofs, b"erofs").unwrap();
        let keep_meta = fs::metadata(&keep_erofs).unwrap();
        let mut used = HashSet::new();
        used.insert((keep_meta.dev(), keep_meta.ino()));

        let keep_cfg = cached_config_path(&home, "amd64", &keep_hex);
        let orphan_cfg = cached_config_path(&home, "amd64", &orphan_hex);
        write_json_atomic(&keep_cfg, &OciImageConfig::default()).unwrap();
        write_json_atomic(&orphan_cfg, &OciImageConfig::default()).unwrap();

        let keep_ref = cached_ref_path(&home, "amd64", "keep:latest");
        let orphan_ref = cached_ref_path(&home, "amd64", "orphan:latest");
        write_json_atomic(
            &keep_ref,
            &CachedRefPointer {
                canonical_ref: "keep:latest".into(),
                digest: format!("sha256:{}", "a".repeat(64)),
                key_hex: keep_hex,
            },
        )
        .unwrap();
        write_json_atomic(
            &orphan_ref,
            &CachedRefPointer {
                canonical_ref: "orphan:latest".into(),
                digest: format!("sha256:{}", "b".repeat(64)),
                key_hex: orphan_hex,
            },
        )
        .unwrap();

        let leftovers: HashSet<PathBuf> = collect_oci_leftovers(&home, &used, |pid| pid == 4242)
            .unwrap()
            .into_iter()
            .map(|(p, _)| p)
            .collect();
        assert!(leftovers.contains(&home.oci_cache().join("staging/pull-999-1")));
        assert!(!leftovers.contains(&home.oci_cache().join("staging/pull-4242-0")));
        assert!(leftovers.contains(&orphan_cfg));
        assert!(leftovers.contains(&orphan_ref));
        assert!(!leftovers.contains(&keep_cfg));
        assert!(!leftovers.contains(&keep_ref));
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn offline_mode_fails_closed_for_uncached_digest_pinned_ref() {
        let tmp = std::env::temp_dir().join(format!(
            "rewind-oci-offline-digest-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        let home = Home::at(tmp.join("home")).unwrap();
        fs::create_dir_all(home.images()).unwrap();
        let dig = format!("sha256:{}", "c".repeat(64));
        let rref = parse_registry_ref(&format!("alpine@{dig}")).unwrap();
        let err = resolve_registry_image_with_mode(&home, &rref, "amd64", true).unwrap_err();
        assert!(err.to_string().contains("REWIND_OCI_OFFLINE=1"));
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn merge_oci_runtime_defaults_follows_docker_semantics() {
        let oci = OciImageConfig {
            entrypoint: vec!["/usr/local/bin/docker-entrypoint.sh".into()],
            cmd: vec!["valkey-server".into()],
            env: vec!["PATH=/usr/local/bin:/usr/bin:/bin".into(), "FOO=from_img".into()],
            working_dir: Some("/data".into()),
            user: Some("999:999".into()),
            uid: Some(999),
            gid: Some(999),
        };
        // Default: entrypoint + cmd
        let merged = merge_oci_runtime_defaults(
            &oci,
            None,
            &[],
            &[("FOO".into(), "override".into()), ("BAR".into(), "1".into())],
            None,
            None,
            None,
        )
        .unwrap();
        assert_eq!(
            merged.argv,
            vec!["/usr/local/bin/docker-entrypoint.sh", "valkey-server"]
        );
        assert!(merged.env.contains(&("FOO".into(), "override".into())));
        assert!(merged.env.contains(&("BAR".into(), "1".into())));
        assert_eq!(merged.cwd, "/data");
        assert_eq!((merged.uid, merged.gid), (999, 999));

        // Explicit command replaces Cmd while keeping Entrypoint.
        let merged2 = merge_oci_runtime_defaults(
            &oci,
            None,
            &["valkey-server".into(), "--appendonly".into(), "yes".into()],
            &[],
            None,
            None,
            None,
        )
        .unwrap();
        assert_eq!(
            merged2.argv,
            vec!["/usr/local/bin/docker-entrypoint.sh", "valkey-server", "--appendonly", "yes"]
        );

        // Explicit empty entrypoint clears Entrypoint.
        let merged3 = merge_oci_runtime_defaults(
            &oci,
            Some(&[]),
            &["/bin/sh".into(), "-c".into(), "echo hi".into()],
            &[],
            Some("/app"),
            Some(0),
            Some(0),
        )
        .unwrap();
        assert_eq!(merged3.argv, vec!["/bin/sh", "-c", "echo hi"]);
        assert_eq!(merged3.cwd, "/app");
        assert_eq!((merged3.uid, merged3.gid), (0, 0));
    }

    #[test]
    fn formats_oci_registry_errors_compactly() {
        let oci_json =
            r#"{"errors":[{"code":"MANIFEST_UNKNOWN","message":"manifest unknown","detail":{}}]}"#;
        assert_eq!(
            format_registry_error(404, oci_json),
            "HTTP 404 (MANIFEST_UNKNOWN: manifest unknown)"
        );
        let auth_json = r#"{"details":"incorrect username or password"}"#;
        assert_eq!(
            format_registry_error(401, auth_json),
            "HTTP 401 (incorrect username or password)"
        );
        assert_eq!(format_registry_error(502, "   "), "HTTP 502");
        let long_html = format!("<html>{}</html>", "x".repeat(300));
        let formatted = format_registry_error(500, &long_html);
        assert!(formatted.starts_with("HTTP 500: <html>"));
        assert!(formatted.ends_with("..."));
        assert!(formatted.len() < 230);
    }
}
