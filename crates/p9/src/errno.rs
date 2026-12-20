//! Linux errno values carried in `Rlerror` replies, and the pure mapping from
//! host errors (`io::ErrorKind` plus raw OS codes) onto those values.

use std::io::{self, ErrorKind};

pub(crate) const EPERM: u32 = 1;
pub(crate) const ENOENT: u32 = 2;
pub(crate) const EIO: u32 = 5;
pub(crate) const EBADF: u32 = 9;
pub(crate) const EACCES: u32 = 13;
pub(crate) const EEXIST: u32 = 17;
pub(crate) const ENOTDIR: u32 = 20;
pub(crate) const EISDIR: u32 = 21;
pub(crate) const EINVAL: u32 = 22;
pub(crate) const EMFILE: u32 = 24;
pub(crate) const EFBIG: u32 = 27;
pub(crate) const ENOSPC: u32 = 28;
pub(crate) const EROFS: u32 = 30;
pub(crate) const ENAMETOOLONG: u32 = 36;
pub(crate) const ENOSYS: u32 = 38;
pub(crate) const ENOTEMPTY: u32 = 39;
pub(crate) const ENOTSUP: u32 = 95;

/// Maps an `io::Error` onto a Linux errno. See [`errno_for_parts`].
pub(crate) fn errno_for(err: &io::Error) -> u32 {
    errno_for_parts(err.kind(), err.raw_os_error())
}

/// Pure mapping from an error kind and an optional raw OS code to a Linux errno.
///
/// A raw code the platform table recognises wins; otherwise the kind decides.
/// On Windows the Win32 code table is used; on Linux the raw value is already a
/// Linux errno. Other Unix hosts fall back to the kind, because their errno
/// numbering differs.
pub(crate) fn errno_for_parts(kind: ErrorKind, raw: Option<i32>) -> u32 {
    let from_raw = raw.and_then(|code| {
        if cfg!(windows) {
            windows_code_to_errno(code)
        } else if cfg!(target_os = "linux") {
            posix_code_to_errno(code)
        } else {
            None
        }
    });
    from_raw.unwrap_or_else(|| kind_to_errno(kind))
}

/// Linux errno values that are numerically identical to the host's on Linux.
pub(crate) fn posix_code_to_errno(code: i32) -> Option<u32> {
    match code {
        1 | 2 | 5 | 9 | 13 | 17 | 18 | 20 | 21 | 22 | 24 | 27 | 28 | 30 | 36 | 38 | 39 | 95 => {
            Some(code as u32)
        }
        _ => None,
    }
}

/// Win32 error codes (as returned by `GetLastError`) mapped to Linux errno.
pub(crate) fn windows_code_to_errno(code: i32) -> Option<u32> {
    Some(match code {
        2 | 3 => ENOENT,                      // FILE_NOT_FOUND, PATH_NOT_FOUND
        5 | 32 | 33 | 1920 | 1921 => EACCES, // ACCESS_DENIED, sharing/lock violation, CANT_ACCESS_FILE, CANT_RESOLVE_FILENAME (link loops)
        19 => EROFS,                          // WRITE_PROTECT
        39 | 112 => ENOSPC,                   // HANDLE_DISK_FULL, DISK_FULL
        50 => ENOTSUP,                        // NOT_SUPPORTED
        80 | 183 => EEXIST,                   // FILE_EXISTS, ALREADY_EXISTS
        87 | 123 | 161 => EINVAL,             // INVALID_PARAMETER, INVALID_NAME, BAD_PATHNAME
        145 => ENOTEMPTY,                     // DIR_NOT_EMPTY
        206 => ENAMETOOLONG,                  // FILENAME_EXCED_RANGE
        267 => ENOTDIR,                       // DIRECTORY
        _ => return None,
    })
}

/// Error kind fallback used when no raw code applies.
pub(crate) fn kind_to_errno(kind: ErrorKind) -> u32 {
    match kind {
        ErrorKind::NotFound => ENOENT,
        ErrorKind::PermissionDenied => EACCES,
        ErrorKind::AlreadyExists => EEXIST,
        ErrorKind::NotADirectory => ENOTDIR,
        ErrorKind::IsADirectory => EISDIR,
        ErrorKind::DirectoryNotEmpty => ENOTEMPTY,
        ErrorKind::ReadOnlyFilesystem => EROFS,
        ErrorKind::StorageFull => ENOSPC,
        ErrorKind::FileTooLarge => EFBIG,
        ErrorKind::InvalidInput | ErrorKind::InvalidData => EINVAL,
        ErrorKind::Unsupported => ENOTSUP,
        _ => EIO,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds_map_to_linux_errno() {
        assert_eq!(kind_to_errno(ErrorKind::NotFound), ENOENT);
        assert_eq!(kind_to_errno(ErrorKind::PermissionDenied), EACCES);
        assert_eq!(kind_to_errno(ErrorKind::AlreadyExists), EEXIST);
        assert_eq!(kind_to_errno(ErrorKind::NotADirectory), ENOTDIR);
        assert_eq!(kind_to_errno(ErrorKind::IsADirectory), EISDIR);
        assert_eq!(kind_to_errno(ErrorKind::DirectoryNotEmpty), ENOTEMPTY);
        assert_eq!(kind_to_errno(ErrorKind::ReadOnlyFilesystem), EROFS);
        assert_eq!(kind_to_errno(ErrorKind::StorageFull), ENOSPC);
        assert_eq!(kind_to_errno(ErrorKind::FileTooLarge), EFBIG);
        assert_eq!(kind_to_errno(ErrorKind::InvalidInput), EINVAL);
        assert_eq!(kind_to_errno(ErrorKind::InvalidData), EINVAL);
        assert_eq!(kind_to_errno(ErrorKind::Unsupported), ENOTSUP);
        assert_eq!(kind_to_errno(ErrorKind::TimedOut), EIO);
        assert_eq!(kind_to_errno(ErrorKind::Other), EIO);
    }

    #[test]
    fn windows_codes_map_to_linux_errno() {
        assert_eq!(windows_code_to_errno(2), Some(ENOENT));
        assert_eq!(windows_code_to_errno(3), Some(ENOENT));
        assert_eq!(windows_code_to_errno(5), Some(EACCES));
        assert_eq!(windows_code_to_errno(32), Some(EACCES));
        assert_eq!(windows_code_to_errno(19), Some(EROFS));
        assert_eq!(windows_code_to_errno(112), Some(ENOSPC));
        assert_eq!(windows_code_to_errno(183), Some(EEXIST));
        assert_eq!(windows_code_to_errno(87), Some(EINVAL));
        assert_eq!(windows_code_to_errno(145), Some(ENOTEMPTY));
        assert_eq!(windows_code_to_errno(206), Some(ENAMETOOLONG));
        assert_eq!(windows_code_to_errno(267), Some(ENOTDIR));
        assert_eq!(windows_code_to_errno(1), None);
    }

    #[test]
    fn posix_codes_are_identity_only_for_known_values() {
        assert_eq!(posix_code_to_errno(2), Some(ENOENT));
        assert_eq!(posix_code_to_errno(39), Some(ENOTEMPTY));
        assert_eq!(posix_code_to_errno(40), None);
        assert_eq!(posix_code_to_errno(-1), None);
    }

    #[test]
    fn raw_code_is_used_on_the_current_platform_or_kind_falls_back() {
        // 145 is ERROR_DIR_NOT_EMPTY on Windows; on Linux it is not a known
        // errno, so the kind decides.
        let expected = if cfg!(windows) { ENOTEMPTY } else { EIO };
        assert_eq!(errno_for_parts(ErrorKind::Other, Some(145)), expected);
        // Raw 2 is ENOENT on Linux; on Windows 2 is also FILE_NOT_FOUND.
        if cfg!(any(windows, target_os = "linux")) {
            assert_eq!(errno_for_parts(ErrorKind::Other, Some(2)), ENOENT);
        }
        assert_eq!(errno_for_parts(ErrorKind::AlreadyExists, None), EEXIST);
    }

    #[test]
    fn io_error_wrapper_uses_its_kind() {
        let err = io::Error::from(ErrorKind::NotADirectory);
        assert_eq!(errno_for(&err), ENOTDIR);
    }
}
