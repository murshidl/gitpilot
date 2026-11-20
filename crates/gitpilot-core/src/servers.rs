//! Connected servers (machine-local, `servers.toml` next to GitPilot's config).
//!
//! A server is connected once and then used by any project's deploy environments.
//! Nothing secret is stored: SSH logs in with the user's own key (OpenSSH, agent or
//! `~/.ssh`), and GitHub credentials stay in gh. Two connection methods:
//! - [`ConnectMethod::Runner`]: GitHub's self-hosted runner is installed on the server
//!   (over SSH, once per repository). The runner polls GitHub, so internal / VPN servers
//!   need no inbound ports. Refused for public repositories.
//! - [`ConnectMethod::Ssh`]: GitHub-hosted runners SSH into the server with a dedicated
//!   per-environment deploy key that GitPilot creates and stores as a GitHub secret.

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::ui::{ChildCommand, ChildPurpose, StepKind, Ui, UiExt};
use crate::{config, process, util};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[cfg_attr(feature = "clap", derive(clap::ValueEnum))]
#[serde(rename_all = "lowercase")]
pub enum ConnectMethod {
    /// Self-hosted GitHub runner on the server (internal / VPN servers).
    #[default]
    Runner,
    /// GitHub-hosted runner deploys over SSH with a deploy key (public servers).
    Ssh,
}

impl std::fmt::Display for ConnectMethod {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            ConnectMethod::Runner => "runner",
            ConnectMethod::Ssh => "ssh",
        })
    }
}

/// Default base folder for deployments on a server.
pub const DEFAULT_DEPLOY_DIR: &str = "/opt/gitpilot";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Server {
    pub host: String,
    pub user: String,
    #[serde(default = "default_port")]
    pub port: u16,
    #[serde(default)]
    pub method: ConnectMethod,
    #[serde(default = "default_dir")]
    pub deploy_dir: String,
}

fn default_port() -> u16 {
    22
}
fn default_dir() -> String {
    DEFAULT_DEPLOY_DIR.to_owned()
}

/// A named server (front ends list these).
#[derive(Debug, Clone, Serialize)]
pub struct ServerEntry {
    pub name: String,
    #[serde(flatten)]
    pub server: Server,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct ServersFile {
    #[serde(default = "one")]
    version: u32,
    #[serde(default)]
    servers: BTreeMap<String, Server>,
}

fn one() -> u32 {
    1
}

// ------------------------------------------------------------------ validation

fn charset(value: &str, extra: &[u8]) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || extra.contains(&c))
}

/// Server / environment names: lowercase letters, digits and `-`, starting with a
/// letter, at most 30 characters (they become runner labels and job ids).
pub fn valid_label_name(kind: &str, name: &str) -> Result<()> {
    let ok = name.len() <= 30
        && name.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
        && name
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
        && !name.ends_with('-');
    if !ok {
        bail!(
            "Invalid {kind} name '{name}': use lowercase letters, digits and '-', start with a letter (max 30)."
        );
    }
    Ok(())
}

impl Server {
    /// Values end up in ssh arguments, remote scripts and workflow YAML.
    pub fn validate(&self) -> Result<()> {
        if !charset(&self.host, b".-:") || self.host.starts_with('-') || self.host.len() > 253 {
            bail!(
                "Invalid host '{}': use a DNS name or IP address.",
                self.host
            );
        }
        let user_ok = self.user.len() <= 32
            && self
                .user
                .as_bytes()
                .first()
                .is_some_and(|c| c.is_ascii_lowercase() || *c == b'_')
            && charset(&self.user, b"_.-");
        if !user_ok {
            bail!("Invalid SSH user '{}'.", self.user);
        }
        if self.port == 0 {
            bail!("Invalid SSH port 0.");
        }
        valid_deploy_dir(&self.deploy_dir)
    }

    /// `user@host` for ssh.
    pub fn destination(&self) -> String {
        format!("{}@{}", self.user, self.host)
    }
}

/// Absolute Linux path with a conservative character set (no spaces, no `..`).
pub fn valid_deploy_dir(dir: &str) -> Result<()> {
    if !dir.starts_with('/') || dir.contains("..") || !charset(dir, b"/._-") || dir.len() > 200 {
        bail!("Invalid deploy folder '{dir}': use an absolute path like /opt/gitpilot.");
    }
    Ok(())
}

// ------------------------------------------------------------------ store

/// `servers.toml` next to config.toml.
pub fn servers_file() -> Result<PathBuf> {
    Ok(config::config_file()?
        .parent()
        .context("Invalid config directory")?
        .join("servers.toml"))
}

/// Machine-local server registry at an explicit path (tests use a temp file).
pub struct Store {
    path: PathBuf,
}

impl Store {
    pub fn default_location() -> Result<Self> {
        Ok(Self {
            path: servers_file()?,
        })
    }

    pub fn at(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    fn read(&self) -> Result<ServersFile> {
        if !self.path.exists() {
            return Ok(ServersFile {
                version: 1,
                ..ServersFile::default()
            });
        }
        let text = fs::read_to_string(&self.path)
            .with_context(|| format!("Cannot read {}", self.path.display()))?;
        let file: ServersFile =
            toml::from_str(&text).with_context(|| format!("Invalid {}", self.path.display()))?;
        if file.version != 1 {
            bail!("Unknown servers.toml version {}", file.version);
        }
        Ok(file)
    }

    fn write(&self, file: &ServersFile) -> Result<()> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&self.path, toml::to_string_pretty(file)?)
            .with_context(|| format!("Cannot write {}", self.path.display()))
    }

    pub fn list(&self) -> Result<Vec<ServerEntry>> {
        Ok(self
            .read()?
            .servers
            .into_iter()
            .map(|(name, server)| ServerEntry { name, server })
            .collect())
    }

    pub fn get(&self, name: &str) -> Result<Server> {
        self.read()?.servers.remove(name).with_context(|| {
            format!("No server named '{name}'. Add it first: gitpilot server add {name} --host ... --user ...")
        })
    }

    /// Add (or with `replace`, update) a server.
    pub fn add(&self, name: &str, server: Server, replace: bool) -> Result<ServerEntry> {
        valid_label_name("server", name)?;
        server.validate()?;
        let mut file = self.read()?;
        if file.servers.contains_key(name) && !replace {
            bail!("Server '{name}' already exists (use --replace to update it).");
        }
        file.version = 1;
        file.servers.insert(name.to_owned(), server.clone());
        self.write(&file)?;
        Ok(ServerEntry {
            name: name.to_owned(),
            server,
        })
    }

    /// Forget a server locally (nothing on the server or GitHub is changed).
    pub fn remove(&self, name: &str) -> Result<()> {
        let mut file = self.read()?;
        if file.servers.remove(name).is_none() {
            bail!("No server named '{name}'.");
        }
        self.write(&file)
    }
}

// ------------------------------------------------------------------ ssh

/// `ssh` arguments: key-only login (BatchMode, no password prompts), 10 s connect
/// timeout, first-use host key accepted and remembered, then refused if it changes.
pub fn ssh_args(server: &Server, remote: &str) -> Vec<String> {
    vec![
        "-o".into(),
        "BatchMode=yes".into(),
        "-o".into(),
        "ConnectTimeout=10".into(),
        "-o".into(),
        "StrictHostKeyChecking=accept-new".into(),
        "-p".into(),
        server.port.to_string(),
        "--".into(),
        server.destination(),
        remote.into(),
    ]
}

/// Run `script` on the server with `sh -s` (the script travels on stdin, never in argv).
fn ssh_script(ui: &dyn Ui, server: &Server, script: &str, visible: bool) -> Result<String> {
    let args = ssh_args(server, "sh -s");
    if visible {
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let command = ChildCommand::new(ChildPurpose::Server, "ssh", &refs).stdin(script);
        process::run(ui, &command).map(|()| String::new())
    } else {
        let out = process::output_with_stdin("ssh", &args, script.as_bytes()).context(
            "OpenSSH client (ssh) not found. Windows: Settings > System > Optional features > OpenSSH Client",
        )?;
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr).trim().to_owned();
            bail!("{}", ssh_hint(server, &err));
        }
        Ok(stdout)
    }
}

/// Turn common ssh failures into the fix.
fn ssh_hint(server: &Server, stderr: &str) -> String {
    let lower = stderr.to_ascii_lowercase();
    let fix = if lower.contains("permission denied") {
        format!(
            "GitPilot logs in with your SSH key only (no passwords). Install your public key on the server once, e.g. in PowerShell:\n  type $env:USERPROFILE\\.ssh\\id_ed25519.pub | ssh -p {} {} \"mkdir -p ~/.ssh && cat >> ~/.ssh/authorized_keys\"\n(no key yet? run: ssh-keygen -t ed25519)",
            server.port,
            server.destination()
        )
    } else if lower.contains("host key verification failed")
        || lower.contains("remote host identification has changed")
    {
        "The server's host key changed since the last connection. Verify it with the server admin before removing the old entry from ~/.ssh/known_hosts.".to_owned()
    } else if lower.contains("timed out")
        || lower.contains("no route")
        || lower.contains("could not resolve")
        || lower.contains("connection refused")
    {
        format!(
            "Cannot reach {}:{} from this PC (VPN connected? firewall? correct host/port?).",
            server.host, server.port
        )
    } else if lower.contains("not recognized") || lower.contains("no such file") {
        "OpenSSH client not found. Windows: Settings > System > Optional features > OpenSSH Client."
            .to_owned()
    } else {
        String::new()
    };
    if fix.is_empty() {
        format!("ssh {} failed: {stderr}", server.destination())
    } else {
        format!("ssh {} failed: {stderr}\n{fix}", server.destination())
    }
}

/// What [`check`] found on the server.
#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub struct ServerCheck {
    pub name: String,
    pub reachable: bool,
    pub os: String,
    pub arch: String,
    pub distro: String,
    /// Docker server version, "missing" or "no-access" (user not in the docker group).
    pub docker: String,
    /// `docker compose` version or "missing".
    pub compose: String,
    pub curl: bool,
    /// `sudo -n` works (needed once to install the runner as a service).
    pub sudo_passwordless: bool,
    /// "writable", "missing" (created on first deploy if the parent allows) or "readonly".
    pub deploy_dir: String,
    /// GitPilot runner folders found (`~/gitpilot-runner-<owner>-<repo>`).
    pub runners: Vec<String>,
    /// Problems to fix before deploying.
    pub problems: Vec<String>,
}

impl ServerCheck {
    pub fn ready(&self) -> bool {
        self.reachable && self.problems.is_empty()
    }
}

/// The read-only probe run on the server.
pub fn check_script(deploy_dir: &str) -> String {
    format!(
        r#"echo "os=$(uname -s)"
echo "arch=$(uname -m)"
# shellcheck source=/dev/null
if [ -r /etc/os-release ]; then . /etc/os-release; echo "distro=$PRETTY_NAME"; fi
if command -v docker >/dev/null 2>&1; then
  v=$(docker version --format '{{{{.Server.Version}}}}' 2>/dev/null) && echo "docker=$v" || echo "docker=no-access"
  c=$(docker compose version --short 2>/dev/null) && echo "compose=$c" || echo "compose=missing"
else
  echo "docker=missing"; echo "compose=missing"
fi
command -v curl >/dev/null 2>&1 && echo "curl=yes" || echo "curl=missing"
sudo -n true >/dev/null 2>&1 && echo "sudo=passwordless" || echo "sudo=password"
if [ -d '{dir}' ]; then [ -w '{dir}' ] && echo "deploy_dir=writable" || echo "deploy_dir=readonly"; else echo "deploy_dir=missing"; fi
for d in "$HOME"/gitpilot-runner-*; do [ -f "$d/.runner" ] && echo "runner=${{d##*/gitpilot-runner-}}"; done
true
"#,
        dir = deploy_dir
    )
}

pub fn parse_check(name: &str, output: &str) -> ServerCheck {
    let mut check = ServerCheck {
        name: name.to_owned(),
        reachable: true,
        ..ServerCheck::default()
    };
    for line in output.lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.trim().to_owned();
        match key.trim() {
            "os" => check.os = value,
            "arch" => check.arch = value,
            "distro" => check.distro = value,
            "docker" => check.docker = value,
            "compose" => check.compose = value,
            "curl" => check.curl = value == "yes",
            "sudo" => check.sudo_passwordless = value == "passwordless",
            "deploy_dir" => check.deploy_dir = value,
            "runner" => check.runners.push(value),
            _ => {}
        }
    }
    if check.os != "Linux" {
        check.problems.push(format!(
            "Deploys need a Linux server (found '{}').",
            check.os
        ));
    }
    match check.docker.as_str() {
        "missing" => check
            .problems
            .push("Docker is not installed (https://docs.docker.com/engine/install/).".into()),
        "no-access" => check.problems.push(
            "Your user cannot run docker: sudo usermod -aG docker $USER, then log in again.".into(),
        ),
        _ => {}
    }
    if check.compose == "missing" {
        check
            .problems
            .push("Docker Compose v2 plugin missing (docker compose).".into());
    }
    if !check.curl {
        check
            .problems
            .push("curl is missing (used for the health check).".into());
    }
    if check.deploy_dir == "readonly" {
        check.problems.push(
            "The deploy folder is not writable: sudo mkdir -p DIR && sudo chown $USER DIR".into(),
        );
    }
    check
}

/// Connect over SSH and check what deployments need. Read-only on the server.
pub fn check(ui: &dyn Ui, name: &str, server: &Server) -> Result<ServerCheck> {
    server.validate()?;
    let label = format!("ssh {} (test connection)", server.destination());
    ui.step_started(StepKind::Server, &label);
    let result = ssh_script(ui, server, &check_script(&server.deploy_dir), false);
    ui.step_finished(StepKind::Server, &label, result.is_ok());
    let output = result?;
    let mut check = parse_check(name, &output);
    if check.deploy_dir == "missing" {
        ui.info(format!(
            "{} does not exist yet; the first deploy creates it (or: sudo mkdir -p {0} && sudo chown {} {0}).",
            server.deploy_dir, server.user
        ));
    }
    for problem in &check.problems {
        ui.warn(problem.clone());
    }
    check.problems.dedup();
    Ok(check)
}

// ------------------------------------------------------------------ runner install

/// The GitHub Actions runner release to install, with its published SHA-256.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RunnerRelease {
    pub version: String,
    pub asset: String,
    pub url: String,
    pub sha256: String,
}

/// `uname -m` -> runner arch.
pub fn runner_arch(uname_m: &str) -> Result<&'static str> {
    match uname_m {
        "x86_64" | "amd64" => Ok("x64"),
        "aarch64" | "arm64" => Ok("arm64"),
        "armv7l" | "armv7" => Ok("arm"),
        other => bail!("No GitHub runner build for architecture '{other}'."),
    }
}

/// Pick the Linux asset from `gh api repos/actions/runner/releases/latest`; only
/// assets with a published sha256 digest are accepted (the download is verified).
pub fn parse_runner_release(json: &str, arch: &str) -> Result<RunnerRelease> {
    let v: Value = serde_json::from_str(json).context("Invalid runner release JSON")?;
    let tag = v["tag_name"].as_str().context("Missing tag_name")?;
    let version = tag.trim_start_matches('v').to_owned();
    if !charset(&version, b".") {
        bail!("Unexpected runner version {tag}");
    }
    let asset = format!("actions-runner-linux-{arch}-{version}.tar.gz");
    let item = v["assets"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|a| a["name"].as_str() == Some(asset.as_str()))
        .with_context(|| format!("Runner release {tag} has no {asset}"))?;
    let url = item["browser_download_url"]
        .as_str()
        .context("Missing download URL")?
        .to_owned();
    if !url.starts_with("https://github.com/actions/runner/releases/download/") {
        bail!("Unexpected runner download URL {url}");
    }
    let sha256 = item["digest"]
        .as_str()
        .and_then(|d| d.strip_prefix("sha256:"))
        .filter(|d| d.len() == 64 && d.bytes().all(|c| c.is_ascii_hexdigit()))
        .context("Runner asset has no published sha256 digest; refusing an unverified download")?
        .to_ascii_lowercase();
    Ok(RunnerRelease {
        version,
        asset,
        url,
        sha256,
    })
}

/// Runner label used by deploy jobs: `gitpilot-<server>`.
pub fn runner_label(server_name: &str) -> String {
    format!("gitpilot-{server_name}")
}

/// Folder of the runner for one repository on the server.
pub fn runner_dir_name(repo: &str) -> String {
    format!(
        "gitpilot-runner-{}",
        repo.replace('/', "-").to_ascii_lowercase()
    )
}

/// The install script (sent on stdin; the registration token is in it, never in argv).
pub fn runner_install_script(
    release: &RunnerRelease,
    repo: &str,
    server_name: &str,
    token: &str,
) -> String {
    let dir = runner_dir_name(repo);
    let label = runner_label(server_name);
    format!(
        r#"set -eu
TOKEN='{token}'
DIR="$HOME/{dir}"
mkdir -p "$DIR"
cd "$DIR"
if [ -f .runner ]; then
  echo "GitPilot runner for {repo} is already configured in $DIR"
else
  echo "Downloading GitHub Actions runner {version}"
  curl -fsSL -o runner.tar.gz '{url}'
  echo '{sha}  runner.tar.gz' | sha256sum -c -
  tar xzf runner.tar.gz
  rm -f runner.tar.gz
  ./config.sh --unattended --url 'https://github.com/{repo}' --token "$TOKEN" --name "{label}-$(hostname -s)" --labels '{label}' --replace
fi
unset TOKEN
if sudo -n true >/dev/null 2>&1; then
  sudo -n ./svc.sh status >/dev/null 2>&1 || sudo -n ./svc.sh install "$(id -un)"
  sudo -n ./svc.sh start || true
  echo "GITPILOT_RUNNER=service"
else
  echo "GITPILOT_RUNNER=needs-sudo"
  echo "Run once on the server to start it as a service: cd $DIR && sudo ./svc.sh install $(id -un) && sudo ./svc.sh start"
fi
"#,
        version = release.version,
        url = release.url,
        sha = release.sha256,
    )
}

/// Result of [`install_runner`].
#[derive(Debug, Clone, Serialize)]
pub struct RunnerInstall {
    pub server: String,
    pub repository: String,
    pub label: String,
    pub version: String,
    /// Installed as a systemd service (false: needs one `sudo ./svc.sh install`).
    pub service: bool,
}

fn valid_token(token: &str) -> Result<()> {
    if token.len() < 20 || token.len() > 200 || !charset(token, b"_-") {
        bail!("Unexpected runner registration token format from GitHub");
    }
    Ok(())
}

/// Install + register GitHub's runner for `repo` on the server (label `gitpilot-<name>`).
/// Refused for public repositories (anyone could run code on the server via a PR).
pub fn install_runner(
    ui: &dyn Ui,
    name: &str,
    server: &Server,
    repo: &str,
    private: bool,
) -> Result<RunnerInstall> {
    server.validate()?;
    valid_label_name("server", name)?;
    if !private {
        bail!(
            "{repo} is public: a self-hosted runner would let pull requests run code on your server. Use the ssh method for public repositories."
        );
    }
    let check = check(ui, name, server)?;
    if !check.curl {
        bail!("curl is required on the server to download the runner.");
    }
    let arch = runner_arch(&check.arch)?;
    let release_json =
        process::capture("gh", &["api", "repos/actions/runner/releases/latest"], None)
            .context("Could not read the latest GitHub Actions runner release")?;
    let release = parse_runner_release(&release_json, arch)?;
    let token_json = process::capture(
        "gh",
        &[
            "api",
            "-X",
            "POST",
            &format!("repos/{repo}/actions/runners/registration-token"),
        ],
        None,
    )
    .with_context(|| {
        format!("Could not get a runner registration token for {repo} (are you an admin of it?)")
    })?;
    let token: Value = serde_json::from_str(&token_json).context("Invalid token response")?;
    let token = token["token"]
        .as_str()
        .context("Missing registration token")?
        .to_owned();
    valid_token(&token)?;
    let label = format!("Install runner {} on {name}", release.version);
    ui.step_started(StepKind::Server, &label);
    let script = runner_install_script(&release, repo, name, &token);
    // Visible output, but the token only travels on stdin.
    let args = ssh_args(server, "sh -s");
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let command = ChildCommand::new(ChildPurpose::Server, "ssh", &refs).stdin(script);
    let status = ui.run_child(&command);
    let ok = matches!(&status, Ok(s) if s.success());
    ui.step_finished(StepKind::Server, &label, ok);
    let status = status.context("Could not run ssh")?;
    if !status.success() {
        bail!("Runner installation on {name} failed (see output above).");
    }
    // Re-check: the runner folder must now be configured.
    let after = parse_check(
        name,
        &ssh_script(ui, server, &check_script(&server.deploy_dir), false)?,
    );
    let dir = runner_dir_name(repo);
    let configured = after
        .runners
        .iter()
        .any(|r| format!("gitpilot-runner-{r}") == dir);
    if !configured {
        bail!("The runner did not register (no {dir}/.runner on the server).");
    }
    let service = check.sudo_passwordless;
    if !service {
        ui.warn(format!(
            "The runner is registered but not running as a service. On the server run once: cd ~/{dir} && sudo ./svc.sh install && sudo ./svc.sh start"
        ));
    }
    Ok(RunnerInstall {
        server: name.to_owned(),
        repository: repo.to_owned(),
        label: runner_label(name),
        version: release.version,
        service,
    })
}

// ------------------------------------------------------------------ ssh deploy key

/// Install `public_key` (one line) for deploys, restricted (no forwarding, no pty).
pub fn authorize_key_script(public_key: &str) -> Result<String> {
    let key = public_key.trim();
    if !key.starts_with("ssh-ed25519 ") || key.contains('\'') || key.contains('\n') {
        bail!("Unexpected public key format");
    }
    let line = format!("no-agent-forwarding,no-port-forwarding,no-X11-forwarding,no-pty {key}");
    Ok(format!(
        r#"set -eu
umask 077
mkdir -p "$HOME/.ssh"
touch "$HOME/.ssh/authorized_keys"
grep -qxF '{line}' "$HOME/.ssh/authorized_keys" || echo '{line}' >> "$HOME/.ssh/authorized_keys"
echo "deploy key installed"
"#
    ))
}

/// A fresh deploy key pair (private key stays in memory only long enough to upload it).
pub struct DeployKey {
    pub private: String,
    pub public: String,
}

pub fn generate_deploy_key(comment: &str) -> Result<DeployKey> {
    let dir = tempfile::tempdir()?;
    let file = dir.path().join("gitpilot_deploy_key");
    let file_arg = file.to_string_lossy().into_owned();
    let out = process::output(
        "ssh-keygen",
        &[
            "-q", "-t", "ed25519", "-N", "", "-C", comment, "-f", &file_arg,
        ],
        None,
    )
    .context("ssh-keygen not found (install the OpenSSH client)")?;
    if !out.status.success() {
        bail!(
            "ssh-keygen failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    let key = DeployKey {
        private: fs::read_to_string(&file)?,
        public: fs::read_to_string(file.with_extension("pub"))?,
    };
    // `dir` is removed on drop: the private key never stays on disk.
    Ok(key)
}

/// Install a deploy key on the server and return the host's known_hosts lines.
pub fn install_deploy_key(ui: &dyn Ui, server: &Server, public_key: &str) -> Result<String> {
    let label = format!("Install deploy key on {}", server.destination());
    ui.step_started(StepKind::Server, &label);
    let result =
        authorize_key_script(public_key).and_then(|script| ssh_script(ui, server, &script, false));
    ui.step_finished(StepKind::Server, &label, result.is_ok());
    result?;
    let port = server.port.to_string();
    let known = process::capture(
        "ssh-keyscan",
        &["-T", "10", "-p", &port, &server.host],
        None,
    )
    .context("ssh-keyscan failed")?;
    let known: Vec<&str> = known
        .lines()
        .filter(|l| !l.starts_with('#') && !l.trim().is_empty())
        .collect();
    if known.is_empty() {
        bail!("ssh-keyscan returned no host keys for {}", server.host);
    }
    Ok(known.join("\n") + "\n")
}

/// Name check shared by front ends.
pub fn valid_server_name(name: &str) -> Result<()> {
    valid_label_name("server", name)?;
    util::valid_name(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server() -> Server {
        Server {
            host: "uat.example.internal".into(),
            user: "deploy".into(),
            port: 2222,
            method: ConnectMethod::Runner,
            deploy_dir: "/opt/gitpilot".into(),
        }
    }

    #[test]
    fn validation_rejects_injection() {
        assert!(server().validate().is_ok());
        for host in ["-oProxyCommand=x", "a b", "h;rm", ""] {
            let mut s = server();
            s.host = host.into();
            assert!(s.validate().is_err(), "{host}");
        }
        let mut s = server();
        s.user = "root;id".into();
        assert!(s.validate().is_err());
        for dir in ["opt", "/opt/../etc", "/opt/a b", "/opt/$(id)"] {
            assert!(valid_deploy_dir(dir).is_err(), "{dir}");
        }
        assert!(valid_label_name("server", "uat-01").is_ok());
        for bad in ["UAT", "1uat", "uat_01", "-x", "a-", &"a".repeat(31)] {
            assert!(valid_label_name("server", bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn store_roundtrip() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::at(tmp.path().join("servers.toml"));
        assert!(store.list().unwrap().is_empty());
        store.add("uat", server(), false).unwrap();
        assert!(store.add("uat", server(), false).is_err());
        let mut prod = server();
        prod.method = ConnectMethod::Ssh;
        store.add("prod", prod.clone(), false).unwrap();
        let list = store.list().unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(store.get("prod").unwrap(), prod);
        let text = fs::read_to_string(tmp.path().join("servers.toml")).unwrap();
        assert!(text.contains("[servers.uat]") && !text.to_lowercase().contains("password"));
        store.remove("uat").unwrap();
        assert!(store.get("uat").is_err());
    }

    #[test]
    fn ssh_is_key_only_and_scripts_go_on_stdin() {
        let args = ssh_args(&server(), "sh -s");
        assert!(args.windows(2).any(|w| w == ["-o", "BatchMode=yes"]));
        assert!(args.windows(2).any(|w| w == ["-p", "2222"]));
        assert_eq!(args[args.len() - 2], "deploy@uat.example.internal");
        assert_eq!(args.last().unwrap(), "sh -s");
        assert_eq!(args[args.len() - 3], "--");
    }

    #[test]
    fn parses_server_check() {
        let out = "os=Linux\narch=x86_64\ndistro=Ubuntu 24.04 LTS\ndocker=28.1.1\ncompose=2.35.1\ncurl=yes\nsudo=password\ndeploy_dir=missing\nrunner=murshidl-app\n";
        let c = parse_check("uat", out);
        assert!(c.ready(), "{:?}", c.problems);
        assert_eq!(c.runners, ["murshidl-app"]);
        assert!(!c.sudo_passwordless);
        let bad = parse_check(
            "x",
            "os=Linux\narch=x86_64\ndocker=no-access\ncompose=missing\ncurl=missing\n",
        );
        assert_eq!(bad.problems.len(), 3);
        assert!(!bad.ready());
        assert!(check_script("/opt/gitpilot").contains("[ -d '/opt/gitpilot' ]"));
    }

    #[test]
    fn runner_release_must_have_a_digest() {
        let json = r#"{"tag_name":"v2.330.0","assets":[
          {"name":"actions-runner-linux-x64-2.330.0.tar.gz","browser_download_url":"https://github.com/actions/runner/releases/download/v2.330.0/actions-runner-linux-x64-2.330.0.tar.gz","digest":"sha256:ABCDEF0123456789abcdef0123456789abcdef0123456789abcdef0123456789"},
          {"name":"actions-runner-linux-arm64-2.330.0.tar.gz","browser_download_url":"https://github.com/actions/runner/releases/download/v2.330.0/actions-runner-linux-arm64-2.330.0.tar.gz"}]}"#;
        let r = parse_runner_release(json, "x64").unwrap();
        assert_eq!(r.version, "2.330.0");
        assert_eq!(r.sha256.len(), 64);
        assert!(r.sha256.starts_with("abcdef"));
        assert!(
            parse_runner_release(json, "arm64").is_err(),
            "no digest = refused"
        );
        assert!(parse_runner_release(json, "arm").is_err());
        assert_eq!(runner_arch("x86_64").unwrap(), "x64");
        assert!(runner_arch("mips").is_err());
    }

    #[test]
    fn install_script_verifies_and_keeps_token_off_argv() {
        let r = RunnerRelease {
            version: "2.330.0".into(),
            asset: "a".into(),
            url: "https://github.com/actions/runner/releases/download/v2.330.0/a".into(),
            sha256: "a".repeat(64),
        };
        let script = runner_install_script(&r, "murshidl/app", "uat", "AABBCCDDEEFF00112233");
        if let Ok(dir) = std::env::var("GITPILOT_DUMP_DIR") {
            let d = std::path::Path::new(&dir);
            fs::write(d.join("runner-install.sh"), &script).unwrap();
            fs::write(d.join("check.sh"), check_script("/opt/gitpilot")).unwrap();
            fs::write(
                d.join("authorize.sh"),
                authorize_key_script("ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIExample x").unwrap(),
            )
            .unwrap();
            fs::write(d.join("deploy.sh"), crate::deploy::DEPLOY_SCRIPT).unwrap();
        }
        assert!(script.contains(&format!(
            "{}  runner.tar.gz' | sha256sum -c -",
            "a".repeat(64)
        )));
        assert!(script.contains("--labels 'gitpilot-uat'"));
        assert!(script.contains("--token \"$TOKEN\""));
        assert!(script.contains("unset TOKEN"));
        assert!(script.contains("gitpilot-runner-murshidl-app"));
        assert!(valid_token("AABBCCDDEEFF00112233").is_ok());
        assert!(valid_token("x'; rm -rf /").is_err());
    }

    #[test]
    fn deploy_key_script_is_restricted() {
        let s =
            authorize_key_script("ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIExample gitpilot").unwrap();
        assert!(s.contains(
            "no-agent-forwarding,no-port-forwarding,no-X11-forwarding,no-pty ssh-ed25519"
        ));
        assert!(authorize_key_script("ssh-rsa AAAA").is_err());
        assert!(authorize_key_script("ssh-ed25519 AAAA'; id").is_err());
    }

    #[test]
    fn hints_for_common_ssh_failures() {
        assert!(ssh_hint(&server(), "Permission denied (publickey).").contains("authorized_keys"));
        assert!(
            ssh_hint(
                &server(),
                "ssh: connect to host x port 22: Connection timed out"
            )
            .contains("VPN")
        );
    }
}
