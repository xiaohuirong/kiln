use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read},
    mem::MaybeUninit,
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    process::Command,
};

pub(super) const BUFFER: usize = 128 * 1024;

pub(super) fn open_root(path: &Path) -> Result<PathBuf> {
    let mount = Path::new("/mnt/Storage");
    let canonical = path.canonicalize()?;
    ensure!(
        canonical == path && path.starts_with(mount) && path != mount,
        "storage must be a canonical dedicated directory below /mnt/Storage"
    );
    let output = Command::new("/usr/bin/findmnt")
        .args(["-rn", "-M", "/mnt/Storage", "-o", "SOURCE"])
        .output()?;
    ensure!(
        output.status.success() && output.stdout == b"/dev/md126p1\n",
        "expected dedicated /mnt/Storage mount on /dev/md126p1"
    );
    let device = mount.metadata()?.dev();
    ensure!(
        device != Path::new("/").metadata()?.dev(),
        "storage must be on the dedicated device"
    );
    for ancestor in path.ancestors().take_while(|p| *p != mount) {
        let metadata = ancestor.symlink_metadata()?;
        ensure!(
            metadata.is_dir() && metadata.dev() == device,
            "linked or cross-device storage path"
        );
    }
    let m = path.metadata()?;
    // geteuid has no arguments and does not access Rust memory.
    let uid = unsafe { libc::geteuid() };
    ensure!(
        uid != 0 && m.uid() == uid && m.mode() & 0o777 == 0o700,
        "storage directory must be owned by the service account, mode 0700"
    );
    Ok(canonical)
}

pub(super) fn lock(root: &Path, name: &str) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(root.join(name))?;
    ensure!(file.metadata()?.is_file(), "invalid lock file");
    file.try_lock().context("image storage is already in use")?;
    Ok(file)
}

pub(super) fn private_dir(path: &Path) -> io::Result<()> {
    fs::DirBuilder::new().mode(0o700).create(path)
}

pub(super) fn free(path: &Path) -> Result<u64> {
    use std::{ffi::CString, os::unix::ffi::OsStrExt};
    let path = CString::new(path.as_os_str().as_bytes())?;
    let mut result = MaybeUninit::<libc::statvfs>::uninit();
    // path is NUL terminated and statvfs initializes the output on success.
    if unsafe { libc::statvfs(path.as_ptr(), result.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error().into());
    }
    let stats = unsafe { result.assume_init() };
    Ok(stats.f_bavail.saturating_mul(stats.f_frsize))
}

pub(super) fn regular(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file() && metadata.nlink() == 1,
        "expected exclusive regular file"
    );
    Ok(file)
}

pub(super) fn hash(mut reader: impl Read) -> Result<(u64, String)> {
    let mut digest = Sha256::new();
    let count = io::copy(&mut reader, &mut digest)?;
    Ok((count, hex::encode(digest.finalize())))
}

pub(super) fn unlink(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}
