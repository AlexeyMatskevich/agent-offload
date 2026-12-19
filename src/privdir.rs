//! Запись временных файлов (логи qrun, stdin qdigest) только в личный каталог.
//!
//! Родительский каталог ($TMPDIR или /tmp) открывается как cap_std::fs::Dir,
//! всё остальное — относительно него, без перехода по ссылкам:
//! - каталог создаётся с правами 0700 и открывается с O_NOFOLLOW (ссылку,
//!   подложенную в общий /tmp, не открываем);
//! - владелец — текущий uid, у группы и остальных нет прав на запись; права
//!   только на чтение (каталоги старых версий, 0755) закрываются через тот же
//!   дескриптор, писать туда никто другой не мог;
//! - файлы создаются как create_new (O_EXCL, ссылку не переходит) с правами 0600;
//! - ротация — rename внутри того же Dir.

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

/// Временный каталог процесса: $TMPDIR или /tmp.
pub fn tmp_root() -> PathBuf {
    std::env::var_os("TMPDIR").filter(|v| !v.is_empty()).map(PathBuf::from).unwrap_or_else(|| "/tmp".into())
}

/// Личный каталог `name` внутри каталога `parent` (путь parent берётся с правами процесса).
pub fn open_in(parent: &Path, name: &str, fix: &str) -> Result<Private, String> {
    let p = Dir::open_ambient_dir(parent, cap_std::ambient_authority()).map_err(|e| format!("cannot open {}: {e}", parent.display()))?;
    private_in(&p, parent, name, fix)
}

/// Личный каталог `name` внутри уже открытого `parent`. `fix` — подсказка, как
/// исправить отказ (например, «set TMPDIR ...»).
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
        // Наш каталог, писать в него никто другой не мог: закрываем чтение для
        // остальных. chmod идёт через /proc/self/fd открытого дескриптора, то есть
        // ровно к этому inode, а не к пути, который могли подменить.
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
    /// Новый файл 0600: O_EXCL, ссылку на месте имени не переходит.
    pub fn create_new(&self, name: &str) -> io::Result<File> {
        self.dir.open_with(name, OpenOptions::new().write(true).create_new(true).mode(0o600).follow(FollowSymlinks::No))
    }

    /// Открыть обычный файл каталога на чтение без перехода по ссылке.
    pub fn open_read(&self, name: &str) -> io::Result<std::fs::File> {
        let f = self.dir.open_with(name, OpenOptions::new().read(true).follow(FollowSymlinks::No).custom_flags(O_NONBLOCK))?;
        if !f.metadata()?.is_file() {
            return Err(io::Error::other("not a regular file"));
        }
        Ok(f.into_std())
    }

    /// Чтение файла из каталога без перехода по ссылке; не обычный файл — ошибка.
    #[cfg(test)]
    pub fn read(&self, name: &str) -> io::Result<Vec<u8>> {
        let mut v = Vec::new();
        io::Read::read_to_end(&mut self.open_read(name)?, &mut v)?;
        Ok(v)
    }

    /// Ссылка `link` на файл `target` того же каталога (только имя, без «/»).
    pub fn symlink(&self, target: &str, link: &str) -> io::Result<()> {
        self.dir.symlink(target, link)
    }

    /// Имя файла, на который указывает ссылка `link`, если это файл этого же
    /// каталога (имя без «/»); иначе None.
    pub fn link_target(&self, link: &str) -> Option<String> {
        let t = self.dir.read_link(link).ok()?.into_os_string().into_string().ok()?;
        (!t.is_empty() && t != "." && t != ".." && !t.contains('/')).then_some(t)
    }

    /// Есть ли такое имя (включая ссылку), без перехода по ссылке.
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
        let p = open_in(&base, "qrun", "fix").unwrap();
        let md = std::fs::symlink_metadata(base.join("qrun")).unwrap();
        assert_eq!(std::os::unix::fs::MetadataExt::mode(&md) & 0o777, 0o700);
        let mut f = p.create_new("a.log").unwrap();
        io::Write::write_all(&mut f, b"hello\n").unwrap();
        assert_eq!(std::os::unix::fs::MetadataExt::mode(&std::fs::metadata(base.join("qrun/a.log")).unwrap()) & 0o777, 0o600);
        // повторное создание того же имени — ошибка, а не перезапись
        assert!(p.create_new("a.log").is_err());
        // имя, занятое ссылкой, не переходится ни при создании, ни при чтении
        std::os::unix::fs::symlink("/etc/passwd", base.join("qrun/evil.log")).unwrap();
        assert!(p.create_new("evil.log").is_err());
        assert!(p.read("evil.log").is_err());
        p.rename("a.log", "b.log").unwrap();
        assert_eq!(p.read("b.log").unwrap(), b"hello\n");
        // вложенный каталог тега
        let t = private_in(&p.dir, &p.path, "tag", "fix").unwrap();
        assert!(t.path.ends_with("qrun/tag"));
        // каталог 0755 (старые версии) закрывается до 0700
        std::fs::set_permissions(base.join("qrun"), std::fs::Permissions::from_mode(0o755)).unwrap();
        open_in(&base, "qrun", "fix").unwrap();
        assert_eq!(std::os::unix::fs::MetadataExt::mode(&std::fs::metadata(base.join("qrun")).unwrap()) & 0o777, 0o700);
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn refuses_symlinked_or_shared_dir() {
        let base = scratch("bad");
        // каталог-ссылка (как подложенный в общий /tmp)
        std::fs::create_dir(base.join("elsewhere")).unwrap();
        std::fs::set_permissions(base.join("elsewhere"), std::fs::Permissions::from_mode(0o700)).unwrap();
        std::os::unix::fs::symlink(base.join("elsewhere"), base.join("qrun")).unwrap();
        let e = open_in(&base, "qrun", "set TMPDIR").err().unwrap();
        assert!(e.contains("not a private directory") && e.contains("set TMPDIR"), "{e}");
        // ссылка на файл
        std::fs::write(base.join("target"), "x").unwrap();
        std::os::unix::fs::symlink(base.join("target"), base.join("q2")).unwrap();
        assert!(open_in(&base, "q2", "fix").is_err());
        // каталог, открытый на запись всем
        std::fs::create_dir(base.join("shared")).unwrap();
        std::fs::set_permissions(base.join("shared"), std::fs::Permissions::from_mode(0o777)).unwrap();
        let e = open_in(&base, "shared", "set TMPDIR").err().unwrap();
        assert!(e.contains("writable by group or others") && e.contains("set TMPDIR"), "{e}");
        // группе на запись — тоже отказ
        std::fs::set_permissions(base.join("shared"), std::fs::Permissions::from_mode(0o770)).unwrap();
        assert!(open_in(&base, "shared", "fix").is_err());
        // и это не обычный файл
        assert!(open_in(&base, "target", "fix").is_err());
        assert!(open_in(&base, "..", "fix").is_err());
        std::fs::set_permissions(base.join("shared"), std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::remove_dir_all(&base).ok();
    }
}
