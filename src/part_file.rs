//! Atomic publication of output archives.
//!
//! An archive is written to a `.part` file next to its output path and
//! renamed into place only once it is complete, so a failed run never
//! destroys a pre-existing file at the output path. The `.part` file lives in
//! the output's directory so the rename stays on one filesystem.
//!
//! The finished file is synced to disk before the rename, so a crash right
//! after publication cannot leave a truncated archive in place of a good
//! previous one. When the output replaces an existing regular file, the new
//! file takes over that file's permission bits.
//!
//! An output path that is a symlink is resolved first ([`resolve_symlinks`]),
//! so the link stays in place and the file it points to is replaced, as a
//! direct write through the link would.

use anyhow::Context;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

enum OpenError {
    /// A file with the chosen name is already there.
    Exists(PathBuf),
    Failed(anyhow::Error),
}

impl OpenError {
    fn into_anyhow(self) -> anyhow::Error {
        match self {
            OpenError::Exists(path) => anyhow::anyhow!(
                "failed to create temporary file '{}': it already exists",
                path.display()
            ),
            OpenError::Failed(e) => e,
        }
    }
}

/// The in-progress `.part` file for an output path. It is deleted on drop
/// unless [`PartFile::persist`] renamed it into place.
pub(crate) struct PartFile {
    path: Option<PathBuf>,
}

impl PartFile {
    /// Create `<output>.part`, replacing any leftover one, and return it with
    /// its open file.
    ///
    /// A plain file is used instead of `tempfile::NamedTempFile` so a new
    /// output's permissions follow the umask rather than being 0600. When
    /// `output` is an existing regular file, its permission bits are applied
    /// to the `.part` file before any data is written, so replacing a
    /// restricted archive does not widen its access. `output` must already be
    /// resolved through [`resolve_symlinks`], so the bits come from the file
    /// that is actually replaced.
    pub(crate) fn create(output: &Path) -> anyhow::Result<(Self, File)> {
        let mut name = output
            .file_name()
            .ok_or_else(|| anyhow::anyhow!("output path '{}' has no file name", output.display()))?
            .to_os_string();
        name.push(".part");
        let path = output.with_file_name(name);
        // A `.part` file left by an interrupted run may be read-only (it
        // inherits the mode of the output it was meant to replace) or a
        // symlink. It is removed rather than reopened, so it can neither block
        // this run nor redirect the write to another file.
        match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(anyhow::anyhow!(
                    "failed to remove leftover temporary file '{}': {e}",
                    path.display()
                ));
            }
        }
        Self::open_new(path, output).map_err(OpenError::into_anyhow)
    }

    /// Create a `.part` file with a name unique within the directory of `output`
    /// and return it with its open file. Unlike [`PartFile::create`] it never
    /// removes or reuses an existing file, so an unrelated file that happens
    /// to carry the same name is left alone. The name does not depend on
    /// `output`'s file name, so it cannot exceed the file system's name length
    /// limit. Permissions are handled as in [`PartFile::create`].
    pub(crate) fn create_unique(output: &Path) -> anyhow::Result<(Self, File)> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        // A name is only retried when another file already has it.
        const MAX_ATTEMPTS: u32 = 1000;
        for _ in 0..MAX_ATTEMPTS {
            let name = format!(
                ".sbk-{}-{}.part",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            );
            let path = output.with_file_name(name);
            match Self::open_new(path, output) {
                Ok(created) => return Ok(created),
                Err(OpenError::Exists(_)) => continue,
                Err(OpenError::Failed(e)) => return Err(e),
            }
        }
        Err(anyhow::anyhow!(
            "failed to find an unused temporary file name next to '{}'",
            output.display()
        ))
    }

    fn open_new(path: PathBuf, output: &Path) -> Result<(Self, File), OpenError> {
        let file = File::options()
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(|e| {
                if e.kind() == std::io::ErrorKind::AlreadyExists {
                    OpenError::Exists(path.clone())
                } else {
                    OpenError::Failed(anyhow::anyhow!(
                        "failed to create temporary file '{}': {e}",
                        path.display()
                    ))
                }
            })?;
        let part = Self { path: Some(path) };
        // On failure `part` is dropped here and removes the `.part` file.
        copy_existing_permissions(output, &file).map_err(OpenError::Failed)?;
        Ok((part, file))
    }

    /// Sync the finished `.part` file to disk, then rename it to `output`,
    /// replacing any file there. The caller must have flushed and closed its
    /// handle to the file. If the sync or the rename fails, the `.part` file
    /// is deleted and `output` is left untouched.
    pub(crate) fn persist(mut self, output: &Path) -> anyhow::Result<()> {
        let Some(path) = self.path.take() else {
            return Ok(());
        };
        if let Err(e) = sync_file(&path) {
            let _ = std::fs::remove_file(&path);
            return Err(anyhow::anyhow!(
                "failed to write '{}' to disk: {e}",
                path.display()
            ));
        }
        if let Err(e) = std::fs::rename(&path, output) {
            let _ = std::fs::remove_file(&path);
            return Err(anyhow::anyhow!(
                "failed to move '{}' into place as '{}': {e}",
                path.display(),
                output.display()
            ));
        }
        sync_parent_directory(output);
        Ok(())
    }
}

/// Flush the file's data and metadata to stable storage. `File::flush` does
/// not do this, and a rename can reach the disk before the file's contents do.
fn sync_file(path: &Path) -> std::io::Result<()> {
    // Unix syncs through a read-only handle, which also works when the file
    // carries a read-only mode copied from the output it replaces.
    #[cfg(unix)]
    let file = File::open(path)?;
    // Windows requires write access to flush a file. Nothing is written and
    // the file is not truncated.
    #[cfg(not(unix))]
    let file = std::fs::OpenOptions::new().write(true).open(path)?;
    file.sync_all()
}

/// Persist the rename itself by syncing the directory that holds `output`.
///
/// This is best effort: the archive is already complete and in place, and
/// not every platform or filesystem can sync a directory, so a failure here
/// is not reported as a failed run.
#[cfg(unix)]
fn sync_parent_directory(output: &Path) {
    let dir = match output.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir,
        _ => Path::new("."),
    };
    if let Ok(dir) = File::open(dir) {
        let _ = dir.sync_all();
    }
}

#[cfg(not(unix))]
fn sync_parent_directory(_output: &Path) {}

/// Give `part` the permission bits of `output` when `output` is an existing
/// regular file. A missing output, or one that is not a regular file, leaves
/// the umask-derived permissions of the new file as they are.
#[cfg(unix)]
fn copy_existing_permissions(output: &Path, part: &File) -> anyhow::Result<()> {
    let Ok(meta) = std::fs::metadata(output) else {
        return Ok(());
    };
    if !meta.is_file() {
        return Ok(());
    }
    part.set_permissions(meta.permissions()).map_err(|e| {
        anyhow::anyhow!(
            "failed to copy the permissions of '{}' to the new archive: {e}",
            output.display()
        )
    })
}

#[cfg(not(unix))]
fn copy_existing_permissions(_output: &Path, _part: &File) -> anyhow::Result<()> {
    Ok(())
}

/// Follow a chain of symlinks starting at `path` to the path it finally
/// names, which may not exist yet (a dangling link). A relative link target
/// is resolved against the directory containing the link, as the operating
/// system does.
pub(crate) fn resolve_symlinks(path: &Path) -> anyhow::Result<PathBuf> {
    // Matches the Linux limit on symlinks followed while resolving one path.
    const MAX_LINKS: usize = 40;
    let mut current = path.to_path_buf();
    for _ in 0..MAX_LINKS {
        match std::fs::symlink_metadata(&current) {
            Ok(meta) if meta.file_type().is_symlink() => {
                let target = std::fs::read_link(&current).with_context(|| {
                    format!("failed to read symbolic link '{}'", current.display())
                })?;
                current = match current.parent() {
                    Some(dir) => dir.join(target),
                    None => target,
                };
            }
            _ => return Ok(current),
        }
    }
    Err(anyhow::anyhow!(
        "output '{}' has too many levels of symbolic links",
        path.display()
    ))
}

impl Drop for PartFile {
    fn drop(&mut self) {
        if let Some(path) = &self.path {
            let _ = std::fs::remove_file(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn names(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }

    #[test]
    fn unique_part_files_next_to_one_output_get_distinct_names() {
        let dir = tempfile::tempdir().unwrap();
        let output = dir.path().join("out.bin");
        let (a, _fa) = PartFile::create_unique(&output).unwrap();
        let (b, _fb) = PartFile::create_unique(&output).unwrap();
        assert_eq!(names(dir.path()).len(), 2);
        drop((a, b));
        assert!(names(dir.path()).is_empty(), "dropping removes the files");
    }

    #[test]
    fn unique_part_file_never_touches_a_file_named_like_the_classic_part_name() {
        let dir = tempfile::tempdir().unwrap();
        let output = dir.path().join("out.bin");
        std::fs::write(dir.path().join("out.bin.part"), b"unrelated").unwrap();
        let (part, mut file) = PartFile::create_unique(&output).unwrap();
        file.write_all(b"data").unwrap();
        drop(file);
        part.persist(&output).unwrap();
        assert_eq!(std::fs::read(&output).unwrap(), b"data");
        assert_eq!(
            std::fs::read(dir.path().join("out.bin.part")).unwrap(),
            b"unrelated"
        );
        assert_eq!(names(dir.path()), ["out.bin", "out.bin.part"]);
    }

    #[test]
    fn unique_part_file_name_does_not_depend_on_the_output_name_length() {
        let dir = tempfile::tempdir().unwrap();
        let output = dir.path().join("n".repeat(250));
        let (part, _file) = PartFile::create_unique(&output).unwrap();
        drop(part);
    }

    #[cfg(unix)]
    #[test]
    fn unique_part_file_takes_the_permissions_of_the_file_it_replaces() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let output = dir.path().join("out.bin");
        std::fs::write(&output, b"old").unwrap();
        std::fs::set_permissions(&output, std::fs::Permissions::from_mode(0o640)).unwrap();
        let (part, mut file) = PartFile::create_unique(&output).unwrap();
        file.write_all(b"new").unwrap();
        drop(file);
        part.persist(&output).unwrap();
        let mode = std::fs::metadata(&output).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o640);
        assert_eq!(std::fs::read(&output).unwrap(), b"new");
    }
}
