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

use std::collections::{BTreeMap, HashMap};
use std::fs;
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
    let mut doc: Value = serde_yaml_ng::from_str(yaml_text).context("invalid YAML syntax")?;
    doc.apply_merge()
        .context("expanding YAML merge keys (`<<`)")?;
    let compose: ComposeFile =
        serde_yaml_ng::from_value(doc).context("invalid Compose schema")?;

    if compose.services.is_empty() {
        bail!("Compose file defines no `services`");
    }

    let x_cluster = compose.x_rewind.unwrap_or_default();
    let cluster_name = compose
        .name
        .as_deref()
        .map(expand_compose_vars)
        .transpose()?
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| fallback_name.to_string());

    let mut network = x_cluster.network.unwrap_or_default();
    if network.subnet.is_none() {
        network.subnet = extract_top_level_subnet(&compose.networks);
    }

    let mut nodes = Vec::with_capacity(compose.services.len());
    for (svc_name, svc) in &compose.services {
        nodes.push(convert_service(svc_name, svc, base_dir)?);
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
    let labels = parse_labels(svc.labels.as_ref())?;

    let image = match &svc.image {
        Some(raw) => Some(expand_compose_vars(raw)?),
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
        Some(spec) => Some(parse_command_spec(spec)?),
        None => None,
    };
    let command = match &svc.command {
        Some(spec) => parse_command_spec(spec)?,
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
            let expanded = expand_compose_vars(&raw_path)?;
            let p = PathBuf::from(&expanded);
            let resolved = if p.is_absolute() {
                p
            } else {
                base_dir.join(p)
            };
            for (k, v) in parse_env_file(&resolved)
                .with_context(|| format!("service {name:?} env_file {}", resolved.display()))?
            {
                upsert_env(&mut env_pairs, k, v);
            }
        }
    }
    if let Some(env_spec) = &svc.environment {
        for (k, v) in parse_env_spec(env_spec)? {
            upsert_env(&mut env_pairs, k, v);
        }
    }
    let env: Vec<String> = env_pairs
        .into_iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect();

    let cwd = match &svc.working_dir {
        Some(w) => Some(expand_compose_vars(w)?),
        None => None,
    };

    let (uid, gid) = match &svc.user {
        Some(u) => {
            let expanded = expand_compose_vars(&u.as_string())?;
            parse_compose_user(name, &expanded)?
        }
        None => (None, None),
    };

    // Parse volumes -> persistent ext4 disk + bind-mounted UTF-8 config files.
    let mut disk_mount: Option<String> = x.and_then(|xr| xr.disk_mount.clone());
    let mut disk_mib: Option<u64> = x
        .and_then(|xr| xr.disk_mib)
        .or_else(|| label_parse(&labels, "rewind.disk_mib").ok().flatten());
    let disk_image: Option<PathBuf> = x.and_then(|xr| xr.disk_image.clone());
    let mut files: Vec<NodeFileSpec> = x.map(|xr| xr.files.clone()).unwrap_or_default();

    for vol in &svc.volumes {
        apply_volume(
            name,
            vol,
            base_dir,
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
    })
}

fn parse_labels(spec: Option<&EnvOrMap>) -> Result<HashMap<String, String>> {
    let mut out = HashMap::new();
    let Some(spec) = spec else {
        return Ok(out);
    };
    for (k, v) in parse_env_spec(spec)? {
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

fn parse_command_spec(spec: &StringOrList) -> Result<Vec<String>> {
    match spec {
        StringOrList::One(s) => {
            let expanded = expand_compose_vars(s)?;
            split_shell_words(&expanded)
        }
        StringOrList::Many(list) => {
            let mut out = Vec::with_capacity(list.len());
            for item in list {
                out.push(expand_compose_vars(item)?);
            }
            Ok(out)
        }
    }
}

fn parse_env_spec(spec: &EnvOrMap) -> Result<Vec<(String, String)>> {
    let mut out = Vec::new();
    match spec {
        EnvOrMap::List(items) => {
            for item in items {
                if let Some((k, v)) = item.split_once('=') {
                    out.push((k.to_string(), expand_compose_vars(v)?));
                } else if let Ok(v) = std::env::var(item) {
                    out.push((item.clone(), v));
                }
            }
        }
        EnvOrMap::Map(map) => {
            for (k, v) in map {
                match v {
                    Some(val) => out.push((k.clone(), expand_compose_vars(&val.to_string_value())?)),
                    None => {
                        if let Ok(host_v) = std::env::var(k) {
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

fn apply_volume(
    svc_name: &str,
    vol: &ComposeVolume,
    base_dir: &Path,
    disk_mount: &mut Option<String>,
    disk_mib: &mut Option<u64>,
    files: &mut Vec<NodeFileSpec>,
) -> Result<()> {
    let (kind, source, target) = match vol {
        ComposeVolume::Short(raw) => {
            let expanded = expand_compose_vars(raw)?;
            let parts: Vec<&str> = expanded.split(':').collect();
            match parts.as_slice() {
                [target] => ("volume".to_string(), None, (*target).to_string()),
                [src, target] | [src, target, _] => {
                    let is_bind = src.starts_with('.') || src.starts_with('/') || src.starts_with('~');
                    let kind = if is_bind { "bind" } else { "volume" };
                    (
                        kind.to_string(),
                        Some((*src).to_string()),
                        (*target).to_string(),
                    )
                }
                _ => bail!("service {svc_name:?}: invalid volume spec {raw:?}"),
            }
        }
        ComposeVolume::Long(long) => (
            long.kind.clone(),
            long.source
                .as_deref()
                .map(expand_compose_vars)
                .transpose()?,
            expand_compose_vars(&long.target)?,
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
            let src_path = PathBuf::from(&src);
            let resolved = if src_path.is_absolute() {
                src_path
            } else {
                base_dir.join(src_path)
            };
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
            files.push(NodeFileSpec {
                path: target,
                contents,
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

/// Expands Docker Compose `${VAR}`, `${VAR:-default}`, `${VAR-default}`, and `$$`.
fn expand_compose_vars(input: &str) -> Result<String> {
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
            if let Some((var, default)) = expr.split_once(":-") {
                match std::env::var(var) {
                    Ok(v) if !v.is_empty() => out.push_str(&v),
                    _ => out.push_str(default),
                }
            } else if let Some((var, default)) = expr.split_once('-') {
                match std::env::var(var) {
                    Ok(v) => out.push_str(&v),
                    Err(_) => out.push_str(default),
                }
            } else if let Ok(v) = std::env::var(expr) {
                out.push_str(&v);
            }
            i += 2 + rel_end + 1;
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

        let yaml = r#"
name: valkey-ha
x-rewind:
  mem_mib: 256
  max_virtual_ms: 20000
  stop_when: driver

x-valkey-common: &valkey
  image: valkey/valkey:9.2
  command: valkey-server /etc/valkey/valkey.conf --port 6379
  environment:
    VALKEY_MODE: cluster
    PORT: 6379
  deploy:
    resources:
      limits:
        memory: 384M
        cpus: "2"

networks:
  sim:
    ipam:
      config:
        - subnet: 10.20.0.0/24

services:
  n1:
    <<: *valkey
    volumes:
      - n1_data:/data
      - ./valkey.conf:/etc/valkey/valkey.conf:ro
    networks:
      sim:
        ipv4_address: 10.20.0.11
    labels:
      rewind.zone: us-east-1a
      rewind.disk_mib: "128"
  driver:
    image: oci-archive:./driver.tar
    entrypoint: ["/usr/bin/python3"]
    command: ["-u", "/app/driver.py", "--target", "n1:6379"]
    working_dir: /app
    user: "1000:1000"
    labels:
      com.antithesis.role: driver
"#;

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
    fn rejects_build_without_image_and_dir_bind_mount() {
        let dir = TestDir::new("rejects");
        let build_only = "services:\n  app:\n    build: .\n";
        let err = parse_compose_str(build_only, dir.path(), "x").unwrap_err();
        assert!(err.to_string().contains("build:"));

        let dir_mount = "services:\n  app:\n    image: alpine:3.21\n    volumes:\n      - .:/app\n";
        let err = parse_compose_str(dir_mount, dir.path(), "x").unwrap_err();
        assert!(err.to_string().contains("directory bind mount"));
    }

    #[test]
    fn splits_shell_words_with_quotes_and_escapes() {
        let words = split_shell_words(r#"sh -c "echo 'hello world' && echo \$HOME""#).unwrap();
        assert_eq!(words, vec!["sh", "-c", "echo 'hello world' && echo $HOME"]);
    }

    #[test]
    fn expands_compose_variable_defaults_and_escapes() {
        assert_eq!(
            expand_compose_vars("valkey:${REWIND_TEST_UNSET_VAR_XYZ:-9.2} $$literal").unwrap(),
            "valkey:9.2 $literal"
        );
    }
}
