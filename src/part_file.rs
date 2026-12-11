//! Atomic publication of output archives.
//!
//! An archive is written to a `.part` file next to its output path and
//! renamed into place only once it is complete, so a failed run never
//! destroys a pre-existing file at the output path. The `.part` file lives in
//! the output's directory so the rename stays on one filesystem.

use std::fs::File;
use std::path::{Path, PathBuf};

/// The in-progress `.part` file for an output path. It is deleted on drop
/// unless [`PartFile::persist`] renamed it into place.
pub(crate) struct PartFile {
    path: Option<PathBuf>,
}

impl PartFile {
    /// Create (or truncate) `<output>.part` and return it with its open file.
    ///
    /// A plain file is used instead of `tempfile::NamedTempFile` so the
    /// archive's permissions follow the umask rather than being 0600.
    pub(crate) fn create(output: &Path) -> anyhow::Result<(Self, File)> {
        let mut name = output
            .file_name()
            .ok_or_else(|| anyhow::anyhow!("output path '{}' has no file name", output.display()))?
            .to_os_string();
        name.push(".part");
        let path = output.with_file_name(name);
        let file = File::create(&path).map_err(|e| {
            anyhow::anyhow!("failed to create temporary file '{}': {e}", path.display())
        })?;
        Ok((Self { path: Some(path) }, file))
    }

    /// Rename the finished `.part` file to `output`, replacing any file there.
    /// The caller must have closed its handle to the file. If the rename
    /// fails, the `.part` file is deleted and `output` is left untouched.
    pub(crate) fn persist(mut self, output: &Path) -> anyhow::Result<()> {
        if let Some(path) = self.path.take()
            && let Err(e) = std::fs::rename(&path, output)
        {
            let _ = std::fs::remove_file(&path);
            return Err(anyhow::anyhow!(
                "failed to move '{}' into place as '{}': {e}",
                path.display(),
                output.display()
            ));
        }
        Ok(())
    }
}

impl Drop for PartFile {
    fn drop(&mut self) {
        if let Some(path) = &self.path {
            let _ = std::fs::remove_file(path);
        }
    }
}
