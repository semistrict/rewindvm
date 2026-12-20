//! Parser that turns a `docker-compose.yml` / `compose.yaml` file into a
//! Rewind [`ClusterSpecFile`].
//!
//! Supported Compose constructs:
//! - `name` and top-level `x-rewind` cluster overrides (`mem_mib`, `cores`,
//!   `stop_when`, `max_virtual_ms`, `slice_us`, `network`, `faults`,
//!   `nemesis`, `packages`).
//! - `networks.<name>.ipam.config[].subnet` -> `network.subnet`.
//! - `services.<name>`: `image`, `entrypoint`, `command`, `environment`
//!   (map or list, with `${VAR:-default}` expansion), `env_file`,
//!   `working_dir`, numeric `user`, `mem_limit` / `deploy.resources.limits.memory`,
//!   `networks.<name>.ipv4_address`, `volumes` (named/anonymous volumes map to
//!   crash-consistent ext4 disks; relative UTF-8 file bind mounts map to
//!   inline `files`), `labels` (`rewind.*`), and per-service `x-rewind`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use rewind_trace::cluster::{
    ClusterSpecFile, FaultSpecFile, NemesisSpecFile, NetworkSpecFile, NodeFileSpec, NodeSpecFile,
};
use serde::Deserialize;
use serde_yaml_ng::Value;

const DEFAULT_VOLUME_DISK_MIB: u64 = 64;
const MAX_BIND_FILE_BYTES: u64 = 4 * 1024 * 1024;

/// Parses a `docker-compose.yml` / `compose.yaml` file into a [`ClusterSpecFile`].
pub fn parse_compose_file(path: &Path) -> Result<ClusterSpecFile> {
    let text = fs::read_to_string(path)
        .with_context(|| format!("reading Compose file {}", path.display()))?;
    let base_dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let fallback_name = default_cluster_name_from_path(path);
    parse_compose_str(&text, base_dir, &fallback_name)
        .with_context(|| format!("parsing Compose file {}", path.display()))
}

/// Converts a Compose file into a [`ClusterSpecFile`], optionally writing it
/// atomically to `out_path` and rebasing any relative local paths (`image`,
/// `root`, `disk_image`) against the Compose file's directory when `out_path`
/// lives in a different directory.
pub fn from_compose_file(path: &Path, out_path: Option<&Path>) -> Result<ClusterSpecFile> {
    let mut spec = parse_compose_file(path)?;
    if let Some(out) = out_path {
        let compose_dir = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let out_dir = out
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let same_dir = match (fs::canonicalize(compose_dir), fs::canonicalize(out_dir)) {
            (Ok(a), Ok(b)) => a == b,
            _ => compose_dir == out_dir,
        };
        if !same_dir {
            let abs_compose_dir =
                fs::canonicalize(compose_dir).unwrap_or_else(|_| compose_dir.to_path_buf());
            for node in &mut spec.nodes {
                if let Some(img) = &node.image {
                    node.image = Some(crate::oci::rebase_local_oci_ref(img, &abs_compose_dir));
                }
                if let Some(root) = &node.root
                    && !root.is_absolute()
                {
                    node.root = Some(abs_compose_dir.join(root));
                }
                if let Some(disk_img) = &node.disk_image
                    && !disk_img.is_absolute()
                {
                    node.disk_image = Some(abs_compose_dir.join(disk_img));
                }
            }
        }
        write_cluster_spec_json(&spec, out)?;
    }
    Ok(spec)
}

/// Atomically writes `spec` as pretty-printed JSON to `out_path` via a
/// same-directory temporary file and rename.
pub fn write_cluster_spec_json(spec: &ClusterSpecFile, out_path: &Path) -> Result<()> {
    let pretty = serde_json::to_string_pretty(spec).context("serializing cluster spec JSON")?;
    let parent = out_path
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    let file_name = out_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("cluster.json");
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    let tmp = parent.join(format!(
        ".{file_name}.tmp.{}.{nanos}",
        std::process::id()
    ));
    if let Err(err) = fs::write(&tmp, format!("{pretty}\n")) {
        let _ = fs::remove_file(&tmp);
        return Err(err).with_context(|| format!("writing {}", tmp.display()));
    }
    if let Err(err) = fs::rename(&tmp, out_path) {
        let _ = fs::remove_file(&tmp);
        return Err(err).with_context(|| {
            format!("renaming {} -> {}", tmp.display(), out_path.display())
        });
    }
    Ok(())
}

/// Parses Compose YAML text relative to `base_dir`.
pub fn parse_compose_str(
    yaml_text: &str,
    base_dir: &Path,
    fallback_name: &str,
) -> Result<ClusterSpecFile> {
    parse_compose_str_with_profiles(yaml_text, base_dir, fallback_name, None)
}

fn parse_compose_str_with_profiles(
    yaml_text: &str,
    base_dir: &Path,
    fallback_name: &str,
    active_profiles_override: Option<&HashSet<String>>,
) -> Result<ClusterSpecFile> {
    let dotenv = load_project_dotenv(base_dir)?;
    let mut doc: Value = serde_yaml_ng::from_str(yaml_text).context("invalid YAML syntax")?;
    doc.apply_merge()
        .context("expanding YAML merge keys (`<<`)")?;
    let compose: ComposeFile =
        serde_yaml_ng::from_value(doc).context("invalid Compose schema")?;

    if compose.services.is_empty() {
        bail!("Compose file defines no `services`");
    }

    warn_unsupported_keys("top-level Compose", &compose.extra, &["version", "volumes"]);

    let x_cluster = compose.x_rewind.unwrap_or_default();
    let cluster_name = compose
        .name
        .as_deref()
        .map(|s| expand_compose_vars(s, &dotenv))
        .transpose()?
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| fallback_name.to_string());

    let mut network = x_cluster.network.unwrap_or_default();
    if network.subnet.is_none() {
        network.subnet = extract_top_level_subnet(&compose.networks);
    }

    let active_profiles = match active_profiles_override {
        Some(p) => p.clone(),
        None => active_compose_profiles(&dotenv),
    };
    let mut nodes = Vec::with_capacity(compose.services.len());
    for (svc_name, svc) in &compose.services {
        if !svc.profiles.is_empty()
            && !svc.profiles.iter().any(|p| active_profiles.contains(p))
        {
            continue;
        }
        warn_unsupported_keys(
            &format!("Compose service {svc_name:?}"),
            &svc.extra,
            &["container_name"],
        );
        nodes.push(convert_service(svc_name, svc, base_dir, &dotenv)?);
    }
    if nodes.is_empty() {
        bail!(
            "Compose file has no enabled services (all services require a matching `COMPOSE_PROFILES` entry)"
        );
    }

    Ok(ClusterSpecFile {
        name: cluster_name,
        mem_mib: x_cluster.mem_mib,
        cores: x_cluster.cores,
        stop_when: x_cluster.stop_when,
        max_virtual_ms: x_cluster.max_virtual_ms,
        slice_us: x_cluster.slice_us,
        packages: x_cluster.packages,
        network,
        faults: x_cluster.faults,
        nemesis: x_cluster.nemesis,
        nodes,
    })
}

fn active_compose_profiles(dotenv: &HashMap<String, String>) -> HashSet<String> {
    lookup_compose_var("COMPOSE_PROFILES", dotenv)
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .collect()
}

fn warn_unsupported_keys(scope: &str, extra: &BTreeMap<String, Value>, benign: &[&str]) {
    let ignored: Vec<&str> = extra
        .keys()
        .map(String::as_str)
        .filter(|k| !k.starts_with("x-") && !benign.contains(k))
        .collect();
    if !ignored.is_empty() {
        eprintln!(
            "warning: {scope} ignores unsupported key(s): {}",
            ignored.join(", ")
        );
    }
}

fn join_clean(base_dir: &Path, rel: &Path) -> PathBuf {
    if rel.is_absolute() {
        return rel.to_path_buf();
    }
    let stripped = rel.strip_prefix(".").unwrap_or(rel);
    if base_dir == Path::new(".") || base_dir.as_os_str().is_empty() {
        stripped.to_path_buf()
    } else {
        base_dir.join(stripped)
    }
}

fn load_project_dotenv(base_dir: &Path) -> Result<HashMap<String, String>> {
    let path = base_dir.join(".env");
    if !path.is_file() {
        return Ok(HashMap::new());
    }
    let pairs = parse_env_file(&path)
        .with_context(|| format!("reading Compose project {}", path.display()))?;
    Ok(pairs.into_iter().collect())
}

fn default_cluster_name_from_path(path: &Path) -> String {
    let raw = path
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty() && *s != "." && *s != "..")
        .or_else(|| path.file_stem().and_then(|s| s.to_str()))
        .unwrap_or("compose-cluster");
    let sanitized: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    if sanitized.is_empty() {
        "compose-cluster".into()
    } else {
        sanitized
    }
}

#[derive(Debug, Deserialize)]
struct ComposeFile {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    services: BTreeMap<String, ComposeService>,
    #[serde(default)]
    networks: BTreeMap<String, Option<ComposeTopNetwork>>,
    #[serde(default, rename = "x-rewind")]
    x_rewind: Option<ComposeClusterRewind>,
    #[serde(flatten)]
    extra: BTreeMap<String, Value>,
}

#[derive(Debug, Default, Deserialize)]
struct ComposeClusterRewind {
    #[serde(default)]
    mem_mib: Option<u64>,
    #[serde(default)]
    cores: Option<u32>,
    #[serde(default)]
    stop_when: Option<String>,
    #[serde(default)]
    max_virtual_ms: Option<u64>,
    #[serde(default)]
    slice_us: Option<u64>,
    #[serde(default)]
    packages: Vec<String>,
    #[serde(default)]
    network: Option<NetworkSpecFile>,
    #[serde(default)]
    faults: Vec<FaultSpecFile>,
    #[serde(default)]
    nemesis: Option<NemesisSpecFile>,
}

#[derive(Debug, Default, Deserialize)]
struct ComposeTopNetwork {
    #[serde(default)]
    ipam: Option<ComposeIpam>,
}

#[derive(Debug, Default, Deserialize)]
struct ComposeIpam {
    #[serde(default)]
    config: Vec<ComposeIpamConfig>,
}

#[derive(Debug, Default, Deserialize)]
struct ComposeIpamConfig {
    #[serde(default)]
    subnet: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct ComposeService {
    #[serde(default)]
    image: Option<String>,
    #[serde(default)]
    build: Option<Value>,
    #[serde(default)]
    hostname: Option<String>,
    #[serde(default)]
    profiles: Vec<String>,
    #[serde(default)]
    extra_hosts: Option<EnvOrMap>,
    #[serde(default)]
    entrypoint: Option<StringOrList>,
    #[serde(default)]
    command: Option<StringOrList>,
    #[serde(default)]
    environment: Option<EnvOrMap>,
    #[serde(default)]
    env_file: Option<StringOrList>,
    #[serde(default)]
    working_dir: Option<String>,
    #[serde(default)]
    user: Option<StringOrInt>,
    #[serde(default)]
    volumes: Vec<ComposeVolume>,
    #[serde(default)]
    labels: Option<EnvOrMap>,
    #[serde(default)]
    networks: Option<ServiceNetworks>,
    #[serde(default)]
    mem_limit: Option<StringOrInt>,
    #[serde(default)]
    deploy: Option<ComposeDeploy>,
    #[serde(default, rename = "x-rewind")]
    x_rewind: Option<ComposeNodeRewind>,
    #[serde(flatten)]
    extra: BTreeMap<String, Value>,
}

#[derive(Debug, Default, Deserialize)]
struct ComposeNodeRewind {
    #[serde(default)]
    ip: Option<String>,
    #[serde(default)]
    role: Option<String>,
    #[serde(default)]
    zone: Option<String>,
    #[serde(default)]
    rack: Option<String>,
    #[serde(default)]
    dc: Option<String>,
    #[serde(default)]
    root: Option<PathBuf>,
    #[serde(default)]
    packages: Vec<String>,
    #[serde(default)]
    mem_mib: Option<u64>,
    #[serde(default)]
    cores: Option<u32>,
    #[serde(default)]
    clock_skew_ms: Option<i64>,
    #[serde(default)]
    clock_drift_ppm: Option<i32>,
    #[serde(default)]
    display: Option<bool>,
    #[serde(default)]
    display_width: Option<u32>,
    #[serde(default)]
    display_height: Option<u32>,
    #[serde(default)]
    disk_mib: Option<u64>,
    #[serde(default)]
    disk_image: Option<PathBuf>,
    #[serde(default)]
    disk_mount: Option<String>,
    #[serde(default)]
    nested_kvm: Option<bool>,
    #[serde(default)]
    files: Vec<NodeFileSpec>,
}

#[derive(Debug, Default, Deserialize)]
struct ComposeDeploy {
    #[serde(default)]
    replicas: Option<u64>,
    #[serde(default)]
    resources: Option<ComposeResources>,
}

#[derive(Debug, Default, Deserialize)]
struct ComposeResources {
    #[serde(default)]
    limits: Option<ComposeResourceLimits>,
}

#[derive(Debug, Default, Deserialize)]
struct ComposeResourceLimits {
    #[serde(default)]
    memory: Option<StringOrInt>,
    #[serde(default)]
    cpus: Option<StringOrFloat>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum StringOrList {
    One(String),
    Many(Vec<String>),
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum StringOrInt {
    Str(String),
    Int(u64),
}

impl StringOrInt {
    fn as_string(&self) -> String {
        match self {
            Self::Str(s) => s.clone(),
            Self::Int(n) => n.to_string(),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum StringOrFloat {
    Str(String),
    Float(f64),
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum EnvOrMap {
    List(Vec<String>),
    Map(BTreeMap<String, Option<ScalarValue>>),
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum ScalarValue {
    Str(String),
    Bool(bool),
    Int(i64),
    Uint(u64),
    Float(f64),
}

impl ScalarValue {
    fn to_string_value(&self) -> String {
        match self {
            Self::Str(s) => s.clone(),
            Self::Bool(b) => b.to_string(),
            Self::Int(n) => n.to_string(),
            Self::Uint(n) => n.to_string(),
            Self::Float(f) => f.to_string(),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum ServiceNetworks {
    List(#[expect(dead_code, reason = "deserialized for Compose list-form `networks:` syntax")] Vec<String>),
    Map(BTreeMap<String, Option<ServiceNetworkConfig>>),
}

#[derive(Debug, Default, Deserialize)]
struct ServiceNetworkConfig {
    #[serde(default)]
    ipv4_address: Option<String>,
    #[serde(default)]
    aliases: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum ComposeVolume {
    Short(String),
    Long(ComposeLongVolume),
}

#[derive(Debug, Deserialize)]
struct ComposeLongVolume {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    source: Option<String>,
    target: String,
    #[serde(default)]
    read_only: bool,
}

fn extract_top_level_subnet(
    networks: &BTreeMap<String, Option<ComposeTopNetwork>>,
) -> Option<String> {
    for net in networks.values().flatten() {
        if let Some(ipam) = &net.ipam {
            for cfg in &ipam.config {
                if let Some(subnet) = &cfg.subnet {
                    return Some(subnet.clone());
                }
            }
        }
    }
    None
}

fn convert_service(
    name: &str,
    svc: &ComposeService,
    base_dir: &Path,
    dotenv: &HashMap<String, String>,
) -> Result<NodeSpecFile> {
    if let Some(deploy) = &svc.deploy
        && let Some(replicas) = deploy.replicas
        && replicas > 1
    {
        bail!(
            "service {name:?}: `deploy.replicas: {replicas}` is not supported; \
             declare explicit services (e.g. `{name}-1`, `{name}-2`) so each node has a deterministic hostname"
        );
    }

    let x = svc.x_rewind.as_ref();
    let labels = parse_labels(svc.labels.as_ref(), dotenv)?;

    let image = match &svc.image {
        Some(raw) => Some(expand_compose_vars(raw, dotenv)?),
        None => None,
    };
    let root = x.and_then(|xr| xr.root.clone());
    let packages = x.map(|xr| xr.packages.clone()).unwrap_or_default();

    if image.is_none() && root.is_none() && packages.is_empty() {
        if svc.build.is_some() {
            bail!(
                "service {name:?} specifies `build:` without `image:`; Rewind does not run Docker builds directly; \
                 build the image first and set `image: \"docker-daemon:<tag>\"` or `image: \"oci-archive:<file.tar>\"`"
            );
        }
        bail!(
            "service {name:?} must specify `image:` (or `x-rewind.root` / `x-rewind.packages`)"
        );
    }

    let entrypoint = match &svc.entrypoint {
        Some(spec) => Some(parse_command_spec(spec, dotenv)?),
        None => None,
    };
    let command = match &svc.command {
        Some(spec) => parse_command_spec(spec, dotenv)?,
        None => Vec::new(),
    };

    // Merge env_file(s) first, then inline `environment:` overrides.
    let mut env_pairs: Vec<(String, String)> = Vec::new();
    if let Some(env_files) = &svc.env_file {
        let paths = match env_files {
            StringOrList::One(p) => vec![p.clone()],
            StringOrList::Many(ps) => ps.clone(),
        };
        for raw_path in paths {
            let expanded = expand_compose_vars(&raw_path, dotenv)?;
            let p = expand_tilde_path(&expanded);
            let resolved = join_clean(base_dir, &p);
            for (k, v) in parse_env_file(&resolved)
                .with_context(|| format!("service {name:?} env_file {}", resolved.display()))?
            {
                upsert_env(&mut env_pairs, k, v);
            }
        }
    }
    if let Some(env_spec) = &svc.environment {
        for (k, v) in parse_env_spec(env_spec, dotenv)? {
            upsert_env(&mut env_pairs, k, v);
        }
    }
    let env: Vec<String> = env_pairs
        .into_iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect();

    let cwd = match &svc.working_dir {
        Some(w) => Some(expand_compose_vars(w, dotenv)?),
        None => None,
    };

    let (uid, gid) = match &svc.user {
        Some(u) => {
            let expanded = expand_compose_vars(&u.as_string(), dotenv)?;
            parse_compose_user(name, &expanded)?
        }
        None => (None, None),
    };

    // Parse volumes -> persistent ext4 disk + bind-mounted UTF-8 config files.
    let mut disk_mount: Option<String> = x.and_then(|xr| xr.disk_mount.clone());
    let mut disk_mib: Option<u64> = x
        .and_then(|xr| xr.disk_mib)
        .or(label_parse(&labels, "rewind.disk_mib")?);
    let disk_image: Option<PathBuf> = x.and_then(|xr| xr.disk_image.clone());
    let mut files: Vec<NodeFileSpec> = x.map(|xr| xr.files.clone()).unwrap_or_default();

    for vol in &svc.volumes {
        apply_volume(
            name,
            vol,
            base_dir,
            dotenv,
            &mut disk_mount,
            &mut disk_mib,
            &mut files,
        )?;
    }

    let ip = x
        .and_then(|xr| xr.ip.clone())
        .or_else(|| labels.get("rewind.ip").cloned())
        .or_else(|| extract_service_ipv4(svc.networks.as_ref()));

    let role = x
        .and_then(|xr| xr.role.clone())
        .or_else(|| labels.get("rewind.role").cloned())
        .or_else(|| {
            labels
                .get("com.antithesis.role")
                .map(|r| match r.as_str() {
                    "driver" | "workload" | "client" => "driver".to_string(),
                    other => other.to_string(),
                })
        });

    let zone = x
        .and_then(|xr| xr.zone.clone())
        .or_else(|| labels.get("rewind.zone").cloned());
    let rack = x
        .and_then(|xr| xr.rack.clone())
        .or_else(|| labels.get("rewind.rack").cloned());
    let dc = x
        .and_then(|xr| xr.dc.clone())
        .or_else(|| labels.get("rewind.dc").cloned());

    let deploy_mem = svc
        .deploy
        .as_ref()
        .and_then(|d| d.resources.as_ref())
        .and_then(|r| r.limits.as_ref())
        .and_then(|l| l.memory.as_ref())
        .or(svc.mem_limit.as_ref())
        .map(|m| parse_memory_mib(&m.as_string()))
        .transpose()
        .with_context(|| format!("service {name:?} memory limit"))?;

    let deploy_cores = svc
        .deploy
        .as_ref()
        .and_then(|d| d.resources.as_ref())
        .and_then(|r| r.limits.as_ref())
        .and_then(|l| l.cpus.as_ref())
        .map(parse_cpus)
        .transpose()
        .with_context(|| format!("service {name:?} deploy.resources.limits.cpus"))?;

    let mem_mib = x
        .and_then(|xr| xr.mem_mib)
        .or(label_parse(&labels, "rewind.mem_mib")?)
        .or(deploy_mem);
    let cores = x
        .and_then(|xr| xr.cores)
        .or(label_parse(&labels, "rewind.cores")?)
        .or(deploy_cores);
    let clock_skew_ms = x
        .and_then(|xr| xr.clock_skew_ms)
        .or(label_parse(&labels, "rewind.clock_skew_ms")?)
        .unwrap_or(0);
    let clock_drift_ppm = x
        .and_then(|xr| xr.clock_drift_ppm)
        .or(label_parse(&labels, "rewind.clock_drift_ppm")?)
        .unwrap_or(0);

    let mut aliases = Vec::new();
    if let Some(h) = &svc.hostname {
        let expanded = expand_compose_vars(h, dotenv)?;
        let trimmed = expanded.trim();
        if !trimmed.is_empty() && trimmed != name {
            aliases.push(trimmed.to_string());
        }
    }
    for alias in extract_service_aliases(svc.networks.as_ref(), dotenv)? {
        if alias != name && !aliases.iter().any(|a| a == &alias) {
            aliases.push(alias);
        }
    }
    let extra_hosts = parse_extra_hosts(svc.extra_hosts.as_ref(), dotenv)?;

    Ok(NodeSpecFile {
        name: name.to_string(),
        ip,
        role,
        zone,
        rack,
        dc,
        root,
        image,
        packages,
        entrypoint,
        command,
        env,
        cwd,
        uid,
        gid,
        mem_mib,
        cores,
        clock_skew_ms,
        clock_drift_ppm,
        display: x.and_then(|xr| xr.display).unwrap_or(false),
        display_width: x.and_then(|xr| xr.display_width),
        display_height: x.and_then(|xr| xr.display_height),
        disk_mib,
        disk_image,
        disk_mount,
        nested_kvm: x.and_then(|xr| xr.nested_kvm).unwrap_or(false),
        files,
        aliases,
        extra_hosts,
    })
}

fn parse_labels(
    spec: Option<&EnvOrMap>,
    dotenv: &HashMap<String, String>,
) -> Result<HashMap<String, String>> {
    let mut out = HashMap::new();
    let Some(spec) = spec else {
        return Ok(out);
    };
    for (k, v) in parse_env_spec(spec, dotenv)? {
        out.insert(k, v);
    }
    Ok(out)
}

fn label_parse<T: std::str::FromStr>(
    labels: &HashMap<String, String>,
    key: &str,
) -> Result<Option<T>>
where
    T::Err: std::fmt::Display,
{
    match labels.get(key) {
        Some(raw) => raw
            .trim()
            .parse::<T>()
            .map(Some)
            .map_err(|e| anyhow::anyhow!("invalid label {key}={raw:?}: {e}")),
        None => Ok(None),
    }
}

fn extract_service_ipv4(networks: Option<&ServiceNetworks>) -> Option<String> {
    let ServiceNetworks::Map(map) = networks? else {
        return None;
    };
    for cfg in map.values().flatten() {
        if let Some(ip) = &cfg.ipv4_address {
            return Some(ip.clone());
        }
    }
    None
}

fn extract_service_aliases(
    networks: Option<&ServiceNetworks>,
    dotenv: &HashMap<String, String>,
) -> Result<Vec<String>> {
    let mut out = Vec::new();
    let Some(ServiceNetworks::Map(map)) = networks else {
        return Ok(out);
    };
    for cfg in map.values().flatten() {
        for raw in &cfg.aliases {
            let expanded = expand_compose_vars(raw, dotenv)?;
            let trimmed = expanded.trim();
            if !trimmed.is_empty() && !out.iter().any(|a| a == trimmed) {
                out.push(trimmed.to_string());
            }
        }
    }
    Ok(out)
}

fn parse_extra_hosts(
    spec: Option<&EnvOrMap>,
    dotenv: &HashMap<String, String>,
) -> Result<Vec<String>> {
    let mut out = Vec::new();
    let Some(spec) = spec else {
        return Ok(out);
    };
    match spec {
        EnvOrMap::List(items) => {
            for item in items {
                out.push(expand_compose_vars(item, dotenv)?);
            }
        }
        EnvOrMap::Map(map) => {
            for (host, val) in map {
                if let Some(ip) = val {
                    let ip_exp = expand_compose_vars(&ip.to_string_value(), dotenv)?;
                    out.push(format!("{host}:{ip_exp}"));
                }
            }
        }
    }
    Ok(out)
}

fn parse_command_spec(
    spec: &StringOrList,
    dotenv: &HashMap<String, String>,
) -> Result<Vec<String>> {
    match spec {
        StringOrList::One(s) => {
            let expanded = expand_compose_vars(s, dotenv)?;
            split_shell_words(&expanded)
        }
        StringOrList::Many(list) => {
            let mut out = Vec::with_capacity(list.len());
            for item in list {
                out.push(expand_compose_vars(item, dotenv)?);
            }
            Ok(out)
        }
    }
}

fn lookup_compose_var(key: &str, dotenv: &HashMap<String, String>) -> Option<String> {
    std::env::var(key)
        .ok()
        .or_else(|| dotenv.get(key).cloned())
}

fn parse_env_spec(
    spec: &EnvOrMap,
    dotenv: &HashMap<String, String>,
) -> Result<Vec<(String, String)>> {
    let mut out = Vec::new();
    match spec {
        EnvOrMap::List(items) => {
            for item in items {
                if let Some((k, v)) = item.split_once('=') {
                    out.push((k.to_string(), expand_compose_vars(v, dotenv)?));
                } else if let Some(v) = lookup_compose_var(item, dotenv) {
                    out.push((item.clone(), v));
                }
            }
        }
        EnvOrMap::Map(map) => {
            for (k, v) in map {
                match v {
                    Some(val) => out.push((
                        k.clone(),
                        expand_compose_vars(&val.to_string_value(), dotenv)?,
                    )),
                    None => {
                        if let Some(host_v) = lookup_compose_var(k, dotenv) {
                            out.push((k.clone(), host_v));
                        }
                    }
                }
            }
        }
    }
    Ok(out)
}

fn parse_env_file(path: &Path) -> Result<Vec<(String, String)>> {
    let text = fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let mut out = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some((k, v)) = trimmed.split_once('=') else {
            continue;
        };
        let key = k.trim().strip_prefix("export ").unwrap_or(k.trim()).trim();
        let val = strip_matching_quotes(v.trim());
        out.push((key.to_string(), val));
    }
    Ok(out)
}

fn strip_matching_quotes(s: &str) -> String {
    if s.len() >= 2
        && ((s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')))
    {
        s[1..s.len() - 1].to_string()
    } else {
        s.to_string()
    }
}

fn upsert_env(env: &mut Vec<(String, String)>, key: String, val: String) {
    if let Some((_, existing)) = env.iter_mut().find(|(k, _)| *k == key) {
        *existing = val;
    } else {
        env.push((key, val));
    }
}

fn parse_compose_user(svc_name: &str, raw: &str) -> Result<(Option<u32>, Option<u32>)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok((None, None));
    }
    let (u_str, g_str) = match trimmed.split_once(':') {
        Some((u, g)) => (u, Some(g)),
        None => (trimmed, None),
    };
    let uid = u_str.parse::<u32>().map_err(|_| {
        anyhow::anyhow!(
            "service {svc_name:?}: Compose `user: {raw:?}` must use numeric `uid` or `uid:gid`"
        )
    })?;
    let gid = match g_str {
        Some(g) if !g.is_empty() => Some(g.parse::<u32>().map_err(|_| {
            anyhow::anyhow!(
                "service {svc_name:?}: Compose `user: {raw:?}` has non-numeric gid {g:?}"
            )
        })?),
        _ => None,
    };
    Ok((Some(uid), gid))
}

fn expand_tilde_path(raw: &str) -> PathBuf {
    if let Some(rest) = raw.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME")
    {
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(raw)
}

fn apply_volume(
    svc_name: &str,
    vol: &ComposeVolume,
    base_dir: &Path,
    dotenv: &HashMap<String, String>,
    disk_mount: &mut Option<String>,
    disk_mib: &mut Option<u64>,
    files: &mut Vec<NodeFileSpec>,
) -> Result<()> {
    let (kind, source, target, read_only) = match vol {
        ComposeVolume::Short(raw) => {
            let expanded = expand_compose_vars(raw, dotenv)?;
            let parts: Vec<&str> = expanded.split(':').collect();
            match parts.as_slice() {
                [target] => ("volume".to_string(), None, (*target).to_string(), false),
                [src, target] => {
                    let is_bind = src.starts_with('.') || src.starts_with('/') || src.starts_with('~');
                    let kind = if is_bind { "bind" } else { "volume" };
                    (
                        kind.to_string(),
                        Some((*src).to_string()),
                        (*target).to_string(),
                        false,
                    )
                }
                [src, target, opts] => {
                    let is_bind = src.starts_with('.') || src.starts_with('/') || src.starts_with('~');
                    let kind = if is_bind { "bind" } else { "volume" };
                    let ro = opts.split(',').any(|o| o.trim() == "ro");
                    (
                        kind.to_string(),
                        Some((*src).to_string()),
                        (*target).to_string(),
                        ro,
                    )
                }
                _ => bail!("service {svc_name:?}: invalid volume spec {raw:?}"),
            }
        }
        ComposeVolume::Long(long) => (
            long.kind.clone(),
            long.source
                .as_deref()
                .map(|s| expand_compose_vars(s, dotenv))
                .transpose()?,
            expand_compose_vars(&long.target, dotenv)?,
            long.read_only,
        ),
    };

    if !target.starts_with('/') {
        bail!("service {svc_name:?}: volume target {target:?} must be an absolute guest path");
    }

    match kind.as_str() {
        "tmpfs" => {
            // Rewind's root OverlayFS upper layer is already writable tmpfs.
            Ok(())
        }
        "volume" => {
            if let Some(existing) = disk_mount.as_deref()
                && existing != target
            {
                bail!(
                    "service {svc_name:?}: multiple persistent volumes ({existing:?} and {target:?}) are not supported; \
                     Rewind attaches one persistent ext4 disk per node"
                );
            }
            *disk_mount = Some(target);
            if disk_mib.is_none() {
                *disk_mib = Some(DEFAULT_VOLUME_DISK_MIB);
            }
            Ok(())
        }
        "bind" => {
            let src = source.ok_or_else(|| {
                anyhow::anyhow!("service {svc_name:?}: bind volume for {target:?} is missing source")
            })?;
            let src_path = expand_tilde_path(&src);
            let resolved = join_clean(base_dir, &src_path);
            let meta = fs::metadata(&resolved).with_context(|| {
                format!(
                    "service {svc_name:?}: bind volume source {} does not exist",
                    resolved.display()
                )
            })?;
            if !meta.is_file() {
                bail!(
                    "service {svc_name:?}: directory bind mount {}:{} is not supported directly; \
                     bind-mount individual config files or pack directories into an OCI image / disk image",
                    resolved.display(),
                    target
                );
            }
            if meta.len() > MAX_BIND_FILE_BYTES {
                bail!(
                    "service {svc_name:?}: bind-mounted file {} is {} bytes (max {} bytes)",
                    resolved.display(),
                    meta.len(),
                    MAX_BIND_FILE_BYTES
                );
            }
            let contents = fs::read_to_string(&resolved).with_context(|| {
                format!(
                    "service {svc_name:?}: bind-mounted file {} must be UTF-8 text",
                    resolved.display()
                )
            })?;
            let mut mode = meta.permissions().mode() & 0o7777;
            if read_only {
                mode &= !0o222;
            }
            files.push(NodeFileSpec {
                path: target,
                contents,
                mode: Some(mode),
            });
            Ok(())
        }
        other => bail!("service {svc_name:?}: unsupported Compose volume type {other:?}"),
    }
}

fn parse_memory_mib(raw: &str) -> Result<u64> {
    let s = raw.trim().to_ascii_lowercase();
    if s.is_empty() {
        bail!("empty memory limit");
    }
    let (num_part, unit) = match s.find(|c: char| !c.is_ascii_digit() && c != '.') {
        Some(idx) => (&s[..idx], s[idx..].trim()),
        None => (s.as_str(), ""),
    };
    let val: f64 = num_part
        .parse()
        .with_context(|| format!("invalid memory quantity {raw:?}"))?;
    if !val.is_finite() || val <= 0.0 {
        bail!("memory limit {raw:?} must be positive");
    }
    let bytes = match unit {
        "" | "b" => val,
        "k" | "kb" | "ki" | "kib" => val * 1024.0,
        "m" | "mb" | "mi" | "mib" => val * 1024.0 * 1024.0,
        "g" | "gb" | "gi" | "gib" => val * 1024.0 * 1024.0 * 1024.0,
        other => bail!("unsupported memory unit {other:?} in {raw:?}"),
    };
    let mib = (bytes / (1024.0 * 1024.0)).ceil() as u64;
    Ok(mib.max(16))
}

fn parse_cpus(spec: &StringOrFloat) -> Result<u32> {
    let val = match spec {
        StringOrFloat::Float(f) => *f,
        StringOrFloat::Str(s) => s
            .trim()
            .parse::<f64>()
            .with_context(|| format!("invalid cpus value {s:?}"))?,
    };
    if !val.is_finite() || val <= 0.0 {
        bail!("cpus limit must be positive");
    }
    Ok((val.ceil() as u32).max(1))
}

/// Expands Docker Compose `$VAR`, `${VAR}`, `${VAR:-default}`, `${VAR-default}`,
/// `${VAR:?err}`, `${VAR?err}`, and `$$` using process env with sibling `.env`
/// fallback.
fn expand_compose_vars(input: &str, dotenv: &HashMap<String, String>) -> Result<String> {
    if !input.contains('$') {
        return Ok(input.to_string());
    }
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'$' {
            let ch = input[i..].chars().next().unwrap_or('\0');
            out.push(ch);
            i += ch.len_utf8();
            continue;
        }
        if i + 1 < bytes.len() && bytes[i + 1] == b'$' {
            out.push('$');
            i += 2;
            continue;
        }
        if i + 1 < bytes.len() && bytes[i + 1] == b'{' {
            let Some(rel_end) = input[i + 2..].find('}') else {
                bail!("unterminated variable substitution in {input:?}");
            };
            let expr = &input[i + 2..i + 2 + rel_end];
            let name_len = expr
                .bytes()
                .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_')
                .count();
            let var = &expr[..name_len];
            let rest = &expr[name_len..];
            if rest.is_empty() {
                if let Some(v) = lookup_compose_var(var, dotenv) {
                    out.push_str(&v);
                }
            } else if let Some(default) = rest.strip_prefix(":-") {
                match lookup_compose_var(var, dotenv) {
                    Some(v) if !v.is_empty() => out.push_str(&v),
                    _ => out.push_str(default),
                }
            } else if let Some(msg) = rest.strip_prefix(":?") {
                match lookup_compose_var(var, dotenv) {
                    Some(v) if !v.is_empty() => out.push_str(&v),
                    _ => bail!(
                        "required Compose variable {var} is unset or empty: {}",
                        if msg.is_empty() { "required" } else { msg }
                    ),
                }
            } else if let Some(default) = rest.strip_prefix('-') {
                match lookup_compose_var(var, dotenv) {
                    Some(v) => out.push_str(&v),
                    None => out.push_str(default),
                }
            } else if let Some(msg) = rest.strip_prefix('?') {
                match lookup_compose_var(var, dotenv) {
                    Some(v) => out.push_str(&v),
                    None => bail!(
                        "required Compose variable {var} is unset: {}",
                        if msg.is_empty() { "required" } else { msg }
                    ),
                }
            } else {
                bail!("unsupported Compose variable substitution `${{{expr}}}`");
            }
            i += 2 + rel_end + 1;
            continue;
        }
        // Bare `$VAR` POSIX identifier.
        if i + 1 < bytes.len() && (bytes[i + 1].is_ascii_alphabetic() || bytes[i + 1] == b'_') {
            let start = i + 1;
            let mut end = start + 1;
            while end < bytes.len()
                && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_')
            {
                end += 1;
            }
            let var = &input[start..end];
            if let Some(v) = lookup_compose_var(var, dotenv) {
                out.push_str(&v);
            }
            i = end;
            continue;
        }
        out.push('$');
        i += 1;
    }
    Ok(out)
}

/// Splits a Compose `command:` / `entrypoint:` string into argv words using
/// POSIX shell quoting rules (single quotes, double quotes, backslash escapes).
pub fn split_shell_words(input: &str) -> Result<Vec<String>> {
    let mut words = Vec::new();
    let mut cur = String::new();
    let mut in_word = false;
    let mut in_single = false;
    let mut in_double = false;
    let mut chars = input.chars().peekable();

    while let Some(c) = chars.next() {
        if in_single {
            if c == '\'' {
                in_single = false;
            } else {
                cur.push(c);
            }
            continue;
        }
        if in_double {
            match c {
                '"' => in_double = false,
                '\\' => {
                    if let Some(&next) = chars.peek() {
                        if matches!(next, '"' | '\\' | '$' | '`' | '\n') {
                            chars.next();
                            cur.push(next);
                        } else {
                            cur.push('\\');
                        }
                    } else {
                        bail!("trailing backslash in double-quoted string {input:?}");
                    }
                }
                _ => cur.push(c),
            }
            continue;
        }
        match c {
            '\'' => {
                in_single = true;
                in_word = true;
            }
            '"' => {
                in_double = true;
                in_word = true;
            }
            '\\' => {
                let next = chars
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("trailing backslash in command {input:?}"))?;
                cur.push(next);
                in_word = true;
            }
            c if c.is_ascii_whitespace() => {
                if in_word {
                    words.push(std::mem::take(&mut cur));
                    in_word = false;
                }
            }
            _ => {
                cur.push(c);
                in_word = true;
            }
        }
    }
    if in_single || in_double {
        bail!("unterminated quote in command {input:?}");
    }
    if in_word {
        words.push(cur);
    }
    Ok(words)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestDir(PathBuf);
    impl TestDir {
        fn new(tag: &str) -> Self {
            let p = std::env::temp_dir().join(format!(
                "rewind-compose-test-{tag}-{}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&p);
            fs::create_dir_all(&p).unwrap();
            Self(p)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn parses_multi_service_compose_with_anchors_volumes_and_x_rewind() {
        let dir = TestDir::new("multi");
        let conf_path = dir.path().join("valkey.conf");
        fs::write(&conf_path, "appendonly yes\n").unwrap();

        let yaml = include_str!("compose_test_fixture.yml");
        let spec = parse_compose_str(yaml, dir.path(), "fallback").unwrap();
        assert_eq!(spec.name, "valkey-ha");
        assert_eq!(spec.mem_mib, Some(256));
        assert_eq!(spec.max_virtual_ms, Some(20000));
        assert_eq!(spec.stop_when.as_deref(), Some("driver"));
        assert_eq!(spec.network.subnet.as_deref(), Some("10.20.0.0/24"));
        assert_eq!(spec.nodes.len(), 2);

        // BTreeMap ordering: "driver" then "n1"
        let driver = &spec.nodes[0];
        assert_eq!(driver.name, "driver");
        assert_eq!(driver.role.as_deref(), Some("driver"));
        assert_eq!(driver.image.as_deref(), Some("oci-archive:./driver.tar"));
        assert_eq!(
            driver.entrypoint.as_deref(),
            Some(&["/usr/bin/python3".to_string()][..])
        );
        assert_eq!(
            driver.command,
            vec!["-u", "/app/driver.py", "--target", "n1:6379"]
        );
        assert_eq!(driver.cwd.as_deref(), Some("/app"));
        assert_eq!(driver.uid, Some(1000));
        assert_eq!(driver.gid, Some(1000));

        let n1 = &spec.nodes[1];
        assert_eq!(n1.name, "n1");
        assert_eq!(n1.image.as_deref(), Some("valkey/valkey:9.2"));
        assert_eq!(
            n1.command,
            vec!["valkey-server", "/etc/valkey/valkey.conf", "--port", "6379"]
        );
        assert_eq!(n1.ip.as_deref(), Some("10.20.0.11"));
        assert_eq!(n1.zone.as_deref(), Some("us-east-1a"));
        assert_eq!(n1.disk_mount.as_deref(), Some("/data"));
        assert_eq!(n1.disk_mib, Some(128));
        assert_eq!(n1.mem_mib, Some(384));
        assert_eq!(n1.cores, Some(2));
        assert_eq!(n1.files.len(), 1);
        assert_eq!(n1.files[0].path, "/etc/valkey/valkey.conf");
        assert_eq!(n1.files[0].contents, "appendonly yes\n");
        assert!(n1.env.contains(&"VALKEY_MODE=cluster".to_string()));
        assert!(n1.env.contains(&"PORT=6379".to_string()));
    }

    #[test]
    fn from_compose_rebases_relative_paths_across_directories() {
        let dir = TestDir::new("rebase");
        let src_dir = dir.path().join("compose");
        let out_dir = dir.path().join("out");
        fs::create_dir_all(&src_dir).unwrap();
        fs::create_dir_all(&out_dir).unwrap();
        fs::write(src_dir.join("valkey.conf"), "appendonly yes\n").unwrap();
        let compose_path = src_dir.join("docker-compose.yml");
        fs::write(&compose_path, include_str!("compose_test_fixture.yml")).unwrap();

        let out_json = out_dir.join("cluster.json");
        let spec = from_compose_file(&compose_path, Some(&out_json)).unwrap();
        let abs_src = fs::canonicalize(&src_dir).unwrap();
        assert_eq!(
            spec.nodes[0].image.as_deref(),
            Some(format!("oci-archive:{}/./driver.tar", abs_src.display()).as_str())
        );
        // Registry refs stay unchanged.
        assert_eq!(spec.nodes[1].image.as_deref(), Some("valkey/valkey:9.2"));
    }

    #[test]
    fn rejects_build_without_image_dir_bind_mount_and_bad_disk_mib_label() {
        let dir = TestDir::new("rejects");
        let build_only = "services:\n  app:\n    build: .\n";
        let err = parse_compose_str(build_only, dir.path(), "x").unwrap_err();
        assert!(err.to_string().contains("build:"));

        let dir_mount = "services:\n  app:\n    image: alpine:3.21\n    volumes:\n      - .:/app\n";
        let err = parse_compose_str(dir_mount, dir.path(), "x").unwrap_err();
        assert!(err.to_string().contains("directory bind mount"));

        let bad_disk_mib = "services:\n  app:\n    image: alpine:3.21\n    labels:\n      rewind.disk_mib: not-a-number\n";
        assert!(parse_compose_str(bad_disk_mib, dir.path(), "x").is_err());
    }

    #[test]
    fn splits_shell_words_with_quotes_and_escapes() {
        let words = split_shell_words(r#"sh -c "echo 'hello world' && echo \$HOME""#).unwrap();
        assert_eq!(words, vec!["sh", "-c", "echo 'hello world' && echo $HOME"]);
    }

    #[test]
    fn expands_compose_vars_dotenv_bare_and_required_errors() {
        let mut dotenv = HashMap::new();
        dotenv.insert("TAG".to_string(), "9.2".to_string());
        assert_eq!(
            expand_compose_vars(
                "valkey:$TAG ${REWIND_TEST_UNSET_VAR_XYZ:-fallback} $$literal",
                &dotenv
            )
            .unwrap(),
            "valkey:9.2 fallback $literal"
        );
        let err = expand_compose_vars("${REWIND_TEST_UNSET_REQ:?must set this}", &dotenv)
            .unwrap_err();
        assert!(err.to_string().contains("must set this"));
        let err_dash = expand_compose_vars("${REWIND_TEST_UNSET_REQ?msg-with-dash}", &dotenv)
            .unwrap_err();
        assert!(err_dash.to_string().contains("msg-with-dash"));
        assert_eq!(
            expand_compose_vars("${REWIND_TEST_UNSET_REQ:-a?b}", &dotenv).unwrap(),
            "a?b"
        );
    }

    #[test]
    fn preserves_bind_mount_modes_ro_profiles_aliases_extra_hosts_and_clean_paths() {
        use std::os::unix::fs::PermissionsExt;

        let dir = TestDir::new("polish");
        fs::write(dir.path().join("run.sh"), "#!/bin/sh\necho hi\n").unwrap();
        fs::set_permissions(dir.path().join("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(dir.path().join("secret.key"), "top-secret\n").unwrap();
        fs::set_permissions(
            dir.path().join("secret.key"),
            fs::Permissions::from_mode(0o600),
        )
        .unwrap();
        fs::write(dir.path().join("app.conf"), "mode=sim\n").unwrap();
        fs::set_permissions(
            dir.path().join("app.conf"),
            fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        fs::write(dir.path().join("ro-script.sh"), "#!/bin/sh\n").unwrap();
        fs::set_permissions(
            dir.path().join("ro-script.sh"),
            fs::Permissions::from_mode(0o755),
        )
        .unwrap();

        let yaml = include_str!("compose_profiles_fixture.yml");
        // Without active profiles, `debug_tool` is excluded (independent of host env).
        let empty_profiles = HashSet::new();
        let spec = parse_compose_str_with_profiles(
            yaml,
            dir.path(),
            "fallback",
            Some(&empty_profiles),
        )
        .unwrap();
        assert_eq!(spec.nodes.len(), 1);
        let n1 = &spec.nodes[0];
        assert_eq!(n1.name, "n1");
        assert_eq!(
            n1.aliases,
            vec!["etcd-1.internal", "leader.local", "etcd.cluster"]
        );
        assert_eq!(n1.extra_hosts, vec!["peer.ext:10.0.0.99", "dns.ext=10.0.0.100"]);
        let by_path: HashMap<&str, Option<u32>> = n1
            .files
            .iter()
            .map(|f| (f.path.as_str(), f.mode))
            .collect();
        assert_eq!(by_path.get("/app/run.sh"), Some(&Some(0o755)));
        assert_eq!(by_path.get("/app/secret.key"), Some(&Some(0o600)));
        assert_eq!(by_path.get("/etc/app.conf"), Some(&Some(0o444)));
        assert_eq!(by_path.get("/app/ro-script.sh"), Some(&Some(0o555)));

        // Enabling `debug` profile includes `debug_tool`.
        let debug_profiles: HashSet<String> = ["debug".to_string()].into_iter().collect();
        let spec_with_debug = parse_compose_str_with_profiles(
            yaml,
            dir.path(),
            "fallback",
            Some(&debug_profiles),
        )
        .unwrap();
        assert_eq!(spec_with_debug.nodes.len(), 2);
        let dbg = spec_with_debug
            .nodes
            .iter()
            .find(|n| n.name == "debug_tool")
            .unwrap();
        assert_eq!(dbg.extra_hosts, vec!["map.ext:10.0.0.101"]);

        // Clean path joining must avoid `././` duplication.
        assert_eq!(
            join_clean(Path::new("."), Path::new("./cfgdir/app.conf")),
            PathBuf::from("cfgdir/app.conf")
        );
        assert_eq!(
            join_clean(Path::new("/work/sim"), Path::new("./cfgdir/app.conf")),
            PathBuf::from("/work/sim/cfgdir/app.conf")
        );
    }
}
