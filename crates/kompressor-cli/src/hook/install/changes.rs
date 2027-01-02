//! Undo earlier writes when a later step of install or uninstall fails.
//! In particular, reinstall removes the old registration before adding the new one.

use super::*;
use crate::wrap::paths;

#[derive(Default)]
pub(super) struct Changes {
    undo: Vec<(PathBuf, Option<String>, bool)>,
}

impl Changes {
    pub(super) fn run(action: impl FnOnce(&mut Self) -> CliResult) -> CliResult {
        let mut changes = Self::default();
        let result = action(&mut changes);
        if result.is_err() {
            for (path, before, private) in changes.undo.into_iter().rev() {
                let restored = match before {
                    Some(text) if private => paths::write_private(&path, &text),
                    Some(text) => paths::replace(&path, &text),
                    None => std::fs::remove_file(&path),
                };
                if let Err(error) = restored {
                    eprintln!("kompressor: could not restore {}: {error}", path.display());
                }
            }
        }
        result
    }

    pub(super) fn write(&mut self, path: &Path, text: &str) -> CliResult {
        self.change(path, false, || {
            paths::replace(path, text)
                .map_err(|e| CliError::runtime(&format!("could not write {}", path.display()), e))
        })
    }

    pub(super) fn delete(&mut self, path: &Path, private: bool) -> CliResult {
        if !path
            .try_exists()
            .map_err(|e| CliError::runtime(&path.display().to_string(), e))?
        {
            return Ok(());
        }
        self.change(path, private, || {
            std::fs::remove_file(path)
                .map_err(|e| CliError::runtime(&format!("could not remove {}", path.display()), e))
        })
    }

    pub(super) fn change(
        &mut self,
        path: &Path,
        private: bool,
        action: impl FnOnce() -> CliResult,
    ) -> CliResult {
        let before = read_text(path)?;
        action()?;
        self.undo.push((path.to_owned(), before, private));
        Ok(())
    }
}
