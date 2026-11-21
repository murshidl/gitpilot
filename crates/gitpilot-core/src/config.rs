use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use directories::{BaseDirs, ProjectDirs};
use serde::{Deserialize, Serialize};

use crate::project::ProjectKind;
use crate::scan::{self, Severity};
use crate::types::Visibility;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub version: u32,
    pub project_root: PathBuf,
    pub default_visibility: Visibility,
    pub registered_projects: BTreeMap<String, PathBuf>,
    /// Workspace folders removed from GitPilot's list (the folders are not touched).
    pub hidden_projects: Vec<PathBuf>,
}

impl Default for AppConfig {
    fn default() -> Self {
        let home = BaseDirs::new()
            .map(|base| base.home_dir().to_path_buf())
            .unwrap_or_else(|| PathBuf::from("."));
        Self {
            version: 1,
            project_root: home.join("GitPilotProjects"),
            default_visibility: Visibility::Private,
            registered_projects: BTreeMap::new(),
            hidden_projects: Vec::new(),
        }
    }
}

pub fn config_file() -> Result<PathBuf> {
    let dir = ProjectDirs::from("io", "gitpilot", "GitPilot")
        .context("Could not identify the OS-specific configuration directory")?;
    Ok(dir.config_dir().join("config.toml"))
}

pub fn load() -> Result<AppConfig> {
    let file = config_file()?;
    if !file.exists() {
        let settings = AppConfig::default();
        save(&settings)?;
        return Ok(settings);
    }
    let text = fs::read_to_string(&file)
        .with_context(|| format!("Could not read configuration: {}", file.display()))?;
    let parsed: AppConfig =
        toml::from_str(&text).with_context(|| format!("Invalid TOML in {}", file.display()))?;
    if parsed.version != 1 {
        bail!("Unknown GitPilot config version {}", parsed.version);
    }
    Ok(parsed)
}

pub fn save(config: &AppConfig) -> Result<()> {
    let path = config_file()?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let text = toml::to_string_pretty(config)?;
    fs::write(&path, text).with_context(|| format!("Could not write {}", path.display()))?;
    Ok(())
}

/// Machine configuration summary (`gitpilot config show`).
#[derive(Debug, Clone, Serialize)]
pub struct ConfigInfo {
    pub config_file: PathBuf,
    pub project_root: PathBuf,
    pub default_visibility: Visibility,
    pub registered_projects: usize,
}

pub fn info() -> Result<ConfigInfo> {
    let app = load()?;
    Ok(ConfigInfo {
        config_file: config_file()?,
        project_root: app.project_root,
        default_visibility: app.default_visibility,
        registered_projects: app.registered_projects.len(),
    })
}

/// Set the workspace root. Returns the canonical path that was saved.
pub fn set_root(path: &Path) -> Result<PathBuf> {
    let path = dunce::canonicalize(path)
        .with_context(|| format!("Directory not found: {}", path.display()))?;
    if !path.is_dir() {
        bail!("Path is not a directory: {}", path.display());
    }
    let mut app = load()?;
    app.project_root = path;
    save(&app)?;
    Ok(app.project_root)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct PipelineConfig {
    pub schema_version: u32,
    pub name: String,
    pub kind: ProjectKind,
    pub default_branch: String,
    /// Resolve `uses:` tags to commit SHAs (recorded in `[actions]`) when generating.
    pub pin_actions: bool,
    /// GitPilot owns `.github/workflows/gitpilot.yml` (regenerates it on pin / re-sync).
    /// `false` after `gitpilot pipeline eject`: the file is then never touched again.
    pub managed: bool,
    /// Long-lived integration branch (usually `develop`): CI also runs on pushes to it
    /// and non-production environments deploy from it. Empty = main only.
    pub integration_branch: String,
    /// `sha256:<hex>` of the workflow GitPilot last wrote; a different file content means
    /// it was edited by hand (`pipeline validate`, app Overview).
    pub workflow_hash: String,
    /// Resolved pins: "owner/repo@tag" = "<40-hex commit sha>". Managed by
    /// `gitpilot pipeline init` / `gitpilot pipeline pin`.
    pub actions: BTreeMap<String, String>,
    pub security: SecuritySettings,
    pub deploy: DeploySettings,
    /// What the `ci` job needs to build: a throwaway database, setup commands, build-time
    /// values. `None` (older files): detected on the next `pipeline resync`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ci: Option<CiSettings>,
    /// Named deploy environments on connected servers (`gitpilot env add`). When any
    /// exist they replace the fixed staging/production jobs of `[deploy]`.
    pub environments: Vec<EnvironmentConfig>,
}

/// One deploy environment (no hosts, users or secrets: those live on this PC and in
/// GitHub environment variables/secrets).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct EnvironmentConfig {
    /// uat, prod, ... (lowercase, digits, '-').
    pub name: String,
    /// Connected server name (machine-local registry; informational in CI).
    pub server: String,
    pub method: crate::servers::ConnectMethod,
    /// Self-hosted runner label (runner method): gitpilot-<server>.
    pub runner_label: String,
    /// Deploy on every push to the default branch (otherwise only on Deploy).
    pub auto_deploy: bool,
    /// Requires a GitHub required-reviewer approval before the job runs.
    pub approval: bool,
    /// A GitHub environment exists (false: private repo without environment support;
    /// secrets/variables are then repository-level with an _<ENV> suffix).
    pub github_environment: bool,
    /// Checked from the server after `docker compose up --wait`.
    pub health_url: String,
    /// Base folder on the server.
    pub deploy_dir: String,
    /// Branch deployed to this environment (empty = the default branch).
    pub branch: String,
}

impl Default for EnvironmentConfig {
    fn default() -> Self {
        Self {
            name: String::new(),
            server: String::new(),
            method: crate::servers::ConnectMethod::Runner,
            runner_label: String::new(),
            auto_deploy: false,
            approval: false,
            github_environment: true,
            health_url: "http://127.0.0.1:3000/health".to_owned(),
            deploy_dir: crate::servers::DEFAULT_DEPLOY_DIR.to_owned(),
            branch: String::new(),
        }
    }
}

impl EnvironmentConfig {
    pub fn validate(&self) -> Result<()> {
        crate::servers::valid_label_name("environment", &self.name)?;
        if self.name == "none" {
            bail!("'none' is reserved");
        }
        crate::servers::valid_label_name("server", &self.server)?;
        crate::servers::valid_deploy_dir(&self.deploy_dir)?;
        if self.method == crate::servers::ConnectMethod::Runner
            && (self.runner_label.is_empty()
                || !self
                    .runner_label
                    .bytes()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-'))
        {
            bail!("Invalid runner label '{}'", self.runner_label);
        }
        let url_ok = (self.health_url.starts_with("http://")
            || self.health_url.starts_with("https://"))
            && self.health_url.len() <= 300
            && self
                .health_url
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b":/._-?&=%#~+".contains(&c));
        if !url_ok {
            bail!("Invalid health URL '{}'", self.health_url);
        }
        Ok(())
    }

    /// The branch this environment deploys (falls back to `default_branch`).
    pub fn branch_or<'a>(&'a self, default_branch: &'a str) -> &'a str {
        if self.branch.is_empty() {
            default_branch
        } else {
            &self.branch
        }
    }

    /// GitHub Actions job id: deploy_<name with '-' as '_'>.
    pub fn job_id(&self) -> String {
        format!("deploy_{}", self.name.replace('-', "_"))
    }

    /// Repository-level secret/variable suffix when no GitHub environment exists.
    pub fn suffix(&self) -> String {
        if self.github_environment {
            String::new()
        } else {
            format!("_{}", self.name.replace('-', "_").to_ascii_uppercase())
        }
    }
}

pub fn is_commit_sha(value: &str) -> bool {
    value.len() == 40 && value.bytes().all(|c| c.is_ascii_hexdigit())
}

impl PipelineConfig {
    /// Pins are interpolated into `uses:` lines, so both sides are strictly checked.
    pub fn validate_actions(&self) -> Result<()> {
        for (action, sha) in &self.actions {
            let valid_ref = action.split_once('@').is_some_and(|(repo, tag)| {
                repo.split('/').count() == 2 && charset_ok(repo, b"/._-") && charset_ok(tag, b"._-")
            });
            if !valid_ref || !is_commit_sha(sha) {
                bail!("Invalid [actions] pin in gitpilot.toml: {action} = {sha}");
            }
        }
        Ok(())
    }
}

impl Default for PipelineConfig {
    fn default() -> Self {
        Self {
            schema_version: 1,
            name: "example".to_owned(),
            kind: ProjectKind::Static,
            default_branch: "main".to_owned(),
            pin_actions: true,
            managed: true,
            integration_branch: String::new(),
            workflow_hash: String::new(),
            actions: BTreeMap::new(),
            security: SecuritySettings::default(),
            deploy: DeploySettings::default(),
            ci: None,
            environments: Vec::new(),
        }
    }
}

/// Extra things the `ci` job needs (apps that read a database or a secret while building).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CiSettings {
    /// Throwaway database service for the job, deleted when it ends: "" (none) or "postgres".
    pub database: String,
    /// Variables that receive the throwaway database URL (e.g. DATABASE_URL, DIRECT_URL).
    pub database_env: Vec<String>,
    /// Commands run after installing dependencies, before lint/build (e.g. migrations).
    pub before_build: Vec<String>,
    /// Variables set to a fresh random value in every run (apps that refuse to build
    /// without e.g. AUTH_SECRET). Never stored anywhere.
    pub random_env: Vec<String>,
    /// Plain, NON-secret build-time values. They are visible in the workflow file.
    pub env: BTreeMap<String, String>,
    /// Build-time values from GitHub Actions secrets: VARIABLE = "SECRET_NAME".
    pub secrets: BTreeMap<String, String>,
}

pub const CI_DATABASES: &[&str] = &["", "postgres"];

fn env_name_ok(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
        && name.len() <= 100
        && !name.to_ascii_uppercase().starts_with("GITHUB_")
}

fn ci_text_ok(value: &str) -> bool {
    value.len() <= 500
        && !value.contains("${{")
        && value.chars().all(|c| c == ' ' || (c.is_ascii_graphic()))
}

impl CiSettings {
    pub fn is_empty(&self) -> bool {
        self == &Self::default()
    }

    /// Values are written into the generated workflow, so they are restricted.
    pub fn validate(&self) -> Result<()> {
        if !CI_DATABASES.contains(&self.database.as_str()) {
            bail!(
                "[ci] database must be \"\" or \"postgres\" (got {:?})",
                self.database
            );
        }
        if !self.database.is_empty() && self.database_env.is_empty() {
            bail!(
                "[ci] database_env is empty: name the variable(s) for the database URL, e.g. [\"DATABASE_URL\"]"
            );
        }
        let names = self
            .database_env
            .iter()
            .chain(&self.random_env)
            .chain(self.env.keys())
            .chain(self.secrets.keys())
            .chain(self.secrets.values());
        for name in names {
            if !env_name_ok(name) {
                bail!(
                    "[ci] invalid variable or secret name: {name:?} (letters, digits, _; not GITHUB_*)"
                );
            }
        }
        for value in self.env.values().chain(&self.before_build) {
            if !ci_text_ok(value) || value.trim().is_empty() {
                bail!(
                    "[ci] invalid value or command: {value:?} (one line, printable ASCII, no ${{{{ }}}})"
                );
            }
        }
        Ok(())
    }
}

/// Security scanning settings. Every field has a secure default, so older gitpilot.toml
/// files without a `[security]` section get full scanning automatically.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SecuritySettings {
    /// Add the `security` job to the generated GitHub Actions workflow.
    pub enabled: bool,
    /// Secret scanning (built-in patterns + gitleaks over full Git history).
    pub secrets: bool,
    /// Static analysis of source code (Semgrep).
    pub sast: bool,
    /// Known-vulnerable dependencies from lockfiles (Trivy).
    pub dependencies: bool,
    /// Dockerfile / compose / IaC misconfigurations (Trivy).
    pub iac: bool,
    /// Scan the built container image before it is pushed (deploy workflows).
    pub container: bool,
    /// Weekly scheduled re-scan so new CVEs are caught without a code change.
    pub schedule: bool,
    /// Fail the scan / CI job on findings at or above this level.
    pub fail_on: Severity,
    /// Semgrep rule sets (registry names like "p/default", or repo-relative rule files).
    pub semgrep_rules: Vec<String>,
    /// Glob paths excluded from all scanners (e.g. "tests/fixtures/**").
    pub ignore: Vec<String>,
    /// Scanner container images. Pin by digest (image@sha256:...) for maximum assurance.
    pub images: ScannerImages,
}

impl Default for SecuritySettings {
    fn default() -> Self {
        Self {
            enabled: true,
            secrets: true,
            sast: true,
            dependencies: true,
            iac: true,
            container: true,
            schedule: true,
            fail_on: Severity::High,
            semgrep_rules: vec!["p/default".to_owned()],
            ignore: vec![],
            images: ScannerImages::default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ScannerImages {
    pub gitleaks: String,
    pub semgrep: String,
    pub trivy: String,
}

impl Default for ScannerImages {
    fn default() -> Self {
        Self {
            gitleaks: scan::GITLEAKS_IMAGE.to_owned(),
            semgrep: scan::SEMGREP_IMAGE.to_owned(),
            trivy: scan::TRIVY_IMAGE.to_owned(),
        }
    }
}

fn charset_ok(value: &str, extra: &[u8]) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || extra.contains(&c))
}

impl SecuritySettings {
    /// Values are interpolated into generated workflow shell commands, so they are
    /// restricted to conservative character sets.
    pub fn validate(&self) -> Result<()> {
        for image in [
            &self.images.gitleaks,
            &self.images.semgrep,
            &self.images.trivy,
        ] {
            if !charset_ok(image, b"./:@_-") || image.starts_with('-') {
                bail!("Invalid scanner image in gitpilot.toml: {image}");
            }
        }
        for rules in &self.semgrep_rules {
            if !charset_ok(rules, b"./_-") || rules.starts_with('-') || rules.contains("..") {
                bail!("Invalid semgrep_rules entry: {rules}");
            }
        }
        for pattern in &self.ignore {
            if !charset_ok(pattern, b"./_-*") || pattern.starts_with('-') || pattern.contains("..")
            {
                bail!("Invalid ignore pattern: {pattern} (use letters, digits, . / _ - *)");
            }
        }
        scan::ignore_set(&self.ignore)?;
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct DeploySettings {
    pub enabled: bool,
    pub staging: DeployTarget,
    pub production: DeployTarget,
}

impl Default for DeploySettings {
    fn default() -> Self {
        Self {
            enabled: false,
            staging: DeployTarget {
                runner_label: "gitpilot-staging".to_owned(),
                compose_file: "/opt/gitpilot/staging/compose.yml".to_owned(),
                health_url: "http://127.0.0.1:3000/health".to_owned(),
            },
            production: DeployTarget {
                runner_label: "gitpilot-production".to_owned(),
                compose_file: "/opt/gitpilot/production/compose.yml".to_owned(),
                health_url: "http://127.0.0.1:3000/health".to_owned(),
            },
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct DeployTarget {
    pub runner_label: String,
    pub compose_file: String,
    pub health_url: String,
}

impl Default for DeployTarget {
    fn default() -> Self {
        Self {
            runner_label: "gitpilot-staging".to_owned(),
            compose_file: "/opt/gitpilot/staging/compose.yml".to_owned(),
            health_url: "http://127.0.0.1:3000/health".to_owned(),
        }
    }
}

pub fn pipeline_file(project: &Path) -> PathBuf {
    project.join("gitpilot.toml")
}

pub fn read_pipeline(project: &Path) -> Result<PipelineConfig> {
    let file = pipeline_file(project);
    let text = fs::read_to_string(&file)
        .with_context(|| format!("Missing {} (run: gitpilot pipeline init)", file.display()))?;
    let parsed: PipelineConfig = toml::from_str(&text)
        .with_context(|| format!("Invalid pipeline configuration: {}", file.display()))?;
    if parsed.schema_version != 1 {
        bail!(
            "Unsupported gitpilot.toml schema version {}",
            parsed.schema_version
        );
    }
    Ok(parsed)
}

pub fn write_pipeline(project: &Path, settings: &PipelineConfig) -> Result<()> {
    let text = toml::to_string_pretty(settings)?;
    fs::write(pipeline_file(project), text)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_roundtrip() {
        let config = AppConfig::default();
        let encoded = toml::to_string(&config).unwrap();
        let decoded: AppConfig = toml::from_str(&encoded).unwrap();
        assert_eq!(decoded.default_visibility, Visibility::Private);
    }

    #[test]
    fn pipeline_config_roundtrip() {
        let original = PipelineConfig::default();
        let text = toml::to_string(&original).unwrap();
        let copy: PipelineConfig = toml::from_str(&text).unwrap();
        assert!(!copy.deploy.enabled);
        assert_eq!(copy.default_branch, "main");
        assert!(copy.security.enabled);
        assert_eq!(copy.security.fail_on, Severity::High);
    }

    #[test]
    fn v1_config_without_security_section_gets_secure_defaults() {
        let old = "schema_version = 1\nname = \"x\"\nkind = \"rust\"\ndefault_branch = \"main\"\n";
        let parsed: PipelineConfig = toml::from_str(old).unwrap();
        assert!(parsed.security.secrets && parsed.security.sast && parsed.security.dependencies);
        parsed.security.validate().unwrap();
    }

    #[test]
    fn action_pins_are_validated() {
        let mut cfg = PipelineConfig::default();
        cfg.actions.insert(
            "actions/checkout@v7".to_owned(),
            "0123456789abcdef0123456789abcdef01234567".to_owned(),
        );
        assert!(cfg.validate_actions().is_ok());
        let text = toml::to_string_pretty(&cfg).unwrap();
        let back: PipelineConfig = toml::from_str(&text).unwrap();
        assert_eq!(back.actions.len(), 1);
        cfg.actions
            .insert("actions/checkout@v7 # x".to_owned(), "abc".to_owned());
        assert!(cfg.validate_actions().is_err());
    }

    #[test]
    fn security_settings_reject_shell_injection() {
        let s = SecuritySettings {
            ignore: vec!["tests/'; curl evil #".to_owned()],
            ..Default::default()
        };
        assert!(s.validate().is_err());
        let mut s = SecuritySettings::default();
        s.images.trivy = "aquasec/trivy:0.69.3 && rm -rf /".to_owned();
        assert!(s.validate().is_err());
        let mut s = SecuritySettings::default();
        s.images.trivy = "aquasec/trivy@sha256:abc123".to_owned();
        s.ignore = vec!["tests/fixtures/**".to_owned()];
        assert!(s.validate().is_ok());
    }
}
