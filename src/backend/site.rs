use crate::backend::docker::{exec_in_container, require_containers_running_sync, ExecOptions};
use crate::backend::settings::{ensure_webroot_exists, get_webroot_from_settings};
use crate::backend::utils::{
    emit_notification, ensure_state_root, home_dir, run_command, save_json, NotificationType,
    DOCKER_SITE_ROOT_PATH,
};
use crate::backend::wp_cli::{WEB_CONTAINER_NAME, WP_CLI_ERROR_REPORTING};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use tracing::{error, info, warn};

static SITES_LOCK: Mutex<()> = Mutex::new(());

pub fn caddy_template_path() -> std::path::PathBuf {
    crate::backend::utils::project_root().join("config/frankenphp/template-site.caddy")
}
pub fn caddy_sites_enabled_path() -> std::path::PathBuf {
    crate::backend::utils::project_root().join("config/frankenphp/sites-enabled")
}
pub fn worker_template_path() -> std::path::PathBuf {
    crate::backend::utils::project_root().join("config/frankenphp/template-worker.php")
}
pub fn worker_scripts_path() -> std::path::PathBuf {
    crate::backend::utils::project_root().join("config/frankenphp/workers")
}

/// Requests a worker serves before it recycles (plugin/static-state leaks are
/// bounded by this; WordPress `exit()` redirects recycle earlier).
pub const WORKER_MAX_REQUESTS: u32 = 200;

/// Multisite (subdirectory) rewrite block rendered in place of
/// `{{MULTISITE_BLOCK}}` — port of the nginx wordpress-ms-subdir.conf rules.
/// Subdomain multisites and single sites need no extra rewrites.
const MULTISITE_SUBDIR_CADDY_BLOCK: &str = r#"	# WordPress multisite (subdirectory) rewrites — wordpress-ms-subdir.conf parity.
	@wpadmin {
		not file
		path_regexp wpadmin ^(/[^/]+)?/wp-admin$
	}
	redir @wpadmin https://{host}{uri}/ permanent

	@ms_wp {
		not file
		path_regexp mswp ^(/[^/]+)?(/wp-.*)
	}
	rewrite @ms_wp {re.mswp.2}

	@ms_php {
		not file
		path_regexp msphp ^(/[^/]+)?(/.*\.php)
	}
	rewrite @ms_php {re.msphp.2}
"#;

#[cfg(target_os = "windows")]
pub const HOSTS_FILE_PATH: &str = r"C:\Windows\System32\drivers\etc\hosts";
#[cfg(not(target_os = "windows"))]
pub const HOSTS_FILE_PATH: &str = "/etc/hosts";

/// Typed site status. `Unknown` catches any legacy/foreign value in sites.json.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SiteStatus {
    Active,
    Provisioning,
    #[serde(other)]
    Unknown,
}

impl std::fmt::Display for SiteStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Active => "active",
            Self::Provisioning => "provisioning",
            Self::Unknown => "unknown",
        })
    }
}

/// Multisite topology. `subdir` is accepted as a legacy alias for
/// `subdirectory` (configs written by older versions).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum MultisiteType {
    #[default]
    #[serde(rename = "subdirectory", alias = "subdir")]
    Subdirectory,
    #[serde(rename = "subdomain")]
    Subdomain,
    #[serde(other)]
    Unknown,
}

impl std::fmt::Display for MultisiteType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Subdirectory => "subdirectory",
            Self::Subdomain => "subdomain",
            Self::Unknown => "unknown",
        })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Site {
    pub name: String,
    pub path: String,
    pub url: String,
    pub status: SiteStatus,
    pub aliases: Option<String>,
    pub web_root: Option<String>,
    pub multisite: Option<MultisiteConfig>,
    /// Experimental FrankenPHP worker mode. `None` = off, so sites.json
    /// written by older builds parses unchanged and main-branch builds
    /// ignore the field on rollback.
    pub php_worker: Option<bool>,
}

impl Site {
    /// Worker mode is only active when requested AND not a multisite site
    /// (multisite is refused at create/update time; this keeps rendering
    /// defensive for hand-edited state).
    pub fn worker_mode(&self) -> bool {
        self.php_worker.unwrap_or(false) && !self.multisite.as_ref().is_some_and(|m| m.enabled)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MultisiteConfig {
    pub enabled: bool,
    #[serde(rename = "type")]
    pub site_type: MultisiteType,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WordPressInstallConfig {
    pub title: String,
    pub admin_user: String,
    pub admin_password: String,
    pub admin_email: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SiteCreateRequest {
    pub domain: String,
    pub web_root: Option<String>,
    pub aliases: Option<String>,
    pub multisite: Option<MultisiteConfig>,
    pub php_worker: Option<bool>,
    pub wordpress: Option<WordPressInstallConfig>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SiteUpdateRequest {
    pub aliases: Option<String>,
    pub web_root: Option<String>,
    /// `None` keeps the current worker-mode state, `Some(bool)` sets it.
    pub php_worker: Option<bool>,
}

pub fn sites_file() -> Result<PathBuf, String> {
    Ok(ensure_state_root()?.join("sites.json"))
}

/// Split a space/comma-separated alias list into trimmed, non-empty tokens.
pub fn split_aliases(s: &str) -> impl Iterator<Item = &str> {
    s.split(|c: char| c.is_whitespace() || c == ',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn read_sites_checked() -> Result<Vec<Site>, String> {
    let path = sites_file()?;
    crate::backend::utils::load_json_or_report(&path, "sites")
}

fn write_sites_unchecked(sites: &[Site]) -> Result<(), String> {
    save_json(&sites_file()?, sites, "sites")
}

fn acquire_sites_lock() -> Result<std::sync::MutexGuard<'static, ()>, String> {
    SITES_LOCK
        .lock()
        .map_err(|e| format!("Sites lock poisoned: {e}"))
}

pub fn update_or_insert_site(sites: &mut Vec<Site>, site: Site) {
    if let Some(existing) = sites.iter_mut().find(|s| s.name == site.name) {
        *existing = site;
    } else {
        sites.push(site);
    }
}

/// Validate a site/domain name: non-empty, alphanumeric plus `.`, `-`, `_`,
/// no empty/`..` segments (so it can never escape a directory or inject
/// Caddy/SQL syntax).
pub fn validate_site_name(input: &str) -> Result<String, String> {
    if input.is_empty() {
        return Err("Site name cannot be empty".to_string());
    }

    if !input
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_'))
    {
        return Err("Site name contains unsupported characters".to_string());
    }

    if input.split('.').any(|seg| seg.is_empty()) || input.split('.').any(|seg| seg == "..") {
        return Err("Site name contains invalid '.' segments".to_string());
    }

    Ok(input.to_string())
}

/// Validate a web-root segment: relative, single path segment, no traversal,
/// no path/control characters.
fn validate_site_webroot(input: &str) -> Result<(), String> {
    if input.is_empty() {
        return Ok(());
    }
    if input.contains('/')
        || input.contains('\\')
        || input.contains("..")
        || input.chars().any(char::is_control)
    {
        return Err(format!(
            "Web root '{input}' must be a single relative path segment without '..' or '/'"
        ));
    }
    Ok(())
}

fn validate_site_aliases(aliases: Option<&str>) -> Result<(), String> {
    if let Some(a) = aliases {
        for alias in split_aliases(a) {
            validate_site_name(alias)?;
        }
    }
    Ok(())
}

/// Append `.test` when the input has no top-level dot (mirrors the previous
/// renderer behaviour).
pub fn format_domain(domain: &str) -> String {
    let trimmed = domain.trim();
    if trimmed.contains('.') {
        trimmed.to_string()
    } else {
        format!("{trimmed}.test")
    }
}

/// Simple email format check (mirrors the previous renderer validation).
pub fn is_valid_email(email: &str) -> bool {
    let at = email.find('@');
    let Some(at) = at else {
        return false;
    };
    let local = &email[..at];
    let domain = &email[at + 1..];
    !local.is_empty()
        && !local.contains(char::is_whitespace)
        && domain.contains('.')
        && !domain.contains(char::is_whitespace)
}

fn parse_domains(domain: &str, aliases: Option<&str>) -> Result<Vec<String>, String> {
    let mut domains = vec![validate_site_name(domain)?];
    if let Some(a) = aliases {
        for alias in split_aliases(a) {
            domains.push(validate_site_name(alias)?);
        }
    }
    Ok(domains)
}

/// Collect every site name and alias across `sites` (same order, consecutive
/// duplicates removed) — the input `regenerate_certificate` needs.
pub(crate) fn collect_domains(sites: &[Site]) -> Vec<String> {
    let mut domains: Vec<String> = Vec::new();
    for s in sites {
        domains.push(s.name.clone());
        if let Some(aliases) = &s.aliases {
            for alias in split_aliases(aliases) {
                domains.push(alias.to_string());
            }
        }
    }
    // Sort before dedup: `dedup` alone only removes consecutive repeats.
    domains.sort();
    domains.dedup();
    domains
}

pub(crate) fn regenerate_certificate(domains: &[String]) -> Result<(), String> {
    let cert_dir = crate::backend::utils::project_root().join("config/certs");

    if domains.is_empty() {
        return Ok(());
    }

    // Ensure mkcert is available — look in common locations
    let mkcert = find_mkcert()?;

    // Build mkcert args: -cert-file, -key-file, then all domains
    let cert_out = cert_dir.join("cert.pem");
    let key_out = cert_dir.join("key.pem");
    let s_cert_out = cert_out.to_str().ok_or("Non-UTF8 cert path")?.to_string();
    let s_key_out = key_out.to_str().ok_or("Non-UTF8 cert path")?.to_string();

    let mut args = vec!["-cert-file", &s_cert_out, "-key-file", &s_key_out];
    let domain_refs: Vec<&str> = domains.iter().map(String::as_str).collect();
    args.extend(domain_refs);

    info!(
        "Regenerating certificate with mkcert for domains: {}",
        domains.join(", ")
    );

    let result = run_command(&mkcert, &args)?;
    if !result.status.success() {
        let stderr = String::from_utf8_lossy(&result.stderr).to_string();
        return Err(format!("mkcert failed: {stderr}"));
    }

    // Ensure mkcert's CA is available for TLS trust (not used by Caddy's
    // config directly, but kept in sync for host-side tooling).
    let caroot_output = run_command(&mkcert, &["-CAROOT"])?;
    let caroot = String::from_utf8_lossy(&caroot_output.stdout)
        .trim()
        .to_string();
    let ca_src = std::path::Path::new(&caroot).join("rootCA.pem");
    let ca_dst = cert_dir.join("ca.pem");
    if ca_src.exists() {
        fs::copy(&ca_src, &ca_dst).map_err(|e| format!("Failed to copy mkcert CA: {e}"))?;
    }

    Ok(())
}

/// Find the mkcert binary. Checks PATH first, then common install locations.
pub fn find_mkcert() -> Result<String, String> {
    // Check PATH
    if let Ok(paths) = std::env::var("PATH") {
        for dir in std::env::split_paths(&paths) {
            let candidate = dir.join("mkcert");
            if candidate.exists() {
                return Ok(candidate.to_string_lossy().to_string());
            }
        }
    }
    // Check common user install locations
    let home = home_dir();
    let common_locations = vec![
        home.join(".local/bin/mkcert"),
        home.join(".cargo/bin/mkcert"),
        home.join("bin/mkcert"),
    ];
    for loc in &common_locations {
        if loc.exists() {
            return Ok(loc.to_string_lossy().to_string());
        }
    }
    Err("mkcert not found. Please install mkcert first:\n  https://github.com/FiloSottile/mkcert#installation\nor run: scripts/setup-certs.sh".to_string())
}

/// Validate the generated config inside `devwp_web` before reloading; an
/// invalid config must never be applied (and a reload that fails mid-way
/// would stop the running server). A transport failure of the check itself
/// also skips the reload — we cannot know the config is safe to apply.
pub(crate) fn caddy_reload() {
    match crate::backend::docker::reload_web_config() {
        Ok(()) => {}
        Err(error) => {
            crate::state::push_notification(NotificationType::Error, error);
        }
    }
}

/// The absolute site root inside the web container, honoring a web root.
fn container_site_root(domain: &str, web_root: Option<&str>) -> String {
    match web_root.filter(|r| !r.is_empty()) {
        Some(wr) => format!("{DOCKER_SITE_ROOT_PATH}/{domain}/{wr}"),
        None => format!("{DOCKER_SITE_ROOT_PATH}/{domain}"),
    }
}

/// Pure rendering of the per-site Caddy config (template substitution).
fn render_caddy_config(
    domain: &str,
    aliases: Option<&str>,
    web_root: Option<&str>,
    multisite: Option<&MultisiteConfig>,
    worker_enabled: bool,
) -> Result<String, String> {
    let template_path = caddy_template_path();
    let template = fs::read_to_string(&template_path).map_err(|e| {
        format!(
            "Failed to read Caddy template {}: {e} — start DevWP once from the repository checkout so its location is recorded",
            template_path.display()
        )
    })?;

    let mut domain_list = vec![domain.to_string()];
    if let Some(a) = aliases {
        for alias in split_aliases(a) {
            domain_list.push(alias.to_string());
        }
    }

    let multisite_block = match multisite {
        Some(m) if m.enabled && m.site_type == MultisiteType::Subdirectory => {
            MULTISITE_SUBDIR_CADDY_BLOCK
        }
        _ => "",
    };

    let worker_line = if worker_enabled && !multisite.is_some_and(|m| m.enabled) {
        format!("\t\tworker /etc/frankenphp/workers/{domain}.php 2")
    } else {
        String::new()
    };

    Ok(template
        .replace("{{DOMAINS}}", &domain_list.join(", "))
        .replace("{{ROOT}}", &container_site_root(domain, web_root))
        .replace("{{MULTISITE_BLOCK}}", multisite_block)
        .replace("{{WORKER_LINE}}", &worker_line))
}

pub(crate) fn generate_caddy_config(
    domain: &str,
    aliases: Option<&str>,
    web_root: Option<&str>,
    multisite: Option<&MultisiteConfig>,
    worker_enabled: bool,
) -> Result<(), String> {
    let config = render_caddy_config(domain, aliases, web_root, multisite, worker_enabled)?;

    let sites_enabled = caddy_sites_enabled_path();
    fs::create_dir_all(&sites_enabled)
        .map_err(|e| format!("Failed to create sites-enabled directory: {e}"))?;

    let conf_path = sites_enabled.join(format!("{domain}.caddy"));
    fs::write(conf_path, config).map_err(|e| format!("Failed to write Caddy config: {e}"))?;

    Ok(())
}

/// Pure rendering of the per-site worker script.
fn render_worker_script(domain: &str, web_root: Option<&str>) -> Result<String, String> {
    let template_path = worker_template_path();
    let template = fs::read_to_string(&template_path).map_err(|e| {
        format!(
            "Failed to read worker template {}: {e}",
            template_path.display()
        )
    })?;

    Ok(template
        .replace("{{ABS_SITE_ROOT}}", &container_site_root(domain, web_root))
        .replace("{{MAX_REQUESTS}}", &WORKER_MAX_REQUESTS.to_string()))
}

/// Render and write the per-site worker script. Must run BEFORE a config
/// referencing it is written/reloaded — Caddy fails to start a worker
/// whose file does not exist.
pub(crate) fn write_worker_script(domain: &str, web_root: Option<&str>) -> Result<(), String> {
    let script = render_worker_script(domain, web_root)?;

    let workers = worker_scripts_path();
    fs::create_dir_all(&workers).map_err(|e| format!("Failed to create workers directory: {e}"))?;
    fs::write(workers.join(format!("{domain}.php")), script)
        .map_err(|e| format!("Failed to write worker script: {e}"))
}

pub(crate) fn remove_worker_script(domain: &str) {
    let _ = fs::remove_file(worker_scripts_path().join(format!("{domain}.php")));
}

pub(crate) fn add_hosts_entry(domain: &str, aliases: Option<&str>) -> Result<(), String> {
    let domains = parse_domains(domain, aliases)?;
    let hosts_path = Path::new(HOSTS_FILE_PATH);
    let current = fs::read_to_string(hosts_path).unwrap_or_default();

    let entries_to_add: Vec<String> = domains
        .iter()
        .filter(|d| {
            !current.lines().any(|line| {
                let trimmed = line.trim();
                if trimmed.starts_with('#') {
                    return false;
                }
                let parts: Vec<&str> = trimmed.split_whitespace().collect();
                parts.len() >= 2 && parts[1..].contains(&d.as_str())
            })
        })
        .map(|d| format!("127.0.0.1 {d}"))
        .collect();

    if entries_to_add.is_empty() {
        return Ok(());
    }

    let to_append = format!("\n{}\n", entries_to_add.join("\n"));

    // Try direct append first (works when running as root or on permissive systems).
    let direct_result = fs::OpenOptions::new()
        .append(true)
        .open(hosts_path)
        .and_then(|mut f| f.write_all(to_append.as_bytes()));

    match direct_result {
        Ok(_) => return Ok(()),
        Err(e) if e.kind() != std::io::ErrorKind::PermissionDenied => {
            return Err(format!("Failed to open hosts file: {e}"));
        }
        _ => {}
    }

    elevate_hosts(&to_append, true)
}

/// Stage hosts content in a temp file so it never has to survive
/// AppleScript/PowerShell string escaping (a `'` in a hosts comment must not
/// break out of the elevated command). Windows hosts files want CRLF endings.
#[cfg(any(target_os = "macos", target_os = "windows"))]
fn stage_hosts_temp(content: &str) -> Result<PathBuf, String> {
    #[cfg(target_os = "windows")]
    let content = content.replace("\r\n", "\n").replace('\n', "\r\n");

    let tmp = std::env::temp_dir().join(format!(
        "devwp-hosts-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0),
    ));
    fs::write(&tmp, content).map_err(|e| format!("Failed to stage hosts content: {e}"))?;

    let path = tmp.display().to_string();
    if path.contains('\'') || path.contains('"') || path.contains('\\') {
        let _ = fs::remove_file(&tmp);
        return Err("Temp path contains shell metacharacters".to_string());
    }
    Ok(tmp)
}

/// Write (`append == false`) or append to the hosts file with elevated
/// privileges, after the direct unelevated attempt was denied. Linux pipes
/// the content through `pkexec tee`; macOS/Windows elevate a helper that
/// copies the staged temp file, so only validated paths cross a quoting
/// boundary.
#[allow(unreachable_code)]
fn elevate_hosts(content: &str, append: bool) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        let mut cmd = Command::new("pkexec");
        cmd.arg("tee");
        if append {
            cmd.arg("-a");
        }
        let mut child = cmd
            .arg(HOSTS_FILE_PATH)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .map_err(|_| {
                format!(
                    "pkexec not available. Run manually:\n  echo '127.0.0.1 <domain>' | sudo tee {}{}",
                    if append { "-a " } else { "" },
                    HOSTS_FILE_PATH
                )
            })?;
        {
            let mut stdin = child
                .stdin
                .take()
                .ok_or_else(|| "pkexec closed stdin before receiving data".to_string())?;
            stdin
                .write_all(content.as_bytes())
                .map_err(|e| format!("Failed to write to pkexec stdin: {e}"))?;
        }
        // stdin dropped — tee sees EOF and can exit
        let status = child
            .wait()
            .map_err(|e| format!("pkexec wait failed: {e}"))?;
        if !status.success() {
            return Err(format!(
                "pkexec exited with code {:?}. Run the sudo command manually.",
                status.code()
            ));
        }
        return Ok(());
    }

    #[cfg(target_os = "macos")]
    {
        let tmp = stage_hosts_temp(content)?;
        let script = format!(
            "do shell script \"/bin/cat '{}' {} {}\" with administrator privileges",
            tmp.display(),
            if append { ">>" } else { ">" },
            HOSTS_FILE_PATH
        );
        let status = Command::new("osascript")
            .args(["-e", &script])
            .status()
            .map_err(|e| format!("Failed to launch osascript: {e}"))?;
        let _ = fs::remove_file(&tmp);
        if !status.success() {
            return Err("Failed to modify hosts file: osascript returned non-zero".to_string());
        }
        return Ok(());
    }

    #[cfg(target_os = "windows")]
    {
        let tmp = stage_hosts_temp(content)?;
        let verb = if append { "Add-Content" } else { "Set-Content" };
        // The elevated child copies the staged file, so only two validated
        // paths cross the PowerShell quoting boundary.
        let inner = format!(
            "{verb} -Path '{HOSTS_FILE_PATH}' -Encoding Ascii -Value (Get-Content -Raw '{}')",
            tmp.display()
        );
        let ps_cmd = format!(
            "Start-Process -Verb RunAs -Wait powershell -ArgumentList @('-NoProfile','-Command','{}')",
            inner.replace('\'', "''")
        );
        let status = Command::new("powershell")
            .args(["-NoProfile", "-Command", &ps_cmd])
            .status()
            .map_err(|e| format!("Failed to launch PowerShell: {e}"))?;
        let _ = fs::remove_file(&tmp);
        if !status.success() {
            return Err("Failed to modify hosts file: elevation declined or failed".to_string());
        }
        return Ok(());
    }

    Err(
        "Failed to modify hosts file: permission denied and no elevation method available"
            .to_string(),
    )
}

fn remove_hosts_entry(domain: &str, aliases: Option<&str>) -> Result<(), String> {
    let domains = parse_domains(domain, aliases)?;
    let hosts_path = Path::new(HOSTS_FILE_PATH);

    let current = match fs::read_to_string(hosts_path) {
        Ok(content) => content,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(format!("Failed to read hosts file: {e}")),
    };

    let new_content: String = current
        .lines()
        .filter(|line| {
            let trimmed = line.trim();
            if trimmed.starts_with('#') || trimmed.is_empty() {
                return true;
            }
            let parts: Vec<&str> = trimmed.split_whitespace().collect();
            // Only remove exact single-domain lines we added: "127.0.0.1 <domain>"
            !domains
                .iter()
                .any(|d| parts.len() == 2 && parts[0] == "127.0.0.1" && parts[1] == d)
        })
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";

    if new_content == current {
        return Ok(());
    }

    let direct_result = fs::write(hosts_path, new_content.as_bytes());
    match direct_result {
        Ok(_) => return Ok(()),
        Err(e) if e.kind() != std::io::ErrorKind::PermissionDenied => {
            return Err(format!("Failed to write hosts file: {e}"));
        }
        _ => {}
    }

    elevate_hosts(&new_content, false)
}

pub fn get_sites() -> Vec<Site> {
    // A read path: recover from a poisoned lock rather than fail the listing.
    let _lock = SITES_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut sites = match read_sites_checked() {
        Ok(sites) => sites,
        Err(error) => {
            // Never scan-and-rewrite past a corrupt state file: that would
            // permanently drop aliases/multisite/web_root metadata.
            emit_notification(NotificationType::Error, error);
            return Vec::new();
        }
    };
    let pruned = prune_invalid_sites(&mut sites);
    let webroot = get_webroot_from_settings();
    let mut discovered = false;

    if let Ok(entries) = fs::read_dir(webroot) {
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }

            if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                // Hidden/tool directories (e.g. `.runtime`) are not sites.
                if validate_site_name(name).is_err() || sites.iter().any(|s| s.name == name) {
                    continue;
                }

                sites.push(Site {
                    name: name.to_string(),
                    path: path.to_string_lossy().to_string(),
                    url: format!("https://{name}"),
                    status: SiteStatus::Active,
                    aliases: None,
                    web_root: None,
                    multisite: None,
                    php_worker: None,
                });
                discovered = true;
            }
        }
    }

    // Persist only when the webroot scan found directories the state file
    // does not know about (or dropped invalid entries) — otherwise every UI
    // refresh rewrites sites.json (extra IO and a wider race window against
    // concurrent writers).
    if discovered || pruned {
        let _ = write_sites_unchecked(&sites);
    }
    sites
}

/// Drop entries whose name fails [`validate_site_name`]. Older builds
/// auto-discovered every webroot directory, including hidden ones such as
/// `.runtime`; edit/delete refuse such names, so they could never be removed
/// from the list. Their directories are left untouched. Returns whether
/// anything was dropped.
fn prune_invalid_sites(sites: &mut Vec<Site>) -> bool {
    let before = sites.len();
    sites.retain(|site| {
        let valid = validate_site_name(&site.name).is_ok();
        if !valid {
            warn!(
                "Dropping invalid site entry '{}' from sites.json",
                site.name
            );
        }
        valid
    });
    sites.len() != before
}

/// MariaDB database name for a site domain (`.` and `-` become `_`).
pub fn db_name_for(domain: &str) -> String {
    domain.replace(['.', '-'], "_")
}

/// `wp config create` argv for a fresh site (DB creds are the stack's
/// hardcoded MariaDB root account).
fn wp_config_create_argv(db_name: &str) -> Vec<String> {
    vec![
        "config".to_string(),
        "create".to_string(),
        format!("--dbname={db_name}"),
        format!("--dbuser={}", crate::backend::utils::DB_ROOT_USER),
        format!("--dbpass={}", crate::backend::utils::DB_ROOT_PASSWORD),
        format!("--dbhost={}", crate::backend::utils::DB_HOST),
    ]
}

/// `wp core multisite-convert` argv. `--subdomains` selects the subdomain
/// topology; subdirectory (the WordPress default, and the fallback for
/// `Unknown` legacy configs) needs no flag.
fn wp_multisite_convert_argv(multisite: &MultisiteConfig) -> Vec<String> {
    let mut argv = vec!["core".to_string(), "multisite-convert".to_string()];
    if multisite.site_type == MultisiteType::Subdomain {
        argv.push("--subdomains".to_string());
    }
    argv
}

/// Create the site's database via the mariadb container. Safe only because
/// `validate_site_name` restricts the charset of everything that flows into
/// `db_name` (alphanumerics plus `.`, `-`, `_`, and the `.`/`-` → `_` mapping
/// happens before this point).
pub(crate) fn create_database(db_name: &str) -> Result<(), String> {
    let sql = format!("CREATE DATABASE IF NOT EXISTS `{db_name}`");
    let user_arg = format!("-u{}", crate::backend::utils::DB_ROOT_USER);
    let pass_arg = format!("-p{}", crate::backend::utils::DB_ROOT_PASSWORD);
    let output = exec_in_container(
        crate::backend::utils::DB_HOST,
        &["mariadb", &user_arg, &pass_arg, "-e", &sql],
        &ExecOptions::default(),
    )?;
    if !output.success() {
        return Err(format!("Failed to create database: {}", output.stderr));
    }
    Ok(())
}

/// `wp core install` argv; empty config fields fall back to the same
/// defaults the previous renderer flow used.
fn wp_install_args(domain: &str, config: &WordPressInstallConfig) -> Vec<String> {
    let or_default = |value: &str, default: &str| {
        if value.is_empty() {
            default.to_string()
        } else {
            value.to_string()
        }
    };
    vec![
        "core".to_string(),
        "install".to_string(),
        format!("--url=https://{domain}"),
        format!("--title={}", or_default(&config.title, domain)),
        format!("--admin_user={}", or_default(&config.admin_user, "root")),
        format!(
            "--admin_password={}",
            or_default(&config.admin_password, "root")
        ),
        format!(
            "--admin_email={}",
            or_default(&config.admin_email, "root@example.com")
        ),
        "--skip-email".to_string(),
    ]
}

/// Probe a file's existence in the php container via `php -r`. WP-CLI
/// aborts `core download`/`config create` when the target files already
/// exist, so re-provisioning must check first — a non-zero exit means
/// "absent" (a valid answer), only API failures are errors.
fn file_exists_in_php_container(work_dir: &str, relative_path: &str) -> Result<bool, String> {
    let code = format!("exit( is_file( '{relative_path}' ) ? 0 : 1 );");
    let output = exec_in_container(
        WEB_CONTAINER_NAME,
        &["php", "-r", &code],
        &ExecOptions {
            working_dir: Some(work_dir.to_string()),
            env: Vec::new(),
        },
    )?;
    Ok(output.success())
}

/// Whether the WordPress install at `work_dir` already runs as a multisite
/// network (`wp core is-installed --network`; exit 1 is a valid "no", only
/// container/API failures are errors).
fn multisite_network_installed(work_dir: &str) -> Result<bool, String> {
    let argv = [
        "php".to_string(),
        "-d".to_string(),
        WP_CLI_ERROR_REPORTING.to_string(),
        "/usr/local/bin/wp".to_string(),
        "core".to_string(),
        "is-installed".to_string(),
        "--network".to_string(),
    ];
    let argv_refs: Vec<&str> = argv.iter().map(String::as_str).collect();
    let output = exec_in_container(
        WEB_CONTAINER_NAME,
        &argv_refs,
        &ExecOptions {
            working_dir: Some(work_dir.to_string()),
            env: Vec::new(),
        },
    )?;
    Ok(output.success())
}

/// Error for a `wp-config.php` found in the directory above the install.
/// WP-CLI's `config create` (like WordPress core) locates the config in the
/// working directory *and one level up*, so a stray parent config aborts
/// provisioning with the opaque "already exists" message — and letting
/// WordPress load that file would silently connect the site to the wrong
/// database.
fn parent_config_conflict_error(domain: &str, web_root: Option<&str>) -> String {
    let parent = match web_root {
        Some(_) => format!("{DOCKER_SITE_ROOT_PATH}/{domain}"),
        None => DOCKER_SITE_ROOT_PATH.to_string(),
    };
    format!(
        "wp config create failed: a wp-config.php exists in {parent}, the directory \
         above the WordPress install. WordPress would use it instead of a \
         site-specific config and connect to the wrong database. Move it into \
         the site directory or delete it, then retry."
    )
}

fn install_wordpress(
    domain: &str,
    web_root: Option<&str>,
    config: &WordPressInstallConfig,
    multisite: Option<&MultisiteConfig>,
) -> Result<(), String> {
    let work_dir = match web_root {
        Some(wr) => format!("{DOCKER_SITE_ROOT_PATH}/{domain}/{wr}"),
        None => format!("{DOCKER_SITE_ROOT_PATH}/{domain}"),
    };

    let db_name = db_name_for(domain);

    let run_wp = |phase: &str, args: &[String]| -> Result<(), String> {
        let mut argv = vec![
            "php".to_string(),
            "-d".to_string(),
            WP_CLI_ERROR_REPORTING.to_string(),
            "/usr/local/bin/wp".to_string(),
        ];
        argv.extend_from_slice(args);
        let argv_refs: Vec<&str> = argv.iter().map(String::as_str).collect();
        let output = exec_in_container(
            WEB_CONTAINER_NAME,
            &argv_refs,
            &ExecOptions {
                working_dir: Some(work_dir.clone()),
                env: Vec::new(),
            },
        )?;
        if output.success() {
            Ok(())
        } else {
            let detail = if !output.stderr.is_empty() {
                output.stderr
            } else {
                output.stdout
            };
            Err(format!("wp {phase} failed: {detail}"))
        }
    };

    // Each step is skipped when its output already exists, so retrying a
    // partially-failed provision (or targeting a directory that already
    // holds a wp-config.php) resumes instead of tripping WP-CLI's
    // "already exists" guards.
    if file_exists_in_php_container(&work_dir, "wp-load.php")? {
        emit_notification(
            NotificationType::Info,
            format!("[{domain}] WordPress files already present, skipping download"),
        );
    } else {
        emit_notification(
            NotificationType::Info,
            format!("[{domain}] Downloading WordPress..."),
        );
        run_wp(
            "core download",
            &["core".to_string(), "download".to_string()],
        )?;
    }

    if file_exists_in_php_container(&work_dir, "wp-config.php")? {
        emit_notification(
            NotificationType::Info,
            format!("[{domain}] wp-config.php already exists, skipping config create"),
        );
    } else if file_exists_in_php_container(&work_dir, "../wp-config.php")? {
        return Err(parent_config_conflict_error(domain, web_root));
    } else {
        emit_notification(
            NotificationType::Info,
            format!("[{domain}] Creating wp-config.php..."),
        );
        run_wp("config create", &wp_config_create_argv(&db_name))?;
    }

    emit_notification(
        NotificationType::Info,
        format!("[{domain}] Creating database..."),
    );
    create_database(&db_name)?;

    emit_notification(
        NotificationType::Info,
        format!("[{domain}] Running WordPress install..."),
    );
    run_wp("core install", &wp_install_args(domain, config))?;

    // Multisite sites are provisioned by converting the freshly installed
    // single site: `core multisite-convert` creates the network tables and
    // (WP-CLI >= 2.5) writes the MULTISITE constants into wp-config.php.
    // Like the steps above, this is skipped when the network already exists
    // so a partially-failed provision can resume.
    if let Some(multisite) = multisite.filter(|m| m.enabled) {
        if multisite_network_installed(&work_dir)? {
            emit_notification(
                NotificationType::Info,
                format!("[{domain}] Multisite network already present, skipping conversion"),
            );
        } else {
            emit_notification(
                NotificationType::Info,
                format!(
                    "[{domain}] Converting to multisite ({})...",
                    multisite.site_type
                ),
            );
            run_wp(
                "core multisite-convert",
                &wp_multisite_convert_argv(multisite),
            )?;
        }
    }

    Ok(())
}

/// Regenerate the shared TLS certificate for `sites`. In the GUI this runs
/// on a worker thread (mkcert can be slow with many sites); in headless
/// (CLI) mode it must run inline so the process cannot exit mid-run.
pub(crate) fn run_cert_regen<F>(job: F)
where
    F: FnOnce() + Send + 'static,
{
    if crate::backend::utils::headless_mode() {
        job();
    } else {
        std::thread::spawn(job);
    }
}

/// Insert or update a site entry in sites.json under the sites lock. Used by
/// [`crate::backend::transfer`] after import restored the site on disk.
pub fn upsert_site(site: Site) -> Result<(), String> {
    let _lock = acquire_sites_lock()?;
    let mut sites = read_sites_checked()?;
    update_or_insert_site(&mut sites, site);
    write_sites_unchecked(&sites)
}

/// Whether a site with this name is already registered in sites.json.
pub fn site_entry_exists(name: &str) -> bool {
    get_sites().iter().any(|s| s.name == name)
}

/// Generate missing per-site Caddy configs (and worker scripts) for every
/// registered site. Sites provisioned before the FrankenPHP migration only
/// have nginx configs on disk; this writes their Caddy equivalents once, on
/// the first launch of a FrankenPHP build. Existing files are left alone.
///
/// Caddy refuses the whole config when a site root is missing
/// (`resolve_root_symlink` stats it at provision time), so stale sites.json
/// entries without a directory are skipped, not generated.
pub fn reconcile_site_configs() -> Result<usize, String> {
    let sites = get_sites();
    let webroot = get_webroot_from_settings();
    let mut written = 0;
    for site in &sites {
        if caddy_sites_enabled_path()
            .join(format!("{}.caddy", site.name))
            .exists()
        {
            continue;
        }
        let root = match site.web_root.as_deref().filter(|r| !r.is_empty()) {
            Some(web_root) => webroot.join(&site.name).join(web_root),
            None => webroot.join(&site.name),
        };
        if !root.is_dir() {
            info!(
                "Skipping Caddy config for {}: {} does not exist",
                site.name,
                root.display()
            );
            continue;
        }
        let worker_enabled = site.worker_mode();
        if worker_enabled {
            write_worker_script(&site.name, site.web_root.as_deref())?;
        }
        generate_caddy_config(
            &site.name,
            site.aliases.as_deref(),
            site.web_root.as_deref(),
            site.multisite.as_ref(),
            worker_enabled,
        )?;
        written += 1;
    }
    Ok(written)
}

/// Host path of the site root a generated per-site Caddy config serves (its
/// `root * /src/www/...` directive mapped onto `webroot`). `None` for files
/// without such a directive (e.g. `00-placeholder.caddy`).
fn caddy_config_host_root(config: &str, webroot: &Path) -> Option<PathBuf> {
    let root = config
        .lines()
        .find_map(|line| line.trim().strip_prefix("root * "))?
        .trim();
    let relative = root.strip_prefix(&format!("{DOCKER_SITE_ROOT_PATH}/"))?;
    Some(webroot.join(relative))
}

/// Remove generated per-site Caddy configs (and their worker scripts) whose
/// site root no longer exists on the host, e.g. a site directory deleted
/// outside DevWP. Caddy refuses the whole config when any `php_server` root
/// is missing, so one stale file keeps the web container from starting.
/// [`reconcile_site_configs`] regenerates the config once the directory is
/// back. Returns the names of the removed configs.
pub fn disable_orphaned_site_configs() -> Vec<String> {
    let Ok(entries) = fs::read_dir(caddy_sites_enabled_path()) else {
        return Vec::new();
    };
    let webroot = get_webroot_from_settings();
    let mut disabled = Vec::new();
    for path in entries.flatten().map(|entry| entry.path()) {
        if path.extension().and_then(|ext| ext.to_str()) != Some("caddy") {
            continue;
        }
        let Some(name) = path.file_stem().and_then(|stem| stem.to_str()) else {
            continue;
        };
        let Some(root) = fs::read_to_string(&path)
            .ok()
            .and_then(|config| caddy_config_host_root(&config, &webroot))
        else {
            continue;
        };
        if root.is_dir() {
            continue;
        }
        if let Err(e) = fs::remove_file(&path) {
            error!(
                "Failed to remove stale Caddy config {}: {e}",
                path.display()
            );
            continue;
        }
        remove_worker_script(name);
        info!(
            "Removed Caddy config for {name}: {} does not exist",
            root.display()
        );
        disabled.push(name.to_string());
    }
    disabled
}

pub fn create_site(site: SiteCreateRequest) -> Result<(), String> {
    // The domain, web root and aliases flow into filesystem paths, Caddy
    // config and SQL — validate everything up front, never trust the UI.
    validate_site_name(&site.domain)?;
    if let Some(web_root) = &site.web_root {
        validate_site_webroot(web_root)?;
    }
    validate_site_aliases(site.aliases.as_deref())?;
    if site.php_worker == Some(true) && site.multisite.as_ref().is_some_and(|m| m.enabled) {
        return Err("PHP worker mode is not available for multisite sites".to_string());
    }

    // Provisioning execes inside the stack (Caddy reload, plus the WordPress
    // installer in web/mariadb) — refuse before any host mutation while the
    // required containers are down.
    let mut required_containers: Vec<&str> = vec!["devwp_web"];
    if site.wordpress.is_some() {
        required_containers.push(crate::backend::utils::DB_HOST);
    }
    require_containers_running_sync(&required_containers)?;

    let webroot = ensure_webroot_exists()?;
    let site_root = webroot.join(&site.domain);
    fs::create_dir_all(&site_root).map_err(|e| format!("Failed to create site root: {e}"))?;

    if let Some(web_root) = &site.web_root {
        fs::create_dir_all(site_root.join(web_root))
            .map_err(|e| format!("Failed to create site webroot directory: {e}"))?;
    }

    let _lock = acquire_sites_lock()?;
    let mut sites = read_sites_checked()?;

    // Generate the worker script and vhost before committing to sites.json:
    // a template failure must not leave a registered site without its Caddy
    // config (and the worker file must exist before a config referencing it).
    let worker_enabled = site.php_worker.unwrap_or(false);
    if worker_enabled {
        write_worker_script(&site.domain, site.web_root.as_deref())?;
    }
    generate_caddy_config(
        &site.domain,
        site.aliases.as_deref(),
        site.web_root.as_deref(),
        site.multisite.as_ref(),
        worker_enabled,
    )?;

    update_or_insert_site(
        &mut sites,
        Site {
            name: site.domain.clone(),
            path: site_root.to_string_lossy().to_string(),
            url: format!("https://{}", site.domain),
            status: SiteStatus::Active,
            aliases: site.aliases.clone(),
            web_root: site.web_root.clone(),
            multisite: site.multisite.clone(),
            php_worker: site.php_worker,
        },
    );

    if let Err(error) = write_sites_unchecked(&sites) {
        // Roll the vhost back so state and config stay consistent.
        let _ = fs::remove_file(caddy_sites_enabled_path().join(format!("{}.caddy", site.domain)));
        remove_worker_script(&site.domain);
        return Err(error);
    }
    drop(_lock);

    // Regenerate TLS certificate in background — this can be slow with many sites.
    // The callback runs on a worker thread, so it only touches SyncSignal state;
    // only the domain strings are moved, not the whole site list. The Caddy
    // reload must happen inside the callback: Caddy reads cert files at config
    // load only, so reloading before mkcert finishes would keep serving the
    // previous certificate until the next restart.
    let domains_for_cert = collect_domains(&sites);
    run_cert_regen(move || {
        if let Err(e) = regenerate_certificate(&domains_for_cert) {
            emit_notification(
                NotificationType::Warning,
                format!("Certificate regeneration failed: {e}"),
            );
        } else {
            emit_notification(
                NotificationType::Success,
                "TLS certificates regenerated for all sites",
            );
        }
        caddy_reload();
    });

    if let Err(e) = add_hosts_entry(&site.domain, site.aliases.as_deref()) {
        emit_notification(
            NotificationType::Warning,
            format!(
                "Site created but hosts entry not added: {e}\nSite is accessible via URL but domain won't resolve without a hosts entry."
            ),
        );
    }

    if let Some(wp_config) = &site.wordpress {
        install_wordpress(
            &site.domain,
            site.web_root.as_deref(),
            wp_config,
            site.multisite.as_ref(),
        )?;
    }

    emit_notification(
        NotificationType::Success,
        format!("Site {} created", site.domain),
    );
    Ok(())
}

pub fn delete_site(site: Site) -> Result<(), String> {
    // Validate before any mutation — matches create_site/update_site ordering.
    validate_site_name(&site.name)?;

    // The deletion ends with a Caddy reload inside the container — refuse
    // while web is down rather than deleting files it can no longer unload.
    require_containers_running_sync(&["devwp_web"])?;

    let _lock = acquire_sites_lock()?;
    let mut sites = read_sites_checked()?;
    sites.retain(|existing| existing.name != site.name);
    write_sites_unchecked(&sites)?;
    drop(_lock);

    let webroot = get_webroot_from_settings();
    let canonical_webroot = fs::canonicalize(&webroot).unwrap_or(webroot);
    let path = if site.path.trim().is_empty() {
        canonical_webroot.join(&site.name)
    } else {
        PathBuf::from(&site.path)
    };

    // Never delete outside the webroot — the stored path is trusted state,
    // but a migrated/edited sites.json must not be able to wipe arbitrary dirs.
    let canonical = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
    if !canonical.starts_with(&canonical_webroot) {
        return Err(format!(
            "Refusing to delete '{}': outside the webroot '{}'",
            path.display(),
            canonical_webroot.display()
        ));
    }

    if path.exists() {
        fs::remove_dir_all(path).map_err(|e| format!("Failed to remove site directory: {e}"))?;
    }

    let conf_path = caddy_sites_enabled_path().join(format!("{}.caddy", site.name));
    if conf_path.exists() {
        let _ = fs::remove_file(conf_path);
    }
    remove_worker_script(&site.name);

    // Regenerate TLS certificate in the background, then reload Caddy from the
    // same callback — Caddy reads cert files at config load only, so the reload
    // must not race (or precede) the regenerated certificate landing on disk.
    let domains_for_cert = collect_domains(&sites);
    run_cert_regen(move || {
        if let Err(e) = regenerate_certificate(&domains_for_cert) {
            emit_notification(
                NotificationType::Warning,
                format!("Certificate regeneration failed: {e}"),
            );
        }
        caddy_reload();
    });

    let _ = remove_hosts_entry(&site.name, site.aliases.as_deref());

    emit_notification(
        NotificationType::Success,
        format!("Site {} deleted", site.name),
    );
    Ok(())
}

/// Interpret an `SiteUpdateRequest` field: `None` keeps the existing value,
/// `Some("")` (or whitespace) clears it, `Some(value)` sets it.
fn updated_field(new: Option<String>, existing: Option<String>) -> Option<String> {
    match new {
        None => existing,
        Some(s) if s.trim().is_empty() => None,
        Some(s) => Some(s),
    }
}

pub fn update_site(site: Site, data: SiteUpdateRequest) -> Result<(), String> {
    // Validate the incoming data before any side effect writes config/certs.
    validate_site_name(&site.name)?;
    if let Some(web_root) = &data.web_root {
        validate_site_webroot(web_root)?;
    }
    validate_site_aliases(data.aliases.as_deref())?;

    // The update ends with a Caddy reload inside the container — refuse
    // while web is down rather than writing a config it cannot load.
    require_containers_running_sync(&["devwp_web"])?;

    let _lock = acquire_sites_lock()?;
    let mut sites = read_sites_checked()?;

    let existing = sites
        .iter()
        .find(|s| s.name == site.name)
        .cloned()
        .unwrap_or(site);

    let existing_name = existing.name.clone();
    let old_aliases = existing.aliases.clone();

    // Worker toggle: `None` keeps the current state, `Some(bool)` sets it.
    let worker_requested = data.php_worker.or(existing.php_worker);
    if worker_requested == Some(true) && existing.multisite.as_ref().is_some_and(|m| m.enabled) {
        return Err("PHP worker mode is not available for multisite sites".to_string());
    }
    let worker_was_enabled = existing.worker_mode();

    let updated = Site {
        aliases: updated_field(data.aliases, existing.aliases.clone()),
        web_root: updated_field(data.web_root, existing.web_root.clone()),
        php_worker: worker_requested,
        ..existing
    };
    let worker_now_enabled = updated.worker_mode();

    update_or_insert_site(&mut sites, updated.clone());
    write_sites_unchecked(&sites)?;
    drop(_lock);

    // The worker script must exist before a config referencing it is
    // reloaded; rewriting it also picks up web-root changes.
    if worker_now_enabled {
        write_worker_script(&updated.name, updated.web_root.as_deref())?;
    } else {
        remove_worker_script(&updated.name);
    }

    // Remove old alias hosts entries, regenerate cert and Caddy config, add new ones
    let _ = remove_hosts_entry(&existing_name, old_aliases.as_deref());
    let _ = regenerate_certificate(&collect_domains(&sites));
    generate_caddy_config(
        &updated.name,
        updated.aliases.as_deref(),
        updated.web_root.as_deref(),
        updated.multisite.as_ref(),
        worker_now_enabled,
    )?;
    caddy_reload();
    if worker_now_enabled && !worker_was_enabled {
        // Newly referenced workers start with the reloaded config; the admin
        // restart is a best-effort consistency kick.
        if let Err(error) = crate::backend::docker::restart_web_workers() {
            emit_notification(
                NotificationType::Warning,
                format!("Worker restart failed: {error}"),
            );
        }
    }
    add_hosts_entry(&updated.name, updated.aliases.as_deref())?;

    emit_notification(NotificationType::Success, "Site updated");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_site_name_accepts_valid_names() {
        assert!(validate_site_name("example.test").is_ok());
        assert!(validate_site_name("my-site_2.test").is_ok());
        assert!(validate_site_name("example-com").is_ok());
    }

    #[test]
    fn validate_site_name_rejects_invalid_names() {
        assert!(validate_site_name("").is_err());
        assert!(validate_site_name("bad name.test").is_err());
        assert!(validate_site_name("bad/name").is_err());
        assert!(validate_site_name("bad:name").is_err());
        assert!(validate_site_name("..").is_err());
        assert!(validate_site_name("a..b").is_err());
        assert!(validate_site_name(".hidden").is_err());
        assert!(validate_site_name("example..test").is_err());
    }

    #[test]
    fn prune_invalid_sites_drops_hidden_directories() {
        let site = |name: &str| Site {
            name: name.to_string(),
            path: format!("/www/{name}"),
            url: format!("https://{name}"),
            status: SiteStatus::Active,
            aliases: None,
            web_root: None,
            multisite: None,
            php_worker: None,
        };
        let mut sites = vec![site("a.test"), site(".runtime"), site("b.test")];
        assert!(prune_invalid_sites(&mut sites));
        let names: Vec<&str> = sites.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["a.test", "b.test"]);
        assert!(!prune_invalid_sites(&mut sites));
    }

    #[test]
    fn validate_site_aliases_rejects_bad_tokens() {
        assert!(validate_site_aliases(Some("alias1.test alias2.test")).is_ok());
        assert!(validate_site_aliases(Some("bad/alias")).is_err());
        assert!(
            validate_site_aliases(Some("bad\nalias")).is_ok(),
            "newline splits into tokens"
        );
        assert!(validate_site_aliases(Some("..")).is_err());
        assert!(validate_site_aliases(None).is_ok());
    }

    #[test]
    fn validate_site_webroot_rejects_traversal() {
        assert!(validate_site_webroot("public").is_ok());
        assert!(validate_site_webroot("a/b").is_err());
        assert!(validate_site_webroot("..").is_err());
        assert!(validate_site_webroot("a\nb").is_err());
    }

    #[test]
    fn format_domain_appends_tld() {
        assert_eq!(format_domain("example"), "example.test");
        assert_eq!(format_domain("example.test"), "example.test");
        assert_eq!(format_domain("sub.example.com"), "sub.example.com");
    }

    #[test]
    fn db_name_for_maps_dots_and_dashes() {
        assert_eq!(db_name_for("example.test"), "example_test");
        assert_eq!(db_name_for("my-site.test"), "my_site_test");
        assert_eq!(db_name_for("plain"), "plain");
    }

    #[test]
    fn wp_multisite_convert_argv_flags_only_subdomain() {
        let convert_argv = |site_type| {
            wp_multisite_convert_argv(&MultisiteConfig {
                enabled: true,
                site_type,
            })
        };
        assert_eq!(
            convert_argv(MultisiteType::Subdirectory),
            vec!["core".to_string(), "multisite-convert".to_string()]
        );
        assert_eq!(
            convert_argv(MultisiteType::Unknown),
            vec!["core".to_string(), "multisite-convert".to_string()]
        );
        assert_eq!(
            convert_argv(MultisiteType::Subdomain),
            vec![
                "core".to_string(),
                "multisite-convert".to_string(),
                "--subdomains".to_string()
            ]
        );
    }

    #[test]
    fn parent_config_conflict_error_names_webroot_without_web_root() {
        let error = parent_config_conflict_error("example.test", None);
        assert!(
            error.contains("/src/www"),
            "points at the webroot mount: {error}"
        );
        assert!(error.contains("wp-config.php"));
    }

    #[test]
    fn parent_config_conflict_error_names_site_root_with_web_root() {
        let error = parent_config_conflict_error("example.test", Some("public"));
        assert!(
            error.contains("/src/www/example.test"),
            "points at the site root: {error}"
        );
    }

    #[test]
    fn is_valid_email_matches_simple_emails() {
        assert!(is_valid_email("root@example.com"));
        assert!(is_valid_email("a.b+c@sub.example.co.uk"));
        assert!(!is_valid_email(""));
        assert!(!is_valid_email("no-at-sign"));
        assert!(!is_valid_email("no-domain@"));
        assert!(!is_valid_email("space at@example.com"));
    }

    #[test]
    fn update_or_insert_updates_existing() {
        let mut sites = vec![Site {
            name: "a.test".into(),
            path: "p".into(),
            url: "u".into(),
            status: SiteStatus::Active,
            aliases: None,
            web_root: None,
            multisite: None,
            php_worker: None,
        }];
        update_or_insert_site(
            &mut sites,
            Site {
                name: "a.test".into(),
                path: "p2".into(),
                url: "u2".into(),
                status: SiteStatus::Active,
                aliases: None,
                web_root: None,
                multisite: None,
                php_worker: Some(true),
            },
        );
        assert_eq!(sites.len(), 1);
        assert_eq!(sites[0].path, "p2");
        assert_eq!(sites[0].php_worker, Some(true));
    }

    #[test]
    fn update_or_insert_appends_new() {
        let mut sites = Vec::new();
        update_or_insert_site(
            &mut sites,
            Site {
                name: "b.test".into(),
                path: "p".into(),
                url: "u".into(),
                status: SiteStatus::Active,
                aliases: None,
                web_root: None,
                multisite: None,
                php_worker: None,
            },
        );
        assert_eq!(sites.len(), 1);
    }

    #[test]
    fn worker_mode_requires_opt_in_and_non_multisite() {
        let base = || Site {
            name: "a.test".into(),
            path: "p".into(),
            url: "u".into(),
            status: SiteStatus::Active,
            aliases: None,
            web_root: None,
            multisite: None,
            php_worker: None,
        };
        assert!(!base().worker_mode(), "absent flag = off");
        assert!(!Site {
            php_worker: Some(false),
            ..base()
        }
        .worker_mode());
        assert!(Site {
            php_worker: Some(true),
            ..base()
        }
        .worker_mode());
        // Defensive: worker never renders for multisite, even for
        // hand-edited state where the two conflict.
        assert!(!Site {
            multisite: Some(MultisiteConfig {
                enabled: true,
                site_type: MultisiteType::Subdirectory,
            }),
            php_worker: Some(true),
            ..base()
        }
        .worker_mode());
    }

    #[test]
    fn sites_json_parses_legacy_entries_without_php_worker() {
        let legacy = r#"[{
            "name": "a.test",
            "path": "/home/x/www/a.test",
            "url": "https://a.test",
            "status": "active",
            "aliases": null,
            "webRoot": null,
            "multisite": null
        }]"#;
        let sites: Vec<Site> = serde_json::from_str(legacy).expect("legacy sites.json parses");
        assert_eq!(sites.len(), 1);
        assert_eq!(sites[0].php_worker, None);
        assert!(!sites[0].worker_mode());
    }

    #[test]
    fn generate_caddy_config_renders_classic_site() {
        let config = render_caddy_config("example.test", None, None, None, false).expect("render");
        assert_eq!(
            config.lines().nth(1),
            Some("example.test {"),
            "site label follows the header comment: {config}"
        );
        assert!(config.contains("root * /src/www/example.test"));
        assert!(config.contains("php_server {\n\t\troot /src/www/example.test"));
        assert!(!config.contains("worker"), "classic site has no worker");
    }

    #[test]
    fn caddy_config_host_root_maps_container_root_onto_webroot() {
        let webroot = Path::new("/home/user/www");
        let classic = render_caddy_config("gone.test", None, None, None, false).expect("render");
        assert_eq!(
            caddy_config_host_root(&classic, webroot),
            Some(webroot.join("gone.test"))
        );
        let nested =
            render_caddy_config("shop.test", None, Some("public"), None, false).expect("render");
        assert_eq!(
            caddy_config_host_root(&nested, webroot),
            Some(webroot.join("shop.test/public"))
        );
        let placeholder = "# Keeps the import glob non-empty.\n";
        assert_eq!(caddy_config_host_root(placeholder, webroot), None);
    }

    #[test]
    fn generate_caddy_config_renders_worker_aliases_and_web_root() {
        let config = render_caddy_config(
            "shop.test",
            Some("a.test b.test"),
            Some("public"),
            None,
            true,
        )
        .expect("render");
        assert!(
            config.contains("shop.test, a.test, b.test {"),
            "aliases join the site label: {config}"
        );
        assert!(config.contains("root * /src/www/shop.test/public"));
        assert!(config.contains("worker /etc/frankenphp/workers/shop.test.php 2"));
    }

    #[test]
    fn generate_caddy_config_renders_multisite_variants() {
        let subdir = MultisiteConfig {
            enabled: true,
            site_type: MultisiteType::Subdirectory,
        };
        let config = render_caddy_config("sub.test", None, None, Some(&subdir), false).unwrap();
        assert!(config.contains("path_regexp wpadmin"));
        assert!(config.contains("redir @wpadmin https://{host}{uri}/ permanent"));
        assert!(config.contains("rewrite @ms_wp {re.mswp.2}"));
        assert!(!config.contains("worker"));

        // Subdomain multisite needs no rewrites; worker stays refused even
        // when requested.
        let subdom = MultisiteConfig {
            enabled: true,
            site_type: MultisiteType::Subdomain,
        };
        let config = render_caddy_config("dom.test", None, None, Some(&subdom), true).unwrap();
        assert!(!config.contains("path_regexp wpadmin"));
        assert!(!config.contains("rewrite @ms_wp"));
        assert!(!config.contains("worker"), "worker refused for multisite");
    }

    #[test]
    fn worker_script_template_renders_site_root_and_max_requests() {
        let script = render_worker_script("w.test", Some("public")).expect("render");
        assert!(script.contains("$site_root = '/src/www/w.test/public';"));
        assert!(script.contains(". '/wp-load.php';"));
        assert!(script.contains("?? 200"));
        assert!(script.contains("frankenphp_handle_request"));
    }
}
