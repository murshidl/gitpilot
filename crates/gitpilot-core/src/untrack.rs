//! Stop tracking: remove files or folders from Git (they stay on disk), add matching
//! `.gitignore` rules, and commit that through the staged secret gate after a
//! confirmation. Typical: an accidentally committed `.env`, `node_modules/`, `dist/`,
//! `.next/`, `target/`.
//!
//! History is never rewritten: files that were already pushed stay in GitHub's history,
//! so secrets in them must be rotated (see [`HISTORY_GUIDE`]).

use std::fs;
use std::path::Path;

use anyhow::{Context, Result, bail};
use serde::Serialize;

use crate::ui::{ConfirmKind, Event, StepKind, Ui, UiExt};
use crate::{git, process, scan, security, util};

/// Build output folders that should never be in Git.
pub const BUILD_DIRS: [&str; 4] = ["node_modules", "dist", ".next", "target"];

/// GitHub's guide for removing sensitive data from history (manual; never automatic).
pub const HISTORY_GUIDE: &str = "https://docs.github.com/en/authentication/keeping-your-account-and-data-secure/removing-sensitive-data-from-a-repository";

/// A tracked path GitPilot suggests to stop tracking.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Suggestion {
    /// Repository-relative file or folder (`/` separators, folders without trailing `/`).
    pub path: String,
    /// build_output | env | sensitive
    pub kind: &'static str,
    /// Tracked files under it.
    pub files: usize,
}

/// What [`stop_tracking`] would do (read-only).
#[derive(Debug, Clone, Serialize)]
pub struct Plan {
    pub items: Vec<String>,
    /// Tracked files that leave Git (first 200).
    pub files: Vec<String>,
    pub file_count: usize,
    /// New `.gitignore` lines (empty when the paths are already ignored).
    pub rules: Vec<String>,
    /// `.gitignore` change as a small unified diff.
    pub gitignore_diff: String,
    /// Some of these files are already in GitHub's history.
    pub on_github: bool,
    /// .env / key / credential files among them: rotate their secrets.
    pub sensitive: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Outcome {
    pub committed: bool,
    pub file_count: usize,
    pub rules: Vec<String>,
    pub commit: String,
    pub on_github: bool,
    pub sensitive: Vec<String>,
}

fn tracked(path: &Path) -> Result<Vec<String>> {
    Ok(git::tracked_files(path)?
        .into_iter()
        .map(|f| f.replace('\\', "/"))
        .collect())
}

/// Folder prefix up to and including the first build-output segment
/// (`apps/web/.next/x/y.js` -> `apps/web/.next`).
fn build_prefix(file: &str) -> Option<String> {
    let parts: Vec<&str> = file.split('/').collect();
    let index = parts[..parts.len().saturating_sub(1)]
        .iter()
        .position(|p| BUILD_DIRS.contains(p))?;
    Some(parts[..=index].join("/"))
}

/// Committed build output folders, `.env` and other sensitive files.
pub fn suggestions(path: &Path) -> Result<Vec<Suggestion>> {
    let path = util::project_path(Some(path.to_path_buf()))?;
    git::require_repo(&path)?;
    Ok(suggest_from(&tracked(&path)?))
}

pub fn suggest_from(files: &[String]) -> Vec<Suggestion> {
    let mut out: Vec<Suggestion> = Vec::new();
    for f in files {
        if let Some(prefix) = build_prefix(f) {
            match out.iter_mut().find(|s| s.path == prefix) {
                Some(s) => s.files += 1,
                None => out.push(Suggestion {
                    path: prefix,
                    kind: "build_output",
                    files: 1,
                }),
            }
        } else if security::unsafe_filename(f) {
            let name = f.rsplit('/').next().unwrap_or(f).to_ascii_lowercase();
            let kind = if name == ".env" || name.starts_with(".env.") {
                "env"
            } else {
                "sensitive"
            };
            out.push(Suggestion {
                path: f.clone(),
                kind,
                files: 1,
            });
        }
    }
    out
}

/// Tracked files whose path contains `query` (case-insensitive), for a picker.
pub fn search(path: &Path, query: &str, limit: usize) -> Result<Vec<String>> {
    let path = util::project_path(Some(path.to_path_buf()))?;
    git::require_repo(&path)?;
    let q = query.trim().to_ascii_lowercase();
    let mut out = Vec::new();
    let mut dirs: Vec<String> = Vec::new();
    for f in tracked(&path)? {
        if !q.is_empty() && !f.to_ascii_lowercase().contains(&q) {
            continue;
        }
        // Offer the top-level folder once instead of thousands of files below it.
        if let Some((top, _)) = f.split_once('/') {
            let top = top.to_owned();
            if top.to_ascii_lowercase().contains(&q) || q.is_empty() {
                if !dirs.contains(&top) {
                    dirs.push(top.clone());
                    out.push(format!("{top}/"));
                }
                continue;
            }
        }
        out.push(f);
        if out.len() >= limit {
            break;
        }
    }
    out.truncate(limit);
    Ok(out)
}

/// A user-supplied repository-relative path: no absolute paths, `..`, options or
/// the repository's own files.
pub fn valid_item(item: &str) -> Result<String> {
    let item = item.trim().replace('\\', "/");
    let item = item
        .trim_end_matches('/')
        .trim_start_matches("./")
        .to_owned();
    let bad = item.is_empty()
        || item == "."
        || item.starts_with('/')
        || item.starts_with('-')
        || item.contains(':')
        || item.contains('\0')
        || item.split('/').any(|c| c.is_empty() || c == "..")
        || item == ".gitignore"
        || item == ".git"
        || item.starts_with(".git/");
    if bad {
        bail!("Invalid path to stop tracking: {item}");
    }
    Ok(item)
}

fn files_under<'a>(all: &'a [String], item: &str) -> Vec<&'a String> {
    let dir = format!("{item}/");
    all.iter()
        .filter(|f| f.as_str() == item || f.starts_with(&dir))
        .collect()
}

fn ignored(path: &Path, file: &str) -> bool {
    process::succeeded(
        "git",
        &["check-ignore", "-q", "--no-index", "--", file],
        Some(path),
    )
    .unwrap_or(false)
}

/// `.gitignore` rule for `item`: build folders and `.env*` anywhere, other paths anchored.
pub fn rule_for(item: &str, is_dir: bool) -> String {
    let name = item.rsplit('/').next().unwrap_or(item);
    if is_dir && BUILD_DIRS.contains(&name) {
        format!("{name}/")
    } else if !is_dir
        && (name == ".env" || name.starts_with(".env."))
        && !name.ends_with(".example")
    {
        name.to_owned()
    } else if is_dir {
        format!("/{item}/")
    } else {
        format!("/{item}")
    }
}

pub fn plan(path: &Path, items: &[String]) -> Result<Plan> {
    let path = util::project_path(Some(path.to_path_buf()))?;
    git::require_repo(&path)?;
    if items.is_empty() {
        bail!("Choose at least one file or folder.");
    }
    let all = tracked(&path)?;
    let mut clean_items = Vec::new();
    let mut files: Vec<String> = Vec::new();
    let mut rules: Vec<String> = Vec::new();
    for raw in items {
        let item = valid_item(raw)?;
        let under = files_under(&all, &item);
        if under.is_empty() {
            bail!("{item} is not tracked by Git (nothing to stop tracking).");
        }
        let is_dir = !(under.len() == 1 && under[0] == &item);
        let probe = if is_dir {
            format!("{item}/")
        } else {
            item.clone()
        };
        // Already ignored (e.g. "node_modules" in .gitignore, but committed earlier):
        // only the untracking is needed.
        if !ignored(&path, &probe) && !ignored(&path, under[0]) {
            let rule = rule_for(&item, is_dir);
            if !rules.contains(&rule) {
                rules.push(rule);
            }
        }
        files.extend(under.into_iter().cloned());
        if !clean_items.contains(&item) {
            clean_items.push(item);
        }
    }
    files.sort();
    files.dedup();
    let sensitive: Vec<String> = files
        .iter()
        .filter(|f| security::unsafe_filename(f))
        .cloned()
        .collect();
    let on_github = clean_items.iter().any(|item| {
        process::capture(
            "git",
            &["log", "--remotes=origin", "-1", "--format=%h", "--", item],
            Some(&path),
        )
        .map(|o| !o.is_empty())
        .unwrap_or(false)
    });
    let gitignore_diff = if rules.is_empty() {
        String::new()
    } else {
        let mut d = String::from("--- a/.gitignore\n+++ b/.gitignore\n@@ end of file @@\n");
        if !path.join(".gitignore").exists() {
            d = String::from("--- /dev/null\n+++ b/.gitignore (new file)\n");
        }
        d.push_str("+# Stopped tracking with GitPilot\n");
        for r in &rules {
            d.push_str(&format!("+{r}\n"));
        }
        d
    };
    let file_count = files.len();
    files.truncate(200);
    Ok(Plan {
        items: clean_items,
        files,
        file_count,
        rules,
        gitignore_diff,
        on_github,
        sensitive,
    })
}

fn append_rules(path: &Path, rules: &[String]) -> Result<()> {
    if rules.is_empty() {
        return Ok(());
    }
    let file = path.join(".gitignore");
    let mut text = fs::read_to_string(&file).unwrap_or_default();
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str("# Stopped tracking with GitPilot\n");
    for r in rules {
        text.push_str(r);
        text.push('\n');
    }
    fs::write(&file, text).context("Could not write .gitignore")
}

/// Untrack `items`, add `.gitignore` rules, review + secret gate + confirm + commit.
/// Needs an empty index (only this change is committed). On failure or "no" the index
/// and `.gitignore` are restored. Nothing is pushed (use Sync / Push afterwards).
pub fn stop_tracking(
    ui: &dyn Ui,
    path: &Path,
    items: &[String],
    message: &str,
    yes: bool,
) -> Result<Outcome> {
    let path = util::project_path(Some(path.to_path_buf()))?;
    git::require_repo(&path)?;
    git::current_branch(&path)?;
    if git::has_staged_changes(&path)? {
        bail!(
            "You have staged changes. Commit or unstage them first: Stop tracking commits only its own change."
        );
    }
    let message = message.trim();
    if message.is_empty() || message.len() > 5000 || message.contains('\0') {
        bail!("Invalid commit message");
    }
    let plan = plan(&path, items)?;
    if plan.on_github {
        ui.warn(
            "These files are already in GitHub's history. Stop tracking removes them from now on, not from old commits: rotate any secrets they contain. Cleaning history is a manual step (GitHub's guide); GitPilot never rewrites history.",
        );
    }
    let gitignore = path.join(".gitignore");
    let original = fs::read(&gitignore).ok();
    let label = format!(
        "git rm -r --cached ({} file(s)) + .gitignore",
        plan.file_count
    );
    let result = (|| -> Result<String> {
        ui.step_started(StepKind::Untrack, &label);
        let staged = (|| -> Result<()> {
            let mut args = vec!["rm", "-r", "-q", "--cached", "--"];
            args.extend(plan.items.iter().map(String::as_str));
            process::capture("git", &args, Some(&path))?;
            append_rules(&path, &plan.rules)?;
            if !plan.rules.is_empty() {
                process::capture("git", &["add", "--", ".gitignore"], Some(&path))?;
            }
            Ok(())
        })();
        ui.step_finished(StepKind::Untrack, &label, staged.is_ok());
        staged?;
        let mut shown: Vec<String> = plan
            .files
            .iter()
            .take(100)
            .map(|f| format!("{f} (stays on disk)"))
            .collect();
        if plan.file_count > 100 {
            shown.push(format!("… {} more file(s)", plan.file_count - 100));
        }
        if !plan.rules.is_empty() {
            shown.push(format!(".gitignore (+ {})", plan.rules.join(" ")));
        }
        ui.event(Event::StagedFiles { files: shown });
        scan::gate_staged(ui, &path)?;
        util::ask(
            ui,
            ConfirmKind::StopTracking,
            &format!(
                "Stop tracking {} file(s) (they stay on this PC){} and commit?",
                plan.file_count,
                if plan.rules.is_empty() {
                    String::new()
                } else {
                    format!(", add {} .gitignore rule(s)", plan.rules.len())
                }
            ),
            yes,
        )?;
        git::commit_if_needed(ui, &path, message)?;
        process::capture("git", &["rev-parse", "--short", "HEAD"], Some(&path))
    })();
    match result {
        Ok(commit) => Ok(Outcome {
            committed: true,
            file_count: plan.file_count,
            rules: plan.rules,
            commit,
            on_github: plan.on_github,
            sensitive: plan.sensitive,
        }),
        Err(error) => {
            let _ = process::succeeded("git", &["reset", "-q"], Some(&path));
            match original {
                Some(bytes) => {
                    let _ = fs::write(&gitignore, bytes);
                }
                None => {
                    let _ = fs::remove_file(&gitignore);
                }
            }
            ui.event(Event::Unstaged);
            Err(error)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suggestions_group_build_output_and_flag_env() {
        let files: Vec<String> = [
            "node_modules/a/index.js",
            "node_modules/b/x.js",
            "apps/web/.next/cache/x",
            "src/target.rs",
            ".env",
            "config/.env.production",
            "server.pem",
            "README.md",
        ]
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
        let s = suggest_from(&files);
        let got: Vec<(&str, &str, usize)> = s
            .iter()
            .map(|x| (x.path.as_str(), x.kind, x.files))
            .collect();
        assert_eq!(
            got,
            vec![
                ("node_modules", "build_output", 2),
                ("apps/web/.next", "build_output", 1),
                (".env", "env", 1),
                ("config/.env.production", "env", 1),
                ("server.pem", "sensitive", 1),
            ]
        );
    }

    #[test]
    fn items_and_rules() {
        assert!(valid_item("../x").is_err());
        assert!(valid_item("/etc/passwd").is_err());
        assert!(valid_item("C:/x").is_err());
        assert!(valid_item("-rf").is_err());
        assert!(valid_item(".gitignore").is_err());
        assert!(valid_item(".git/config").is_err());
        assert_eq!(valid_item("node_modules/").unwrap(), "node_modules");
        assert_eq!(valid_item(r"src\secret.txt").unwrap(), "src/secret.txt");
        assert_eq!(rule_for("node_modules", true), "node_modules/");
        assert_eq!(rule_for("apps/web/.next", true), ".next/");
        assert_eq!(rule_for("config/.env.local", false), ".env.local");
        assert_eq!(rule_for("test-secret.txt", false), "/test-secret.txt");
        assert_eq!(rule_for("docs/private", true), "/docs/private/");
    }
}
