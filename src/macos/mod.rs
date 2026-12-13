use std::{
    borrow::Cow,
    ffi::{CStr, CString},
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    process::Command,
    ptr::NonNull,
};

use log::trace;
use objc2::{msg_send, rc::Retained, ClassType};
use objc2_foundation::{NSFileManager, NSURL};

use crate::{into_unknown, Error, TrashContext};

#[derive(Copy, Clone, Debug)]
/// There are 2 ways to trash files: via the ≝Finder app or via the OS NsFileManager call
///
///   | <br>Feature            |≝<br>Finder     |<br>NsFileManager |
///   |:-----------------------|:--------------:|:----------------:|
///   |Undo via "Put back"     | ✓              | ✗                |
///   |Speed                   | ✗<br>Slower    | ✓<br>Faster      |
///   |No sound                | ✗              | ✓                |
///   |No extra permissions    | ✗              | ✓                |
///
pub enum DeleteMethod {
    /// Use an `osascript`, asking the Finder application to delete the files.
    ///
    /// - Might ask the user to give additional permissions to the app
    /// - Produces the sound that Finder usually makes when deleting a file
    /// - Shows the "Put Back" option in the context menu, when using the Finder application
    /// - Requires paths to be valid UTF-8
    ///
    /// This is the default.
    Finder,

    /// Use `trashItemAtURL` from the `NSFileManager` object to delete the files.
    ///
    /// - Somewhat faster than the `Finder` method
    /// - Does *not* require additional permissions
    /// - Does *not* produce the sound that Finder usually makes when deleting a file
    /// - Does *not* show the "Put Back" option on some systems (the file may be restored by for
    ///   example dragging out from the Trash folder). This is a macOS bug. Read more about it
    ///   at:
    ///   - <https://github.com/sindresorhus/macos-trash/issues/4>
    ///   - <https://github.com/Byron/trash-rs/issues/14>
    NsFileManager,
}
impl DeleteMethod {
    /// Returns `DeleteMethod::Finder`
    pub const fn new() -> Self {
        DeleteMethod::Finder
    }
}
impl Default for DeleteMethod {
    fn default() -> Self {
        Self::new()
    }
}
#[derive(Clone, Default, Debug)]
pub struct PlatformTrashContext {
    delete_method: DeleteMethod,
}
impl PlatformTrashContext {
    pub const fn new() -> Self {
        Self { delete_method: DeleteMethod::new() }
    }
}
pub trait TrashContextExtMacos {
    fn set_delete_method(&mut self, method: DeleteMethod);
    fn delete_method(&self) -> DeleteMethod;
}
impl TrashContextExtMacos for TrashContext {
    fn set_delete_method(&mut self, method: DeleteMethod) {
        self.platform_specific.delete_method = method;
    }
    fn delete_method(&self) -> DeleteMethod {
        self.platform_specific.delete_method
    }
}
impl TrashContext {
    pub(crate) fn delete_all_canonicalized(&self, full_paths: Vec<PathBuf>) -> Result<(), Error> {
        match self.platform_specific.delete_method {
            DeleteMethod::Finder => delete_using_finder(&full_paths),
            DeleteMethod::NsFileManager => delete_using_file_mgr(&full_paths),
        }
    }
}

fn delete_using_file_mgr<P: AsRef<Path>>(full_paths: &[P]) -> Result<(), Error> {
    trace!("Starting delete_using_file_mgr");
    // Reject an unrepresentable path before trashing any item in the batch.
    let urls = full_paths.iter().map(|path| file_manager_url(path.as_ref())).collect::<Result<Vec<_>, _>>()?;
    let file_mgr = NSFileManager::defaultManager();
    for (path, url) in full_paths.iter().zip(urls) {
        let path = path.as_ref();

        trace!("Calling trashItemAtURL");
        let res = file_mgr.trashItemAtURL_resultingItemURL_error(&url, None);
        trace!("Finished trashItemAtURL");

        if let Err(err) = res {
            return Err(Error::Unknown {
                description: format!("While deleting '{path:?}', `trashItemAtURL` failed: {err}"),
            });
        }
    }
    Ok(())
}

fn file_manager_url(path: &Path) -> Result<Retained<NSURL>, Error> {
    let bytes = CString::new(path.as_os_str().as_bytes()).map_err(|_| nul_in_path(path))?;
    // A URL can preserve bytes that its text `path` property cannot represent. Never substitute
    // text such as `%80` for a raw byte: that would name a different file on some file systems.
    // Do not append a directory separator to a symlink that points to a directory.
    let is_dir = path.symlink_metadata().is_ok_and(|metadata| metadata.is_dir());
    file_url_from_bytes(&bytes, is_dir).filter(|url| url_preserves_path(url, &bytes)).ok_or_else(|| Error::Unknown {
        description: format!("Foundation could not represent {path:?} as a file URL without changing its bytes"),
    })
}

fn file_url_from_bytes(path: &CStr, is_dir: bool) -> Option<Retained<NSURL>> {
    // Accept a nil result: the generated binding assumes a path in canonical UTF-8.
    // SAFETY: `path` is a NUL-terminated C string that remains valid throughout the call.
    unsafe {
        msg_send![NSURL::class(), fileURLWithFileSystemRepresentation: path.as_ptr(), isDirectory: is_dir, relativeToURL: None::<&NSURL>]
    }
}

fn url_preserves_path(url: &NSURL, path: &CStr) -> bool {
    // Leave room for a directory URL's trailing slash, even though it is stripped on output.
    let mut round_trip = vec![0u8; path.to_bytes_with_nul().len() + 1];
    let buffer = NonNull::new(round_trip.as_mut_ptr().cast()).unwrap();
    // SAFETY: `buffer` points to `round_trip.len()` writable bytes.
    let ok = unsafe { url.getFileSystemRepresentation_maxLength(buffer, round_trip.len()) };
    ok && CStr::from_bytes_until_nul(&round_trip).is_ok_and(|bytes| bytes == path)
}

fn nul_in_path(path: &Path) -> Error {
    Error::Unknown { description: format!("Path {path:?} contains a NUL byte") }
}

fn delete_using_finder<P: AsRef<Path>>(full_paths: &[P]) -> Result<(), Error> {
    let script = finder_script(full_paths)?;
    let result = Command::new("osascript").args(["-e", &script]).output().map_err(into_unknown)?;
    if !result.status.success() {
        let stderr = String::from_utf8_lossy(&result.stderr);
        match result.status.code() {
            None => {
                return Err(Error::Unknown {
                    description: format!("The AppleScript exited with error. stderr: {}", stderr),
                })
            }

            Some(code) => {
                return Err(Error::Os {
                    code,
                    description: format!("The AppleScript exited with error. stderr: {}", stderr),
                })
            }
        };
    }
    Ok(())
}

fn finder_script<P: AsRef<Path>>(full_paths: &[P]) -> Result<String, Error> {
    let posix_files = full_paths
        .iter()
        .map(|path| {
            let path = path.as_ref();
            let text = path.to_str().ok_or_else(|| Error::ConvertOsString { original: path.as_os_str().to_owned() })?;
            if text.contains('\0') {
                return Err(nul_in_path(path));
            }
            Ok(format!(r#"POSIX file "{}""#, esc_quote(text)))
        })
        .collect::<Result<Vec<_>, _>>()?
        .join(", ");
    Ok(format!("tell application \"Finder\" to delete {{ {posix_files} }}"))
}

/// Escapes `"` or `\` with `\` for use in AppleScript text
fn esc_quote(s: &str) -> Cow<'_, str> {
    if s.contains(['"', '\\']) {
        let mut r = String::with_capacity(s.len());
        let chars = s.chars();
        for c in chars {
            match c {
                '"' | '\\' => {
                    r.push('\\');
                    r.push(c);
                } // escapes quote/escape char
                _ => {
                    r.push(c);
                } // no escape required
            }
        }
        Cow::Owned(r)
    } else {
        Cow::Borrowed(s)
    }
}

#[cfg(test)]
mod tests;
