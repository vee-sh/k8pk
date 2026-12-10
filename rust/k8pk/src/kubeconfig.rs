//! Kubeconfig file parsing, merging, and manipulation

use crate::config::{self, K8pkConfig};
use crate::error::{K8pkError, Result};
use globset::{Glob, GlobSetBuilder};
use serde::{Deserialize, Serialize};
use serde_yaml_ng::Value as Yaml;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// Write file content with 0o600 permissions (owner read/write only).
/// Use this for any file that may contain credentials (kubeconfigs, vault, etc.).
pub fn write_restricted(path: &Path, content: &str) -> Result<()> {
    fs::write(path, content)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(path)?.permissions();
        perms.set_mode(0o600);
        fs::set_permissions(path, perms)?;
    }
    Ok(())
}
use std::process::Command as ProcCommand;

/// Kubeconfig file structure
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct KubeConfig {
    #[serde(rename = "apiVersion")]
    pub api_version: Option<String>,
    pub kind: Option<String>,
    pub preferences: Option<Yaml>,
    #[serde(default)]
    pub clusters: Vec<NamedItem>,
    #[serde(default, rename = "current-context")]
    pub current_context: Option<String>,
    #[serde(default)]
    pub contexts: Vec<NamedItem>,
    #[serde(default)]
    pub users: Vec<NamedItem>,
    #[serde(default)]
    pub extensions: Option<Yaml>,
}

/// Named item in kubeconfig (context, cluster, user)
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct NamedItem {
    pub name: String,
    #[serde(default, flatten)]
    pub rest: Yaml,
}

impl KubeConfig {
    /// Ensure required fields have defaults
    pub fn ensure_defaults(&mut self, current_context: Option<&str>) {
        if self.api_version.is_none() {
            self.api_version = Some("v1".to_string());
        }
        if self.kind.is_none() {
            self.kind = Some("Config".to_string());
        }
        if self.preferences.is_none() {
            self.preferences = Some(Yaml::Mapping(Default::default()));
        }
        if self.current_context.is_none() {
            if let Some(ctx) = current_context {
                self.current_context = Some(ctx.to_string());
            }
        }
    }

    /// Get list of context names
    pub fn context_names(&self) -> Vec<String> {
        self.contexts.iter().map(|c| c.name.clone()).collect()
    }

    /// Find a context by name
    pub fn find_context(&self, name: &str) -> Option<&NamedItem> {
        self.contexts.iter().find(|c| c.name == name)
    }

    /// Find a cluster by name
    pub fn find_cluster(&self, name: &str) -> Option<&NamedItem> {
        self.clusters.iter().find(|c| c.name == name)
    }

    /// Find a user by name
    pub fn find_user(&self, name: &str) -> Option<&NamedItem> {
        self.users.iter().find(|u| u.name == name)
    }
}

/// Extract cluster and user references from a context
pub fn extract_context_refs(rest: &Yaml) -> Result<(String, String)> {
    let Yaml::Mapping(map) = rest else {
        return Err(K8pkError::InvalidKubeconfig(
            "invalid context object".into(),
        ));
    };
    let Some(Yaml::Mapping(inner)) = map.get(Yaml::from("context")).cloned() else {
        return Err(K8pkError::InvalidKubeconfig("missing context field".into()));
    };
    let cluster = match inner.get(Yaml::from("cluster")) {
        Some(Yaml::String(s)) => s.clone(),
        _ => return Err(K8pkError::InvalidKubeconfig("missing cluster name".into())),
    };
    let user = match inner.get(Yaml::from("user")) {
        Some(Yaml::String(s)) => s.clone(),
        _ => return Err(K8pkError::InvalidKubeconfig("missing user name".into())),
    };
    Ok((cluster, user))
}

/// Extract server URL from a cluster's rest data
pub fn extract_server_url_from_cluster(rest: &Yaml) -> Option<String> {
    let Yaml::Mapping(map) = rest else {
        return None;
    };
    let Yaml::Mapping(cluster_map) = map.get(Yaml::from("cluster"))? else {
        return None;
    };
    match cluster_map.get(Yaml::from("server")) {
        Some(Yaml::String(s)) => Some(s.clone()),
        _ => None,
    }
}

/// Get server URL for a context from merged kubeconfig (for re-login)
pub fn get_server_for_context(cfg: &KubeConfig, context_name: &str) -> Option<String> {
    let ctx = cfg.find_context(context_name)?;
    let (cluster_name, _) = extract_context_refs(&ctx.rest).ok()?;
    let cluster = cfg.find_cluster(&cluster_name)?;
    extract_server_url_from_cluster(&cluster.rest)
}

/// Check if the cluster for a context has `insecure-skip-tls-verify: true` set.
pub fn get_cluster_insecure_for_context(cfg: &KubeConfig, context_name: &str) -> bool {
    let Some(ctx) = cfg.find_context(context_name) else {
        return false;
    };
    let Ok((cluster_name, _)) = extract_context_refs(&ctx.rest) else {
        return false;
    };
    let Some(cluster) = cfg.find_cluster(&cluster_name) else {
        return false;
    };
    let Yaml::Mapping(map) = &cluster.rest else {
        return false;
    };
    let Some(Yaml::Mapping(cluster_map)) = map.get(Yaml::from("cluster")) else {
        return false;
    };
    matches!(
        cluster_map.get(Yaml::from("insecure-skip-tls-verify")),
        Some(Yaml::Bool(true))
    )
}

/// Set `insecure-skip-tls-verify: true` on all clusters in a kubeconfig.
/// Also removes `certificate-authority` and `certificate-authority-data`
/// since they conflict with insecure mode.
pub fn set_cluster_insecure(cfg: &mut KubeConfig) {
    for cluster in &mut cfg.clusters {
        if let Yaml::Mapping(ref mut map) = cluster.rest {
            if let Some(Yaml::Mapping(ref mut inner)) = map.get_mut(Yaml::from("cluster")) {
                inner.insert(Yaml::from("insecure-skip-tls-verify"), Yaml::Bool(true));
                inner.remove(Yaml::from("certificate-authority"));
                inner.remove(Yaml::from("certificate-authority-data"));
            }
        }
    }
}

/// Set the namespace for a context in a kubeconfig
pub fn set_context_namespace(cfg: &mut KubeConfig, context_name: &str, ns: &str) -> Result<()> {
    if let Some(item) = cfg.contexts.iter_mut().find(|c| c.name == context_name) {
        let mut map = match item.rest.clone() {
            Yaml::Mapping(m) => m,
            _ => Default::default(),
        };
        let mut inner = match map.remove(Yaml::from("context")) {
            Some(Yaml::Mapping(m)) => m,
            _ => Default::default(),
        };
        inner.insert(Yaml::from("namespace"), Yaml::from(ns));
        map.insert(Yaml::from("context"), Yaml::Mapping(inner));
        item.rest = Yaml::Mapping(map);
        Ok(())
    } else {
        Err(K8pkError::ContextNotFound(context_name.to_string()))
    }
}

/// Prune kubeconfig to only include a specific context
pub fn prune_to_context(cfg: &KubeConfig, name: &str) -> Result<KubeConfig> {
    let ctx = cfg
        .find_context(name)
        .ok_or_else(|| K8pkError::ContextNotFound(name.to_string()))?;

    let (cluster_name, user_name) = extract_context_refs(&ctx.rest)?;

    let cluster = cfg
        .find_cluster(&cluster_name)
        .ok_or_else(|| K8pkError::ClusterNotFound(cluster_name.clone()))?;

    let user = cfg
        .find_user(&user_name)
        .ok_or_else(|| K8pkError::UserNotFound(user_name.clone()))?;

    Ok(KubeConfig {
        api_version: Some("v1".into()),
        kind: Some("Config".into()),
        preferences: Some(Yaml::Mapping(Default::default())),
        clusters: vec![cluster.clone()],
        current_context: Some(name.to_string()),
        contexts: vec![ctx.clone()],
        users: vec![user.clone()],
        extensions: None,
    })
}

/// Load and merge multiple kubeconfig files.
/// Deduplicates by name (first occurrence wins, matching kubectl behavior).
/// ponytail: no merge cache; mtime fingerprint was more code than benefit for CLI lifetime
pub fn load_merged(paths: &[PathBuf]) -> Result<KubeConfig> {
    let mut merged = KubeConfig::default();
    let mut seen_clusters = std::collections::HashSet::new();
    let mut seen_contexts = std::collections::HashSet::new();
    let mut seen_users = std::collections::HashSet::new();

    for p in paths {
        if !p.exists() {
            continue;
        }
        let s = fs::read_to_string(p)?;
        if s.trim().is_empty() {
            continue;
        }
        // One broken file in a glob must not take down every context.
        let mut cfg: KubeConfig = match serde_yaml_ng::from_str(&s) {
            Ok(c) => c,
            Err(e) if paths.len() > 1 => {
                eprintln!(
                    "k8pk: skipping unparsable kubeconfig {}: {}",
                    p.display(),
                    e
                );
                continue;
            }
            Err(e) => return Err(e.into()),
        };

        // Relative cert/key/token paths are relative to the source file; isolated
        // copies live in ~/.local/share/k8pk, so pin them to absolute paths.
        let abs = if p.is_absolute() {
            p.clone()
        } else {
            std::env::current_dir()?.join(p)
        };
        if let Some(dir) = abs.parent() {
            absolutize_file_refs(&mut cfg, dir);
        }
        let tag = p
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "kubeconfig".into());

        // current-context: first wins if set
        if merged.current_context.is_none() && cfg.current_context.is_some() {
            merged.current_context = cfg.current_context.clone();
        }

        // Cluster/user names collide across files all the time (RKE2/k3s/kind all
        // use "default"). kubectl's first-wins merge would silently bind this file's
        // contexts to ANOTHER file's cluster and credentials. Rename the colliding
        // entries instead and point this file's contexts at the renamed ones.
        let mut cluster_renames: HashMap<String, String> = HashMap::new();
        let mut user_renames: HashMap<String, String> = HashMap::new();
        for mut cluster in cfg.clusters {
            if seen_clusters.contains(&cluster.name) {
                if merged
                    .clusters
                    .iter()
                    .any(|c| c.name == cluster.name && c.rest == cluster.rest)
                {
                    continue; // identical duplicate
                }
                let new = unique_name(&cluster.name, &tag, &seen_clusters);
                cluster_renames.insert(cluster.name.clone(), new.clone());
                cluster.name = new;
            }
            seen_clusters.insert(cluster.name.clone());
            merged.clusters.push(cluster);
        }
        for mut user in cfg.users {
            if seen_users.contains(&user.name) {
                if merged
                    .users
                    .iter()
                    .any(|u| u.name == user.name && u.rest == user.rest)
                {
                    continue; // identical duplicate
                }
                let new = unique_name(&user.name, &tag, &seen_users);
                user_renames.insert(user.name.clone(), new.clone());
                user.name = new;
            }
            seen_users.insert(user.name.clone());
            merged.users.push(user);
        }
        for mut context in cfg.contexts {
            rename_context_ref(&mut context.rest, "cluster", &cluster_renames);
            rename_context_ref(&mut context.rest, "user", &user_renames);
            if seen_contexts.insert(context.name.clone()) {
                merged.contexts.push(context);
            }
        }

        // carry over top-level defaults only once
        if merged.api_version.is_none() {
            merged.api_version = cfg.api_version;
        }
        if merged.kind.is_none() {
            merged.kind = cfg.kind;
        }
        if merged.preferences.is_none() {
            merged.preferences = cfg.preferences;
        }
        if merged.extensions.is_none() {
            merged.extensions = cfg.extensions;
        }
    }

    Ok(merged)
}

fn unique_name(base: &str, tag: &str, seen: &HashSet<String>) -> String {
    let mut n = format!("{}@{}", base, tag);
    let mut i = 2;
    while seen.contains(&n) {
        n = format!("{}@{}-{}", base, tag, i);
        i += 1;
    }
    n
}

fn rename_context_ref(rest: &mut Yaml, field: &str, renames: &HashMap<String, String>) {
    if renames.is_empty() {
        return;
    }
    if let Yaml::Mapping(m) = rest {
        if let Some(Yaml::Mapping(inner)) = m.get_mut(Yaml::from("context")) {
            if let Some(Yaml::String(s)) = inner.get_mut(Yaml::from(field)) {
                if let Some(new) = renames.get(s.as_str()) {
                    *s = new.clone();
                }
            }
        }
    }
}

/// Make file references absolute against `base` (the source kubeconfig's directory),
/// matching how kubectl resolves them.
fn absolutize_file_refs(cfg: &mut KubeConfig, base: &Path) {
    fn fix(map: &mut serde_yaml_ng::Mapping, key: &str, base: &Path, only_if_has_sep: bool) {
        let Some(Yaml::String(s)) = map.get_mut(Yaml::from(key)) else {
            return;
        };
        if s.is_empty() || s.starts_with('~') || Path::new(s.as_str()).is_absolute() {
            return;
        }
        // exec.command without a separator is looked up on PATH, not relative to the file
        if only_if_has_sep && !s.contains('/') {
            return;
        }
        let joined = base.join(s.as_str()).to_string_lossy().into_owned();
        *s = joined;
    }
    for c in &mut cfg.clusters {
        if let Yaml::Mapping(ref mut m) = c.rest {
            if let Some(Yaml::Mapping(inner)) = m.get_mut(Yaml::from("cluster")) {
                fix(inner, "certificate-authority", base, false);
            }
        }
    }
    for u in &mut cfg.users {
        if let Yaml::Mapping(ref mut m) = u.rest {
            if let Some(Yaml::Mapping(inner)) = m.get_mut(Yaml::from("user")) {
                for k in ["client-certificate", "client-key", "tokenFile"] {
                    fix(inner, k, base, false);
                }
                if let Some(Yaml::Mapping(exec)) = inner.get_mut(Yaml::from("exec")) {
                    fix(exec, "command", base, true);
                }
            }
        }
    }
}

/// List contexts with their source file paths
pub fn list_contexts_with_paths(paths: &[PathBuf]) -> Result<HashMap<String, PathBuf>> {
    let mut context_paths = HashMap::new();

    for p in paths {
        if !p.exists() {
            continue;
        }
        let s = fs::read_to_string(p)?;
        let cfg: KubeConfig = serde_yaml_ng::from_str(&s)?;

        for ctx in &cfg.contexts {
            if !context_paths.contains_key(&ctx.name) {
                context_paths.insert(ctx.name.clone(), p.clone());
            }
        }
    }

    Ok(context_paths)
}

/// Resolve kubeconfig paths from various sources
pub fn resolve_paths(
    override_path: Option<&Path>,
    kubeconfig_dirs: &[PathBuf],
    k8pk_config: &K8pkConfig,
) -> Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    let mut visited = HashSet::new();

    // Priority 1: Explicit path override
    if let Some(p) = override_path {
        paths.push(p.to_path_buf());
        return Ok(paths);
    }

    // Priority 2: $KUBECONFIG env var
    if let Ok(kc) = std::env::var("KUBECONFIG") {
        for p in kc.split(':').filter(|s| !s.is_empty()).map(PathBuf::from) {
            if !visited.contains(&p) {
                paths.push(p.clone());
                visited.insert(p);
            }
        }
    }

    // Priority 3: CLI-specified directories
    for dir in kubeconfig_dirs {
        for p in scan_directory(dir)? {
            if !visited.contains(&p) {
                paths.push(p.clone());
                visited.insert(p);
            }
        }
    }

    // Priority 4: Config file patterns
    for p in find_from_config(k8pk_config)? {
        if !visited.contains(&p) {
            paths.push(p.clone());
            visited.insert(p);
        }
    }

    // Priority 5: k8pk-generated kubeconfig directories (login outputs)
    if let Some(home) = dirs_next::home_dir() {
        let k8pk_dirs = [
            home.join(".kube/rancher"),
            home.join(".kube/ocp"),
            home.join(".kube/gke"),
            home.join(".kube/k8s"),
        ];
        for dir in &k8pk_dirs {
            if dir.exists() && dir.is_dir() {
                for p in scan_directory(dir)? {
                    if !visited.contains(&p) {
                        paths.push(p.clone());
                        visited.insert(p);
                    }
                }
            }
        }
    }

    // Priority 6: Default fallback
    if paths.is_empty() {
        let home = dirs_next::home_dir().ok_or(K8pkError::NoHomeDir)?;
        let default = home.join(".kube").join("config");
        if default.exists() {
            paths.push(default);
        }
    }

    Ok(paths)
}

/// Scan a directory for kubeconfig files
pub fn scan_directory(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut configs = Vec::new();
    if !dir.exists() || !dir.is_dir() {
        return Ok(configs);
    }

    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");

        if path.is_file()
            && (file_name == "config"
                || file_name.ends_with(".yaml")
                || file_name.ends_with(".yml"))
        {
            configs.push(path);
        }
    }

    Ok(configs)
}

/// Find kubeconfigs from k8pk config patterns
pub fn find_from_config(config: &K8pkConfig) -> Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    let mut visited = HashSet::new();

    for include_pattern in &config.configs.include {
        let expanded = config::expand_home(include_pattern);

        if include_pattern.contains('*') {
            // Glob pattern
            let parent = expanded.parent().ok_or_else(|| {
                K8pkError::InvalidKubeconfig(format!("invalid pattern: {}", include_pattern))
            })?;

            if !parent.exists() {
                continue;
            }

            let glob_str = expanded.to_string_lossy();
            let glob = Glob::new(&glob_str).map_err(|_| {
                K8pkError::InvalidKubeconfig(format!("invalid glob: {}", include_pattern))
            })?;
            let mut builder = GlobSetBuilder::new();
            builder.add(glob);
            let globset = builder
                .build()
                .map_err(|_| K8pkError::InvalidKubeconfig("failed to build globset".into()))?;

            if parent.is_dir() {
                for entry in fs::read_dir(parent)? {
                    let entry = entry?;
                    let path = entry.path();

                    if globset.is_match(&path)
                        && !match_globs(&path, &config.configs.exclude)?
                        && !visited.contains(&path)
                        && path.is_file()
                    {
                        paths.push(path.clone());
                        visited.insert(path);
                    }
                }
            }
        } else {
            // Direct file path
            if expanded.exists()
                && expanded.is_file()
                && !match_globs(&expanded, &config.configs.exclude)?
                && !visited.contains(&expanded)
            {
                paths.push(expanded.clone());
                visited.insert(expanded);
            }
        }
    }

    Ok(paths)
}

/// Check if a path matches any of the given glob patterns
pub fn match_globs(path: &Path, patterns: &[String]) -> Result<bool> {
    let mut builder = GlobSetBuilder::new();
    for pattern in patterns {
        let expanded = config::expand_home(pattern);
        let glob_str = expanded.to_string_lossy();
        let glob = Glob::new(&glob_str)
            .map_err(|_| K8pkError::InvalidKubeconfig(format!("invalid glob: {}", pattern)))?;
        builder.add(glob);
    }
    let globset = builder
        .build()
        .map_err(|_| K8pkError::InvalidKubeconfig("failed to build globset".into()))?;
    Ok(globset.is_match(path))
}

/// Join paths for KUBECONFIG environment variable
pub fn join_paths_for_env(paths: &[PathBuf]) -> Option<String> {
    if paths.is_empty() {
        return None;
    }
    Some(
        paths
            .iter()
            .map(|p| p.as_os_str().to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join(":"),
    )
}

/// OpenShift CLI binary for subprocess calls.
/// Override with **`K8PK_OC`** (absolute path or `oc`) for CI, fake `oc` scripts, or non-standard installs.
pub fn oc_cli_path() -> PathBuf {
    std::env::var_os("K8PK_OC")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("oc"))
}

/// True if the real `oc` is on PATH, or **`K8PK_OC`** is set (non-empty).
pub fn oc_available() -> bool {
    if std::env::var_os("K8PK_OC").is_some_and(|s| !s.is_empty()) {
        return true;
    }
    which::which("oc").is_ok()
}

/// How k8pk resolved the OpenShift CLI path (for `k8pk info oc`, doctor, JSON).
#[derive(Debug, Clone)]
pub struct OcCliInfo {
    pub path: PathBuf,
    /// `K8PK_OC`, `PATH`, or `fallback` when `oc` is not on PATH and env is unset.
    pub resolved_via: &'static str,
}

/// Resolved `oc` binary and whether **`K8PK_OC`**, **`which oc`**, or the default name was used.
pub fn oc_cli_info() -> OcCliInfo {
    if std::env::var_os("K8PK_OC").is_some_and(|s| !s.is_empty()) {
        return OcCliInfo {
            path: oc_cli_path(),
            resolved_via: "K8PK_OC",
        };
    }
    match which::which("oc") {
        Ok(p) => OcCliInfo {
            path: p,
            resolved_via: "PATH",
        },
        Err(_) => OcCliInfo {
            path: PathBuf::from("oc"),
            resolved_via: "fallback",
        },
    }
}

/// JSON for `k8pk info all` / scripting.
pub fn oc_cli_info_json() -> serde_json::Value {
    let info = oc_cli_info();
    serde_json::json!({
        "path": info.path.to_string_lossy(),
        "resolved_via": info.resolved_via,
        "available": oc_available(),
    })
}

/// Find the Kubernetes CLI (prefers `oc` over `kubectl`; honors **`K8PK_OC`** like [`oc_cli_path`])
pub fn find_k8s_cli() -> Result<String> {
    if std::env::var_os("K8PK_OC").is_some_and(|s| !s.is_empty()) {
        return Ok(oc_cli_path().to_string_lossy().into_owned());
    }
    if which::which("oc").is_ok() {
        Ok("oc".to_string())
    } else if which::which("kubectl").is_ok() {
        Ok("kubectl".to_string())
    } else {
        Err(K8pkError::NoK8sCli)
    }
}

/// Fast CLI for probes / ns listing: prefer `kubectl` (faster startup than `oc`).
pub fn find_fast_cli() -> Result<String> {
    if which::which("kubectl").is_ok() {
        Ok("kubectl".to_string())
    } else {
        find_k8s_cli()
    }
}

const NS_LIST_TIMEOUT_SECS: u64 = 5;
const NS_CACHE_TTL_SECS: u64 = 60;

fn ns_cache_path(context: &str) -> Option<PathBuf> {
    let home = dirs_next::home_dir()?;
    Some(
        home.join(".local/share/k8pk/ns_cache")
            .join(format!("{}.json", sanitize_filename(context))),
    )
}

fn read_ns_cache(context: &str) -> Option<Vec<String>> {
    let path = ns_cache_path(context)?;
    let meta = fs::metadata(&path).ok()?;
    let modified = meta.modified().ok()?;
    let age = SystemTime::now().duration_since(modified).ok()?.as_secs();
    if age > NS_CACHE_TTL_SECS {
        return None;
    }
    let data = fs::read_to_string(&path).ok()?;
    serde_json::from_str(&data).ok()
}

fn write_ns_cache(context: &str, namespaces: &[String]) {
    let Some(path) = ns_cache_path(context) else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(json) = serde_json::to_string(namespaces) {
        let _ = write_restricted(&path, &json);
    }
}

/// List namespaces via kubectl. `kubeconfig` may be a single file path or a
/// colon-separated KUBECONFIG list.
pub fn list_namespaces(context: &str, kubeconfig: Option<&str>) -> Result<Vec<String>> {
    if let Some(cached) = read_ns_cache(context) {
        return Ok(cached);
    }

    let cli = find_fast_cli()?;
    let timeout = format!("--request-timeout={}s", NS_LIST_TIMEOUT_SECS);
    let mut cmd = ProcCommand::new(&cli);
    // ponytail: -o name is lighter than full JSON
    cmd.args(["--context", context, &timeout, "get", "ns", "-o", "name"]);

    // ponytail: single-file --kubeconfig avoids parsing the mega merge list
    if let Some(kc) = kubeconfig {
        if !kc.contains(':') && Path::new(kc).is_file() {
            cmd.arg("--kubeconfig").arg(kc);
        } else {
            cmd.env("KUBECONFIG", kc);
        }
    }

    let output = cmd.output()?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(K8pkError::CommandFailed(format!(
            "{} get ns failed: {}",
            cli,
            stderr.trim()
        )));
    }

    let mut namespaces: Vec<String> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| {
            let name = line
                .trim()
                .strip_prefix("namespace/")
                .unwrap_or(line.trim());
            if name.is_empty() {
                None
            } else {
                Some(name.to_string())
            }
        })
        .collect();

    namespaces.sort();
    write_ns_cache(context, &namespaces);
    Ok(namespaces)
}

/// Sanitize a string for use in filenames
pub fn sanitize_filename(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            _ => c,
        })
        .collect()
}

/// Distinctive URL heuristics shared with login type detection.
/// Returns None when the URL alone is ambiguous (e.g. bare `:6443`).
pub fn detect_cluster_type_from_url(url: &str) -> Option<&'static str> {
    let lower = url.to_lowercase();
    if lower.contains("/k8s/clusters/") || lower.contains("rancher") {
        return Some("rancher");
    }
    if url.contains(".eks.amazonaws.com") {
        return Some("eks");
    }
    if url.contains(".container.googleapis.com") || url.contains("gke.io") {
        return Some("gke");
    }
    if url.contains(".azmk8s.io") || lower.contains("azure") {
        return Some("aks");
    }
    if lower.contains("openshift") || lower.contains("ocp") {
        return Some("ocp");
    }
    None
}

/// Detect cluster type from context name or server URL
pub fn detect_cluster_type(context_name: &str, server_url: Option<&str>) -> &'static str {
    let ctx_lower = context_name.to_lowercase();
    if context_name.starts_with("arn:aws:eks:") {
        return "eks";
    }
    if context_name.starts_with("gke_") {
        return "gke";
    }
    if context_name.starts_with("aks-") || context_name.contains("azure") {
        return "aks";
    }
    if ctx_lower.contains("rancher") {
        return "rancher";
    }
    if context_name.contains("/api.") && context_name.contains(":6443") {
        return "ocp";
    }

    if let Some(url) = server_url {
        if let Some(t) = detect_cluster_type_from_url(url) {
            return t;
        }
        // ponytail: :6443 alone is a weak OCP signal for organize/which; login ignores it
        if url.contains(":6443") {
            return "ocp";
        }
    }

    "k8s"
}

/// Extract base cluster name from a context name (removes namespace suffixes)
/// This helps group namespace-specific contexts under their base cluster
pub fn extract_base_cluster_name(context_name: &str, server_url: Option<&str>) -> String {
    let cluster_type = detect_cluster_type(context_name, server_url);

    match cluster_type {
        "ocp" => {
            // OpenShift format: project/api-host:port/user or project/api-host:port/user/namespace
            // Extract up to the server part (first two parts separated by /)
            let parts: Vec<&str> = context_name.split('/').collect();
            if parts.len() >= 2 {
                // Return project/server-part (base cluster identifier)
                return format!("{}/{}", parts[0], parts[1]);
            }
        }
        "eks" => {
            // EKS format: arn:aws:eks:region:account:cluster/cluster-name or cluster-name/namespace
            if context_name.contains("cluster/") {
                // Full ARN format - extract cluster name
                if let Some(cluster_part) = context_name.split("cluster/").last() {
                    // If there's a namespace suffix (cluster-name/namespace), remove it
                    return cluster_part
                        .split('/')
                        .next()
                        .unwrap_or(cluster_part)
                        .to_string();
                }
            } else if context_name.contains('/') {
                // cluster-name/namespace format - extract base
                return context_name
                    .split('/')
                    .next()
                    .unwrap_or(context_name)
                    .to_string();
            }
        }
        "gke" => {
            // GKE format: gke_project_zone_cluster or gke_project_zone_cluster_namespace
            // Namespace contexts might have an extra suffix
            let parts: Vec<&str> = context_name.split('_').collect();
            if parts.len() >= 4 {
                // Return base cluster (first 4 parts: gke_project_zone_cluster)
                return parts[0..4].join("_");
            }
        }
        _ => {
            // Generic: cluster-name or cluster-name/namespace
            if context_name.contains('/') {
                return context_name
                    .split('/')
                    .next()
                    .unwrap_or(context_name)
                    .to_string();
            }

            // Rancher Prime pattern: base-cluster-location-type-number
            // Examples:
            //   test-cluster-01-dc01-hw-k8s-controller-01 -> test-cluster-01
            //   test-cluster-02-dc02-hw-k8s-master-01 -> test-cluster-02
            // Pattern: if we see a base cluster name followed by location/type/number pattern,
            // extract just the base cluster (first part before the location identifier)
            if context_name.contains('-') {
                let parts: Vec<&str> = context_name.split('-').collect();
                // Look for patterns like: base-location-number-location-type-number
                // or: base-location-number-location-type-number
                // We want to extract the first meaningful cluster identifier
                // Common patterns:
                //   -{location}-{type}-{number} (e.g., -pdx01-hw-k8s-controller-01)
                //   -{location}-{type}-{number} (e.g., -rno-hw-k8s-master-01)

                // Rancher Prime pattern detection
                // Check if this looks like a node context (has -k8s- or node indicators)
                let has_node_indicator = context_name.contains("-k8s-")
                    || context_name.contains("-controller-")
                    || context_name.contains("-master-")
                    || context_name.contains("-worker-")
                    || context_name.contains("-node-");

                if has_node_indicator && parts.len() > 3 {
                    // For node contexts, the base cluster is typically the first 3 parts
                    // Examples:
                    //   test-cluster-01-dc01-hw-k8s-controller-01 -> test-cluster-01
                    //   test-cluster-02-dc02-hw-k8s-master-01 -> test-cluster-02
                    //   test-cluster-03-dc2-hw-k8s-master-04 -> test-cluster-03
                    //   test-cluster-03-dc7-hw-k8s-master-07 -> test-cluster-03
                    // Check if parts[2] is a number (cluster number like "01")
                    if parts.len() >= 3 && parts[2].chars().all(|c| c.is_ascii_digit()) {
                        // Return first 3 parts as base cluster
                        return format!("{}-{}-{}", parts[0], parts[1], parts[2]);
                    }
                } else if !has_node_indicator {
                    // For contexts that look like base clusters (no node indicators),
                    // check if the last part is a number - if so, it's likely a base cluster
                    // Examples:
                    //   test-cluster-01 -> test-cluster-01 (already base, 3 parts)
                    //   test-cluster-02 -> test-cluster-02 (already base, 3 parts)
                    //   test-cluster-aws-01 -> test-cluster-aws-01 (already base, 4 parts)
                    if let Some(last_part) = parts.last() {
                        if last_part.chars().all(|c| c.is_ascii_digit()) {
                            // This is already a base cluster name (ends in number, no node indicators)
                            return context_name.to_string();
                        }
                    }
                }
            }
        }
    }

    context_name.to_string()
}

/// Generate a friendly name for a context
pub fn friendly_context_name(context_name: &str, cluster_type: &str) -> String {
    match cluster_type {
        "eks" => {
            if let Some(cluster_part) = context_name.split("cluster/").last() {
                return cluster_part.to_string();
            }
        }
        "gke" => {
            let parts: Vec<&str> = context_name.split('_').collect();
            if parts.len() >= 4 {
                return parts[3..].join("_");
            }
        }
        "ocp" => {
            // OpenShift format: project/api-host:port/user -> project@host
            // Example: alvarlamov-sandbox-dev/api-hwinf-k8s-os-pdx1-nvparkosdev-nvidia-com:6443/kube:admin
            //          -> alvarlamov-sandbox-dev@hwinf-k8s-os-pdx1-nvparkosdev-nvidia-com
            let parts: Vec<&str> = context_name.split('/').collect();
            if parts.len() >= 2 {
                let project = parts[0];
                let server_part = parts[1];
                // Remove "api." or "api-" prefix if present
                let server = server_part
                    .trim_start_matches("api.")
                    .trim_start_matches("api-");
                // Extract host (remove port)
                if let Some(host) = server.split(':').next() {
                    return format!("{}@{}", project, host);
                }
            }
        }
        _ => {}
    }
    context_name.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    static OC_ENV_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn oc_cli_path_default_without_k8pk_oc() {
        let _guard = OC_ENV_LOCK.lock().unwrap();
        let saved = std::env::var_os("K8PK_OC");
        std::env::remove_var("K8PK_OC");
        assert_eq!(oc_cli_path(), PathBuf::from("oc"));
        if let Some(v) = saved {
            std::env::set_var("K8PK_OC", v);
        }
    }

    #[test]
    fn oc_cli_path_uses_k8pk_oc_when_set() {
        let _guard = OC_ENV_LOCK.lock().unwrap();
        let saved = std::env::var_os("K8PK_OC");
        std::env::set_var("K8PK_OC", "/tmp/k8pk-test-fake-oc");
        assert_eq!(oc_cli_path(), PathBuf::from("/tmp/k8pk-test-fake-oc"));
        let info = oc_cli_info();
        assert_eq!(info.path, PathBuf::from("/tmp/k8pk-test-fake-oc"));
        assert_eq!(info.resolved_via, "K8PK_OC");
        if let Some(v) = saved {
            std::env::set_var("K8PK_OC", v);
        } else {
            std::env::remove_var("K8PK_OC");
        }
    }

    #[test]
    fn oc_cli_info_json_shape() {
        let _guard = OC_ENV_LOCK.lock().unwrap();
        let saved = std::env::var_os("K8PK_OC");
        std::env::remove_var("K8PK_OC");
        let j = oc_cli_info_json();
        assert!(j.get("path").is_some());
        assert!(j.get("resolved_via").is_some());
        assert_eq!(j["available"], serde_json::json!(oc_available()));
        if let Some(v) = saved {
            std::env::set_var("K8PK_OC", v);
        }
    }

    #[test]
    fn fake_oc_fixture_resolves() {
        let _guard = OC_ENV_LOCK.lock().unwrap();
        let saved = std::env::var_os("K8PK_OC");
        let fixture =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/fake-oc.sh");
        assert!(fixture.exists(), "tests/fixtures/fake-oc.sh must exist");
        std::env::set_var("K8PK_OC", &fixture);
        assert!(oc_available());
        let info = oc_cli_info();
        assert_eq!(info.resolved_via, "K8PK_OC");
        assert_eq!(info.path, fixture);
        let out = std::process::Command::new(oc_cli_path())
            .arg("version")
            .arg("--client")
            .output()
            .expect("fake-oc should execute");
        assert!(out.status.success());
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains("fake-oc"));
        if let Some(v) = saved {
            std::env::set_var("K8PK_OC", v);
        } else {
            std::env::remove_var("K8PK_OC");
        }
    }

    #[test]
    fn test_sanitize_filename() {
        assert_eq!(sanitize_filename("dev-cluster"), "dev-cluster");
        assert_eq!(
            sanitize_filename("arn:aws:eks:us-east-1"),
            "arn_aws_eks_us-east-1"
        );
        assert_eq!(sanitize_filename("path/to/config"), "path_to_config");
    }

    #[test]
    fn test_detect_cluster_type_by_name() {
        assert_eq!(
            detect_cluster_type("arn:aws:eks:us-east-1:123:cluster/prod", None),
            "eks"
        );
        assert_eq!(detect_cluster_type("gke_project_zone_cluster", None), "gke");
        // OCP detection by name requires /api. and :6443 pattern
        assert_eq!(
            detect_cluster_type("admin/api.cluster.example.com:6443", None),
            "ocp"
        );
        assert_eq!(detect_cluster_type("aks-dev-cluster", None), "aks");
        assert_eq!(detect_cluster_type("minikube", None), "k8s");
        assert_eq!(detect_cluster_type("rancher-prod-cluster", None), "rancher");
    }

    #[test]
    fn test_detect_cluster_type_by_url() {
        assert_eq!(
            detect_cluster_type("my-cluster", Some("https://abc123.eks.amazonaws.com")),
            "eks"
        );
        assert_eq!(
            detect_cluster_type(
                "my-cluster",
                Some("https://35.x.x.x.container.googleapis.com")
            ),
            "gke"
        );
        assert_eq!(
            detect_cluster_type("my-cluster", Some("https://api.cluster.example.com:6443")),
            "ocp"
        );
        assert_eq!(
            detect_cluster_type(
                "ctx-name",
                Some("https://rancher.corp.internal/k8s/clusters/c-xyz")
            ),
            "rancher"
        );
        assert_eq!(
            detect_cluster_type(
                "my-cluster",
                Some("https://rancher.example.com/k8s/clusters/c-m-abc")
            ),
            "rancher"
        );
    }

    #[test]
    fn test_friendly_context_name() {
        // EKS format: arn:aws:eks:region:account:cluster/cluster-name -> cluster-name
        assert_eq!(
            friendly_context_name("arn:aws:eks:us-east-1:123:cluster/prod-cluster", "eks"),
            "prod-cluster"
        );
        assert_eq!(
            friendly_context_name("arn:aws:eks:us-west-2:456:cluster/dev-cluster", "eks"),
            "dev-cluster"
        );
        assert_eq!(
            friendly_context_name("arn:aws:eks:eu-west-1:789:cluster/test-cluster", "eks"),
            "test-cluster"
        );

        // GKE format: gke_project_zone_cluster -> cluster
        assert_eq!(
            friendly_context_name("gke_my-project_us-central1_my-cluster", "gke"),
            "my-cluster"
        );
        assert_eq!(
            friendly_context_name("gke_prod-project_europe-west1_prod-cluster", "gke"),
            "prod-cluster"
        );
        assert_eq!(
            friendly_context_name(
                "gke_test-project_asia-east1_test-cluster_dev-namespace",
                "gke"
            ),
            "test-cluster_dev-namespace"
        );

        // OpenShift format: project/api-host:port/user -> project@host
        assert_eq!(
            friendly_context_name(
                "test-project/api-test-cluster-example-com:6443/kube:admin",
                "ocp"
            ),
            "test-project@test-cluster-example-com"
        );
        assert_eq!(
            friendly_context_name(
                "dev-project/api-dev-cluster-example-com:6443/user:admin",
                "ocp"
            ),
            "dev-project@dev-cluster-example-com"
        );
        // Test with api- prefix removal
        assert_eq!(
            friendly_context_name(
                "prod-project/api-prod-cluster-example-com:6443/kube:admin",
                "ocp"
            ),
            "prod-project@prod-cluster-example-com"
        );

        // Generic/unknown types should return as-is
        assert_eq!(
            friendly_context_name("generic-cluster-name", "unknown"),
            "generic-cluster-name"
        );
        assert_eq!(
            friendly_context_name("my-cluster/namespace", "generic"),
            "my-cluster/namespace"
        );

        // Rancher Prime - should use base cluster name
        assert_eq!(
            friendly_context_name("test-cluster-01-dc01-hw-k8s-controller-01", "rancher"),
            "test-cluster-01-dc01-hw-k8s-controller-01" // Falls through to default
        );
    }

    #[test]
    fn test_extract_base_cluster_name_rancher() {
        // Rancher Prime patterns - base clusters
        assert_eq!(
            extract_base_cluster_name("test-cluster-01", None),
            "test-cluster-01"
        );
        assert_eq!(
            extract_base_cluster_name("test-cluster-02", None),
            "test-cluster-02"
        );
        assert_eq!(
            extract_base_cluster_name("test-cluster-04", None),
            "test-cluster-04"
        );
        assert_eq!(
            extract_base_cluster_name("test-cluster-aws-01", None),
            "test-cluster-aws-01"
        );

        // Rancher Prime patterns - node contexts
        assert_eq!(
            extract_base_cluster_name("test-cluster-01-dc01-hw-k8s-controller-01", None),
            "test-cluster-01"
        );
        assert_eq!(
            extract_base_cluster_name("test-cluster-01-dc01-hw-k8s-controller-02", None),
            "test-cluster-01"
        );
        assert_eq!(
            extract_base_cluster_name("test-cluster-02-dc02-hw-k8s-master-01", None),
            "test-cluster-02"
        );
        assert_eq!(
            extract_base_cluster_name("test-cluster-02-dc02-hw-k8s-master-02", None),
            "test-cluster-02"
        );
        assert_eq!(
            extract_base_cluster_name("test-cluster-03-dc2-hw-k8s-master-04", None),
            "test-cluster-03"
        );
        assert_eq!(
            extract_base_cluster_name("test-cluster-03-dc7-hw-k8s-master-07", None),
            "test-cluster-03"
        );
    }

    #[test]
    fn test_kubeconfig_parse() {
        let yaml = r#"
apiVersion: v1
kind: Config
clusters:
  - name: dev
    cluster:
      server: https://dev.example.com:6443
contexts:
  - name: dev
    context:
      cluster: dev
      user: dev-user
users:
  - name: dev-user
    user:
      token: abc123
current-context: dev
"#;
        let config: KubeConfig = serde_yaml_ng::from_str(yaml).unwrap();
        assert_eq!(config.context_names(), vec!["dev".to_string()]);
        assert_eq!(config.current_context, Some("dev".to_string()));
        assert!(config.find_context("dev").is_some());
        assert!(config.find_cluster("dev").is_some());
        assert!(config.find_user("dev-user").is_some());
    }

    #[test]
    fn test_kubeconfig_context_names() {
        let cfg: KubeConfig = serde_yaml_ng::from_str(
            r#"
apiVersion: v1
kind: Config
contexts:
  - name: ctx1
    context:
      cluster: cluster1
  - name: ctx2
    context:
      cluster: cluster2
clusters:
  - name: cluster1
    cluster:
      server: https://cluster1.example.com
  - name: cluster2
    cluster:
      server: https://cluster2.example.com
users:
  - name: user1
"#,
        )
        .unwrap();

        let names = cfg.context_names();
        assert_eq!(names.len(), 2);
        assert!(names.contains(&"ctx1".to_string()));
        assert!(names.contains(&"ctx2".to_string()));
        assert_eq!(cfg.clusters.len(), 2);
    }

    #[test]
    fn test_kubeconfig_find_methods() {
        let cfg: KubeConfig = serde_yaml_ng::from_str(
            r#"
apiVersion: v1
kind: Config
contexts:
  - name: dev
    context:
      cluster: dev-cluster
      user: dev-user
clusters:
  - name: dev-cluster
    cluster:
      server: https://dev.example.com
users:
  - name: dev-user
    user:
      token: secret
"#,
        )
        .unwrap();

        assert!(cfg.find_context("dev").is_some());
        assert!(cfg.find_context("nonexistent").is_none());
        assert!(cfg.find_cluster("dev-cluster").is_some());
        assert!(cfg.find_user("dev-user").is_some());
    }

    fn sample_kubeconfig() -> KubeConfig {
        serde_yaml_ng::from_str(
            r#"
apiVersion: v1
kind: Config
clusters:
  - name: dev-cluster
    cluster:
      server: https://dev.example.com:6443
  - name: prod-cluster
    cluster:
      server: https://prod.example.com:6443
  - name: orphan-cluster
    cluster:
      server: https://orphan.example.com
contexts:
  - name: dev
    context:
      cluster: dev-cluster
      user: dev-user
  - name: prod
    context:
      cluster: prod-cluster
      user: prod-user
users:
  - name: dev-user
    user:
      token: dev-token
  - name: prod-user
    user:
      token: prod-token
  - name: orphan-user
    user:
      token: orphan-token
current-context: dev
"#,
        )
        .unwrap()
    }

    #[test]
    fn test_write_restricted_creates_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.yaml");
        write_restricted(&path, "hello").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "hello");
    }

    #[cfg(unix)]
    #[test]
    fn test_write_restricted_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secret.yaml");
        write_restricted(&path, "secret").unwrap();
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "file should be owner read/write only");
    }

    #[test]
    fn test_prune_to_context() {
        let cfg = sample_kubeconfig();
        let pruned = prune_to_context(&cfg, "dev").unwrap();
        assert_eq!(pruned.contexts.len(), 1);
        assert_eq!(pruned.contexts[0].name, "dev");
        assert_eq!(pruned.clusters.len(), 1);
        assert_eq!(pruned.clusters[0].name, "dev-cluster");
        assert_eq!(pruned.users.len(), 1);
        assert_eq!(pruned.users[0].name, "dev-user");
        assert_eq!(pruned.current_context, Some("dev".to_string()));
    }

    #[test]
    fn test_prune_to_context_not_found() {
        let cfg = sample_kubeconfig();
        let result = prune_to_context(&cfg, "nonexistent");
        assert!(result.is_err());
    }

    #[test]
    fn test_extract_context_refs() {
        let cfg = sample_kubeconfig();
        let ctx = cfg.find_context("dev").unwrap();
        let (cluster, user) = extract_context_refs(&ctx.rest).unwrap();
        assert_eq!(cluster, "dev-cluster");
        assert_eq!(user, "dev-user");
    }

    #[test]
    fn test_extract_server_url_from_cluster() {
        let cfg = sample_kubeconfig();
        let cluster = cfg.find_cluster("dev-cluster").unwrap();
        let url = extract_server_url_from_cluster(&cluster.rest);
        assert_eq!(url, Some("https://dev.example.com:6443".to_string()));
    }

    #[test]
    fn test_get_server_for_context() {
        let cfg = sample_kubeconfig();
        let url = get_server_for_context(&cfg, "prod");
        assert_eq!(url, Some("https://prod.example.com:6443".to_string()));
        assert!(get_server_for_context(&cfg, "nonexistent").is_none());
    }

    #[test]
    fn test_set_context_namespace() {
        let mut cfg = sample_kubeconfig();
        set_context_namespace(&mut cfg, "dev", "kube-system").unwrap();

        // Verify the namespace was set
        let ctx = cfg.find_context("dev").unwrap();
        let (_, _) = extract_context_refs(&ctx.rest).unwrap();
        // Read the namespace from the YAML
        if let Yaml::Mapping(ref map) = ctx.rest {
            if let Some(Yaml::Mapping(inner)) = map.get(Yaml::from("context")) {
                assert_eq!(
                    inner.get(Yaml::from("namespace")),
                    Some(&Yaml::from("kube-system"))
                );
            } else {
                panic!("missing context field");
            }
        } else {
            panic!("invalid rest format");
        }
    }

    #[test]
    fn test_set_context_namespace_not_found() {
        let mut cfg = sample_kubeconfig();
        let result = set_context_namespace(&mut cfg, "nonexistent", "default");
        assert!(result.is_err());
    }

    #[test]
    fn test_kubeconfig_ensure_defaults() {
        let mut cfg = KubeConfig::default();
        cfg.ensure_defaults(None);
        assert_eq!(cfg.api_version, Some("v1".to_string()));
        assert_eq!(cfg.kind, Some("Config".to_string()));
    }

    #[test]
    fn test_kubeconfig_roundtrip() {
        let cfg = sample_kubeconfig();
        let yaml = serde_yaml_ng::to_string(&cfg).unwrap();
        let parsed: KubeConfig = serde_yaml_ng::from_str(&yaml).unwrap();
        assert_eq!(parsed.context_names(), cfg.context_names());
        assert_eq!(parsed.current_context, cfg.current_context);
        assert_eq!(parsed.clusters.len(), cfg.clusters.len());
        assert_eq!(parsed.users.len(), cfg.users.len());
    }

    #[test]
    fn test_load_merged_renames_colliding_cluster_and_user() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("rke2-a.yaml");
        let b = dir.path().join("rke2-b.yaml");
        let mk = |ctx: &str, server: &str, tok: &str| {
            format!(
                "apiVersion: v1\nkind: Config\nclusters:\n- name: default\n  cluster: {{server: '{server}'}}\ncontexts:\n- name: {ctx}\n  context: {{cluster: default, user: default}}\nusers:\n- name: default\n  user: {{token: {tok}}}\n"
            )
        };
        fs::write(&a, mk("rke2-a", "https://a:6443", "ta")).unwrap();
        fs::write(&b, mk("rke2-b", "https://b:6443", "tb")).unwrap();
        let merged = load_merged(&[a, b]).unwrap();
        let pruned = prune_to_context(&merged, "rke2-b").unwrap();
        assert_eq!(
            extract_server_url_from_cluster(&pruned.clusters[0].rest).as_deref(),
            Some("https://b:6443")
        );
        assert_eq!(pruned.users[0].name, "default@rke2-b");
    }

    #[test]
    fn test_load_merged_absolutizes_relative_cert_paths() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("kind.yaml");
        fs::write(
            &f,
            "clusters:\n- name: c\n  cluster: {server: 'https://x', certificate-authority: ca.crt}\ncontexts:\n- name: k\n  context: {cluster: c, user: u}\nusers:\n- name: u\n  user: {client-certificate: certs/u.crt, client-key: /abs/u.key}\n",
        )
        .unwrap();
        let merged = load_merged(&[f]).unwrap();
        let y = serde_yaml_ng::to_string(&merged).unwrap();
        assert!(y.contains(&dir.path().join("ca.crt").to_string_lossy().to_string()));
        assert!(y.contains(&dir.path().join("certs/u.crt").to_string_lossy().to_string()));
        assert!(y.contains("/abs/u.key"));
    }

    #[test]
    fn test_join_paths_for_env_empty() {
        assert_eq!(join_paths_for_env(&[]), None);
    }

    #[test]
    fn test_join_paths_for_env_single() {
        let paths = vec![PathBuf::from("/a/b")];
        assert_eq!(join_paths_for_env(&paths), Some("/a/b".to_string()));
    }

    #[test]
    fn test_join_paths_for_env_multiple() {
        let paths = vec![PathBuf::from("/a"), PathBuf::from("/b")];
        let result = join_paths_for_env(&paths).unwrap();
        assert!(result.contains("/a"));
        assert!(result.contains("/b"));
        assert!(result.contains(':') || result.contains(';'));
    }

    #[test]
    fn test_set_cluster_insecure() {
        let mut cfg = sample_kubeconfig();
        set_cluster_insecure(&mut cfg);
        for cluster in &cfg.clusters {
            if let Yaml::Mapping(ref map) = cluster.rest {
                if let Some(Yaml::Mapping(ref inner)) = map.get(Yaml::from("cluster")) {
                    assert_eq!(
                        inner.get(Yaml::from("insecure-skip-tls-verify")),
                        Some(&Yaml::Bool(true))
                    );
                }
            }
        }
    }

    #[test]
    fn test_get_cluster_insecure_for_context_default_false() {
        let cfg = sample_kubeconfig();
        assert!(!get_cluster_insecure_for_context(&cfg, "dev"));
    }

    #[test]
    fn test_get_cluster_insecure_for_context_after_set() {
        let mut cfg = sample_kubeconfig();
        set_cluster_insecure(&mut cfg);
        assert!(get_cluster_insecure_for_context(&cfg, "dev"));
    }

    #[test]
    fn test_scan_directory_collects_yaml_and_config() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("cluster.yaml"), "apiVersion: v1").unwrap();
        fs::write(dir.path().join("other.yml"), "apiVersion: v1").unwrap();
        fs::write(dir.path().join("config"), "apiVersion: v1").unwrap();
        fs::write(dir.path().join("notes.txt"), "not a config").unwrap();
        fs::write(dir.path().join("binary.dat"), "not a config").unwrap();

        let results = scan_directory(dir.path()).unwrap();
        let names: Vec<String> = results
            .iter()
            .filter_map(|p| p.file_name().and_then(|n| n.to_str()).map(String::from))
            .collect();
        assert!(names.contains(&"cluster.yaml".to_string()));
        assert!(names.contains(&"other.yml".to_string()));
        assert!(names.contains(&"config".to_string()));
        assert!(!names.contains(&"notes.txt".to_string()));
        assert!(!names.contains(&"binary.dat".to_string()));
    }

    #[test]
    fn test_scan_directory_nonexistent_returns_empty() {
        let result = scan_directory(Path::new("/nonexistent/path/for/test")).unwrap();
        assert!(result.is_empty());
    }

    #[test]
    fn test_match_globs_matches_pattern() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("cluster.yaml");
        fs::write(&file, "").unwrap();

        assert!(match_globs(&file, &["*.yaml".to_string()]).unwrap());
        assert!(!match_globs(&file, &["*.json".to_string()]).unwrap());
    }

    #[test]
    fn test_match_globs_empty_patterns() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("test.yaml");
        fs::write(&file, "").unwrap();

        assert!(!match_globs(&file, &[]).unwrap());
    }

    #[test]
    fn test_resolve_paths_override_returns_only_that() {
        let dir = tempfile::tempdir().unwrap();
        let override_file = dir.path().join("override.yaml");
        fs::write(&override_file, "apiVersion: v1").unwrap();

        let cfg = K8pkConfig::default();
        let result = resolve_paths(Some(&override_file), &[], &cfg).unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0], override_file);
    }

    #[test]
    fn test_resolve_paths_deduplicates_kubeconfig_env() {
        let _guard = OC_ENV_LOCK.lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("kube.yaml");
        fs::write(&file, "apiVersion: v1").unwrap();

        let saved_kc = std::env::var_os("KUBECONFIG");
        let saved_home = std::env::var_os("HOME");

        let val = format!("{}:{}", file.display(), file.display());
        std::env::set_var("KUBECONFIG", &val);
        std::env::set_var("HOME", dir.path());

        let cfg = K8pkConfig::default();
        let result = resolve_paths(None, &[], &cfg).unwrap();
        let matching: Vec<_> = result.iter().filter(|p| *p == &file).collect();
        assert_eq!(matching.len(), 1, "duplicates should be removed");

        if let Some(v) = saved_kc {
            std::env::set_var("KUBECONFIG", v);
        } else {
            std::env::remove_var("KUBECONFIG");
        }
        if let Some(v) = saved_home {
            std::env::set_var("HOME", v);
        }
    }

    #[test]
    fn test_resolve_paths_scans_cli_directories() {
        let _guard = OC_ENV_LOCK.lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("configs");
        fs::create_dir(&sub).unwrap();
        fs::write(sub.join("c1.yaml"), "apiVersion: v1").unwrap();
        fs::write(sub.join("c2.yml"), "apiVersion: v1").unwrap();

        let saved_kc = std::env::var_os("KUBECONFIG");
        let saved_home = std::env::var_os("HOME");
        std::env::remove_var("KUBECONFIG");
        std::env::set_var("HOME", dir.path());

        let cfg = K8pkConfig::default();
        let result = resolve_paths(None, std::slice::from_ref(&sub), &cfg).unwrap();
        let names: Vec<String> = result
            .iter()
            .filter_map(|p| p.file_name().and_then(|n| n.to_str()).map(String::from))
            .collect();
        assert!(names.contains(&"c1.yaml".to_string()));
        assert!(names.contains(&"c2.yml".to_string()));

        if let Some(v) = saved_kc {
            std::env::set_var("KUBECONFIG", v);
        }
        if let Some(v) = saved_home {
            std::env::set_var("HOME", v);
        }
    }

    #[test]
    fn test_find_from_config_include_and_exclude() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("kube");
        fs::create_dir(&sub).unwrap();
        fs::write(sub.join("dev.yaml"), "apiVersion: v1").unwrap();
        fs::write(sub.join("staging.yaml"), "apiVersion: v1").unwrap();
        fs::write(sub.join("secrets.yaml"), "apiVersion: v1").unwrap();

        let include = format!("{}/*.yaml", sub.display());
        let exclude = format!("{}/secrets.yaml", sub.display());
        let cfg = K8pkConfig {
            configs: crate::config::ConfigsSection {
                include: vec![include],
                exclude: vec![exclude],
            },
            ..Default::default()
        };
        let result = find_from_config(&cfg).unwrap();
        let names: Vec<String> = result
            .iter()
            .filter_map(|p| p.file_name().and_then(|n| n.to_str()).map(String::from))
            .collect();
        assert!(names.contains(&"dev.yaml".to_string()));
        assert!(names.contains(&"staging.yaml".to_string()));
        assert!(!names.contains(&"secrets.yaml".to_string()));
    }

    #[test]
    fn test_find_from_config_direct_path() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("my-config.yaml");
        fs::write(&file, "apiVersion: v1").unwrap();

        let cfg = K8pkConfig {
            configs: crate::config::ConfigsSection {
                include: vec![file.to_string_lossy().to_string()],
                exclude: vec![],
            },
            ..Default::default()
        };
        let result = find_from_config(&cfg).unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0], file);
    }

    #[test]
    fn test_extract_base_cluster_name_ocp() {
        let name = "myproject/api-cluster.example.com:6443/admin";
        let base = extract_base_cluster_name(name, Some("https://api-cluster.example.com:6443"));
        assert_eq!(base, "myproject/api-cluster.example.com:6443");
    }

    #[test]
    fn test_extract_base_cluster_name_eks() {
        let name = "arn:aws:eks:us-east-1:123456:cluster/my-cluster";
        let base = extract_base_cluster_name(name, None);
        assert_eq!(base, "my-cluster");
    }

    #[test]
    fn test_extract_base_cluster_name_eks_with_namespace() {
        let name = "my-eks-cluster/kube-system";
        let base = extract_base_cluster_name(name, Some("https://eks.us-east-1.amazonaws.com"));
        assert_eq!(base, "my-eks-cluster");
    }

    #[test]
    fn test_extract_base_cluster_name_gke() {
        let name = "gke_my-project_us-central1-a_my-cluster";
        let base = extract_base_cluster_name(name, None);
        assert_eq!(base, "gke_my-project_us-central1-a_my-cluster");
    }

    #[test]
    fn test_extract_base_cluster_name_gke_with_extra() {
        let name = "gke_my-project_us-central1-a_my-cluster_extra";
        let base = extract_base_cluster_name(name, None);
        assert_eq!(base, "gke_my-project_us-central1-a_my-cluster");
    }

    #[test]
    fn test_extract_base_cluster_name_generic_slash() {
        let name = "my-cluster/my-namespace";
        let base = extract_base_cluster_name(name, Some("https://k8s.example.com"));
        assert_eq!(base, "my-cluster");
    }
}
