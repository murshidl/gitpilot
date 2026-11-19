//! Open projects in a code editor (VS Code / Cursor), the file manager, or the browser.
//!
//! Every launcher builds an argument array; nothing is passed through a shell string.
//! On Windows the editors are `.cmd` shims, which Rust starts through `cmd.exe` with its
//! own batch-argument escaping (and rejects arguments it cannot escape safely).

use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::process;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EditorKind {
    VsCode,
    Cursor,
}

impl EditorKind {
    pub const ALL: [EditorKind; 2] = [EditorKind::VsCode, EditorKind::Cursor];

    pub fn label(self) -> &'static str {
        match self {
            EditorKind::VsCode => "VS Code",
            EditorKind::Cursor => "Cursor",
        }
    }

    /// Launcher file names searched on PATH.
    fn launcher_names(self) -> &'static [&'static str] {
        match (self, cfg!(windows)) {
            (EditorKind::VsCode, true) => &["code.cmd"],
            (EditorKind::VsCode, false) => &["code"],
            (EditorKind::Cursor, true) => &["cursor.cmd"],
            (EditorKind::Cursor, false) => &["cursor"],
        }
    }

    /// Default install locations, used when the launcher is not on PATH (a GUI app may
    /// start with a shorter PATH than a terminal).
    fn well_known(self) -> Vec<PathBuf> {
        let mut out = Vec::new();
        if cfg!(windows) {
            let local = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
            let program_files = std::env::var_os("ProgramFiles").map(PathBuf::from);
            match self {
                EditorKind::VsCode => {
                    if let Some(local) = &local {
                        out.push(local.join(r"Programs\Microsoft VS Code\bin\code.cmd"));
                    }
                    if let Some(pf) = &program_files {
                        out.push(pf.join(r"Microsoft VS Code\bin\code.cmd"));
                    }
                }
                EditorKind::Cursor => {
                    if let Some(local) = &local {
                        out.push(local.join(r"Programs\cursor\resources\app\bin\cursor.cmd"));
                    }
                }
            }
        } else if cfg!(target_os = "macos") {
            out.push(PathBuf::from(match self {
                EditorKind::VsCode => {
                    "/Applications/Visual Studio Code.app/Contents/Resources/app/bin/code"
                }
                EditorKind::Cursor => "/Applications/Cursor.app/Contents/Resources/app/bin/cursor",
            }));
        }
        out
    }
}

/// An installed editor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Editor {
    pub kind: EditorKind,
    pub name: &'static str,
    /// Launcher (`code.cmd`, `cursor`, ...).
    pub program: PathBuf,
}

/// Installed editors, VS Code first.
pub fn detect() -> Vec<Editor> {
    let path_dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default();
    EditorKind::ALL
        .into_iter()
        .filter_map(|kind| {
            find_launcher(kind, &path_dirs, &kind.well_known()).map(|program| Editor {
                kind,
                name: kind.label(),
                program,
            })
        })
        .collect()
}

/// The installed editor of `kind`, or the first installed one when `kind` is `None`.
pub fn find(kind: Option<EditorKind>) -> Result<Editor> {
    let editors = detect();
    match kind {
        Some(kind) => editors
            .into_iter()
            .find(|e| e.kind == kind)
            .with_context(|| {
                format!(
                    "{} not found. Install it and enable its shell command ('{}' on PATH).",
                    kind.label(),
                    kind.launcher_names()[0]
                )
            }),
        None => editors
            .into_iter()
            .next()
            .context("No code editor found. Install VS Code (or Cursor) and add 'code' to PATH."),
    }
}

/// First launcher of `kind` in `path_dirs`, then in `well_known`. Cursor ships `code`
/// shims in its own bin folder; those are not VS Code.
fn find_launcher(
    kind: EditorKind,
    path_dirs: &[PathBuf],
    well_known: &[PathBuf],
) -> Option<PathBuf> {
    let is_cursor_dir = |p: &Path| p.to_string_lossy().to_ascii_lowercase().contains("cursor");
    let candidates = path_dirs
        .iter()
        .flat_map(|dir| kind.launcher_names().iter().map(move |name| dir.join(name)))
        .chain(well_known.iter().cloned());
    candidates
        .filter(|p| kind != EditorKind::VsCode || !is_cursor_dir(p))
        .find(|p| p.is_file())
}

/// A file inside `project`, given relative to it (as scanners report findings). Rejects
/// absolute paths and `..`, and anything that resolves outside the project.
pub fn resolve_in_project(project: &Path, file: &Path) -> Result<PathBuf> {
    if file.as_os_str().is_empty() {
        bail!("Empty file path");
    }
    if file.is_absolute()
        || file
            .components()
            .any(|c| !matches!(c, Component::Normal(_) | Component::CurDir))
    {
        bail!(
            "File path must be relative to the project: {}",
            file.display()
        );
    }
    let project = dunce::canonicalize(project)
        .with_context(|| format!("No such directory: {}", project.display()))?;
    let joined = project.join(file);
    let resolved = if joined.exists() {
        dunce::canonicalize(&joined)?
    } else {
        joined
    };
    if !resolved.starts_with(&project) {
        bail!("File is outside the project: {}", file.display());
    }
    Ok(resolved)
}

/// Editor arguments: `<project>` or `<project> --goto <file>[:<line>]`.
/// `file` must already be absolute (see [`resolve_in_project`]).
pub fn open_args(project: &Path, file: Option<&Path>, line: Option<u32>) -> Vec<OsString> {
    let mut args = vec![project.as_os_str().to_owned()];
    if let Some(file) = file {
        let mut target = file.as_os_str().to_owned();
        if let Some(line) = line.filter(|l| *l > 0) {
            target.push(format!(":{line}"));
        }
        args.push("--goto".into());
        args.push(target);
    }
    args
}

/// Open `project` (and optionally `file` at `line`, relative to the project) in `editor`.
pub fn open(editor: &Editor, project: &Path, file: Option<&Path>, line: Option<u32>) -> Result<()> {
    let project = dunce::canonicalize(project)
        .with_context(|| format!("No such directory: {}", project.display()))?;
    let file = file.map(|f| resolve_in_project(&project, f)).transpose()?;
    let args = open_args(&project, file.as_deref(), line);
    spawn_detached(&editor.program, &args)
        .with_context(|| format!("Could not start {}", editor.name))
}

/// Show a folder in Explorer / Finder / the desktop's file manager.
pub fn open_folder(path: &Path) -> Result<()> {
    let path = dunce::canonicalize(path)
        .with_context(|| format!("No such directory: {}", path.display()))?;
    if !path.is_dir() {
        bail!("Not a directory: {}", path.display());
    }
    let program = if cfg!(windows) {
        "explorer.exe"
    } else if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    spawn_detached(Path::new(program), &[path.into_os_string()])
}

/// Only plain `https://` URLs without whitespace, quotes or control characters.
pub fn validate_url(url: &str) -> Result<()> {
    let rest = url
        .strip_prefix("https://")
        .context("Only https:// URLs can be opened")?;
    let host = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if host.is_empty()
        || url.len() > 2048
        || url.chars().any(|c| {
            c.is_whitespace()
                || c.is_control()
                || matches!(c, '"' | '\'' | '<' | '>' | '`' | '^' | '|')
        })
    {
        bail!("Refusing to open URL: {url}");
    }
    Ok(())
}

/// Host of an `https://` URL (lower case, without port).
pub fn url_host(url: &str) -> Option<String> {
    let rest = url.strip_prefix("https://")?;
    let authority = rest.split(['/', '?', '#']).next()?;
    if authority.contains('@') {
        return None;
    }
    Some(authority.split(':').next()?.to_ascii_lowercase())
}

/// Arguments that open a URL in the default browser.
fn url_launcher(url: &str) -> (&'static str, Vec<OsString>) {
    if cfg!(windows) {
        // Not explorer.exe: it splits its command line at commas.
        (
            "rundll32.exe",
            vec!["url.dll,FileProtocolHandler".into(), url.into()],
        )
    } else if cfg!(target_os = "macos") {
        ("open", vec![url.into()])
    } else {
        ("xdg-open", vec![url.into()])
    }
}

/// Open an `https://` URL in the default browser.
pub fn open_url(url: &str) -> Result<()> {
    validate_url(url)?;
    let (program, args) = url_launcher(url);
    spawn_detached(Path::new(program), &args)
}

/// Start a launcher without waiting for it (reaped on a helper thread).
fn spawn_detached(program: &Path, args: &[OsString]) -> Result<()> {
    let mut child = process::command(program)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .with_context(|| format!("Could not start {}", program.display()))?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn goto_arguments_are_an_array_not_a_shell_string() {
        let project = Path::new("/work/my project");
        let file = Path::new("/work/my project/src/main.rs");
        assert_eq!(
            open_args(project, None, None),
            vec![OsString::from("/work/my project")]
        );
        assert_eq!(
            open_args(project, Some(file), Some(12)),
            vec![
                OsString::from("/work/my project"),
                OsString::from("--goto"),
                OsString::from("/work/my project/src/main.rs:12"),
            ]
        );
        assert_eq!(
            open_args(project, Some(file), Some(0))[2],
            OsString::from("/work/my project/src/main.rs")
        );
    }

    #[test]
    fn files_must_stay_inside_the_project() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir(temp.path().join("src")).unwrap();
        std::fs::write(temp.path().join("src/app.py"), "x").unwrap();
        let root = dunce::canonicalize(temp.path()).unwrap();
        assert_eq!(
            resolve_in_project(temp.path(), Path::new("src/app.py")).unwrap(),
            root.join("src").join("app.py")
        );
        assert!(resolve_in_project(temp.path(), Path::new("../x")).is_err());
        assert!(resolve_in_project(temp.path(), Path::new("src/../../x")).is_err());
        assert!(resolve_in_project(temp.path(), &root.join("src/app.py")).is_err());
        assert!(resolve_in_project(temp.path(), Path::new("")).is_err());
        // Not yet existing files (e.g. deleted since the scan) still resolve inside.
        assert!(resolve_in_project(temp.path(), Path::new("gone.txt")).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_out_of_the_project_are_rejected() {
        let outside = tempfile::tempdir().unwrap();
        let temp = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), temp.path().join("link")).unwrap();
        assert!(resolve_in_project(temp.path(), Path::new("link")).is_err());
    }

    #[test]
    fn detects_launchers_and_skips_cursor_code_shims() {
        let temp = tempfile::tempdir().unwrap();
        let cursor_bin = temp.path().join("cursor").join("bin");
        let vscode_bin = temp.path().join("Microsoft VS Code").join("bin");
        std::fs::create_dir_all(&cursor_bin).unwrap();
        std::fs::create_dir_all(&vscode_bin).unwrap();
        for name in EditorKind::VsCode
            .launcher_names()
            .iter()
            .chain(EditorKind::Cursor.launcher_names())
        {
            std::fs::write(cursor_bin.join(name), "").unwrap();
        }
        let dirs = vec![cursor_bin.clone()];
        assert_eq!(find_launcher(EditorKind::VsCode, &dirs, &[]), None);
        assert_eq!(
            find_launcher(EditorKind::Cursor, &dirs, &[]),
            Some(cursor_bin.join(EditorKind::Cursor.launcher_names()[0]))
        );
        let code = vscode_bin.join(EditorKind::VsCode.launcher_names()[0]);
        std::fs::write(&code, "").unwrap();
        assert_eq!(
            find_launcher(EditorKind::VsCode, &dirs, std::slice::from_ref(&code)),
            Some(code)
        );
    }

    #[test]
    fn only_plain_https_urls_open() {
        assert!(validate_url("https://github.com/o/r/actions/runs/1").is_ok());
        assert!(validate_url("http://github.com").is_err());
        assert!(validate_url("file:///etc/passwd").is_err());
        assert!(validate_url("https://").is_err());
        assert!(validate_url("https://github.com/a b").is_err());
        assert!(validate_url("https://github.com/\"&calc").is_err());
        assert_eq!(
            url_host("https://GitHub.com:443/x").as_deref(),
            Some("github.com")
        );
        assert_eq!(url_host("https://evil@github.com/x"), None);
        let (program, args) = url_launcher("https://github.com/o/r");
        assert!(!program.is_empty());
        assert_eq!(
            args.last().unwrap(),
            &OsString::from("https://github.com/o/r")
        );
    }
}
