use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde::Serialize;
use serde_json::Value;

use crate::error::MissingScope;
use crate::process;
use crate::ui::{ChildPurpose, Ui, UiExt};

/// GitHub rejects pushes that create or change `.github/workflows/*` unless the OAuth
/// token has this scope. `gh auth login` does not request it by default.
pub const WORKFLOW_SCOPE: &str = "workflow";

/// Scopes GitPilot needs (gh's defaults `repo`, `read:org`, `gist` + `workflow`).
pub const REQUIRED_SCOPES: &[&str] = &["repo", "read:org", WORKFLOW_SCOPE];

// ------------------------------------------------------------------ session cache

/// How long a cached account is trusted before `gh` is asked again.
pub const SESSION_CACHE_TTL: Duration = Duration::from_secs(10 * 60);

static CACHE_ENABLED: AtomicBool = AtomicBool::new(false);
static CACHE: Mutex<Option<(Instant, String)>> = Mutex::new(None);

fn cache() -> std::sync::MutexGuard<'static, Option<(Instant, String)>> {
    CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Called once by long-running front ends (the desktop app): [`require`] then reuses the
/// verified account for [`SESSION_CACHE_TTL`] instead of spawning `gh` 4 times per call
/// (CI badges and Actions polling call it constantly). Login, switch, logout and refresh
/// invalidate it. Off by default, so the CLI checks every time as before.
pub fn enable_session_cache(enabled: bool) {
    CACHE_ENABLED.store(enabled, Ordering::Relaxed);
    invalidate_session();
}

/// Forget the cached account (after any change of the GitHub login).
pub fn invalidate_session() {
    *cache() = None;
    crate::github::clear_repo_cache();
}

/// Whether [`enable_session_cache`] is on.
pub fn session_cache_enabled() -> bool {
    CACHE_ENABLED.load(Ordering::Relaxed)
}

fn cached_account() -> Option<String> {
    if !CACHE_ENABLED.load(Ordering::Relaxed) {
        return None;
    }
    match &*cache() {
        Some((at, user)) if at.elapsed() < SESSION_CACHE_TTL => Some(user.clone()),
        _ => None,
    }
}

fn remember_account(user: &str) {
    if CACHE_ENABLED.load(Ordering::Relaxed) {
        *cache() = Some((Instant::now(), user.to_owned()));
    }
}

// ------------------------------------------------------------------ account checks

pub fn is_authenticated() -> bool {
    process::succeeded(
        "gh",
        &["auth", "status", "--active", "--hostname", "github.com"],
        None,
    )
    .unwrap_or(false)
}

pub fn whoami() -> Result<String> {
    if let Some(user) = cached_account() {
        return Ok(user);
    }
    let user = process::capture("gh", &["api", "user", "--jq", ".login"], None)
        .context("GitHub authentication missing. Start with: gitpilot auth login")?;
    remember_account(&user);
    Ok(user)
}

pub fn require() -> Result<String> {
    if let Some(user) = cached_account() {
        return Ok(user);
    }
    process::ensure_installed("gh")?;
    process::ensure_installed("git")?;
    if !is_authenticated() {
        bail!("Not connected to GitHub. Run: gitpilot auth login");
    }
    whoami()
}

fn gh(ui: &dyn Ui, args: &[&str]) -> Result<()> {
    process::interactive(ui, ChildPurpose::Auth, "gh", args, None)
}

/// `gh auth login` arguments: browser flow, HTTPS, and the `workflow` scope on top of
/// gh's defaults so generated workflows can be pushed.
pub fn login_args() -> Vec<&'static str> {
    vec![
        "auth",
        "login",
        "--hostname",
        "github.com",
        "--web",
        "--git-protocol",
        "https",
        "--scopes",
        WORKFLOW_SCOPE,
    ]
}

/// Browser login through GitHub CLI. Returns the connected account.
pub fn login(ui: &dyn Ui) -> Result<String> {
    process::ensure_installed("git")?;
    process::ensure_installed("gh")?;
    invalidate_session();
    ui.info("\nGitPilot -> GitHub browser authentication");
    ui.info(
        "Your token stays in GitHub CLI / the OS credential store, never in GitPilot config.\n",
    );
    let result = gh(ui, &login_args());
    invalidate_session();
    result?;
    setup_git(ui)?;
    whoami()
}

/// `gh auth refresh` arguments that add the scopes GitPilot needs to the active token.
pub fn refresh_args() -> Vec<&'static str> {
    vec![
        "auth",
        "refresh",
        "--hostname",
        "github.com",
        "--scopes",
        WORKFLOW_SCOPE,
    ]
}

/// Add the `workflow` scope to the active login (`gh auth refresh -h github.com -s
/// workflow`, browser flow like login). Returns the active account.
pub fn refresh(ui: &dyn Ui) -> Result<String> {
    process::ensure_installed("gh")?;
    invalidate_session();
    let result = gh(ui, &refresh_args());
    invalidate_session();
    result?;
    setup_git(ui)?;
    whoami()
}

/// Make git use GitHub CLI credentials.
pub fn setup_git(ui: &dyn Ui) -> Result<()> {
    gh(ui, &["auth", "setup-git"])
}

/// `gh auth status` output, shown as-is, followed by GitPilot's scope check.
pub fn status(ui: &dyn Ui) -> Result<()> {
    process::ensure_installed("gh")?;
    gh(ui, &["auth", "status"])?;
    if let Ok(accounts) = accounts()
        && let Some(active) = accounts.iter().find(|a| a.active)
    {
        let missing = active.missing_scopes();
        if missing.is_empty() {
            ui.info(format!(
                "GitPilot scope check: @{} has {}",
                active.login,
                REQUIRED_SCOPES.join(", ")
            ));
        } else {
            ui.warn(format!(
                "@{} is missing the {} scope(s): pushing .github/workflows/* will be rejected. Fix: gitpilot auth refresh",
                active.login,
                missing.join(", ")
            ));
        }
    }
    Ok(())
}

/// Switch the active account. Returns the now-active account.
pub fn switch(ui: &dyn Ui, user: Option<&str>) -> Result<String> {
    process::ensure_installed("gh")?;
    invalidate_session();
    let result = if let Some(user) = user {
        gh(
            ui,
            &["auth", "switch", "--hostname", "github.com", "--user", user],
        )
    } else {
        gh(ui, &["auth", "switch", "--hostname", "github.com"])
    };
    invalidate_session();
    result?;
    setup_git(ui)?;
    whoami()
}

pub fn logout(ui: &dyn Ui, user: Option<&str>) -> Result<()> {
    let mut args = vec!["auth", "logout", "--hostname", "github.com"];
    if let Some(user) = user {
        args.extend(["--user", user]);
    }
    invalidate_session();
    let result = gh(ui, &args);
    invalidate_session();
    result
}

// ------------------------------------------------------------------ accounts + scopes

/// One github.com account known to GitHub CLI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AuthAccount {
    pub login: String,
    pub active: bool,
    /// "success" or the problem gh reports (e.g. "error" for an expired token).
    pub state: String,
    /// OAuth scopes of the token. `None` when gh does not report them (fine-grained or
    /// GitHub App tokens): then GitPilot cannot pre-check and lets GitHub decide.
    pub scopes: Option<Vec<String>>,
    /// keyring, GH_TOKEN, oauth_token, ...
    pub token_source: String,
}

impl AuthAccount {
    pub fn has_scope(&self, scope: &str) -> bool {
        self.scopes
            .as_ref()
            .is_none_or(|s| s.iter().any(|x| x == scope))
    }

    /// Required scopes the token is known to lack (empty when scopes are unknown).
    pub fn missing_scopes(&self) -> Vec<String> {
        REQUIRED_SCOPES
            .iter()
            .filter(|s| !self.has_scope(s))
            .map(|s| (*s).to_owned())
            .collect()
    }
}

/// `'gist', 'read:org', 'repo'` (text output) or `gist, read:org` / `["gist"]` (JSON).
pub fn parse_scope_list(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(|s| s.trim().trim_matches(['\'', '"']).trim())
        .filter(|s| !s.is_empty() && *s != "none")
        .map(str::to_owned)
        .collect()
}

/// Structured `gh auth status --json hosts` (gh 2.73+). The token field is never read.
pub fn parse_status_json(json: &str) -> Result<Vec<AuthAccount>> {
    let value: Value = serde_json::from_str(json).context("Invalid gh auth status JSON")?;
    let entries = value["hosts"]["github.com"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let text = |v: &Value| v.as_str().unwrap_or_default().to_owned();
    Ok(entries
        .iter()
        .filter(|e| e["login"].as_str().is_some_and(|l| !l.is_empty()))
        .map(|e| AuthAccount {
            login: text(&e["login"]),
            active: e["active"].as_bool().unwrap_or(false),
            state: text(&e["state"]),
            scopes: match &e["scopes"] {
                Value::String(s) if !s.trim().is_empty() => Some(parse_scope_list(s)),
                Value::Array(items) => Some(
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect(),
                ),
                _ => None,
            },
            token_source: text(&e["tokenSource"]),
        })
        .collect())
}

/// Text `gh auth status` (any gh version): one block per account under `github.com`.
pub fn parse_status_text(text: &str) -> Vec<AuthAccount> {
    let account = regex::Regex::new(
        r"(Logged in to|Failed to log in to) github\.com (?:account|as) ([A-Za-z0-9-]+)(?: \(([^)]*)\))?",
    )
    .expect("valid regex");
    let mut out: Vec<AuthAccount> = Vec::new();
    for line in text.lines() {
        if let Some(c) = account.captures(line) {
            let login = c[2].to_owned();
            if out.iter().any(|a| a.login == login) {
                continue;
            }
            out.push(AuthAccount {
                login,
                active: false,
                state: if &c[1] == "Logged in to" {
                    "success".to_owned()
                } else {
                    "error".to_owned()
                },
                scopes: None,
                token_source: c.get(3).map_or("", |m| m.as_str()).to_owned(),
            });
            continue;
        }
        let Some(current) = out.last_mut() else {
            continue;
        };
        let trimmed = line.trim().trim_start_matches('-').trim();
        if let Some(rest) = trimmed.strip_prefix("Active account:") {
            current.active = rest.trim() == "true";
        } else if let Some(rest) = trimmed.strip_prefix("Token scopes:") {
            current.scopes = Some(parse_scope_list(rest));
        }
    }
    out
}

/// Whether the installed gh supports `gh auth status --json` (structured output).
pub fn status_json_supported() -> bool {
    process::output("gh", &["auth", "status", "--help"], None)
        .map(|o| {
            let mut help = String::from_utf8_lossy(&o.stdout).into_owned();
            help.push_str(&String::from_utf8_lossy(&o.stderr));
            help.contains("--json")
        })
        .unwrap_or(false)
}

/// All github.com accounts gh knows, with scopes. Uses structured output when the
/// installed gh supports it, otherwise parses the text output.
pub fn accounts() -> Result<Vec<AuthAccount>> {
    process::ensure_installed("gh")?;
    if status_json_supported() {
        let out = process::output(
            "gh",
            &[
                "auth",
                "status",
                "--hostname",
                "github.com",
                "--json",
                "hosts",
            ],
            None,
        )?;
        if out.status.success()
            && let Ok(list) = parse_status_json(&String::from_utf8_lossy(&out.stdout))
        {
            return Ok(list);
        }
    }
    let out = process::output("gh", &["auth", "status", "--hostname", "github.com"], None)?;
    let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&out.stderr));
    Ok(parse_status_text(&text))
}

/// The active account (if any).
pub fn active_account() -> Result<Option<AuthAccount>> {
    Ok(accounts()?.into_iter().find(|a| a.active))
}

/// Fail with [`MissingScope`] when the active token is known to lack `scope`.
pub fn ensure_scope(scope: &str) -> Result<()> {
    ensure_scope_with(scope, active_account)
}

pub(crate) fn ensure_scope_with(
    scope: &str,
    active: impl FnOnce() -> Result<Option<AuthAccount>>,
) -> Result<()> {
    // Unknown scopes (no account info, fine-grained token) -> let GitHub decide.
    if let Ok(Some(account)) = active()
        && !account.has_scope(scope)
    {
        return Err(MissingScope {
            scope: scope.to_owned(),
            account: account.login,
        }
        .into());
    }
    Ok(())
}

/// True for a repository path under `.github/workflows/`.
pub fn is_workflow_path(path: &str) -> bool {
    let normalized = path.replace('\\', "/");
    let normalized = normalized.trim_start_matches("./").trim_matches('"');
    normalized.starts_with(".github/workflows/")
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEXT: &str = "github.com\n  \u{2713} Logged in to github.com account murshidl (keyring)\n  - Active account: true\n  - Git operations protocol: https\n  - Token: gho_************************************\n  - Token scopes: 'gist', 'read:org', 'repo'\n\n  \u{2713} Logged in to github.com account comstar-bot (keyring)\n  - Active account: false\n  - Git operations protocol: https\n  - Token: gho_************************************\n  - Token scopes: 'gist', 'read:org', 'repo', 'workflow'\n";

    #[test]
    fn parses_accounts_and_scopes_from_text() {
        let accounts = parse_status_text(TEXT);
        assert_eq!(accounts.len(), 2);
        assert_eq!(accounts[0].login, "murshidl");
        assert!(accounts[0].active);
        assert_eq!(accounts[0].token_source, "keyring");
        assert_eq!(
            accounts[0].scopes.as_deref().unwrap(),
            ["gist", "read:org", "repo"]
        );
        assert_eq!(accounts[0].missing_scopes(), vec!["workflow"]);
        assert!(!accounts[1].active);
        assert!(accounts[1].missing_scopes().is_empty());
    }

    #[test]
    fn parses_structured_status_without_reading_the_token() {
        let json = r#"{"hosts":{"github.com":[
          {"state":"success","error":"","active":true,"host":"github.com","login":"murshidl","tokenSource":"keyring","token":"gho_SECRET","scopes":"gist, read:org, repo, workflow","gitProtocol":"https"},
          {"state":"success","active":false,"host":"github.com","login":"other","tokenSource":"GH_TOKEN","scopes":""}]}}"#;
        let accounts = parse_status_json(json).unwrap();
        assert_eq!(accounts.len(), 2);
        assert!(accounts[0].has_scope("workflow"));
        assert!(accounts[0].missing_scopes().is_empty());
        assert_eq!(accounts[1].scopes, None, "unknown scopes are not 'none'");
        assert!(accounts[1].has_scope("workflow"));
        assert!(!format!("{accounts:?}").contains("SECRET"));
        let array = r#"{"hosts":{"github.com":[{"login":"a","active":true,"scopes":["repo"]}]}}"#;
        assert_eq!(
            parse_status_json(array).unwrap()[0].missing_scopes(),
            ["read:org", "workflow"]
        );
    }

    #[test]
    fn missing_scope_is_a_typed_error_and_unknown_scopes_pass() {
        let without = AuthAccount {
            login: "murshidl".into(),
            active: true,
            state: "success".into(),
            scopes: Some(vec!["repo".into(), "read:org".into()]),
            token_source: "keyring".into(),
        };
        let err = ensure_scope_with(WORKFLOW_SCOPE, || Ok(Some(without.clone()))).unwrap_err();
        let typed = crate::error::find::<MissingScope>(&err).unwrap();
        assert_eq!(typed.scope, "workflow");
        assert!(
            err.to_string()
                .contains("gh auth refresh -h github.com -s workflow")
        );
        let mut with = without.clone();
        with.scopes.as_mut().unwrap().push("workflow".into());
        assert!(ensure_scope_with(WORKFLOW_SCOPE, || Ok(Some(with))).is_ok());
        let mut unknown = without;
        unknown.scopes = None;
        assert!(ensure_scope_with(WORKFLOW_SCOPE, || Ok(Some(unknown))).is_ok());
        assert!(ensure_scope_with(WORKFLOW_SCOPE, || Ok(None)).is_ok());
    }

    #[test]
    fn login_and_refresh_request_the_workflow_scope() {
        let login = login_args();
        let i = login.iter().position(|a| *a == "--scopes").unwrap();
        assert_eq!(login[i + 1], "workflow");
        assert!(login.contains(&"--web"));
        assert_eq!(
            refresh_args(),
            [
                "auth",
                "refresh",
                "--hostname",
                "github.com",
                "--scopes",
                "workflow"
            ]
        );
    }

    #[test]
    fn workflow_paths() {
        assert!(is_workflow_path(".github/workflows/gitpilot.yml"));
        assert!(is_workflow_path(".github\\workflows\\ci.yml"));
        assert!(!is_workflow_path(".github/dependabot.yml"));
        assert!(!is_workflow_path("docs/.github/workflows/x.yml"));
    }

    #[test]
    fn session_cache_is_off_by_default_and_invalidated() {
        // Serialised with other cache users by being the only test touching it.
        enable_session_cache(true);
        remember_account("cached-user");
        assert_eq!(cached_account().as_deref(), Some("cached-user"));
        invalidate_session();
        assert_eq!(cached_account(), None);
        remember_account("cached-user");
        enable_session_cache(false);
        assert_eq!(cached_account(), None);
    }
}
