use std::ffi::CString;
use std::fs::File;
use std::io::Read;
use std::os::fd::FromRawFd;
use std::path::{Component, Path};

use crate::error::{Error, Result};

pub const MEDIA_EXTENSIONS: &[&str] = &[
    "wav", "mp3", "flac", "ogg", "aac", "mp4", "m4a", "mov", "webm", "mkv",
];

pub fn is_media_ext(ext: &str) -> bool {
    MEDIA_EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str())
}

/// Confined POSIX `openat` traversal with `O_NOFOLLOW`, rejecting symlinks, FIFOs, and oversized files.
pub fn open_import(root: Option<&Path>, name: &str, limit: usize) -> Result<File> {
    let root = root.ok_or_else(|| {
        Error::validation("File imports disabled. Configure a dedicated IMPORT_ROOT")
    })?;
    let path = Path::new(name);
    let mut parts: Vec<String> = Vec::new();
    if name.contains('\0') || name.contains('\\') || name.contains(':') {
        return Err(Error::validation("Provide a relative path inside IMPORT_ROOT"));
    }
    for comp in path.components() {
        match comp {
            Component::Normal(os) => {
                let s = os
                    .to_str()
                    .ok_or_else(|| Error::validation("Provide a relative path inside IMPORT_ROOT"))?;
                parts.push(s.to_string());
            }
            _ => {
                return Err(Error::validation("Provide a relative path inside IMPORT_ROOT"));
            }
        }
    }
    if parts.is_empty() {
        return Err(Error::validation("Provide a relative path inside IMPORT_ROOT"));
    }

    let root_c = CString::new(root.as_os_str().as_encoded_bytes())
        .map_err(|_| Error::validation("Cannot open import. Check relative path, permissions and symlinks"))?;

    unsafe {
        let mut fd = libc::open(root_c.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY);
        if fd < 0 {
            return Err(Error::validation(
                "Cannot open import. Check relative path, permissions and symlinks",
            ));
        }
        for (i, part) in parts.iter().enumerate() {
            let part_c = match CString::new(part.as_bytes()) {
                Ok(c) => c,
                Err(_) => {
                    libc::close(fd);
                    return Err(Error::validation(
                        "Cannot open import. Check relative path, permissions and symlinks",
                    ));
                }
            };
            let mut flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK;
            if i + 1 < parts.len() {
                flags |= libc::O_DIRECTORY;
            }
            let child = libc::openat(fd, part_c.as_ptr(), flags);
            libc::close(fd);
            if child < 0 {
                return Err(Error::validation(
                    "Cannot open import. Check relative path, permissions and symlinks",
                ));
            }
            fd = child;
        }
        let mut st: libc::stat = std::mem::zeroed();
        if libc::fstat(fd, &mut st) != 0 {
            libc::close(fd);
            return Err(Error::validation(
                "Cannot open import. Check relative path, permissions and symlinks",
            ));
        }
        let is_reg = (st.st_mode & libc::S_IFMT) == libc::S_IFREG;
        if !is_reg || st.st_size < 0 || (st.st_size as u64) > (limit as u64) {
            libc::close(fd);
            return Err(Error::validation(
                "Expected a regular file within configured size limits",
            ));
        }
        // Clear O_NONBLOCK before returning standard blocking File
        let cur_flags = libc::fcntl(fd, libc::F_GETFL);
        if cur_flags >= 0 {
            let _ = libc::fcntl(fd, libc::F_SETFL, cur_flags & !libc::O_NONBLOCK);
        }
        Ok(File::from_raw_fd(fd))
    }
}

pub fn read_import(root: Option<&Path>, name: &str, limit: usize) -> Result<Vec<u8>> {
    let file = open_import(root, name, limit)?;
    let mut buf = Vec::new();
    file.take((limit as u64) + 1)
        .read_to_end(&mut buf)
        .map_err(|_| {
            Error::validation("Cannot open import. Check relative path, permissions and symlinks")
        })?;
    if buf.len() > limit {
        return Err(Error::validation("Import exceeds configured size limit"));
    }
    Ok(buf)
}

pub fn file_identity(file: &File) -> Result<String> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::MetadataExt;
    let _ = file.as_raw_fd();
    let meta = file.metadata().map_err(|e| Error::runtime(e.to_string()))?;
    Ok(format!(
        "{}:{}:{}:{}:{}",
        meta.dev(),
        meta.ino(),
        meta.size(),
        meta.mtime() as i128 * 1_000_000_000 + meta.mtime_nsec() as i128,
        meta.ctime() as i128 * 1_000_000_000 + meta.ctime_nsec() as i128,
    ))
}
