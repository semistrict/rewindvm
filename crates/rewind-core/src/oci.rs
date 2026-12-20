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

use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File};
use std::io::{self, BufReader, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{PermissionsExt, symlink};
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
        let p = PathBuf::from(rest);
        let resolved = if p.is_absolute() { p } else { base_dir.join(p) };
        return Ok(OciSource::Archive(resolved));
    }
    if let Some(rest) = trimmed.strip_prefix("oci-dir:") {
        if rest.is_empty() {
            bail!("OCI directory path must not be empty");
        }
        let p = PathBuf::from(rest);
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
    let Ok(text) = fs::read_to_string(rootfs.join("etc/passwd")) else {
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
    let text = fs::read_to_string(rootfs.join("etc/group")).ok()?;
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
    let canonical = rref.canonical_string();
    let offline = std::env::var_os("REWIND_OCI_OFFLINE")
        .is_some_and(|v| v == "1" || v == "true" || v == "yes");

    // Fast path: digest-pinned ref or offline mode checks local cache first.
    if rref.is_digest {
        let hex = validate_sha256_digest(&rref.reference)?;
        if let Some(hit) = load_cached_oci(home, guest_arch, &rref.reference, hex)? {
            return Ok(hit);
        }
    } else if offline {
        let ref_path = cached_ref_path(home, guest_arch, &canonical);
        if ref_path.is_file() {
            let ptr: CachedRefPointer = serde_json::from_slice(&fs::read(&ref_path)?)?;
            if let Some(hit) = load_cached_oci(home, guest_arch, &ptr.digest, &ptr.key_hex)? {
                return Ok(hit);
            }
        }
        bail!("OCI image {canonical} is not cached and REWIND_OCI_OFFLINE=1");
    }

    let agent = ureq::Agent::new_with_config(
        ureq::config::Config::builder()
            .http_status_as_error(false)
            .build(),
    );
    let mut bearer_token: Option<String> = None;

    let (manifest_bytes, manifest_digest) = fetch_manifest_with_auth(
        &agent,
        &rref.registry,
        &rref.repository,
        &rref.reference,
        &mut bearer_token,
    )?;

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
            let (child_bytes, _) = fetch_manifest_with_auth(
                &agent,
                &rref.registry,
                &rref.repository,
                &child_desc.digest,
                &mut bearer_token,
            )?;
            verify_sha256(&child_bytes, &child_desc.digest)?;
            let parsed: OciManifest =
                serde_json::from_slice(&child_bytes).context("parsing OCI platform manifest")?;
            (parsed, child_desc.digest)
        } else {
            let digest = manifest_digest.unwrap_or_else(|| sha256_digest(&manifest_bytes));
            let hex = validate_sha256_digest(&digest)?.to_string();
            if let Some(hit) = load_cached_oci(home, guest_arch, &digest, &hex)? {
                let _ = write_json_atomic(
                    &cached_ref_path(home, guest_arch, &canonical),
                    &CachedRefPointer {
                        canonical_ref: canonical,
                        digest: digest.clone(),
                        key_hex: hex,
                    },
                );
                return Ok(hit);
            }
            let parsed: OciManifest =
                serde_json::from_slice(&manifest_bytes).context("parsing OCI image manifest")?;
            (parsed, digest)
        };

    let key_hex = validate_sha256_digest(&resolved_digest)?.to_string();
    if let Some(hit) = load_cached_oci(home, guest_arch, &resolved_digest, &key_hex)? {
        return Ok(hit);
    }

    let stage = TempStageDir::new(&home.oci_cache().join("staging"), "pull")?;
    let rootfs = stage.path.join("rootfs");
    fs::create_dir_all(&rootfs)?;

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
        unpack_layer_file(&layer_file, &rootfs).with_context(|| {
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

fn scheme_for_registry(registry: &str) -> &'static str {
    if registry.starts_with("localhost:") || registry == "localhost" || registry.starts_with("127.")
    {
        "http"
    } else {
        "https"
    }
}

fn basic_auth_header_for_registry(registry: &str) -> Option<String> {
    if let (Ok(u), Ok(p)) = (
        std::env::var("REWIND_OCI_USERNAME"),
        std::env::var("REWIND_OCI_PASSWORD"),
    ) && !u.is_empty()
    {
        let encoded = base64::engine::general_purpose::STANDARD.encode(format!("{u}:{p}"));
        return Some(format!("Basic {encoded}"));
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
        bail!("OCI registry GET {url} failed with HTTP {status}: {body}");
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
        bail!("OCI blob GET {url} failed with HTTP {status}: {body}");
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
        bail!("OCI layer GET {url} failed with HTTP {status}: {body}");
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
    if let Some(basic) = basic_auth_header_for_registry(registry) {
        req = req.header("Authorization", &basic);
    }
    let resp = req
        .call()
        .with_context(|| format!("fetching OCI bearer token from {token_url}"))?;
    let status = resp.status().as_u16();
    if !(200..300).contains(&status) {
        let body = resp.into_body().read_to_string().unwrap_or_default();
        bail!("OCI token endpoint {token_url} returned HTTP {status}: {body}");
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
    unpack_layer_file(archive_path, &unpacked_archive)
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

    // Format A: OCI Image Layout (`index.json` + `blobs/sha256/...`).
    let index_path = layout_dir.join("index.json");
    if index_path.is_file() {
        let index_bytes = fs::read(&index_path)?;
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
            let blob_path = layout_dir.join("blobs").join("sha256").join(hex);
            verify_file_sha256(&blob_path, &layer.digest)?;
            unpack_layer_file(&blob_path, &rootfs)
                .with_context(|| format!("unpacking OCI layout layer {idx} ({})", layer.digest))?;
        }
        return finalize_staged_oci_image(home, guest_arch, digest, key_hex, &config_bytes, &rootfs);
    }

    // Format B: `docker save` legacy layout (`manifest.json` + layer tars).
    let docker_manifest_path = layout_dir.join("manifest.json");
    if docker_manifest_path.is_file() {
        let entries: Vec<DockerSaveManifestEntry> =
            serde_json::from_slice(&fs::read(&docker_manifest_path)?)
                .context("parsing docker-save manifest.json")?;
        let entry = entries
            .into_iter()
            .next()
            .context("docker-save manifest.json is empty")?;
        let cfg_rel = sanitize_relative_path(Path::new(&entry.config))?;
        let config_bytes = fs::read(layout_dir.join(&cfg_rel))
            .with_context(|| format!("reading docker-save config {}", entry.config))?;
        for (idx, layer_rel) in entry.layers.iter().enumerate() {
            let safe_rel = sanitize_relative_path(Path::new(layer_rel))?;
            let layer_path = layout_dir.join(&safe_rel);
            unpack_layer_file(&layer_path, &rootfs)
                .with_context(|| format!("unpacking docker-save layer {idx} ({layer_rel})"))?;
        }
        return finalize_staged_oci_image(home, guest_arch, digest, key_hex, &config_bytes, &rootfs);
    }

    bail!(
        "directory {} is neither an OCI layout (index.json) nor a docker-save archive (manifest.json)",
        layout_dir.display()
    )
}

fn read_oci_layout_blob(layout_dir: &Path, digest: &str) -> Result<Vec<u8>> {
    let hex = validate_sha256_digest(digest)?;
    let path = layout_dir.join("blobs").join("sha256").join(hex);
    let bytes = fs::read(&path).with_context(|| format!("reading OCI blob {}", path.display()))?;
    verify_sha256(&bytes, digest)?;
    Ok(bytes)
}

fn finalize_staged_oci_image(
    home: &Home,
    guest_arch: &str,
    digest: &str,
    key_hex: &str,
    config_bytes: &[u8],
    rootfs: &Path,
) -> Result<ResolvedOciImage> {
    let config = parse_raw_image_config(config_bytes, rootfs)?;
    let erofs_out = cached_erofs_path(home, guest_arch, key_hex);
    if !erofs_out.exists() {
        let tmp = crate::image::temp_beside(&erofs_out);
        crate::image::from_dir(rootfs, &tmp)?;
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

// =========================================================================
// Deterministic OCI Layer Unpacker (gzip / zstd / plain tar + whiteouts)
// =========================================================================

fn unpack_layer_file(layer_path: &Path, rootfs: &Path) -> Result<()> {
    let mut file = File::open(layer_path)
        .with_context(|| format!("opening OCI layer {}", layer_path.display()))?;
    let mut magic = [0u8; 4];
    let n = file.read(&mut magic)?;
    file.seek(SeekFrom::Start(0))?;

    if n >= 2 && magic[0] == 0x1f && magic[1] == 0x8b {
        let gz = flate2::read::GzDecoder::new(BufReader::new(file));
        unpack_tar_reader(gz, rootfs)
    } else if n >= 4 && magic == [0x28, 0xb5, 0x2f, 0xfd] {
        let zs = zstd::stream::read::Decoder::new(BufReader::new(file))
            .context("initializing zstd decoder for OCI layer")?;
        unpack_tar_reader(zs, rootfs)
    } else {
        unpack_tar_reader(BufReader::new(file), rootfs)
    }
}

fn unpack_tar_reader<R: Read>(reader: R, rootfs: &Path) -> Result<()> {
    let mut archive = tar::Archive::new(reader);
    let mut created_in_layer: HashSet<PathBuf> = HashSet::new();

    for entry_res in archive.entries().context("reading OCI tar entries")? {
        let mut entry = entry_res.context("reading OCI tar entry")?;
        let raw_path = entry.path().context("reading tar entry path")?.into_owned();
        let rel = sanitize_relative_path(&raw_path)?;
        if rel.as_os_str().is_empty() {
            continue;
        }

        // Handle OCI whiteouts (`.wh..wh..opq` and `.wh.<name>`).
        if let Some(fname) = rel.file_name().and_then(|n| n.to_str()) {
            if fname == ".wh..wh..opq" {
                let parent_rel = rel.parent().unwrap_or_else(|| Path::new(""));
                let parent_abs = rootfs.join(parent_rel);
                if parent_abs.is_dir() {
                    clear_lower_children(&parent_abs, parent_rel, &created_in_layer)?;
                }
                continue;
            }
            if let Some(target_name) = fname.strip_prefix(".wh.") {
                if !target_name.is_empty() && !target_name.contains('/') {
                    let parent_rel = rel.parent().unwrap_or_else(|| Path::new(""));
                    let target_abs = rootfs.join(parent_rel).join(target_name);
                    remove_path_force(&target_abs)?;
                }
                continue;
            }
        }

        let dest = rootfs.join(&rel);
        if let Some(parent) = dest.parent() {
            ensure_writable_dir(parent)?;
        }

        let entry_type = entry.header().entry_type();
        let mode = entry.header().mode().unwrap_or(0o644) & 0o7777;

        match entry_type {
            tar::EntryType::Directory => {
                if let Ok(meta) = fs::symlink_metadata(&dest)
                    && !meta.is_dir()
                {
                    remove_path_force(&dest)?;
                }
                fs::create_dir_all(&dest)?;
                let _ = fs::set_permissions(&dest, fs::Permissions::from_mode((mode | 0o700) & 0o7777));
                created_in_layer.insert(rel);
            }
            tar::EntryType::Regular | tar::EntryType::Continuous => {
                if fs::symlink_metadata(&dest).is_ok() {
                    remove_path_force(&dest)?;
                }
                let mut out = File::create(&dest)
                    .with_context(|| format!("creating {}", dest.display()))?;
                io::copy(&mut entry, &mut out)?;
                // Preserve execute/setuid bits while keeping owner-write so
                // later layers can overwrite cleanly (mkfs.erofs --all-root
                // still respects mode bits).
                let safe_mode = (mode | 0o200) & 0o7777;
                let _ = fs::set_permissions(&dest, fs::Permissions::from_mode(safe_mode));
                created_in_layer.insert(rel);
            }
            tar::EntryType::Symlink => {
                let Some(link_name) = entry.link_name()? else {
                    continue;
                };
                if fs::symlink_metadata(&dest).is_ok() {
                    remove_path_force(&dest)?;
                }
                symlink(link_name.as_ref(), &dest)
                    .with_context(|| format!("creating symlink {}", dest.display()))?;
                created_in_layer.insert(rel);
            }
            tar::EntryType::Link => {
                let Some(link_name) = entry.link_name()? else {
                    continue;
                };
                let target_rel = sanitize_relative_path(link_name.as_ref())?;
                let target_abs = rootfs.join(&target_rel);
                if fs::symlink_metadata(&dest).is_ok() {
                    remove_path_force(&dest)?;
                }
                if target_abs.exists() {
                    fs::hard_link(&target_abs, &dest).with_context(|| {
                        format!(
                            "creating hard link {} -> {}",
                            dest.display(),
                            target_abs.display()
                        )
                    })?;
                    created_in_layer.insert(rel);
                }
            }
            // Device nodes / FIFOs / PAX headers are safely skipped.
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
) -> Result<()> {
    let _ = make_writable(dir_abs);
    for entry in fs::read_dir(dir_abs)? {
        let entry = entry?;
        let child_rel = dir_rel.join(entry.file_name());
        if created_in_layer.contains(&child_rel) {
            continue;
        }
        remove_path_force(&entry.path())?;
    }
    Ok(())
}

fn ensure_writable_dir(dir: &Path) -> Result<()> {
    if let Ok(meta) = fs::symlink_metadata(dir) {
        if meta.is_dir() {
            let _ = make_writable(dir);
            return Ok(());
        }
        remove_path_force(dir)?;
    }
    fs::create_dir_all(dir)?;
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

        unpack_layer_file(&layer1, &rootfs).unwrap();
        unpack_layer_file(&layer2, &rootfs).unwrap();

        assert_eq!(fs::read_to_string(rootfs.join("etc/keep.txt")).unwrap(), "keep");
        assert!(!rootfs.join("etc/remove_me.txt").exists());
        assert!(!rootfs.join("var/old/a.txt").exists());
        assert!(!rootfs.join("var/old/b.txt").exists());
        assert_eq!(fs::read_to_string(rootfs.join("var/old/c.txt")).unwrap(), "new_c");

        assert_eq!(resolve_container_user("valkey", &rootfs), (Some(999), Some(998)));
        assert_eq!(resolve_container_user("1000:1001", &rootfs), (Some(1000), Some(1001)));

        // Path traversal must fail closed.
        assert!(sanitize_relative_path(Path::new("../escape")).is_err());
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
}
