use crate::{
    macos::{
        file_manager_url, file_url_from_bytes, finder_script, url_preserves_path, DeleteMethod, TrashContextExtMacos,
    },
    tests::{get_unique_name, init_logging},
    Error, TrashContext,
};
use serial_test::serial;
use std::ffi::{CString, OsStr};
use std::fs::{self, File};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

#[test]
#[serial]
fn test_delete_with_finder_quoted_paths() {
    init_logging();
    let mut trash_ctx = TrashContext::default();
    trash_ctx.set_delete_method(DeleteMethod::Finder);

    let mut path1 = PathBuf::from(get_unique_name());
    let mut path2 = PathBuf::from(get_unique_name());
    path1.set_extension(r#"a"b,"#);
    path2.set_extension(r#"x80=%80 slash=\ pc=% quote=" comma=,"#);
    File::create_new(&path1).unwrap();
    File::create_new(&path2).unwrap();
    trash_ctx.delete_all([&path1, &path2]).unwrap();
    assert!(!path1.exists());
    assert!(!path2.exists());
}

#[test]
#[serial]
fn test_delete_with_ns_file_manager() {
    init_logging();
    let mut trash_ctx = TrashContext::default();
    trash_ctx.set_delete_method(DeleteMethod::NsFileManager);

    let path = get_unique_name();
    File::create_new(&path).unwrap();
    trash_ctx.delete(&path).unwrap();
    assert!(File::open(&path).is_err());
}

#[test]
fn test_path_preflight_file_manager_distinguishes_literal_percent_from_raw_byte() {
    // HFS+ can resolve both spellings to the same file. Test the URL representation, not lookup.
    let literal = Path::new("/tmp/%80");
    let invalid = Path::new(OsStr::from_bytes(b"/tmp/\x80"));
    let literal_bytes = CString::new(literal.as_os_str().as_bytes()).unwrap();
    let invalid_bytes = CString::new(invalid.as_os_str().as_bytes()).unwrap();

    let literal_url = file_manager_url(literal).unwrap();
    assert!(url_preserves_path(&literal_url, &literal_bytes));
    assert!(!url_preserves_path(&literal_url, &invalid_bytes));

    match file_manager_url(invalid) {
        Ok(url) => {
            assert!(url_preserves_path(&url, &invalid_bytes));
            assert!(!url_preserves_path(&url, &literal_bytes));
        }
        Err(Error::Unknown { .. }) => {
            // It is OK to reject this path only if Foundation cannot represent it byte-for-byte.
            let is_dir = invalid.symlink_metadata().is_ok_and(|metadata| metadata.is_dir());
            let candidate = file_url_from_bytes(&invalid_bytes, is_dir);
            assert!(!candidate.is_some_and(|url| url_preserves_path(&url, &invalid_bytes)));
        }
        Err(err) => panic!("unexpected path conversion error: {err}"),
    }
}

#[test]
fn test_path_preflight_file_manager_preserves_utf8_directory() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().canonicalize().unwrap().join(r#"café %80 " \"#);
    fs::create_dir(&dir).unwrap();

    let url = file_manager_url(&dir).unwrap();
    assert!(url.hasDirectoryPath());
    assert!(url_preserves_path(&url, &CString::new(dir.as_os_str().as_bytes()).unwrap()));

    let link = dir.with_file_name("link");
    std::os::unix::fs::symlink(&dir, &link).unwrap();
    let url = file_manager_url(&link).unwrap();
    assert!(!url.hasDirectoryPath());
    assert!(url_preserves_path(&url, &CString::new(link.as_os_str().as_bytes()).unwrap()));
}

#[test]
fn test_path_preflight_finder_preserves_literal_percent_and_rejects_raw_byte() {
    let literal = Path::new(r#"/tmp/café %80 " \"#);
    let invalid = Path::new(OsStr::from_bytes(b"/tmp/caf\xc3\xa9 \x80 \" \\"));
    assert_eq!(
        finder_script(&[literal]).unwrap(),
        r#"tell application "Finder" to delete { POSIX file "/tmp/café %80 \" \\" }"#,
    );
    assert!(matches!(
        finder_script(&[literal, invalid]),
        Err(Error::ConvertOsString { original }) if original == invalid.as_os_str()
    ));
}

#[test]
fn test_path_preflight_rejects_nul() {
    let invalid = Path::new("/tmp/%80\0suffix");
    assert!(file_manager_url(invalid).is_err());
    assert!(finder_script(&[invalid]).is_err());
}
