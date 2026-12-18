use std::fs::{File, Metadata};
use std::io::{self, Read};
use std::path::{Component, Path};

use crate::error::{Error, Result};

pub const MEDIA_EXTENSIONS: &[&str] = &[
    "wav", "mp3", "flac", "ogg", "aac", "mp4", "m4a", "mov", "webm", "mkv",
];

pub fn is_media_ext(ext: &str) -> bool {
    MEDIA_EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str())
}

fn validate_relative_parts(name: &str) -> Result<Vec<String>> {
    let path = Path::new(name);
    let mut parts: Vec<String> = Vec::new();
    if name.contains('\0') || name.contains('\\') || name.contains(':') {
        return Err(Error::validation(
            "Provide a relative path inside IMPORT_ROOT",
        ));
    }
    for comp in path.components() {
        match comp {
            Component::Normal(os) => {
                let s = os.to_str().ok_or_else(|| {
                    Error::validation("Provide a relative path inside IMPORT_ROOT")
                })?;
                parts.push(s.to_string());
            }
            _ => {
                return Err(Error::validation(
                    "Provide a relative path inside IMPORT_ROOT",
                ));
            }
        }
    }
    if parts.is_empty() {
        return Err(Error::validation(
            "Provide a relative path inside IMPORT_ROOT",
        ));
    }
    Ok(parts)
}

/// Confined POSIX `openat` traversal with `O_NOFOLLOW`, rejecting symlinks, FIFOs, and oversized files.
#[cfg(unix)]
pub fn open_import(root: Option<&Path>, name: &str, limit: usize) -> Result<File> {
    use std::ffi::CString;
    use std::os::fd::FromRawFd;

    let root = root.ok_or_else(|| {
        Error::validation("File imports disabled. Configure a dedicated IMPORT_ROOT")
    })?;
    let parts = validate_relative_parts(name)?;

    let root_c = CString::new(root.as_os_str().as_encoded_bytes()).map_err(|_| {
        Error::validation("Cannot open import. Check relative path, permissions and symlinks")
    })?;

    unsafe {
        let mut fd = libc::open(
            root_c.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        );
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
            // Close-on-exec keeps these descriptors out of any program the runtime starts.
            let mut flags =
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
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

/// Confined Windows / non-Unix import traversal rejecting symlinks, reparse points, device names,
/// root escapes, and oversized files.
#[cfg(not(unix))]
pub fn open_import(root: Option<&Path>, name: &str, limit: usize) -> Result<File> {
    let root = root.ok_or_else(|| {
        Error::validation("File imports disabled. Configure a dedicated IMPORT_ROOT")
    })?;
    let parts = validate_relative_parts(name)?;
    let bad = || {
        Error::validation("Cannot open import. Check relative path, permissions and symlinks")
    };

    for part in &parts {
        let stem = part.split('.').next().unwrap_or("").to_ascii_uppercase();
        if matches!(
            stem.as_str(),
            "CON"
                | "PRN"
                | "AUX"
                | "NUL"
                | "COM1"
                | "COM2"
                | "COM3"
                | "COM4"
                | "COM5"
                | "COM6"
                | "COM7"
                | "COM8"
                | "COM9"
                | "LPT1"
                | "LPT2"
                | "LPT3"
                | "LPT4"
                | "LPT5"
                | "LPT6"
                | "LPT7"
                | "LPT8"
                | "LPT9"
        ) {
            return Err(Error::validation(
                "Provide a relative path inside IMPORT_ROOT",
            ));
        }
    }

    let root_meta = std::fs::symlink_metadata(root).map_err(|_| bad())?;
    if !root_meta.is_dir() || is_reparse_or_symlink(&root_meta) {
        return Err(bad());
    }
    let canon_root = std::fs::canonicalize(root).map_err(|_| bad())?;

    let mut cur = canon_root.clone();
    for (i, part) in parts.iter().enumerate() {
        cur.push(part);
        let st = std::fs::symlink_metadata(&cur).map_err(|_| bad())?;
        if is_reparse_or_symlink(&st) {
            return Err(bad());
        }
        if i + 1 < parts.len() {
            if !st.is_dir() {
                return Err(bad());
            }
        } else if !st.is_file() {
            return Err(Error::validation(
                "Expected a regular file within configured size limits",
            ));
        }
    }

    let canon_target = std::fs::canonicalize(&cur).map_err(|_| bad())?;
    if !canon_target.starts_with(&canon_root) {
        return Err(bad());
    }

    // The checks above name a path. These check the file that was opened, so a
    // link swapped in after them is refused instead of followed.
    let file = open_unfollowed(&canon_target).map_err(|_| bad())?;
    let meta = file.metadata().map_err(|_| bad())?;
    if is_reparse_or_symlink(&meta) || !opened_inside(&file, &canon_root) {
        return Err(bad());
    }
    if !meta.is_file() || meta.len() > (limit as u64) {
        return Err(Error::validation(
            "Expected a regular file within configured size limits",
        ));
    }
    Ok(file)
}

/// Open `path` itself. A link or junction in the last position is opened, not followed.
#[cfg(windows)]
fn open_unfollowed(path: &Path) -> std::io::Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
}

#[cfg(not(any(unix, windows)))]
fn open_unfollowed(path: &Path) -> std::io::Result<File> {
    File::open(path)
}

/// True when the opened file, by its final resolved name, lies under `root`.
#[cfg(windows)]
fn opened_inside(file: &File, root: &Path) -> bool {
    use std::ffi::{OsString, c_void};
    use std::os::windows::ffi::OsStringExt;
    use std::os::windows::io::AsRawHandle;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetFinalPathNameByHandleW(
            file: *mut c_void,
            path: *mut u16,
            len: u32,
            flags: u32,
        ) -> u32;
    }

    let mut buf = vec![0u16; 1024];
    loop {
        // Flags 0 ask for the normalized DOS name, the form `canonicalize` returns.
        let len = unsafe {
            GetFinalPathNameByHandleW(
                file.as_raw_handle() as *mut c_void,
                buf.as_mut_ptr(),
                buf.len() as u32,
                0,
            )
        } as usize;
        if len == 0 {
            return false;
        }
        if len < buf.len() {
            return Path::new(&OsString::from_wide(&buf[..len])).starts_with(root);
        }
        buf.resize(len + 1, 0);
    }
}

#[cfg(not(any(unix, windows)))]
fn opened_inside(_file: &File, _root: &Path) -> bool {
    true
}

#[cfg(not(unix))]
pub(crate) fn is_reparse_or_symlink(meta: &Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return true;
        }
    }
    false
}

pub fn read_import(root: Option<&Path>, name: &str, limit: usize) -> Result<Vec<u8>> {
    read_open_import(open_import(root, name, limit)?, limit)
}

pub(crate) fn read_open_import(file: File, limit: usize) -> Result<Vec<u8>> {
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

/// Device, file ID, size, modification time and change (Windows creation) time in ns.
pub type MetadataStamp = (u64, u64, u64, i128, i128);

/// Stat trusted model components without opening potentially blocking files on Unix.
pub(crate) fn model_file_stamp(path: &Path) -> io::Result<MetadataStamp> {
    #[cfg(windows)]
    {
        metadata_stamp(&File::open(path)?)
    }
    #[cfg(not(windows))]
    {
        std::fs::metadata(path).map(stamp_from_metadata)
    }
}

#[cfg(not(windows))]
pub fn metadata_stamp(file: &File) -> io::Result<MetadataStamp> {
    file.metadata().map(stamp_from_metadata)
}

#[cfg(not(windows))]
fn stamp_from_metadata(meta: Metadata) -> MetadataStamp {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        (
            meta.dev(),
            meta.ino(),
            meta.size(),
            meta.mtime() as i128 * 1_000_000_000 + meta.mtime_nsec() as i128,
            meta.ctime() as i128 * 1_000_000_000 + meta.ctime_nsec() as i128,
        )
    }
    #[cfg(not(unix))]
    {
        use std::time::UNIX_EPOCH;
        let to_ns = |t: std::io::Result<std::time::SystemTime>| -> i128 {
            t.ok()
                .and_then(|st| st.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_nanos() as i128)
                .unwrap_or(0)
        };
        (
            0,
            0,
            meta.len(),
            to_ns(meta.modified()),
            to_ns(meta.created()),
        )
    }
}

#[cfg(windows)]
pub fn metadata_stamp(file: &File) -> io::Result<MetadataStamp> {
    use std::os::windows::io::{AsRawHandle, RawHandle};

    // Rust 1.89 has no stable MetadataExt accessors for the volume and file ID.
    // BY_HANDLE_FILE_INFORMATION uses DWORD pairs (low, high) for each FILETIME.
    #[repr(C)]
    #[derive(Default)]
    struct ByHandleFileInformation {
        attributes: u32,
        creation: [u32; 2],
        last_access: [u32; 2],
        last_write: [u32; 2],
        volume_serial: u32,
        size_high: u32,
        size_low: u32,
        links: u32,
        index_high: u32,
        index_low: u32,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetFileInformationByHandle(file: RawHandle, info: *mut ByHandleFileInformation) -> i32;
    }

    let mut info = ByHandleFileInformation::default();
    // SAFETY: the borrowed File keeps the handle live and info is writable for the call.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let combine = |high: u32, low: u32| (u64::from(high) << 32) | u64::from(low);
    // FILETIME counts 100 ns intervals since 1601-01-01 UTC.
    let unix_ns =
        |[low, high]: [u32; 2]| (i128::from(combine(high, low)) - 116_444_736_000_000_000) * 100;
    Ok((
        u64::from(info.volume_serial),
        combine(info.index_high, info.index_low),
        combine(info.size_high, info.size_low),
        unix_ns(info.last_write),
        unix_ns(info.creation),
    ))
}

pub fn file_identity(file: &File) -> Result<String> {
    let (dev, ino, size, mtime_ns, ctime_ns) =
        metadata_stamp(file).map_err(|_| Error::runtime("Cannot identify opened file"))?;
    Ok(format!("{dev}:{ino}:{size}:{mtime_ns}:{ctime_ns}"))
}
