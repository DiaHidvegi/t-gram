//! Confined, verified access to files inside an export directory.
//!
//! Everything the tool reads from an export (HTML/JSON and every media file)
//! goes through [`ExportRoot`]. A tampered export could otherwise reference
//! `../../.ssh/id_rsa`, an absolute path, or a symlink to a private file and
//! have it uploaded to Telegram. Defences:
//!
//! * relative paths are validated syntactically (no `..`, no absolute paths,
//!   no URL schemes, no backslashes, no control characters);
//! * every path component is checked with `lstat` and symlinks are refused;
//! * the final file must be a regular file with a single hard link (a hard
//!   link could alias a file outside the export);
//! * the canonical path must still be inside the canonical export root;
//! * when a file is opened, it is opened with `O_NOFOLLOW` and its device,
//!   inode and size must match what was validated, so a file swapped after
//!   validation is rejected.

use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};

use crate::error::{Error, Result};
use crate::limits::MAX_REL_PATH_BYTES;

/// A validated export directory.
#[derive(Debug, Clone)]
pub struct ExportRoot {
    root: PathBuf,
}

/// A file inside the export that passed all checks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedFile {
    /// The relative path as it was resolved (after optional
    /// percent-decoding).
    pub rel_path: String,
    abs_path: PathBuf,
    /// File size in bytes at validation time.
    pub size: u64,
    identity: FileIdentity,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileIdentity {
    dev: u64,
    ino: u64,
}

#[cfg(unix)]
fn identity(meta: &fs::Metadata) -> FileIdentity {
    use std::os::unix::fs::MetadataExt;
    FileIdentity {
        dev: meta.dev(),
        ino: meta.ino(),
    }
}

#[cfg(not(unix))]
fn identity(_meta: &fs::Metadata) -> FileIdentity {
    FileIdentity { dev: 0, ino: 0 }
}

#[cfg(unix)]
fn hard_link_count(meta: &fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    meta.nlink()
}

#[cfg(not(unix))]
fn hard_link_count(_meta: &fs::Metadata) -> u64 {
    1
}

/// Open for reading without following symlinks: on macOS in any path
/// component (`O_NOFOLLOW_ANY`), elsewhere in the last one (the components
/// were checked individually before). Never blocks on FIFOs.
fn open_no_follow(path: &Path, rel: &str) -> Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(target_os = "macos")]
    let no_follow = libc::O_NOFOLLOW_ANY; // must not be combined with O_NOFOLLOW (EINVAL)
    #[cfg(all(unix, not(target_os = "macos")))]
    let no_follow = libc::O_NOFOLLOW;
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(no_follow | libc::O_CLOEXEC | libc::O_NONBLOCK);
    }
    options.open(path).map_err(|e| {
        #[cfg(unix)]
        if e.raw_os_error() == Some(libc::ELOOP) {
            return Error::unsafe_path(rel, "symbolic link inside export");
        }
        Error::io(
            format!("cannot open {}", crate::sanitize::for_terminal(rel, 200)),
            e,
        )
    })
}

/// Split and validate a relative path coming from an export.
fn checked_components(rel: &str) -> Result<Vec<&str>> {
    if rel.is_empty() {
        return Err(Error::unsafe_path(rel, "empty path"));
    }
    if rel.len() > MAX_REL_PATH_BYTES {
        return Err(Error::unsafe_path(rel, "path too long"));
    }
    if rel.chars().any(|c| c.is_control()) {
        return Err(Error::unsafe_path(rel, "control character in path"));
    }
    if rel.contains('\\') {
        return Err(Error::unsafe_path(rel, "backslash in path"));
    }
    if rel.starts_with('/') {
        return Err(Error::unsafe_path(rel, "absolute path"));
    }
    let components: Vec<&str> = rel.split('/').collect();
    if components.first().is_some_and(|first| first.contains(':')) {
        return Err(Error::unsafe_path(rel, "URL or drive prefix"));
    }
    for component in &components {
        match *component {
            "" => return Err(Error::unsafe_path(rel, "empty path component")),
            "." | ".." => return Err(Error::unsafe_path(rel, "relative traversal")),
            _ => {}
        }
    }
    Ok(components)
}

impl ExportRoot {
    /// Open an export directory chosen by the user.
    ///
    /// The directory itself may be reached through a symlink (the user chose
    /// it); everything *inside* it is held to the strict rules.
    pub fn open(dir: &Path) -> Result<Self> {
        let meta = fs::metadata(dir)
            .map_err(|e| Error::io(format!("cannot access {}", dir.display()), e))?;
        if !meta.is_dir() {
            return Err(Error::NotAnExport(format!(
                "{} is not a directory",
                dir.display()
            )));
        }
        let root = fs::canonicalize(dir)
            .map_err(|e| Error::io(format!("cannot resolve {}", dir.display()), e))?;
        Ok(Self { root })
    }

    /// The canonical export directory.
    pub fn path(&self) -> &Path {
        &self.root
    }

    /// Names of the entries directly inside the export directory (valid UTF-8
    /// names only).
    pub fn top_level_names(&self) -> Result<Vec<String>> {
        let entries =
            fs::read_dir(&self.root).map_err(|e| Error::io("cannot list export directory", e))?;
        let mut names = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|e| Error::io("cannot list export directory", e))?;
            if let Ok(name) = entry.file_name().into_string() {
                names.push(name);
            }
        }
        names.sort();
        Ok(names)
    }

    /// Resolve a relative path referenced by the export.
    ///
    /// Returns `Ok(None)` if the file does not exist (e.g. media that was not
    /// included in the export). Returns an error if the path is unsafe; such
    /// errors indicate a tampered export and must abort the operation.
    ///
    /// If the literal path does not exist and it contains `%`, the
    /// percent-decoded form is tried as well (subject to the same checks).
    pub fn resolve(&self, rel: &str) -> Result<Option<VerifiedFile>> {
        let components = checked_components(rel)?;
        if let Some(found) = self.verify(rel, &components)? {
            return Ok(Some(found));
        }
        if rel.contains('%') {
            if let Ok(decoded) = percent_encoding::percent_decode_str(rel).decode_utf8() {
                let decoded = decoded.into_owned();
                let components = checked_components(&decoded)?;
                return self.verify(&decoded, &components);
            }
        }
        Ok(None)
    }

    fn verify(&self, rel: &str, components: &[&str]) -> Result<Option<VerifiedFile>> {
        let mut path = self.root.clone();
        let last_index = components.len().saturating_sub(1);
        let mut final_meta = None;
        for (index, component) in components.iter().enumerate() {
            path.push(component);
            let meta = match fs::symlink_metadata(&path) {
                Ok(meta) => meta,
                Err(e)
                    if e.kind() == ErrorKind::NotFound || e.kind() == ErrorKind::NotADirectory =>
                {
                    return Ok(None);
                }
                Err(e) => {
                    return Err(Error::io(
                        format!("cannot inspect {}", crate::sanitize::for_terminal(rel, 200)),
                        e,
                    ));
                }
            };
            if meta.file_type().is_symlink() {
                return Err(Error::unsafe_path(rel, "symbolic link inside export"));
            }
            if index < last_index {
                if !meta.is_dir() {
                    return Ok(None);
                }
            } else {
                final_meta = Some(meta);
            }
        }
        let Some(meta) = final_meta else {
            return Ok(None);
        };
        if !meta.file_type().is_file() {
            return Err(Error::unsafe_path(rel, "not a regular file"));
        }
        if hard_link_count(&meta) > 1 {
            return Err(Error::unsafe_path(
                rel,
                "file has multiple hard links (copy the export to a fresh folder)",
            ));
        }
        let canonical =
            fs::canonicalize(&path).map_err(|e| Error::io("cannot resolve export file", e))?;
        if !canonical.starts_with(&self.root) {
            return Err(Error::unsafe_path(
                rel,
                "resolves outside the export directory",
            ));
        }
        // Open the file without following symlinks in any component (atomic
        // on macOS) and take its identity from the open descriptor, so a
        // directory swapped for a symlink during the checks above cannot
        // make an outside file look verified.
        let handle = open_no_follow(&path, rel)?;
        let opened = handle
            .metadata()
            .map_err(|e| Error::io("cannot inspect export file", e))?;
        if !opened.file_type().is_file()
            || identity(&opened) != identity(&meta)
            || opened.len() != meta.len()
            || hard_link_count(&opened) > 1
        {
            return Err(Error::unsafe_path(
                rel,
                "file changed while it was being validated",
            ));
        }
        Ok(Some(VerifiedFile {
            rel_path: rel.to_string(),
            abs_path: path,
            size: opened.len(),
            identity: identity(&opened),
        }))
    }

    /// Open a previously verified file for reading, re-checking that it is
    /// still the same regular file of the same size.
    pub fn open_file(&self, file: &VerifiedFile) -> Result<File> {
        let display = crate::sanitize::for_terminal(&file.rel_path, 200);
        let handle = open_no_follow(&file.abs_path, &file.rel_path)?;
        let meta = handle
            .metadata()
            .map_err(|e| Error::io(format!("cannot inspect {display}"), e))?;
        if !meta.file_type().is_file() {
            return Err(Error::unsafe_path(&file.rel_path, "not a regular file"));
        }
        if identity(&meta) != file.identity || meta.len() != file.size || hard_link_count(&meta) > 1
        {
            return Err(Error::unsafe_path(
                &file.rel_path,
                "file changed after it was validated",
            ));
        }
        Ok(handle)
    }

    /// Read a verified file completely, refusing files above `limit` bytes.
    pub fn read_limited(&self, file: &VerifiedFile, limit: u64, what: &str) -> Result<Vec<u8>> {
        if file.size > limit {
            return Err(Error::TooLarge {
                what: what.to_string(),
                size: file.size,
                limit,
            });
        }
        let handle = self.open_file(file)?;
        let mut buf = Vec::with_capacity(usize::try_from(file.size).unwrap_or(0));
        handle
            .take(limit.saturating_add(1))
            .read_to_end(&mut buf)
            .map_err(|e| Error::io(format!("cannot read {what}"), e))?;
        if buf.len() as u64 != file.size {
            return Err(Error::unsafe_path(
                &file.rel_path,
                "file changed while reading",
            ));
        }
        Ok(buf)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn setup() -> (tempfile::TempDir, ExportRoot) {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("photos")).unwrap();
        fs::write(dir.path().join("photos/p.jpg"), b"jpeg").unwrap();
        fs::write(dir.path().join("messages.html"), b"<html></html>").unwrap();
        let root = ExportRoot::open(dir.path()).unwrap();
        (dir, root)
    }

    #[test]
    fn resolves_normal_files() {
        let (_dir, root) = setup();
        let f = root.resolve("photos/p.jpg").unwrap().unwrap();
        assert_eq!(f.size, 4);
        assert_eq!(root.read_limited(&f, 100, "x").unwrap(), b"jpeg");
        assert!(root.resolve("photos/missing.jpg").unwrap().is_none());
        assert!(root.resolve("photos/p.jpg/sub").unwrap().is_none());
    }

    #[test]
    fn rejects_traversal_and_absolute_paths() {
        let (_dir, root) = setup();
        for bad in [
            "../secret",
            "photos/../../secret",
            "./photos/p.jpg",
            "/etc/passwd",
            "photos//p.jpg",
            "photos/",
            "",
            "C:/Windows/win.ini",
            "file:///etc/passwd",
            "https://example.com/x.jpg",
            "photos\\..\\..\\secret",
            "photos/p.jpg\0",
            "photos/\x1b[2J.jpg",
        ] {
            assert!(
                matches!(root.resolve(bad), Err(Error::UnsafePath { .. })),
                "{bad:?} was not rejected"
            );
        }
    }

    #[test]
    fn rejects_percent_encoded_traversal() {
        let (_dir, root) = setup();
        assert!(matches!(
            root.resolve("%2e%2e/secret"),
            Err(Error::UnsafePath { .. })
        ));
        assert!(matches!(
            root.resolve("photos/%2E%2E%2F%2E%2E%2Fsecret"),
            Err(Error::UnsafePath { .. })
        ));
        assert!(matches!(
            root.resolve("%2Fetc%2Fpasswd"),
            Err(Error::UnsafePath { .. })
        ));
    }

    #[test]
    fn percent_decoding_fallback_for_real_names() {
        let (dir, root) = setup();
        fs::write(dir.path().join("photos/my file.jpg"), b"x").unwrap();
        let f = root.resolve("photos/my%20file.jpg").unwrap().unwrap();
        assert_eq!(f.rel_path, "photos/my file.jpg");
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlinks_anywhere() {
        let (dir, root) = setup();
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("secret"), b"top secret").unwrap();
        std::os::unix::fs::symlink(
            outside.path().join("secret"),
            dir.path().join("photos/link.jpg"),
        )
        .unwrap();
        std::os::unix::fs::symlink(outside.path(), dir.path().join("evil_dir")).unwrap();
        std::os::unix::fs::symlink("p.jpg", dir.path().join("photos/inner_link.jpg")).unwrap();
        assert!(matches!(
            root.resolve("photos/link.jpg"),
            Err(Error::UnsafePath { .. })
        ));
        assert!(matches!(
            root.resolve("evil_dir/secret"),
            Err(Error::UnsafePath { .. })
        ));
        assert!(matches!(
            root.resolve("photos/inner_link.jpg"),
            Err(Error::UnsafePath { .. })
        ));
    }

    #[cfg(unix)]
    #[test]
    fn rejects_hard_links() {
        let (dir, root) = setup();
        fs::hard_link(
            dir.path().join("photos/p.jpg"),
            dir.path().join("photos/h.jpg"),
        )
        .unwrap();
        assert!(matches!(
            root.resolve("photos/h.jpg"),
            Err(Error::UnsafePath { .. })
        ));
    }

    #[cfg(unix)]
    #[test]
    fn rejects_fifos_and_directories() {
        let (dir, root) = setup();
        let status = std::process::Command::new("mkfifo")
            .arg(dir.path().join("photos/fifo.jpg"))
            .status()
            .unwrap();
        assert!(status.success());
        assert!(matches!(
            root.resolve("photos/fifo.jpg"),
            Err(Error::UnsafePath { .. })
        ));
        assert!(matches!(
            root.resolve("photos"),
            Err(Error::UnsafePath { .. })
        ));
    }

    #[test]
    fn detects_files_swapped_after_validation() {
        let (dir, root) = setup();
        let f = root.resolve("photos/p.jpg").unwrap().unwrap();
        // Grow the file.
        let mut h = OpenOptions::new()
            .append(true)
            .open(dir.path().join("photos/p.jpg"))
            .unwrap();
        h.write_all(b"more").unwrap();
        assert!(matches!(root.open_file(&f), Err(Error::UnsafePath { .. })));
        // Replace it with a different inode of the original size.
        fs::remove_file(dir.path().join("photos/p.jpg")).unwrap();
        fs::write(dir.path().join("photos/p.jpg"), b"jpeg").unwrap();
        #[cfg(unix)]
        assert!(matches!(root.open_file(&f), Err(Error::UnsafePath { .. })));
    }

    #[test]
    fn size_limit_enforced() {
        let (_dir, root) = setup();
        let f = root.resolve("messages.html").unwrap().unwrap();
        assert!(matches!(
            root.read_limited(&f, 3, "x"),
            Err(Error::TooLarge { .. })
        ));
    }
}
