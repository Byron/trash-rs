use std::fs::{create_dir, File};
#[cfg(windows)]
use std::path::Path;
use std::path::PathBuf;

use log::trace;

use serial_test::serial;
use trash::{delete, delete_all};

mod util {
    use std::sync::atomic::{AtomicI32, Ordering};

    use once_cell::sync::Lazy;

    // WARNING Expecting that `cargo test` won't be invoked on the same computer more than once within
    // a single millisecond
    static INSTANCE_ID: Lazy<i64> = Lazy::new(|| jiff::Timestamp::now().as_millisecond());
    static ID_OFFSET: AtomicI32 = AtomicI32::new(0);
    pub fn get_unique_name() -> String {
        let id = ID_OFFSET.fetch_add(1, Ordering::SeqCst);
        format!("trash-test-{}-{}", *INSTANCE_ID, id)
    }

    pub fn init_logging() {
        let _ = env_logger::builder().is_test(true).try_init();
    }
}
pub use util::{get_unique_name, init_logging};

#[test]
#[serial]
fn test_delete_file() {
    init_logging();
    trace!("Started test_delete_file");

    let path = get_unique_name();
    File::create_new(&path).unwrap();

    delete(&path).unwrap();
    assert!(File::open(&path).is_err());
    trace!("Finished test_delete_file");
}

#[test]
#[serial]
fn test_delete_folder() {
    init_logging();
    trace!("Started test_delete_folder");

    let path = PathBuf::from(get_unique_name());
    create_dir(&path).unwrap();
    File::create_new(path.join("file_in_folder")).unwrap();

    assert!(path.exists());
    delete(&path).unwrap();
    assert!(!path.exists());

    trace!("Finished test_delete_folder");
}

#[test]
fn test_delete_all() {
    init_logging();
    trace!("Started test_delete_all");
    let count: usize = 3;

    let paths: Vec<_> = (0..count).map(|i| format!("test_file_to_delete_{i}")).collect();
    for path in paths.iter() {
        File::create_new(path).unwrap();
    }

    delete_all(&paths).unwrap();
    for path in paths.iter() {
        assert!(File::open(path).is_err());
    }
    trace!("Finished test_delete_all");
}

#[cfg(unix)]
mod unix {
    use log::trace;
    use std::{
        fs::{create_dir, remove_dir_all, remove_file, File},
        os::unix::fs::symlink,
        path::Path,
    };

    use super::{get_unique_name, init_logging};
    use crate::delete;
    // use crate::init_logging;

    #[test]
    #[ignore = "permission denied in more recent macOS versions"]
    fn test_delete_symlink() {
        init_logging();
        trace!("Started test_delete_symlink");
        let target_path = get_unique_name();
        File::create_new(&target_path).unwrap();

        let link_path = "test_link_to_delete";
        symlink(&target_path, link_path).unwrap();

        delete(link_path).unwrap();
        assert!(File::open(link_path).is_err());
        assert!(File::open(&target_path).is_ok());
        // Cleanup
        remove_file(&target_path).unwrap();
        trace!("Finished test_delete_symlink");
    }

    #[test]
    #[ignore = "permission denied in more recent macOS versions"]
    fn test_delete_symlink_in_folder() {
        init_logging();
        trace!("Started test_delete_symlink_in_folder");
        let target_path = "test_link_target_for_delete_from_folder";
        File::create_new(target_path).unwrap();

        let folder = Path::new("test_parent_folder_for_link_to_delete");
        create_dir(folder).unwrap();
        let link_path = folder.join("test_link_to_delete_from_folder");
        symlink(target_path, &link_path).unwrap();

        delete(&link_path).unwrap();
        assert!(File::open(link_path).is_err());
        assert!(File::open(target_path).is_ok());
        // Cleanup
        remove_file(target_path).unwrap();
        remove_dir_all(folder).unwrap();
        trace!("Finished test_delete_symlink_in_folder");
    }
}

#[test]
#[serial]
fn create_remove_single_file() {
    // Let's create and remove a single file
    let name = get_unique_name();
    File::create_new(&name).unwrap();
    trash::delete(&name).unwrap();
    assert!(File::open(&name).is_err());
}

#[cfg(all(unix, not(target_os = "macos"), not(target_os = "ios"), not(target_os = "android")))]
#[test]
#[serial]
fn create_remove_single_file_invalid_utf8() {
    use std::ffi::OsStr;
    let name = unsafe { OsStr::from_encoded_bytes_unchecked(&[168]) };
    File::create_new(name).unwrap();
    trash::delete(name).unwrap();
}

#[test]
fn recursive_file_deletion() {
    let parent_dir = tempfile::tempdir_in(".").unwrap();
    let dir1 = parent_dir.path().join("dir1");
    let dir2 = parent_dir.path().join("dir2");
    std::fs::create_dir_all(&dir1).unwrap();
    std::fs::create_dir_all(&dir2).unwrap();
    File::create_new(dir1.join("same-name")).unwrap();
    File::create_new(dir2.join("same-name")).unwrap();

    trash::delete(parent_dir.path()).unwrap();
    assert!(!parent_dir.path().exists());
}

#[test]
fn recursive_file_with_content_deletion() {
    let parent_dir = tempfile::tempdir_in(".").unwrap();
    let dir1 = parent_dir.path().join("dir1");
    let dir2 = parent_dir.path().join("dir2");
    std::fs::create_dir_all(&dir1).unwrap();
    std::fs::create_dir_all(&dir2).unwrap();
    File::create_new(dir1.join("same-name")).unwrap();
    std::fs::write(dir2.join("same-name"), b"some content").unwrap();

    trash::delete(parent_dir.path()).unwrap();
    assert!(!parent_dir.path().exists());
}

/// A file the shell refuses to recycle comes back as `Error::Os` carrying the
/// reason the shell gave for that item, and naming it — not as a bare "Some
/// operations were aborted" (issue #96). No elevation needed: everyone,
/// owner included, is denied deleting the file and anything in its folder,
/// and the owner may still change the access list back.
#[cfg(windows)]
#[test]
#[serial]
fn delete_reports_why_an_item_was_refused() {
    use windows::{
        core::HRESULT,
        Win32::{Foundation::E_ACCESSDENIED, UI::Shell::COPYENGINE_E_ACCESS_DENIED_SRC},
    };

    init_logging();
    let dir = PathBuf::from(get_unique_name());
    create_dir(&dir).unwrap();
    let file = dir.join("locked.txt");
    File::create_new(&file).unwrap();

    let icacls = |path: &Path, args: &[&str]| {
        let output = std::process::Command::new("icacls").arg(path).args(args).output().unwrap();
        assert!(output.status.success(), "icacls {path:?} {args:?}: {output:?}");
    };
    const EVERYONE: &str = "*S-1-1-0";
    icacls(&file, &["/deny", &format!("{EVERYONE}:(DE)")]);
    icacls(&dir, &["/deny", &format!("{EVERYONE}:(DC)")]);

    let result = delete(&file);

    icacls(&file, &["/remove:d", EVERYONE]);
    icacls(&dir, &["/remove:d", EVERYONE]);
    std::fs::remove_dir_all(&dir).unwrap();

    match result {
        Err(trash::Error::Os { code, description }) => {
            assert!(
                [COPYENGINE_E_ACCESS_DENIED_SRC, E_ACCESSDENIED].contains(&HRESULT(code)),
                "unexpected code {:#010x}: {description}",
                code as u32
            );
            assert!(description.contains("locked.txt"), "the item is not named: {description}");
            if HRESULT(code) == COPYENGINE_E_ACCESS_DENIED_SRC {
                assert!(description.contains("access denied"), "the reason is missing: {description}");
            } else {
                let message = windows::core::Error::from(HRESULT(code)).message();
                assert!(description.contains(&message), "the system reason is missing: {description}");
            }
        }
        other => panic!("expected Error::Os, got {other:?}"),
    }
}

/// The default quota and percentage-based policies are bounded by the volume
/// size. Also account for an explicit per-volume MaxCapacity (in MiB).
#[cfg(windows)]
fn recycle_bin_quota_upper_bound(path: &Path) -> Option<u64> {
    let output = std::process::Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", r#"
            $ErrorActionPreference = 'Stop'
            $volume = Get-Volume -FilePath $env:TRASH_TEST_FIXTURE
            if ($volume.DriveType -ne 'Fixed' -or $volume.Size -le 0) { exit 1 }
            if ($volume.Path -notmatch '^\\\\\?\\Volume(\{[0-9a-f-]{36}\})\\$') { exit 1 }
            $key = "HKEY_CURRENT_USER\Software\Microsoft\Windows\CurrentVersion\Explorer\BitBucket\Volume\$($Matches[1])"
            $maxMiB = [Microsoft.Win32.Registry]::GetValue($key, 'MaxCapacity', 0)
            if ($null -ne $maxMiB -and $maxMiB -isnot [int]) { exit 1 }
            [Math]::Max([uint64]$volume.Size, [uint64]$maxMiB * 1MB)
        "#])
        .env("TRASH_TEST_FIXTURE", path.canonicalize().ok()?)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    std::str::from_utf8(&output.stdout).ok()?.trim().parse().ok()
}

/// A file larger than the Recycle Bin may hold is left where it is, the items
/// around it are recycled, and `delete_all` names the file and the reason.
/// The shell used to ask whether to delete such a file permanently instead,
/// in a modal dialog that `FOF_NO_UI` does not suppress, so the call blocked
/// until someone answered it — forever where nobody can see the dialog, as
/// in CI. The file is sparse: 1 TiB long, next to nothing on disk.
#[cfg(windows)]
#[test]
#[serial]
fn delete_all_keeps_an_item_too_large_for_the_recycle_bin() {
    use std::{sync::mpsc, time::Duration};
    use windows::{core::HRESULT, Win32::UI::Shell::COPYENGINE_E_RECYCLE_SIZE_TOO_BIG};

    const FIXTURE_SIZE: u64 = 1 << 40;

    init_logging();
    let dir = tempfile::tempdir_in(".").unwrap();
    let before = dir.path().join(get_unique_name());
    let too_large = dir.path().join("too-large.bin");
    let after = dir.path().join(get_unique_name());
    File::create_new(&too_large).unwrap();
    let Some(quota_bound) = recycle_bin_quota_upper_bound(&too_large) else {
        eprintln!("skipped: could not determine a Recycle Bin quota bound for {too_large:?}");
        return;
    };
    if FIXTURE_SIZE <= quota_bound {
        eprintln!("skipped: the fixture may fit within the Recycle Bin quota ({quota_bound} byte upper bound)");
        return;
    }
    let output = std::process::Command::new("fsutil").args(["sparse", "setflag"]).arg(&too_large).output().unwrap();
    if !output.status.success() {
        eprintln!("skipped: could not mark {too_large:?} sparse: {output:?}");
        return;
    }
    File::options().write(true).open(&too_large).unwrap().set_len(FIXTURE_SIZE).unwrap();
    File::create_new(&before).unwrap();
    File::create_new(&after).unwrap();

    // Should the dialog come back, fail rather than wait for an answer.
    let (sender, receiver) = mpsc::channel();
    let paths = [before.clone(), too_large.clone(), after.clone()];
    std::thread::spawn(move || sender.send(delete_all(&paths)).ok());
    let result =
        receiver.recv_timeout(Duration::from_secs(60)).expect("`delete_all` did not return: a dialog is open?");

    assert!(too_large.exists(), "the file was deleted: {result:?}");
    let recycled_items = trash::os_limited::list().expect("could not list the Recycle Bin");
    let original_parent = dir.path().canonicalize().unwrap();
    for path in [&before, &after] {
        assert!(!path.try_exists().unwrap(), "{path:?} is still at its original path");
        let name = path.file_name().unwrap();
        assert!(
            recycled_items.iter().any(|item| {
                item.name == name && item.original_parent.canonicalize().is_ok_and(|parent| parent == original_parent)
            }),
            "{path:?} is missing from the Recycle Bin"
        );
    }
    match result {
        Err(trash::Error::Os { code, description }) => {
            assert_eq!(HRESULT(code), COPYENGINE_E_RECYCLE_SIZE_TOO_BIG, "unexpected code: {description}");
            assert!(description.contains("too-large.bin"), "the item is not named: {description}");
            assert!(description.contains("too large for the Recycle Bin"), "the reason is missing: {description}");
        }
        other => panic!("expected Error::Os, got {other:?}"),
    }
}

/// A file on a network share is left where it is, and `delete` says why: a
/// share has no Recycle Bin, and the shell used to delete such a file
/// permanently, without asking. The share is the administrative share of the
/// drive the tests run on, `\\localhost\C$`; only an elevated process can
/// reach it, so elsewhere there is nothing to check.
#[cfg(windows)]
#[test]
#[serial]
fn delete_keeps_an_item_on_a_network_share() {
    use windows::{core::HRESULT, Win32::UI::Shell::COPYENGINE_E_RECYCLE_BIN_NOT_FOUND};

    init_logging();
    let name = get_unique_name();
    File::create_new(&name).unwrap();
    let local = std::env::current_dir().unwrap().join(&name);
    let (drive, rest) = local.to_str().unwrap().split_once(":\\").expect("the tests run on a drive");
    let shared = PathBuf::from(format!(r"\\localhost\{drive}$\{rest}"));
    if !shared.exists() {
        std::fs::remove_file(&name).unwrap();
        eprintln!("skipped: {shared:?} cannot be reached; administrative shares need an elevated process");
        return;
    }

    let result = delete(&shared);

    let kept = Path::new(&name).exists();
    if kept {
        std::fs::remove_file(&name).unwrap();
    }
    assert!(kept, "the file was deleted: {result:?}");
    match result {
        Err(trash::Error::Os { code, description }) => {
            assert_eq!(HRESULT(code), COPYENGINE_E_RECYCLE_BIN_NOT_FOUND, "unexpected code: {description}");
            assert!(description.contains(&name), "the item is not named: {description}");
            assert!(description.contains("Recycle Bin"), "the reason is missing: {description}");
        }
        other => panic!("expected Error::Os, got {other:?}"),
    }
}
