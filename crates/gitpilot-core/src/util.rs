use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::error::Cancelled;
use crate::ui::{ConfirmKind, Confirmation, Ui};

pub fn project_path(path: Option<PathBuf>) -> Result<PathBuf> {
    let path = match path {
        Some(path) => path,
        None => std::env::current_dir()?,
    };
    // dunce avoids Windows `\\?\` verbatim paths, which git, gh and Docker mishandle.
    let canonical = dunce::canonicalize(&path)
        .with_context(|| format!("No such directory: {}", path.display()))?;
    if !canonical.is_dir() {
        bail!("Not a directory: {}", canonical.display());
    }
    Ok(canonical)
}

pub fn valid_name(name: &str) -> Result<()> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || !name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
    {
        bail!("Invalid name '{name}'. Use letters, numbers, '.', '-' or '_' only.");
    }
    Ok(())
}

/// Ask for confirmation unless `yes` was given. "No" returns [`Cancelled`].
pub fn ask(ui: &dyn Ui, kind: ConfirmKind, question: &str, yes: bool) -> Result<()> {
    if yes {
        return Ok(());
    }
    let accepted = ui.confirm(&Confirmation {
        kind,
        prompt: question.to_owned(),
        default: false,
    });
    if !accepted {
        return Err(Cancelled.into());
    }
    Ok(())
}

pub fn safe_write(path: &Path, content: &str, overwrite: bool) -> Result<()> {
    if path.exists() && !overwrite {
        bail!(
            "File already exists: {} (use --force to replace it)",
            path.display()
        );
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, content).with_context(|| format!("Cannot write {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reject_unsafe_project_names() {
        assert!(valid_name("my-project_1").is_ok());
        assert!(valid_name("../outside").is_err());
        assert!(valid_name("hello world").is_err());
        assert!(valid_name("..").is_err());
    }

    #[test]
    fn ask_skips_prompt_with_yes_and_cancels_on_no() {
        let ui = crate::ui::RecordingUi::answering(false);
        assert!(ask(&ui, ConfirmKind::LocalCi, "Run?", true).is_ok());
        assert!(ui.confirmations().is_empty());
        let err = ask(&ui, ConfirmKind::LocalCi, "Run?", false).unwrap_err();
        assert!(crate::error::find::<Cancelled>(&err).is_some());
        assert_eq!(err.to_string(), "Cancelled: no changes published.");
        assert_eq!(ui.confirmations()[0].prompt, "Run?");
    }
}
