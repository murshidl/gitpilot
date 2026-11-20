use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::auth;
use crate::config;
use crate::process;
use crate::types::Visibility;
use crate::ui::{ChildPurpose, Ui};
use crate::util;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ProjectKind {
    Rust,
    Node,
    Python,
    Go,
    Dotnet,
    Static,
    Docker,
    /// Nothing to build (documents, design files): security-only pipeline. Never
    /// detected automatically; chosen by import / pipeline init for unknown folders.
    Other,
}

impl std::fmt::Display for ProjectKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let name = match self {
            Self::Rust => "Rust",
            Self::Node => "Node.js / web",
            Self::Python => "Python",
            Self::Go => "Go",
            Self::Dotnet => ".NET",
            Self::Static => "Static HTML",
            Self::Docker => "Docker",
            Self::Other => "Other (security scan only)",
        };
        write!(f, "{name}")
    }
}

pub fn detect(path: &Path) -> Result<ProjectKind> {
    if path.join("Cargo.toml").is_file() {
        return Ok(ProjectKind::Rust);
    }
    if path.join("package.json").is_file() {
        return Ok(ProjectKind::Node);
    }
    if path.join("pyproject.toml").is_file() || path.join("requirements.txt").is_file() {
        return Ok(ProjectKind::Python);
    }
    if path.join("go.mod").is_file() {
        return Ok(ProjectKind::Go);
    }
    let files = fs::read_dir(path)?;
    for file in files {
        let path = file?.path();
        if matches!(
            path.extension().and_then(|s| s.to_str()),
            Some("sln" | "slnx" | "csproj" | "fsproj")
        ) {
            return Ok(ProjectKind::Dotnet);
        }
    }
    if path.join("index.html").is_file() {
        return Ok(ProjectKind::Static);
    }
    if path.join("Dockerfile").is_file() {
        return Ok(ProjectKind::Docker);
    }
    bail!(
        "Could not detect project technology in {}. Add a supported manifest (see README).",
        path.display()
    )
}

fn directory_for(root: &Path, visibility: Visibility) -> PathBuf {
    match visibility {
        Visibility::Private => root.join("Private"),
        Visibility::Public => root.join("Public"),
    }
}

/// Create `Private/` and `Public/` under the configured root. Returns the root.
pub fn initialize_workspace() -> Result<PathBuf> {
    let config = config::load()?;
    for v in [Visibility::Private, Visibility::Public] {
        fs::create_dir_all(directory_for(&config.project_root, v))?;
    }
    Ok(config.project_root)
}

pub fn infer_visibility(path: &Path, config: &config::AppConfig) -> Visibility {
    let root = match dunce::canonicalize(&config.project_root) {
        Ok(path) => path,
        Err(_) => return config.default_visibility,
    };
    if path.starts_with(root.join("Public")) {
        Visibility::Public
    } else if path.starts_with(root.join("Private")) {
        Visibility::Private
    } else {
        config.default_visibility
    }
}

pub fn new_local(name: &str, visibility: Visibility) -> Result<PathBuf> {
    util::valid_name(name)?;
    let app = config::load()?;
    let folder = directory_for(&app.project_root, visibility).join(name);
    if folder.exists() {
        bail!("Project already exists: {}", folder.display());
    }
    fs::create_dir_all(&folder)?;
    fs::write(
        folder.join("README.md"),
        format!("# {name}\n\nCreated with GitPilot.\n"),
    )?;
    fs::write(folder.join(".gitignore"), crate::security::DEFAULT_IGNORE)?;
    // LF in the repository on every OS (avoids CRLF churn in workflows and scripts).
    fs::write(
        folder.join(".gitattributes"),
        "* text=auto eol=lf\n*.bat text eol=crlf\n*.cmd text eol=crlf\n*.ps1 text eol=crlf\n",
    )?;
    Ok(folder)
}

/// Register an existing folder. Returns `(name, canonical path)`.
pub fn register(path: &Path) -> Result<(String, PathBuf)> {
    let path = util::project_path(Some(path.to_path_buf()))?;
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .context("Invalid directory name")?;
    util::valid_name(name)?;
    let mut app = config::load()?;
    app.registered_projects
        .insert(name.to_owned(), path.clone());
    config::save(&app)?;
    Ok((name.to_owned(), path))
}

/// Forget a registered project (the folder itself is not touched). Accepts the
/// registered name or its path.
pub fn unregister(name_or_path: &str) -> Result<String> {
    let mut app = config::load()?;
    let wanted = dunce::canonicalize(name_or_path).ok();
    let key = app
        .registered_projects
        .iter()
        .find(|(name, path)| {
            name.as_str() == name_or_path
                || wanted
                    .as_ref()
                    .is_some_and(|w| dunce::canonicalize(path).ok().as_ref() == Some(w))
                || path.to_string_lossy() == name_or_path
        })
        .map(|(name, _)| name.clone())
        .with_context(|| format!("{name_or_path} is not a registered project"))?;
    app.registered_projects.remove(&key);
    config::save(&app)?;
    Ok(key)
}

pub fn all() -> Result<BTreeMap<String, PathBuf>> {
    let config = config::load()?;
    let mut output = BTreeMap::new();
    for visibility in [Visibility::Private, Visibility::Public] {
        let dir = directory_for(&config.project_root, visibility);
        if dir.is_dir() {
            for entry in fs::read_dir(&dir)? {
                let entry = entry?;
                if entry.path().is_dir() {
                    let label = format!("{}/{}", visibility, entry.file_name().to_string_lossy());
                    output.insert(label, entry.path());
                }
            }
        }
    }
    for (name, path) in config.registered_projects {
        output.insert(format!("registered/{name}"), path);
    }
    Ok(output)
}

/// A project found in the workspace or the registry.
#[derive(Debug, Clone, Serialize)]
pub struct ProjectEntry {
    /// "Private/name", "Public/name" or "registered/name".
    pub label: String,
    pub path: PathBuf,
    /// `None` when no supported manifest was found ("Unknown / documents").
    pub kind: Option<ProjectKind>,
}

pub fn list() -> Result<Vec<ProjectEntry>> {
    Ok(all()?
        .into_iter()
        .map(|(label, path)| {
            let kind = detect(&path).ok();
            ProjectEntry { label, path, kind }
        })
        .collect())
}

/// Clone `OWNER/NAME` into Private/ or Public/ (by its GitHub visibility).
/// Returns the destination folder.
pub fn clone_remote(ui: &dyn Ui, repo: &str) -> Result<PathBuf> {
    auth::require()?;
    let data = process::capture(
        "gh",
        &["repo", "view", repo, "--json", "name,isPrivate"],
        None,
    )?;
    let value: serde_json::Value = serde_json::from_str(&data)?;
    let name = value["name"]
        .as_str()
        .context("Invalid GitHub repository metadata")?;
    let private = value["isPrivate"]
        .as_bool()
        .context("Missing visibility metadata")?;
    util::valid_name(name)?;
    let visibility = if private {
        Visibility::Private
    } else {
        Visibility::Public
    };
    let cfg = config::load()?;
    let destination = directory_for(&cfg.project_root, visibility).join(name);
    if destination.exists() {
        bail!("Destination already exists: {}", destination.display());
    }
    fs::create_dir_all(destination.parent().context("Invalid clone destination")?)?;
    let dest_arg = destination.to_string_lossy().into_owned();
    process::interactive(
        ui,
        ChildPurpose::GitHub,
        "gh",
        &["repo", "clone", repo, &dest_arg],
        None,
    )?;
    Ok(destination)
}

/// `gitpilot project detect`.
#[derive(Debug, Clone, Serialize)]
pub struct ProjectInfo {
    pub path: PathBuf,
    pub kind: ProjectKind,
    pub suggested_visibility: Visibility,
    pub has_pipeline_config: bool,
}

pub fn describe(path: &Path) -> Result<ProjectInfo> {
    let path = util::project_path(Some(path.to_path_buf()))?;
    let kind = detect(&path)?;
    let app = config::load()?;
    Ok(ProjectInfo {
        suggested_visibility: infer_visibility(&path, &app),
        has_pipeline_config: path.join("gitpilot.toml").exists(),
        kind,
        path,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn detects_rust() {
        let temp = tempfile::tempdir().unwrap();
        fs::write(temp.path().join("Cargo.toml"), "[package]\nname='x'\n").unwrap();
        assert_eq!(detect(temp.path()).unwrap(), ProjectKind::Rust);
    }
    #[test]
    fn detects_static_html() {
        let temp = tempfile::tempdir().unwrap();
        fs::write(temp.path().join("index.html"), "hello").unwrap();
        assert_eq!(detect(temp.path()).unwrap(), ProjectKind::Static);
    }
}
