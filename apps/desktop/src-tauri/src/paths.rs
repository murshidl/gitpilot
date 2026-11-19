//! Every path that arrives from the web view is canonicalized and must be one of the
//! projects GitPilot knows (workspace `Private/` + `Public/` folders and registered
//! projects). Nothing else on disk can be targeted by an app command.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use gitpilot_core::project;

/// Canonical paths of all workspace + registered projects.
pub fn known_projects() -> Result<Vec<PathBuf>> {
    Ok(project::all()?
        .into_values()
        .filter_map(|p| dunce::canonicalize(p).ok())
        .collect())
}

/// `raw` canonicalized, if it is one of `known`.
pub fn validate_in(raw: &str, known: &[PathBuf]) -> Result<PathBuf> {
    let raw = raw.trim();
    if raw.is_empty() || raw.contains('\0') {
        bail!("Invalid project path");
    }
    let path =
        dunce::canonicalize(Path::new(raw)).with_context(|| format!("No such directory: {raw}"))?;
    if !path.is_dir() {
        bail!("Not a directory: {}", path.display());
    }
    if !known.iter().any(|k| k == &path) {
        bail!(
            "Not a GitPilot project: {}. Add it on the Projects screen first.",
            path.display()
        );
    }
    Ok(path)
}

/// Validate against the current workspace + registry.
pub fn validate_project(raw: &str) -> Result<PathBuf> {
    validate_in(raw, &known_projects()?)
}

/// A folder picked in the native "Add folder" dialog (not yet registered).
pub fn validate_new_folder(raw: &str) -> Result<PathBuf> {
    let raw = raw.trim();
    if raw.is_empty() || raw.contains('\0') {
        bail!("Invalid folder path");
    }
    let path =
        dunce::canonicalize(Path::new(raw)).with_context(|| format!("No such directory: {raw}"))?;
    if !path.is_dir() {
        bail!("Not a directory: {}", path.display());
    }
    if path.parent().is_none() {
        bail!("Refusing to register a drive or filesystem root");
    }
    Ok(path)
}

/// Relative file path of a finding (as scanners report it) or `None`.
pub fn validate_file_arg(file: Option<&str>) -> Result<Option<PathBuf>> {
    match file.map(str::trim) {
        None | Some("") => Ok(None),
        Some(f) if f.contains('\0') || f.len() > 4096 => bail!("Invalid file path"),
        Some(f) => Ok(Some(PathBuf::from(f.replace('\\', "/")))),
    }
}

/// `https://github.com/OWNER/REPO` for a GitHub origin URL (https, ssh or scp form).
pub fn github_web_url(origin: &str) -> Option<String> {
    let url = origin.trim().trim_end_matches('/');
    let rest = url
        .strip_prefix("https://github.com/")
        .or_else(|| url.strip_prefix("git@github.com:"))
        .or_else(|| url.strip_prefix("ssh://git@github.com/"))?;
    let rest = rest.trim_end_matches(".git");
    let mut parts = rest.split('/');
    let (owner, repo) = (parts.next()?, parts.next()?);
    let ok = |s: &str| {
        !s.is_empty()
            && s != "."
            && s != ".."
            && s.bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
    };
    if parts.next().is_some() || !ok(owner) || !ok(repo) {
        return None;
    }
    Some(format!("https://github.com/{owner}/{repo}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_known_projects_pass() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let known = vec![dunce::canonicalize(a.path()).unwrap()];
        let ok = validate_in(&a.path().display().to_string(), &known).unwrap();
        assert_eq!(ok, known[0]);
        assert!(validate_in(&b.path().display().to_string(), &known).is_err());
        assert!(validate_in("", &known).is_err());
        assert!(validate_in("does/not/exist", &known).is_err());
        // Traversal that lands outside the known project is refused...
        let sneaky = a.path().join("..").join(b.path().file_name().unwrap());
        assert!(validate_in(&sneaky.display().to_string(), &known).is_err());
        // ...and a file inside it is not a project.
        std::fs::write(a.path().join("f.txt"), "x").unwrap();
        assert!(validate_in(&a.path().join("f.txt").display().to_string(), &known).is_err());
        // A subfolder of a project is not the project.
        std::fs::create_dir(a.path().join("sub")).unwrap();
        assert!(validate_in(&a.path().join("sub").display().to_string(), &known).is_err());
        // Equivalent spellings canonicalize to the project.
        let dotted = a.path().join("sub").join("..");
        assert_eq!(
            validate_in(&dotted.display().to_string(), &known).unwrap(),
            known[0]
        );
    }

    #[test]
    fn new_folders_must_exist_and_not_be_a_root() {
        let a = tempfile::tempdir().unwrap();
        assert!(validate_new_folder(&a.path().display().to_string()).is_ok());
        assert!(validate_new_folder("/").is_err());
        assert!(validate_new_folder("").is_err());
    }

    #[test]
    fn file_args_are_relative_strings() {
        assert_eq!(validate_file_arg(None).unwrap(), None);
        assert_eq!(validate_file_arg(Some(" ")).unwrap(), None);
        assert_eq!(
            validate_file_arg(Some(r"src\app.py")).unwrap(),
            Some(PathBuf::from("src/app.py"))
        );
        assert!(validate_file_arg(Some("a\0b")).is_err());
    }

    #[test]
    fn github_urls_from_origins() {
        let want = Some("https://github.com/murshidl/gitpilot-ci-demo".to_owned());
        assert_eq!(
            github_web_url("https://github.com/murshidl/gitpilot-ci-demo.git"),
            want
        );
        assert_eq!(
            github_web_url("git@github.com:murshidl/gitpilot-ci-demo.git"),
            want
        );
        assert_eq!(
            github_web_url("ssh://git@github.com/murshidl/gitpilot-ci-demo"),
            want
        );
        assert_eq!(github_web_url("https://gitlab.com/a/b"), None);
        assert_eq!(github_web_url("https://github.com/a/b/c"), None);
        assert_eq!(github_web_url("https://github.com/a/../b"), None);
        assert_eq!(github_web_url("https://github.com/a/b?x=1"), None);
    }
}
