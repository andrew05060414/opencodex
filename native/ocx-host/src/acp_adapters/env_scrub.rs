//! Strict child-process environment scrubbing and egress controls for CLI adapters.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};

pub const BASE_INHERITED_ENV_KEYS: &[&str] = &[
    "PATH",
    "HOME",
    "USERPROFILE",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "TMPDIR",
    "TEMP",
    "TMP",
    "SHELL",
    "SYSTEMROOT",
    "APPDATA",
    "LOCALAPPDATA",
    "PROGRAMFILES",
    "PROGRAMFILES(X86)",
    "COMSPEC",
    "PATHEXT",
    "SYSTEMDRIVE",
    "USERNAME",
    "TZ",
];

pub const DEFAULT_SCRUBBED_PREFIXES: &[&str] = &[
    "OPENAI_",
    "ANTHROPIC_",
    "CLAUDE_",
    "GEMINI_",
    "GOOGLE_",
    "XAI_",
    "GROK_",
    "CURSOR_",
    "DEEPSEEK_",
    "OPENROUTER_",
    "MISTRAL_",
    "COHERE_",
    "TOGETHER_",
    "FIREWORKS_",
    "GROQ_",
    "PERPLEXITY_",
    "AZURE_OPENAI_",
    "AWS_",
    "OPENCODEX_",
    "OCX_",
    "HUGGING_FACE_",
    "META_",
    "MUSE_",
    "CODEBUDDY_",
    "QODER_",
    "QODERCN_",
    "CODEX_",
    "STEP_",
];

pub const DEFAULT_SCRUBBED_EXACT_KEYS: &[&str] =
    &["HF_TOKEN", "GITHUB_TOKEN", "GH_TOKEN", "API_KEY"];

pub const SENSITIVE_SUFFIXES: &[&str] = &[
    "_API_KEY",
    "_APIKEY",
    "_TOKEN",
    "_SECRET",
    "_PASSWORD",
    "_CREDENTIAL",
    "_CREDENTIALS",
    "_OAUTH",
    "_BEARER",
];

pub const SENSITIVE_EXACT_NAMES: &[&str] = &[
    "API_KEY",
    "APIKEY",
    "TOKEN",
    "SECRET",
    "PASSWORD",
    "CREDENTIAL",
    "CREDENTIALS",
    "AUTH_TOKEN",
    "ACCESS_TOKEN",
    "REFRESH_TOKEN",
    "OAUTH_TOKEN",
];

const PROXY_KEYS: &[&str] = &[
    "HTTP_PROXY",
    "http_proxy",
    "HTTPS_PROXY",
    "https_proxy",
    "ALL_PROXY",
    "all_proxy",
];

const CA_CERT_KEYS: &[&str] = &["NODE_EXTRA_CA_CERTS", "SSL_CERT_FILE", "SSL_CERT_DIR"];

const LOOPBACK_NO_PROXY: &[&str] = &["127.0.0.1", "localhost", "::1"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EgressMode {
    Direct,
    Inherit,
    Proxy { url: String, socks5: bool },
}

#[derive(Debug, Clone, Default)]
pub struct EnvScrubConfig {
    pub workspace_tmp: Option<String>,
    pub inherited_keys: Vec<String>,
    pub allowed_credential_keys: BTreeSet<String>,
    pub denied_keys: BTreeSet<String>,
    pub extra_denied_prefixes: Vec<String>,
    pub extra_env: BTreeMap<String, String>,
    pub pinned_env: BTreeMap<String, String>,
    pub extra_ca_keys: Vec<String>,
    pub egress: Option<EgressMode>,
    pub provider_no_proxy: Vec<String>,
}

impl EnvScrubConfig {
    pub fn standard(workspace_tmp: impl Into<String>) -> Self {
        Self {
            workspace_tmp: Some(workspace_tmp.into()),
            inherited_keys: BASE_INHERITED_ENV_KEYS
                .iter()
                .map(|k| (*k).to_owned())
                .collect(),
            ..Self::default()
        }
    }

    pub fn deny_key(mut self, key: impl Into<String>) -> Self {
        self.denied_keys.insert(key.into().to_ascii_uppercase());
        self
    }

    pub fn deny_keys(mut self, keys: &[&str]) -> Self {
        for key in keys {
            self.denied_keys.insert((*key).to_ascii_uppercase());
        }
        self
    }

    pub fn deny_prefix(mut self, prefix: impl Into<String>) -> Self {
        self.extra_denied_prefixes
            .push(prefix.into().to_ascii_uppercase());
        self
    }

    pub fn allow_key(mut self, key: impl Into<String>) -> Self {
        self.allowed_credential_keys.insert(key.into());
        self
    }

    pub fn pin(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.pinned_env.insert(key.into(), value.into());
        self
    }

    pub fn extra(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.extra_env.insert(key.into(), value.into());
        self
    }
}

pub fn has_sensitive_key_shape(key: &str) -> bool {
    let upper = key.to_ascii_uppercase();
    if SENSITIVE_EXACT_NAMES.contains(&upper.as_str()) {
        return true;
    }
    SENSITIVE_SUFFIXES
        .iter()
        .any(|suffix| upper.ends_with(suffix))
}

pub fn is_scrubbed_env_key(
    key: &str,
    allowed: &BTreeSet<String>,
    denied_upper: &BTreeSet<String>,
    extra_denied_prefixes: &[String],
) -> bool {
    let upper = key.to_ascii_uppercase();
    if denied_upper.contains(&upper) {
        return true;
    }
    if allowed.contains(key) {
        return false;
    }
    if extra_denied_prefixes
        .iter()
        .any(|prefix| upper.starts_with(prefix.as_str()))
    {
        return true;
    }
    if DEFAULT_SCRUBBED_EXACT_KEYS.contains(&upper.as_str()) {
        return true;
    }
    if DEFAULT_SCRUBBED_PREFIXES
        .iter()
        .any(|prefix| upper.starts_with(prefix))
    {
        return true;
    }
    has_sensitive_key_shape(&upper)
}

fn merge_no_proxy(
    existing: Option<&str>,
    extra: &[String],
    include_loopback: bool,
) -> Option<String> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    let mut push_item = |raw: &str| {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return;
        }
        let lower = trimmed.to_ascii_lowercase();
        if seen.insert(lower) {
            out.push(trimmed.to_owned());
        }
    };
    if let Some(raw) = existing {
        for part in raw.split(',') {
            push_item(part);
        }
    }
    for entry in extra {
        for part in entry.split(',') {
            push_item(part);
        }
    }
    if include_loopback {
        for host in LOOPBACK_NO_PROXY {
            push_item(host);
        }
    }
    (!out.is_empty()).then(|| out.join(","))
}

fn lookup_host_exact<'a>(host_env: &'a BTreeMap<String, String>, key: &str) -> Option<&'a str> {
    host_env
        .get(key)
        .map(String::as_str)
        .filter(|val| !val.trim().is_empty())
}

/// Looks up a host environment variable by exact name first, then ASCII case-insensitively
/// so mixed-case Windows keys (`Path`, `SystemRoot`, `ComSpec`) are preserved across `env_clear()`.
pub fn lookup_host_env<'a>(host_env: &'a BTreeMap<String, String>, key: &str) -> Option<&'a str> {
    if let Some(exact) = lookup_host_exact(host_env, key) {
        return Some(exact);
    }
    host_env
        .iter()
        .find(|(k, v)| k.eq_ignore_ascii_case(key) && !v.trim().is_empty())
        .map(|(_, v)| v.as_str())
}

pub fn build_scrubbed_env(
    host_env: &BTreeMap<String, String>,
    config: &EnvScrubConfig,
) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    let denied_upper: BTreeSet<String> = config
        .denied_keys
        .iter()
        .map(|k| k.to_ascii_uppercase())
        .collect();
    let extra_prefixes: Vec<String> = config
        .extra_denied_prefixes
        .iter()
        .map(|p| p.to_ascii_uppercase())
        .collect();

    let is_blocked = |k: &str| {
        is_scrubbed_env_key(
            k,
            &config.allowed_credential_keys,
            &denied_upper,
            &extra_prefixes,
        )
    };

    for key in &config.inherited_keys {
        if !is_blocked(key)
            && let Some(val) = lookup_host_env(host_env, key)
        {
            env.insert(key.clone(), val.to_owned());
        }
    }

    for key in &config.allowed_credential_keys {
        if !denied_upper.contains(&key.to_ascii_uppercase())
            && let Some(val) = lookup_host_env(host_env, key)
        {
            env.insert(key.clone(), val.trim().to_owned());
        }
    }

    for (key, value) in &config.extra_env {
        if !is_blocked(key) {
            env.insert(key.clone(), value.clone());
        }
    }

    for key in CA_CERT_KEYS
        .iter()
        .copied()
        .chain(config.extra_ca_keys.iter().map(String::as_str))
    {
        if !denied_upper.contains(&key.to_ascii_uppercase())
            && let Some(val) = lookup_host_env(host_env, key)
        {
            env.insert(key.to_owned(), val.trim().to_owned());
        }
    }

    if let Some(egress) = &config.egress {
        match egress {
            EgressMode::Direct => {
                for key in PROXY_KEYS {
                    env.remove(*key);
                }
            }
            EgressMode::Proxy { url, socks5 } => {
                for key in ["HTTP_PROXY", "http_proxy", "HTTPS_PROXY", "https_proxy"] {
                    env.insert(key.to_owned(), url.clone());
                }
                if *socks5 {
                    env.insert("ALL_PROXY".to_owned(), url.clone());
                    env.insert("all_proxy".to_owned(), url.clone());
                }
                if let Some(bypass) = merge_no_proxy(None, &config.provider_no_proxy, true) {
                    env.insert("NO_PROXY".to_owned(), bypass.clone());
                    env.insert("no_proxy".to_owned(), bypass);
                }
            }
            EgressMode::Inherit => {
                let mut has_proxy = false;
                for key in PROXY_KEYS {
                    if let Some(val) = lookup_host_exact(host_env, key) {
                        env.insert((*key).to_owned(), val.trim().to_owned());
                        has_proxy = true;
                    }
                }
                let host_upper = lookup_host_exact(host_env, "NO_PROXY");
                let host_lower = lookup_host_exact(host_env, "no_proxy");
                if let Some(merged) = merge_no_proxy(
                    host_upper.or(host_lower),
                    &config.provider_no_proxy,
                    has_proxy,
                ) {
                    env.insert("NO_PROXY".to_owned(), merged.clone());
                    if host_lower.is_some() {
                        env.insert("no_proxy".to_owned(), merged);
                    }
                }
            }
        }
    }

    env.insert("NO_COLOR".to_owned(), "1".to_owned());
    if let Some(tmp) = &config.workspace_tmp {
        env.insert("TMPDIR".to_owned(), tmp.clone());
        env.insert("TEMP".to_owned(), tmp.clone());
        env.insert("TMP".to_owned(), tmp.clone());
    }

    // Pinned variables are applied last so host or extra env cannot redirect profile isolation.
    for (key, value) in &config.pinned_env {
        env.insert(key.clone(), value.clone());
    }
    env
}

pub fn capture_current_process_env() -> BTreeMap<String, String> {
    std::env::vars().collect()
}

pub fn path_is_strictly_private_dir(path: &Path) -> bool {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return false;
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        (meta.mode() & 0o077) == 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

pub fn path_is_private_non_empty_file(path: &Path, max_bytes: u64) -> bool {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return false;
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        return false;
    }
    if meta.len() == 0 || meta.len() > max_bytes {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        (meta.mode() & 0o077) == 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Canonicalizes `path` even when its leaf components do not exist yet by resolving every
/// existing ancestor (including platform symlinks like `/var` -> `/private/var`). Fails closed
/// on permission errors, dangling symlinks, or root-escaping traversal.
pub fn canonicalize_best_effort(path: &Path) -> Result<PathBuf, String> {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|e| format!("failed to resolve current directory: {e}"))?
            .join(path)
    };
    match std::fs::canonicalize(&abs) {
        Ok(canon) => return Ok(canon),
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => {
            return Err(format!("failed to canonicalize {}: {err}", abs.display()));
        }
        Err(_) => {}
    }

    let mut resolved = PathBuf::new();
    let mut in_missing_tail = false;
    for comp in abs.components() {
        match comp {
            Component::Prefix(p) => resolved.push(p.as_os_str()),
            Component::RootDir => resolved.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !resolved.pop() {
                    return Err(format!("path escapes root: {}", abs.display()));
                }
                in_missing_tail = false;
            }
            Component::Normal(part) => {
                resolved.push(part);
                if !in_missing_tail {
                    match std::fs::canonicalize(&resolved) {
                        Ok(canon) => resolved = canon,
                        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                            if std::fs::symlink_metadata(&resolved)
                                .is_ok_and(|m| m.file_type().is_symlink())
                            {
                                return Err(format!(
                                    "refusing dangling symlink in path: {}",
                                    resolved.display()
                                ));
                            }
                            in_missing_tail = true;
                        }
                        Err(err) => {
                            return Err(format!(
                                "failed to canonicalize {}: {err}",
                                resolved.display()
                            ));
                        }
                    }
                }
            }
        }
    }
    Ok(resolved)
}

pub fn paths_overlap(a: &Path, b: &Path) -> bool {
    a == b || a.starts_with(b) || b.starts_with(a)
}

/// Validates private `0o700` non-symlink `profiles_root` and child `profile_name`, canonicalizes
/// the resulting directory, verifies containment within `profiles_root`, and fails closed if it
/// overlaps any forbidden home directory (even when a forbidden home does not exist yet).
pub fn resolve_isolated_profile_dir(
    profiles_root: &Path,
    profile_name: &str,
    forbidden_homes: &[&Path],
) -> Result<PathBuf, String> {
    let mut comps = Path::new(profile_name).components();
    let is_single_normal = matches!(comps.next(), Some(Component::Normal(_)))
        && comps.next().is_none()
        && !profile_name.contains(['/', '\\']);
    if !is_single_normal {
        return Err(format!(
            "profile name must be a single path segment: {profile_name}"
        ));
    }
    if !path_is_strictly_private_dir(profiles_root) {
        return Err(format!(
            "profiles root must be an existing private non-symlink directory: {}",
            profiles_root.display()
        ));
    }
    let dir = profiles_root.join(profile_name);
    if !path_is_strictly_private_dir(&dir) {
        return Err(format!(
            "profile directory must be an existing private non-symlink directory: {}",
            dir.display()
        ));
    }
    let canon_root = std::fs::canonicalize(profiles_root)
        .map_err(|e| format!("failed to canonicalize profiles root: {e}"))?;
    let canon_dir = std::fs::canonicalize(&dir)
        .map_err(|e| format!("failed to canonicalize profile directory: {e}"))?;
    if !canon_dir.starts_with(&canon_root) || canon_dir == canon_root {
        return Err(format!(
            "profile directory {} escaped profiles root {}",
            canon_dir.display(),
            canon_root.display()
        ));
    }
    for home in forbidden_homes {
        let canon_home = canonicalize_best_effort(home)?;
        if paths_overlap(&canon_dir, &canon_home) {
            return Err(format!(
                "profile directory {} must not overlap {}",
                canon_dir.display(),
                canon_home.display()
            ));
        }
    }
    Ok(canon_dir)
}
