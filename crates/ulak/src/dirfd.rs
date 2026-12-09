//! Names below a held directory descriptor, every one opened O_NOFOLLOW; never by pathname.

use std::ffi::{CString, OsStr};
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

pub struct Dir(OwnedFd);

pub enum Entry {
    Absent,
    Present(Option<std::fs::Metadata>),
}

fn name(name: &OsStr) -> io::Result<CString> {
    if name.is_empty() || name.as_bytes().contains(&b'/') || name == "." || name == ".." {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a single path component",
        ));
    }
    CString::new(name.as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in a name"))
}

fn fd(raw: libc::c_int) -> io::Result<OwnedFd> {
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a non-negative return from open/openat is a new descriptor
    // nobody else owns.
    Ok(unsafe { OwnedFd::from_raw_fd(raw) })
}

fn ok(ret: libc::c_int) -> io::Result<()> {
    if ret < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn not_a_directory(e: &io::Error) -> bool {
    matches!(e.raw_os_error(), Some(libc::ELOOP) | Some(libc::ENOTDIR))
}

impl Dir {
    // Symlinks above the anchor are the user's layout; the anchor's own name is O_NOFOLLOW.
    pub fn open(path: &Path) -> io::Result<Dir> {
        let (Some(parent), Some(last)) = (path.parent(), path.file_name()) else {
            return Dir::open_followed(path);
        };
        let parent = Dir::open_followed(parent)?;
        let c = name(last)?;
        let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        // SAFETY: valid descriptor and NUL-terminated name.
        fd(unsafe { libc::openat(parent.0.as_raw_fd(), c.as_ptr(), flags) }).map(Dir)
    }

    fn open_followed(path: &Path) -> io::Result<Dir> {
        let path = CString::new(path.as_os_str().as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in a path"))?;
        // SAFETY: `path` is a valid NUL-terminated string for the call.
        fd(unsafe {
            libc::open(
                path.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
        })
        .map(Dir)
    }

    pub fn child(&self, name_: &OsStr) -> io::Result<Option<(Dir, bool)>> {
        let c = name(name_)?;
        let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        let open = || {
            // SAFETY: valid descriptor and NUL-terminated name.
            fd(unsafe { libc::openat(self.0.as_raw_fd(), c.as_ptr(), flags) })
        };
        match open() {
            Ok(dir) => return Ok(Some((Dir(dir), false))),
            Err(e) if not_a_directory(&e) => return Ok(None),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        // SAFETY: valid descriptor and NUL-terminated name.
        match ok(unsafe { libc::mkdirat(self.0.as_raw_fd(), c.as_ptr(), 0o777) }) {
            Ok(()) => {}
            // Made by someone else meanwhile: open whatever is there now.
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
        match open() {
            Ok(dir) => Ok(Some((Dir(dir), true))),
            Err(e) if not_a_directory(&e) => Ok(None),
            Err(e) => Err(e),
        }
    }

    // O_NONBLOCK too, so a FIFO standing here is never waited on.
    pub fn entry(&self, name_: &OsStr) -> io::Result<Entry> {
        let c = name(name_)?;
        let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
        // SAFETY: valid descriptor and NUL-terminated name.
        match fd(unsafe { libc::openat(self.0.as_raw_fd(), c.as_ptr(), flags) }) {
            Ok(owned) => Ok(Entry::Present(File::from(owned).metadata().ok())),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Entry::Absent),
            Err(_) => Ok(Entry::Present(None)),
        }
    }

    pub fn create(&self, name_: &OsStr, mode: u32) -> io::Result<File> {
        let c = name(name_)?;
        let flags =
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        // SAFETY: valid descriptor and NUL-terminated name; the mode is
        // passed as the variadic third argument open(2) expects.
        fd(unsafe { libc::openat(self.0.as_raw_fd(), c.as_ptr(), flags, mode as libc::c_uint) })
            .map(File::from)
    }

    pub fn rename(&self, from: &OsStr, to: &Dir, to_name: &OsStr) -> io::Result<()> {
        let (a, b) = (name(from)?, name(to_name)?);
        // SAFETY: valid descriptors and NUL-terminated names.
        ok(unsafe { libc::renameat(self.0.as_raw_fd(), a.as_ptr(), to.0.as_raw_fd(), b.as_ptr()) })
    }

    pub fn link(&self, from: &OsStr, to: &Dir, to_name: &OsStr) -> io::Result<()> {
        let (a, b) = (name(from)?, name(to_name)?);
        // SAFETY: valid descriptors and NUL-terminated names; flag 0 never
        // follows a symlink source.
        ok(unsafe {
            libc::linkat(
                self.0.as_raw_fd(),
                a.as_ptr(),
                to.0.as_raw_fd(),
                b.as_ptr(),
                0,
            )
        })
    }

    pub fn unlink(&self, name_: &OsStr) -> io::Result<()> {
        let c = name(name_)?;
        // SAFETY: valid descriptor and NUL-terminated name.
        ok(unsafe { libc::unlinkat(self.0.as_raw_fd(), c.as_ptr(), 0) })
    }

    pub fn rmdir(&self, name_: &OsStr) -> io::Result<()> {
        let c = name(name_)?;
        // SAFETY: valid descriptor and NUL-terminated name.
        ok(unsafe { libc::unlinkat(self.0.as_raw_fd(), c.as_ptr(), libc::AT_REMOVEDIR) })
    }

    pub fn try_clone(&self) -> io::Result<Dir> {
        Ok(Dir(self.0.try_clone()?))
    }

    pub fn set_mode(&self, mode: u32) -> io::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        File::from(self.0.try_clone()?).set_permissions(std::fs::Permissions::from_mode(mode))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_directory_is_reached_and_a_symlink_never_is() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let dir = Dir::open(root.path()).unwrap();
        let (made, created) = dir.child(OsStr::new("made")).unwrap().unwrap();
        assert!(created && root.path().join("made").is_dir());
        let (_, created) = dir.child(OsStr::new("made")).unwrap().unwrap();
        assert!(!created);
        std::os::unix::fs::symlink(outside.path(), root.path().join("link")).unwrap();
        assert!(dir.child(OsStr::new("link")).unwrap().is_none());
        std::fs::write(root.path().join("file"), b"x").unwrap();
        assert!(dir.child(OsStr::new("file")).unwrap().is_none());
        assert!(matches!(
            dir.entry(OsStr::new("link")).unwrap(),
            Entry::Present(None)
        ));
        assert!(matches!(
            dir.entry(OsStr::new("gone")).unwrap(),
            Entry::Absent
        ));
        assert!(matches!(
            dir.entry(OsStr::new("file")).unwrap(),
            Entry::Present(Some(_))
        ));

        let mut f = made.create(OsStr::new("t"), 0o600).unwrap();
        std::io::Write::write_all(&mut f, b"bytes").unwrap();
        assert!(
            made.create(OsStr::new("t"), 0o600).is_err(),
            "O_EXCL refuses an existing name"
        );
        made.link(OsStr::new("t"), &dir, OsStr::new("linked"))
            .unwrap();
        assert!(
            made.link(OsStr::new("t"), &dir, OsStr::new("linked"))
                .is_err()
        );
        made.rename(OsStr::new("t"), &dir, OsStr::new("renamed"))
            .unwrap();
        assert_eq!(
            std::fs::read(root.path().join("renamed")).unwrap(),
            b"bytes"
        );
        dir.unlink(OsStr::new("linked")).unwrap();
        assert!(dir.rmdir(OsStr::new("made")).is_ok());
        assert!(dir.child(OsStr::new("../x")).is_err());
        assert!(std::fs::read_dir(outside.path()).unwrap().next().is_none());
    }

    #[test]
    fn an_anchor_replaced_by_a_symlink_is_refused_and_one_above_it_is_not() {
        let base = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let real = base.path().join("real");
        std::fs::create_dir(real.join("")).unwrap();
        std::os::unix::fs::symlink(base.path(), outside.path().join("above")).unwrap();
        assert!(Dir::open(&outside.path().join("above").join("real")).is_ok());
        let anchor = base.path().join("project");
        std::os::unix::fs::symlink(outside.path(), &anchor).unwrap();
        assert!(Dir::open(&anchor).is_err());
        assert!(Dir::open(Path::new("/")).is_ok());
    }
}
