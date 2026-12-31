//! Which directories Nub, and the executables it builds, trust with code they run.
//!
//! Both unpack a Node addon, scripts or a whole Node into a cache and then load it, so
//! nobody but this user and root may be able to replace an entry on the way there. The
//! rule is here once because the two used to hold a copy each.
//!
//! A directory its group can write is private too when the group is this user's own and
//! holds nobody else. Debian and Ubuntu give every account such a group together with a
//! umask of 002, so whichever tool first makes `~/.cache` there makes it mode 775.
//! Refusing that one sent the unpacked files to `/tmp`, where they last until a reboot and
//! can't be loaded at all if it is mounted `noexec`, and Nub then asked Node for its
//! version again on every start.

use std::io;
use std::path::{Path, PathBuf};

/// `path` with its existing parents resolved and its last component left as it is.
///
/// This allows an alias the system owns, such as macOS's `/var`, while [`walk`] still
/// sees the directories that really hold the path.
pub fn canonical(path: &Path) -> io::Result<PathBuf> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    let no_leaf = || io::Error::other("the cache path has no directory name");
    let mut existing = absolute.parent().ok_or_else(no_leaf)?;
    let mut missing = vec![absolute.file_name().ok_or_else(no_leaf)?];
    loop {
        match std::fs::symlink_metadata(existing) {
            Ok(_) => break,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                missing.push(existing.file_name().ok_or_else(no_leaf)?);
                existing = existing.parent().ok_or(error)?;
            }
            Err(error) => return Err(error),
        }
    }
    let mut resolved = std::fs::canonicalize(existing)?;
    resolved.extend(missing.iter().rev());
    Ok(resolved)
}

#[cfg(unix)]
pub use unix::{Refusal, private_entry, walk, walk_to_read};

#[cfg(unix)]
mod unix {
    use std::fmt;
    use std::fs::{self, DirBuilder, Metadata};
    use std::io;
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    use std::path::Path;

    /// Why a path is not private.
    #[derive(Debug)]
    pub enum Refusal {
        Symlinked,
        /// A directory on the way belongs to a user who is neither this one nor root.
        ForeignOwner,
        /// Somebody else can write a directory on the way.
        Shared,
        Io(io::Error),
    }

    impl fmt::Display for Refusal {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            match self {
                Refusal::Symlinked => write!(f, "is a symlink"),
                Refusal::ForeignOwner => write!(f, "owned by another user"),
                Refusal::Shared => write!(f, "writable by other users"),
                Refusal::Io(error) => write!(f, "{error}"),
            }
        }
    }

    impl From<Refusal> for io::Error {
        fn from(refusal: Refusal) -> Self {
            match refusal {
                Refusal::Io(error) => error,
                Refusal::ForeignOwner | Refusal::Shared => {
                    io::Error::new(io::ErrorKind::PermissionDenied, refusal.to_string())
                }
                Refusal::Symlinked => io::Error::other(refusal.to_string()),
            }
        }
    }

    /// Check every directory from the root down to `path`, and with `create` make each
    /// missing one with mode 0700. `Ok(false)` says that `path` does not exist.
    ///
    /// The whole chain counts: whoever can write a parent can rename the directory below
    /// it and put another in its place, whatever mode that one has.
    pub fn walk(path: &Path, create: bool) -> Result<bool, Refusal> {
        walk_for(path, create, false, &own_group)
    }

    /// [`walk`] for a directory that is only read, which may be root's own: an image is
    /// built as root and its program then runs as somebody else.
    pub fn walk_to_read(path: &Path) -> Result<bool, Refusal> {
        walk_for(path, false, true, &own_group)
    }

    /// Whether an entry of a directory [`walk`] or [`walk_to_read`] passed is this user's or
    /// root's, and nobody else can write it. `metadata` describes `path` itself, not what a
    /// symlink leads to.
    pub fn private_entry(path: &Path, metadata: &Metadata) -> bool {
        // SAFETY: `geteuid` has no preconditions and cannot fail.
        (metadata.uid() == unsafe { libc::geteuid() } || metadata.uid() == 0)
            && !others_can_write(path, metadata, &own_group)
    }

    fn walk_for(
        path: &Path,
        create: bool,
        root_may_own: bool,
        own_group: &dyn Fn() -> Option<u32>,
    ) -> Result<bool, Refusal> {
        // SAFETY: `geteuid` has no preconditions and cannot fail.
        let euid = unsafe { libc::geteuid() };
        let is_own = |entry: &Metadata| entry.uid() == euid || root_may_own && entry.uid() == 0;
        let mut chain: Vec<&Path> = path.ancestors().collect();
        chain.reverse();
        let mut parent: Option<(&Path, Metadata)> = None;
        for (index, component) in chain.iter().enumerate() {
            let guard = |child: Option<&Metadata>| match &parent {
                Some((path, metadata)) => {
                    protects(path, metadata, child.is_none_or(is_own), euid, own_group)
                }
                None => Ok(()),
            };
            let mut metadata = match fs::symlink_metadata(component) {
                Ok(metadata) => Some(metadata),
                Err(error) if error.kind() == io::ErrorKind::NotFound => None,
                Err(error) => return Err(Refusal::Io(error)),
            };
            guard(metadata.as_ref())?;
            if metadata.is_none() {
                if !create {
                    return Ok(false);
                }
                match DirBuilder::new().mode(0o700).create(component) {
                    Err(error) if error.kind() != io::ErrorKind::AlreadyExists => {
                        return Err(Refusal::Io(error));
                    }
                    _ => {}
                }
                metadata = Some(fs::symlink_metadata(component).map_err(Refusal::Io)?);
                // Whose it is says who won the race to create it.
                guard(metadata.as_ref())?;
            }
            let metadata = metadata.expect("found or created");
            if metadata.file_type().is_symlink() {
                return Err(Refusal::Symlinked);
            }
            if !metadata.is_dir() {
                return Err(Refusal::Io(io::ErrorKind::NotADirectory.into()));
            }
            if index + 1 == chain.len() {
                if !is_own(&metadata) {
                    return Err(Refusal::ForeignOwner);
                }
                if others_can_write(component, &metadata, own_group) {
                    return Err(Refusal::Shared);
                }
            }
            parent = Some((component, metadata));
        }
        Ok(true)
    }

    /// Whether nobody else can put another entry in the place of one in `path`. `is_own` is
    /// false when the entry is there and belongs to somebody else.
    fn protects(
        path: &Path,
        parent: &Metadata,
        is_own: bool,
        euid: u32,
        own_group: &dyn Fn() -> Option<u32>,
    ) -> Result<(), Refusal> {
        // The owner of a directory can give itself any mode, so its mode today proves
        // nothing. Root could replace the entry anyway.
        if parent.uid() != euid && parent.uid() != 0 {
            return Err(Refusal::ForeignOwner);
        }
        if !others_can_write(path, parent, own_group) {
            return Ok(());
        }
        // In a sticky directory only the owner of an entry can rename it, and a missing
        // one is created atomically and checked again.
        if parent.mode() & 0o1000 == 0 {
            return Err(Refusal::Shared);
        }
        match is_own {
            true => Ok(()),
            false => Err(Refusal::ForeignOwner),
        }
    }

    fn others_can_write(
        path: &Path,
        metadata: &Metadata,
        own_group: &dyn Fn() -> Option<u32>,
    ) -> bool {
        let mode = metadata.mode();
        mode & 0o002 != 0
            || mode & 0o020 != 0 && (own_group() != Some(metadata.gid()) || has_acl(path))
    }

    /// This user's own group, if nobody else is in it. Asked for only when a group can
    /// write a directory, and read once.
    ///
    /// From the files, not through the C library: that can go to the network, and the
    /// musl executables would get another answer than the glibc ones. So an account that
    /// is not in `/etc/passwd` has no such group.
    #[cfg(target_os = "linux")]
    fn own_group() -> Option<u32> {
        static GROUP: std::sync::OnceLock<Option<u32>> = std::sync::OnceLock::new();
        *GROUP.get_or_init(|| {
            let accounts = fs::read("/etc/passwd").ok()?;
            let groups = fs::read("/etc/group").ok()?;
            // SAFETY: `geteuid` has no preconditions and cannot fail.
            sole_group(&accounts, &groups, unsafe { libc::geteuid() })
        })
    }

    #[cfg(not(target_os = "linux"))]
    fn own_group() -> Option<u32> {
        None
    }

    /// The group of user `uid` in these copies of `/etc/passwd` and `/etc/group`: its
    /// primary group, if it has the user's name, no other member, and is no other user's
    /// primary group. `None` whenever a line leaves that open.
    #[cfg(any(target_os = "linux", test))]
    fn sole_group(accounts: &[u8], groups: &[u8], uid: u32) -> Option<u32> {
        let accounts = records(accounts)?;
        let user = accounts
            .iter()
            .find(|account| id(account, 2) == Some(uid))?;
        let (name, gid) = (user[0], id(user, 3)?);
        for account in &accounts {
            if id(account, 3)? == gid && id(account, 2)? != uid {
                return None;
            }
        }
        let mut found = false;
        for group in records(groups)? {
            if id(&group, 2)? != gid {
                continue;
            }
            let mut members = group.get(3)?.split(|byte| *byte == b',');
            if group[0] != name || !members.all(|member| member.is_empty() || member == name) {
                return None;
            }
            found = true;
        }
        found.then_some(gid)
    }

    /// The lines of an account file, split into fields. `None` for a file that continues
    /// elsewhere: a line that starts with `+` or `-` pulls entries in from NIS.
    #[cfg(any(target_os = "linux", test))]
    fn records(text: &[u8]) -> Option<Vec<Vec<&[u8]>>> {
        text.split(|byte| *byte == b'\n')
            .filter(|line| !line.is_empty() && line[0] != b'#')
            .map(|line| {
                (!matches!(line[0], b'+' | b'-'))
                    .then(|| line.split(|byte| *byte == b':').collect())
            })
            .collect()
    }

    #[cfg(any(target_os = "linux", test))]
    fn id(record: &[&[u8]], field: usize) -> Option<u32> {
        std::str::from_utf8(record.get(field)?).ok()?.parse().ok()
    }

    /// Whether an access list can name somebody the mode does not show. With one, the
    /// group bits of the mode are the most any of its entries may do.
    #[cfg(target_os = "linux")]
    fn has_acl(path: &Path) -> bool {
        use std::os::unix::ffi::OsStrExt;
        let Ok(path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
            return true;
        };
        // SAFETY: both strings end in NUL, and a size of 0 asks only for the length.
        let size = unsafe {
            libc::lgetxattr(
                path.as_ptr(),
                c"system.posix_acl_access".as_ptr(),
                std::ptr::null_mut(),
                0,
            )
        };
        size >= 0
            || !matches!(
                io::Error::last_os_error().raw_os_error(),
                Some(libc::ENODATA | libc::EOPNOTSUPP)
            )
    }

    #[cfg(not(target_os = "linux"))]
    fn has_acl(_path: &Path) -> bool {
        true
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::os::unix::fs::PermissionsExt;
        use std::path::PathBuf;
        use std::sync::atomic::{AtomicU32, Ordering};

        /// A new directory with mode 0700, removed when dropped.
        struct Private(PathBuf);

        impl Private {
            fn new() -> Self {
                static NEXT: AtomicU32 = AtomicU32::new(0);
                let next = NEXT.fetch_add(1, Ordering::Relaxed);
                let dir = fs::canonicalize(std::env::temp_dir())
                    .unwrap()
                    .join(format!("nub-private-{}-{next}", std::process::id()));
                DirBuilder::new().mode(0o700).create(&dir).unwrap();
                Private(dir)
            }
        }

        impl Drop for Private {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }

        /// What [`walk_for`] says of `<root>/parent/leaf` with these modes, when
        /// `own_group` is the group both belong to and when it is not.
        fn verdicts(parent: u32, leaf: u32) -> [bool; 2] {
            let root = Private::new();
            let dirs = [root.0.join("parent"), root.0.join("parent/leaf")];
            fs::create_dir_all(&dirs[1]).unwrap();
            for (dir, mode) in dirs.iter().zip([parent, leaf]) {
                fs::set_permissions(dir, fs::Permissions::from_mode(mode)).unwrap();
            }
            let gid = fs::metadata(&dirs[1]).unwrap().gid();
            [Some(gid), None].map(|own| match walk_for(&dirs[1], false, false, &|| own) {
                Ok(exists) => exists,
                Err(Refusal::Shared) => false,
                Err(other) => panic!("{parent:o}/{leaf:o}: {other}"),
            })
        }

        #[test]
        fn a_directory_of_roots_is_only_good_for_reading() {
            // SAFETY: `geteuid` has no preconditions and cannot fail.
            if unsafe { libc::geteuid() } == 0 {
                return;
            }
            let of_root = Path::new("/usr");
            assert!(matches!(walk(of_root, true), Err(Refusal::ForeignOwner)));
            assert!(walk_to_read(of_root).unwrap());
            assert!(private_entry(
                of_root,
                &fs::symlink_metadata(of_root).unwrap()
            ));
        }

        #[test]
        fn a_directory_somebody_else_can_write_is_refused_as_parent_and_as_leaf() {
            for mode in [0o777, 0o757, 0o707, 0o702] {
                assert_eq!(verdicts(0o700, mode), [false, false], "leaf {mode:o}");
                assert_eq!(verdicts(mode, 0o700), [false, false], "parent {mode:o}");
            }
            assert_eq!(verdicts(0o755, 0o755), [true, true]);
            assert_eq!(verdicts(0o1777, 0o700), [true, true], "a sticky parent");
        }

        #[cfg(target_os = "linux")]
        #[test]
        fn a_directory_only_this_users_own_group_can_write_is_private() {
            for mode in [0o775, 0o770, 0o720] {
                assert_eq!(verdicts(0o700, mode), [true, false], "leaf {mode:o}");
                assert_eq!(verdicts(mode, 0o700), [true, false], "parent {mode:o}");
            }
        }

        #[cfg(target_os = "linux")]
        #[test]
        fn an_access_list_makes_a_group_writable_directory_shared() {
            use std::os::unix::ffi::OsStrExt;
            let root = Private::new();
            let dir = &root.0;
            let gid = fs::metadata(dir).unwrap().gid();
            // `u::rwx,u:1:rwx,g::r-x,m::rwx,o::---`, as `setfacl` stores it.
            let mut list = 2u32.to_le_bytes().to_vec();
            for (tag, permissions, id) in [
                (1u16, 7u16, u32::MAX),
                (2, 7, 1),
                (4, 5, u32::MAX),
                (16, 7, u32::MAX),
                (32, 0, u32::MAX),
            ] {
                list.extend(tag.to_le_bytes());
                list.extend(permissions.to_le_bytes());
                list.extend(id.to_le_bytes());
            }
            let path = std::ffi::CString::new(dir.as_os_str().as_bytes()).unwrap();
            // SAFETY: both strings end in NUL, and the pointer and length are `list`'s.
            let set = unsafe {
                libc::lsetxattr(
                    path.as_ptr(),
                    c"system.posix_acl_access".as_ptr(),
                    list.as_ptr().cast(),
                    list.len(),
                    0,
                )
            };
            if set != 0 {
                eprintln!("skipped: {}", io::Error::last_os_error());
                return;
            }
            assert_eq!(fs::metadata(dir).unwrap().mode() & 0o777, 0o770);
            assert!(matches!(
                walk_for(dir, false, false, &|| Some(gid)),
                Err(Refusal::Shared)
            ));
        }

        #[test]
        fn a_group_is_the_users_own_only_when_the_files_leave_no_doubt() {
            let accounts = "root:x:0:0:root:/root:/bin/bash\n\
                            sync:x:4:65534:sync:/bin:/bin/sync\n\
                            octocat:x:1000:1000:,,,:/home/octocat:/bin/bash\n\
                            hubot:x:1001:1001::/home/hubot:/bin/sh\n";
            let groups =
                "root:x:0:\nsudo:x:27:octocat,hubot\noctocat:x:1000:\nhubot:x:1001:hubot\n";
            let own = |accounts: &str, groups: &str, uid| {
                sole_group(accounts.as_bytes(), groups.as_bytes(), uid)
            };
            assert_eq!(own(accounts, groups, 1000), Some(1000));
            assert_eq!(own(accounts, groups, 1001), Some(1001), "listed in its own");
            assert_eq!(own(accounts, groups, 4), None, "a group of another name");
            assert_eq!(own(accounts, groups, 1002), None, "an unknown user");

            let add = |text: &str, line: &str| format!("{text}{line}\n");
            for (why, accounts, groups) in [
                (
                    "another user's primary group",
                    add(accounts, "guest:x:1002:1000::/:/bin/sh"),
                    groups.to_string(),
                ),
                (
                    "another member",
                    accounts.to_string(),
                    groups.replace("octocat:x:1000:", "octocat:x:1000:hubot"),
                ),
                (
                    "a second group with its number",
                    accounts.to_string(),
                    add(groups, "staff:x:1000:"),
                ),
                (
                    "no such group",
                    accounts.to_string(),
                    groups.replace("octocat:x:1000:", ""),
                ),
                (
                    "users from NIS",
                    add(accounts, "+::::::"),
                    groups.to_string(),
                ),
                ("groups from NIS", accounts.to_string(), add(groups, "+:::")),
                (
                    "a line that is not an account",
                    add(accounts, "guest"),
                    groups.to_string(),
                ),
                ("an empty group file", accounts.to_string(), String::new()),
            ] {
                assert_eq!(own(&accounts, &groups, 1000), None, "{why}");
            }
        }
    }
}
