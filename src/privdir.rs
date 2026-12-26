//! Temporary files (run-summary logs, ask-files stdin) are written only to a private directory.
//!
//! The parent directory ($TMPDIR or /tmp) is opened as a cap_std::fs::Dir,
//! everything else is relative to it, without following symlinks:
//! - the directory is created with mode 0700 and opened with O_NOFOLLOW (a symlink
//!   planted in the shared /tmp is not opened);
//! - the owner is the current uid, group and others have no write permission; their
//!   read-only access (directories from older versions, 0755) is removed through the same
//!   descriptor, since nobody else could have written there;
//! - files are created with create_new (O_EXCL, does not follow symlinks) with mode 0600;
//! - rotation is a rename within the same Dir.

use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt};
use cap_std::fs::{Dir, DirBuilder, DirBuilderExt, File, MetadataExt, OpenOptions, OpenOptionsExt};
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};

const O_NONBLOCK: i32 = 0o4000;

pub struct Private {
    pub dir: Dir,
    pub path: PathBuf,
}

/// The process's temporary directory: $TMPDIR or /tmp.
pub fn tmp_root() -> PathBuf {
    std::env::var_os("TMPDIR").filter(|v| !v.is_empty()).map(PathBuf::from).unwrap_or_else(|| "/tmp".into())
}

/// Private directory `name` inside directory `parent` (the parent path is accessed with the process's permissions).
pub fn open_in(parent: &Path, name: &str, fix: &str) -> Result<Private, String> {
    let p = Dir::open_ambient_dir(parent, cap_std::ambient_authority()).map_err(|e| format!("cannot open {}: {e}", parent.display()))?;
    private_in(&p, parent, name, fix)
}

/// Private directory `name` inside an already opened `parent`. `fix` is a hint on how
/// to fix a refusal (for example, "set TMPDIR ...").
pub fn private_in(parent: &Dir, parent_path: &Path, name: &str, fix: &str) -> Result<Private, String> {
    let path = parent_path.join(name);
    if name.is_empty() || name == "." || name == ".." || name.contains('/') {
        return Err(format!("bad directory name: {name:?}"));
    }
    match parent.create_dir_with(name, DirBuilder::new().mode(0o700)) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(format!("cannot create {}: {e}; {fix}", path.display())),
    }
    let dir = parent
        .open_dir_nofollow(name)
        .map_err(|e| format!("{} is not a private directory (a symlink or not a directory: {e}); {fix}", path.display()))?;
    let md = dir.dir_metadata().map_err(|e| format!("{}: {e}", path.display()))?;
    let me = crate::paths::uid();
    if md.uid() != me {
        return Err(format!("{} is owned by uid {}, not by the current user (uid {me}); {fix}", path.display(), md.uid()));
    }
    let mode = md.mode() & 0o7777;
    if mode & 0o022 != 0 {
        return Err(format!("{} is writable by group or others (mode {mode:o}); {fix}", path.display()));
    }
    if mode & 0o077 != 0 {
        // Our directory, nobody else could have written to it: remove read access for
        // others. chmod goes through /proc/self/fd of the open descriptor, that is,
        // exactly to this inode, not to a path that could have been swapped.
        std::fs::set_permissions(format!("/proc/self/fd/{}", dir.as_raw_fd()), std::fs::Permissions::from_mode(0o700))
            .map_err(|e| format!("cannot chmod 700 {}: {e}; {fix}", path.display()))?;
        let m2 = dir.dir_metadata().map_err(|e| format!("{}: {e}", path.display()))?.mode() & 0o7777;
        if m2 & 0o077 != 0 {
            return Err(format!("{} is accessible by group or others (mode {m2:o}); {fix}", path.display()));
        }
    }
    Ok(Private { dir, path })
}

impl Private {
    /// New file 0600: O_EXCL, does not follow a symlink in place of the name.
    pub fn create_new(&self, name: &str) -> io::Result<File> {
        self.dir.open_with(name, OpenOptions::new().write(true).create_new(true).mode(0o600).follow(FollowSymlinks::No))
    }

    /// Opens a regular file of the directory for reading without following symlinks.
    pub fn open_read(&self, name: &str) -> io::Result<std::fs::File> {
        let f = self.dir.open_with(name, OpenOptions::new().read(true).follow(FollowSymlinks::No).custom_flags(O_NONBLOCK))?;
        if !f.metadata()?.is_file() {
            return Err(io::Error::other("not a regular file"));
        }
        Ok(f.into_std())
    }

    /// Reads a file from the directory without following symlinks; not a regular file is an error.
    #[cfg(test)]
    pub fn read(&self, name: &str) -> io::Result<Vec<u8>> {
        let mut v = Vec::new();
        io::Read::read_to_end(&mut self.open_read(name)?, &mut v)?;
        Ok(v)
    }

    /// Symlink `link` to file `target` in the same directory (name only, no "/").
    pub fn symlink(&self, target: &str, link: &str) -> io::Result<()> {
        self.dir.symlink(target, link)
    }

    /// Name of the file that symlink `link` points to, if it is a file in this same
    /// directory (name without "/"); otherwise None.
    pub fn link_target(&self, link: &str) -> Option<String> {
        let t = self.dir.read_link(link).ok()?.into_os_string().into_string().ok()?;
        (!t.is_empty() && t != "." && t != ".." && !t.contains('/')).then_some(t)
    }

    /// Whether such a name exists (including a symlink), without following symlinks.
    pub fn exists(&self, name: &str) -> bool {
        self.dir.symlink_metadata(name).is_ok()
    }

    pub fn rename(&self, from: &str, to: &str) -> io::Result<()> {
        self.dir.rename(from, &self.dir, to)
    }

    pub fn remove(&self, name: &str) -> io::Result<()> {
        self.dir.remove_file(name)
    }

    pub fn names(&self) -> io::Result<Vec<String>> {
        Ok(self.dir.entries()?.filter_map(|e| e.ok().map(|e| e.file_name().to_string_lossy().into_owned())).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("qt-priv-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn creates_private_dir_and_files() {
        let base = scratch("ok");
        let p = open_in(&base, "logs", "fix").unwrap();
        let md = std::fs::symlink_metadata(base.join("logs")).unwrap();
        assert_eq!(std::os::unix::fs::MetadataExt::mode(&md) & 0o777, 0o700);
        let mut f = p.create_new("a.log").unwrap();
        io::Write::write_all(&mut f, b"hello\n").unwrap();
        assert_eq!(std::os::unix::fs::MetadataExt::mode(&std::fs::metadata(base.join("logs/a.log")).unwrap()) & 0o777, 0o600);
        // creating the same name again is an error, not an overwrite
        assert!(p.create_new("a.log").is_err());
        // a name taken by a symlink is not followed on either create or read
        std::os::unix::fs::symlink("/etc/passwd", base.join("logs/evil.log")).unwrap();
        assert!(p.create_new("evil.log").is_err());
        assert!(p.read("evil.log").is_err());
        p.rename("a.log", "b.log").unwrap();
        assert_eq!(p.read("b.log").unwrap(), b"hello\n");
        // nested tag directory
        let t = private_in(&p.dir, &p.path, "tag", "fix").unwrap();
        assert!(t.path.ends_with("logs/tag"));
        // a 0755 directory (older versions) is tightened to 0700
        std::fs::set_permissions(base.join("logs"), std::fs::Permissions::from_mode(0o755)).unwrap();
        open_in(&base, "logs", "fix").unwrap();
        assert_eq!(std::os::unix::fs::MetadataExt::mode(&std::fs::metadata(base.join("logs")).unwrap()) & 0o777, 0o700);
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn refuses_symlinked_or_shared_dir() {
        let base = scratch("bad");
        // directory symlink (like one planted in the shared /tmp)
        std::fs::create_dir(base.join("elsewhere")).unwrap();
        std::fs::set_permissions(base.join("elsewhere"), std::fs::Permissions::from_mode(0o700)).unwrap();
        std::os::unix::fs::symlink(base.join("elsewhere"), base.join("logs")).unwrap();
        let e = open_in(&base, "logs", "set TMPDIR").err().unwrap();
        assert!(e.contains("not a private directory") && e.contains("set TMPDIR"), "{e}");
        // symlink to a file
        std::fs::write(base.join("target"), "x").unwrap();
        std::os::unix::fs::symlink(base.join("target"), base.join("q2")).unwrap();
        assert!(open_in(&base, "q2", "fix").is_err());
        // world-writable directory
        std::fs::create_dir(base.join("shared")).unwrap();
        std::fs::set_permissions(base.join("shared"), std::fs::Permissions::from_mode(0o777)).unwrap();
        let e = open_in(&base, "shared", "set TMPDIR").err().unwrap();
        assert!(e.contains("writable by group or others") && e.contains("set TMPDIR"), "{e}");
        // group-writable is refused too
        std::fs::set_permissions(base.join("shared"), std::fs::Permissions::from_mode(0o770)).unwrap();
        assert!(open_in(&base, "shared", "fix").is_err());
        // and not a regular file
        assert!(open_in(&base, "target", "fix").is_err());
        assert!(open_in(&base, "..", "fix").is_err());
        std::fs::set_permissions(base.join("shared"), std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::remove_dir_all(&base).ok();
    }
}
