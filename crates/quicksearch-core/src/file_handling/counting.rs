//! Fast subtree entry counting for progress denominators: a plain directory
//! scan, or raw directory enumeration on Windows.

/// The oracle [`count_tree_entries_win32`] is tested against. Gated on
/// `test` as well as `windows` because its only caller is a Windows-only
/// test; the `walkdir` import is local because a file-level one is invisible
/// to a host that cannot compile this branch.
#[cfg(all(windows, test))]
pub(super) fn count_tree_entries_walkdir(
    path: &str,
    cancel: &std::sync::atomic::AtomicBool,
) -> Result<usize, String> {
    use std::sync::atomic::Ordering;
    use walkdir::WalkDir;

    let mut n = 0usize;
    // Unreadable subtrees are skipped: this is only a progress estimate.
    for entry in WalkDir::new(path).min_depth(1) {
        if cancel.load(Ordering::Relaxed) {
            return Err("count cancelled".to_string());
        }
        if entry.is_ok() {
            n += 1;
        }
    }
    Ok(n)
}

/// Count tree entries by reading directories in bulk through
/// `GetFileInformationByHandleEx`: one syscall per 64 KiB of directory data
/// instead of `read_dir`'s one per entry. Iterative so a deep tree cannot
/// exhaust the stack. Links (junctions, directory symlinks, mount points) are
/// counted, not followed, like the walker.
#[cfg(windows)]
pub(super) fn count_tree_entries_win32(
    path: &str,
    cancel: &std::sync::atomic::AtomicBool,
) -> Result<usize, String> {
    use std::ffi::OsString;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::sync::atomic::Ordering;
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FileIdBothDirectoryInfo, GetFileInformationByHandleEx,
        FILE_FLAG_BACKUP_SEMANTICS, FILE_ID_BOTH_DIR_INFO, FILE_LIST_DIRECTORY, FILE_SHARE_DELETE,
        FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };

    const BUFFER_BYTES: usize = 64 * 1024;

    /// `FILE_ATTRIBUTE_DIRECTORY`, const-asserted against the real header.
    const ATTR_DIRECTORY: u32 = 0x10;
    const _: () = assert!(
        ATTR_DIRECTORY == windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_DIRECTORY
    );

    /// For a reparse point `EaSize` holds the tag; this is its name-surrogate
    /// bit, std's `is_symlink` test. OneDrive's `CLOUD_*` tags lack it.
    const NAME_SURROGATE: u32 = 0x2000_0000;

    fn wide(path: &std::path::Path) -> Vec<u16> {
        path.as_os_str().encode_wide().chain(Some(0)).collect()
    }

    // The verbatim (`\\?\`) form, so paths past MAX_PATH and names ending in
    // a dot or a space open; `join` keeps the prefix.
    let mut pending = vec![std::fs::canonicalize(path).unwrap_or_else(|_| path.into())];
    let mut count = 0usize;
    // `u64` elements for the records' 8-byte alignment.
    let mut buffer = vec![0u64; BUFFER_BYTES / 8];

    while let Some(dir) = pending.pop() {
        if cancel.load(Ordering::Relaxed) {
            return Err("count cancelled".to_string());
        }

        // FILE_FLAG_BACKUP_SEMANTICS makes CreateFileW open a directory
        // rather than fail.
        let handle = unsafe {
            CreateFileW(
                wide(&dir).as_ptr(),
                FILE_LIST_DIRECTORY,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS,
                0,
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            // An unreadable directory costs its own entries, not the tree's.
            continue;
        }

        loop {
            // Returns zero both on error and at the end of the listing.
            let ok = unsafe {
                GetFileInformationByHandleEx(
                    handle,
                    FileIdBothDirectoryInfo,
                    buffer.as_mut_ptr().cast(),
                    BUFFER_BYTES as u32,
                )
            };
            if ok == 0 {
                break;
            }

            let mut offset = 0usize;
            loop {
                if cancel.load(Ordering::Relaxed) {
                    unsafe { CloseHandle(handle) };
                    return Err("count cancelled".to_string());
                }
                // SAFETY: the API filled `buffer` with a chain of these
                // records, each at the offset the previous one gave, and
                // keeps every record 8-byte aligned, which the `u64` buffer
                // makes true in memory. The pointer is derived from the whole
                // buffer, so its provenance covers the name past the
                // struct's `[u16; 1]`; fields are read through it without
                // forming a reference.
                let info = unsafe {
                    buffer
                        .as_ptr()
                        .cast::<u8>()
                        .add(offset)
                        .cast::<FILE_ID_BOTH_DIR_INFO>()
                };
                let (attributes, ea_size, name_bytes, next) = unsafe {
                    (
                        (*info).FileAttributes,
                        (*info).EaSize,
                        (*info).FileNameLength,
                        (*info).NextEntryOffset,
                    )
                };

                // FileNameLength is in bytes; FileName is UTF-16 and not
                // NUL-terminated, so the length alone says where it ends.
                let name = unsafe {
                    std::slice::from_raw_parts(
                        (&raw const (*info).FileName).cast::<u16>(),
                        name_bytes as usize / 2,
                    )
                };
                let name = OsString::from_wide(name);

                // "." and ".." are entries of the listing, not of the tree.
                let is_dot = name == "." || name == "..";
                if !is_dot {
                    count += 1;
                    let link = crate::platform::attributes_are_reparse_point(attributes)
                        && ea_size & NAME_SURROGATE != 0;
                    if attributes & ATTR_DIRECTORY != 0 && !link {
                        pending.push(dir.join(&name));
                    }
                }

                match next {
                    0 => break,
                    next => offset += next as usize,
                }
            }
        }
        unsafe { CloseHandle(handle) };
    }
    Ok(count)
}

/// Rough tree entry count for progress totals; `cancel` stops it rather than
/// letting it scan an entire root after the run stopped. Its scope is not
/// identical to the walker's classified file count.
pub fn count_tree_entries_fast(
    path: &str,
    cancel: &std::sync::atomic::AtomicBool,
) -> Result<usize, String> {
    #[cfg(windows)]
    return count_tree_entries_win32(path, cancel);

    #[cfg(not(windows))]
    {
        // The root is an entry of its own.
        let mut count = 1;
        // Iterative so a deep tree cannot exhaust the stack. Links are
        // counted, not followed: `DirEntry::file_type` is the entry's own.
        let mut pending = vec![std::path::PathBuf::from(path)];
        while let Some(dir) = pending.pop() {
            // Here as well as per entry: a run of empty or unreadable
            // directories yields no entry to check at.
            if cancel.load(std::sync::atomic::Ordering::Relaxed) {
                return Err("count cancelled".to_string());
            }
            let entries = match std::fs::read_dir(&dir) {
                Ok(entries) => entries,
                Err(e) if count == 1 && e.kind() == std::io::ErrorKind::NotFound => {
                    return Err(e.to_string())
                }
                // An unreadable directory costs its own entries, not the
                // tree's.
                Err(_) => continue,
            };
            for entry in entries.flatten() {
                if cancel.load(std::sync::atomic::Ordering::Relaxed) {
                    return Err("count cancelled".to_string());
                }
                count += 1;
                if entry.file_type().is_ok_and(|t| t.is_dir()) {
                    pending.push(entry.path());
                }
            }
        }
        Ok(count)
    }
}
