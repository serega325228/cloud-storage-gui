use std::ffi::{CStr, CString, OsStr, c_char, c_int, c_void};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::ptr;

use anyhow::{Context, Result, ensure};
use tempfile::{TempPath, tempdir_in};

unsafe extern "C" {
    fn cs_cache_directory() -> *mut c_char;
    fn cs_send_text(bytes: *const u8, len: usize, share: c_int) -> c_int;
    fn cs_document_picker(export_path: *const c_char, imported_path: *mut *mut c_char) -> c_int;
    fn free(ptr: *mut c_void);
}

pub fn copy_text(text: &str) -> Result<()> {
    // The main queue copies the UTF-8 bytes before returning to this worker.
    ensure!(
        unsafe { cs_send_text(text.as_ptr(), text.len(), 0) } != 0,
        "Clipboard unavailable"
    );
    Ok(())
}

pub fn share_url(url: &str) -> Result<()> {
    ensure!(
        unsafe { cs_send_text(url.as_ptr(), url.len(), 1) } != 0,
        "Sharing unavailable"
    );
    Ok(())
}

// The document picker and cache directory return paths allocated with strdup.
unsafe fn take_path(raw: *mut c_char) -> Result<PathBuf> {
    ensure!(!raw.is_null(), "iOS could not provide a local file path");
    let path = PathBuf::from(OsStr::from_bytes(unsafe { CStr::from_ptr(raw) }.to_bytes()));
    unsafe { free(raw.cast()) };
    Ok(path)
}

pub fn cache_dir() -> Result<PathBuf> {
    unsafe { take_path(cs_cache_directory()) }
}

fn file_name(path: &Path) -> Result<&str> {
    ensure!(path.symlink_metadata()?.is_file(), "Select a regular file");
    let name = path
        .file_name()
        .and_then(OsStr::to_str)
        .context("Invalid file name")?;
    ensure!(
        !name.trim().is_empty() && !name.contains('\\') && !name.chars().any(char::is_control),
        "Invalid file name"
    );
    Ok(name)
}

fn completed(status: c_int) -> Result<bool> {
    ensure!(status >= 0, "Could not open the iOS document picker");
    Ok(status != 0)
}

pub fn pick() -> Result<Option<PathBuf>> {
    let mut raw = ptr::null_mut();
    // The native call waits on this worker, never on the UIKit thread.
    if !completed(unsafe { cs_document_picker(ptr::null(), &mut raw) })? {
        return Ok(None);
    }

    // UIKit imported a sandbox copy. Move it rather than copying the bytes again;
    // both guards clean up automatically if validation or the move fails.
    let imported = TempPath::try_from_path(unsafe { take_path(raw)? })?;
    let name = file_name(&imported)?;
    let dir = tempdir_in(cache_dir()?)?;
    let destination = dir.path().join(name);
    imported.persist(&destination)?;
    let _ = dir.keep();
    Ok(Some(destination))
}

pub fn export(path: &Path) -> Result<bool> {
    file_name(path)?;
    let path = CString::new(path.as_os_str().as_bytes())?;
    // UIKit copies the file. The path remains valid until the picker finishes.
    completed(unsafe { cs_document_picker(path.as_ptr(), ptr::null_mut()) })
}
