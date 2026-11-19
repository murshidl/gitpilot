use std::fs;
use std::path::Path;

use anyhow::{Result, bail};

use crate::process;
use crate::ui::{ChildPurpose, Event, Ui, UiExt};

pub const DEFAULT_IGNORE: &str = r#"# GitPilot baseline: review all tracked files before upload
.env
.env.*
!.env.example
node_modules/
.next/
.vercel/
dist/
build/
__pycache__/
.venv/
/target/
*.pem
*.key
*.p12
*.pfx
*.kdbx
.DS_Store
Thumbs.db
"#;

pub fn ensure_ignore(project: &Path) -> Result<()> {
    let file = project.join(".gitignore");
    if !file.exists() {
        fs::write(file, DEFAULT_IGNORE)?;
    }
    Ok(())
}

/// Screen filenames, `git add -A`, report the staged files, then re-check every tracked
/// file (sensitive names, size limits). Returns the staged file list.
pub fn stage_and_review(ui: &dyn Ui, project: &Path) -> Result<Vec<String>> {
    // Inspect already-tracked + visible untracked file names BEFORE staging.
    // `git ls-files` with --others/--exclude-standard does not include ignored files.
    let candidates = process::output(
        "git",
        &[
            "ls-files",
            "--cached",
            "--others",
            "--exclude-standard",
            "-z",
        ],
        Some(project),
    )?;
    if !candidates.status.success() {
        bail!("Could not check files before staging");
    }
    for item in candidates
        .stdout
        .split(|b| *b == 0)
        .filter(|s| !s.is_empty())
    {
        let filename = String::from_utf8_lossy(item).to_string();
        if unsafe_filename(&filename) {
            bail!(
                "Sensitive-looking file detected before staging: {filename}. Exclude and review it before publishing."
            );
        }
    }
    process::interactive(ui, ChildPurpose::Git, "git", &["add", "-A"], Some(project))?;
    let staged = process::capture("git", &["diff", "--cached", "--name-only"], Some(project))?;
    let files: Vec<String> = staged
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(str::to_owned)
        .collect();
    ui.event(Event::StagedFiles {
        files: files.clone(),
    });
    // Check ALL tracked filenames, not only newly staged files.
    // This is a safety screen, NOT a substitute for secret scanning / history review.
    let raw = process::output("git", &["ls-files", "-z"], Some(project))?;
    if !raw.status.success() {
        bail!("Could not inspect tracked files");
    }
    for item in raw.stdout.split(|b| *b == 0).filter(|s| !s.is_empty()) {
        let rel = String::from_utf8_lossy(item).to_string();
        if unsafe_filename(&rel) {
            bail!(
                "Potential sensitive file is tracked: {rel}. Untrack it and clean history before publishing."
            );
        }
        let file = project.join(&rel);
        if let Ok(meta) = fs::metadata(&file) {
            if meta.len() > 100 * 1024 * 1024 {
                bail!(
                    "File exceeds GitHub's regular Git 100 MiB limit: {rel}. Use Git LFS or another store."
                );
            }
            if meta.len() > 50 * 1024 * 1024 {
                ui.warn(format!("large tracked file (over 50 MiB): {rel}"));
            }
        }
    }
    ui.info(
        "\nReview staged files and Git history for credentials, private data, and unwanted uploads.",
    );
    Ok(files)
}

pub(crate) fn unsafe_filename(name: &str) -> bool {
    let normalized = name.replace('\\', "/").to_ascii_lowercase();
    normalized.split('/').any(|segment| {
        segment == ".env"
            || (segment.starts_with(".env.") && segment != ".env.example")
            || matches!(
                segment,
                "id_rsa" | "id_ed25519" | "credentials.json" | "secrets.json"
            )
            || segment.ends_with(".pem")
            || segment.ends_with(".key")
            || segment.ends_with(".p12")
            || segment.ends_with(".pfx")
            || segment.ends_with(".kdbx")
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn screens_sensitive_filenames() {
        assert!(unsafe_filename("foo/.env.production"));
        assert!(unsafe_filename("foo\\secrets.json"));
        assert!(unsafe_filename("certificate.pem"));
        assert!(!unsafe_filename("foo/.env.example"));
        assert!(!unsafe_filename("src/main.rs"));
    }
}
