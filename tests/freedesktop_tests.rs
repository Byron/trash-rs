// Freedesktop trash tests that run entirely inside privileged Docker containers.
//
// Every test case spins up a fresh Ubuntu 24.04 container with CAP_SYS_ADMIN
// (needed for `mount`) and copies the `trash` example binary in via the Docker
// API. All filesystem mutations happen inside the container, so the host is
// never touched.
//
// Prerequisites:
// - Docker daemon running and accessible to the current user.
// - Build the `trash` example binary first:
//   `cargo build --example trash`
// - Run this test target explicitly, since the tests are ignored by default:
//   `cargo test --test freedesktop_tests -- --ignored`.

#![cfg(target_os = "linux")]

use serial_test::serial;
use std::path::{Path, PathBuf};
use testcontainers::{core::ExecCommand, runners::AsyncRunner, ContainerAsync, GenericImage, ImageExt};

const IMAGE: &str = "ubuntu";
const TAG: &str = "24.04";
const HELPER_PATH: &str = "/usr/local/bin/trash";

// ── helpers ──────────────────────────────────────────────────────────────────

/// Locate the compiled `trash` example next to the running integration test.
///
/// Cargo does not expose example paths through `CARGO_BIN_EXE_*`, so derive
/// `target/<triple?>/<profile>/examples/trash` from the current test binary,
/// whether Cargo runs it from `deps/` or `build/trash/<hash>/out/`.
fn find_trash_binary(test_exe: &Path) -> PathBuf {
    test_exe.ancestors().map(|dir| dir.join("examples/trash")).find(|helper| helper.is_file()).unwrap_or_else(|| {
        panic!("trash example not found above {test_exe:?} (build it by running 'cargo build --example trash')")
    })
}

#[test]
fn finds_trash_example_in_both_cargo_layouts() {
    let target = tempfile::tempdir().unwrap();
    let profile = target.path().join("x86_64-unknown-linux-gnu/debug");
    let helper = profile.join("examples/trash");
    std::fs::create_dir_all(helper.parent().unwrap()).unwrap();
    std::fs::write(&helper, "").unwrap();

    for test_path in ["deps/freedesktop_tests-hash", "build/trash/hash/out/freedesktop_tests-hash"] {
        assert_eq!(find_trash_binary(&profile.join(test_path)), helper);
    }
}

struct TestContainer {
    inner: ContainerAsync<GenericImage>,
}

impl TestContainer {
    /// Start a privileged container with the `trash` example binary copied in.
    async fn start() -> Self {
        let test_exe = std::env::current_exe().expect("failed to locate the running test binary");
        let helper = find_trash_binary(&test_exe);
        let inner = GenericImage::new(IMAGE, TAG)
            // Keep the container alive for the duration of the test.
            .with_cmd(["sleep", "infinity"])
            // CAP_SYS_ADMIN is required for `mount` inside the container.
            .with_privileged(true)
            .with_copy_to(HELPER_PATH, helper)
            .start()
            .await
            .expect("failed to start container");

        let container = Self { inner };
        // Ensure the copied binary is executable inside the container.
        container.exec_ok(&format!("chmod +x {HELPER_PATH}")).await;
        container
    }

    /// Execute a shell command inside the container and return its exit code.
    ///
    /// `exit_code()` can return `Ok(None)` while the process is still running.
    /// Poll for the exit code for up to 5 seconds.
    async fn exec_cmd(&self, cmd: &str) -> i64 {
        let result = self
            .inner
            .exec(ExecCommand::new(["sh", "-c", cmd]))
            .await
            .unwrap_or_else(|e| panic!("exec({cmd:?}) failed to launch: {e}"));

        for attempt in 0..50 {
            match result.exit_code().await {
                Ok(Some(code)) => return code,
                Ok(None) => {
                    if attempt == 49 {
                        panic!("exec({cmd:?}) never exited after 5 s");
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                }
                Err(e) => panic!("exit_code() for exec({cmd:?}) failed: {e}"),
            }
        }
        unreachable!()
    }

    /// Execute a setup command and panic if it fails.
    async fn exec_ok(&self, cmd: &str) {
        let code = self.exec_cmd(cmd).await;
        assert_eq!(code, 0, "setup command exited {code}: {cmd}");
    }

    /// Run `trash::delete` in the container with optional env vars via
    /// the copied `trash` example binary.
    async fn delete(&self, env_vars: &[&str], path: &str) -> i64 {
        let env_prefix = env_vars.join(" ");
        let cmd = if env_prefix.is_empty() {
            format!("{HELPER_PATH} delete {path}")
        } else {
            format!("{env_prefix} {HELPER_PATH} delete {path}")
        };
        self.exec_cmd(&cmd).await
    }

    async fn path_is_file(&self, path: &str) -> bool {
        self.exec_cmd(&format!("test -f {path}")).await == 0
    }

    async fn path_exists(&self, path: &str) -> bool {
        self.exec_cmd(&format!("test -e {path}")).await == 0
    }
}

// ── test cases ────────────────────────────────────────────────────────────────

/// The home trash directory (`$HOME/.local/share/Trash`) is a regular directory.
/// Deleting a file should succeed and place it under `Trash/files/`.
#[tokio::test]
#[ignore = "requires a working Docker daemon and privileged containers"]
#[serial]
async fn trash_is_dir() {
    let c = TestContainer::start().await;

    c.exec_ok("mkdir -p /home/u/.local/share/Trash && touch /target-file").await;

    let code = c.delete(&["HOME=/home/u"], "/target-file").await;
    assert_eq!(code, 0, "delete to a directory trash should succeed");

    let verify = c.path_is_file("/home/u/.local/share/Trash/files/target-file").await;
    assert!(verify, "file should appear in Trash/files/");
    c.exec_ok("grep -Fxq 'Path=/target-file' /home/u/.local/share/Trash/info/target-file.trashinfo").await;
}

/// The home trash path is a regular *file* (not a directory).
/// The trash operation should fail because it cannot create subdirectories inside it.
#[tokio::test]
#[ignore = "requires a working Docker daemon and privileged containers"]
#[serial]
async fn trash_is_file() {
    let c = TestContainer::start().await;

    c.exec_ok("mkdir -p /home/u/.local/share && touch /home/u/.local/share/Trash && touch /target-file").await;

    let code = c.delete(&["HOME=/home/u"], "/target-file").await;
    assert_ne!(code, 0, "delete when Trash is a file should fail");

    // The source file must still be present.
    let still_there = c.path_is_file("/target-file").await;
    assert!(still_there, "source file must not have been removed on failure");
}

/// The home trash path is a symbolic link that points to a *directory*.
/// This is valid – the library follows the symlink and uses the target directory.
#[tokio::test]
#[ignore = "requires a working Docker daemon and privileged containers"]
#[serial]
async fn trash_is_symlink_to_dir() {
    let c = TestContainer::start().await;

    c.exec_ok(
        "mkdir /actual-trash && \
         mkdir -p /home/u/.local/share && \
         ln -s /actual-trash /home/u/.local/share/Trash && \
         touch /target-file",
    )
    .await;

    let code = c.delete(&["HOME=/home/u"], "/target-file").await;
    assert_eq!(code, 0, "delete via a symlink-to-dir trash should succeed");

    // The file ends up in the *real* directory the symlink points to.
    let verify = c.path_is_file("/actual-trash/files/target-file").await;
    assert!(verify, "file should appear in the real trash directory");
}

/// The home trash path is a symbolic link that points to a *regular file*.
/// This is invalid; the trash operation should fail.
#[tokio::test]
#[ignore = "requires a working Docker daemon and privileged containers"]
#[serial]
async fn trash_is_symlink_to_file() {
    let c = TestContainer::start().await;

    c.exec_ok(
        "touch /actual-file && \
         mkdir -p /home/u/.local/share && \
         ln -s /actual-file /home/u/.local/share/Trash && \
         touch /target-file",
    )
    .await;

    let code = c.delete(&["HOME=/home/u"], "/target-file").await;
    assert_ne!(code, 0, "delete when Trash symlink points to a file should fail");

    let still_there = c.path_is_file("/target-file").await;
    assert!(still_there, "source file must not have been removed on failure");
}

/// The home trash path is a *broken* symbolic link (the target does not exist).
/// The trash operation should fail.
#[tokio::test]
#[ignore = "requires a working Docker daemon and privileged containers"]
#[serial]
async fn trash_is_symlink_to_nonexistent() {
    let c = TestContainer::start().await;

    c.exec_ok(
        "mkdir -p /home/u/.local/share && \
         ln -s /does-not-exist /home/u/.local/share/Trash && \
         touch /target-file",
    )
    .await;

    let code = c.delete(&["HOME=/home/u"], "/target-file").await;
    assert_ne!(code, 0, "delete when Trash is a broken symlink should fail");

    let still_there = c.path_is_file("/target-file").await;
    assert!(still_there, "source file must not have been removed on failure");
}

/// The home trash directory is itself a *mount point* (a separate tmpfs).
///
/// Because the source file (`/target-file`) lives on the root filesystem and the
/// home trash lives on its own mount, the library correctly identifies that they
/// are on different filesystems.  It therefore creates `/.Trash-0/` (the per-UID
/// trash on the root mount) instead of using the home trash.
#[tokio::test]
#[ignore = "requires a working Docker daemon and privileged containers"]
#[serial]
async fn trash_is_mount() {
    let c = TestContainer::start().await;

    c.exec_ok(
        "mkdir -p /home/u/.local/share/Trash && \
         mount -t tmpfs tmpfs /home/u/.local/share/Trash && \
         touch /target-file",
    )
    .await;

    let code = c.delete(&["HOME=/home/u"], "/target-file").await;
    assert_eq!(code, 0, "delete should succeed even when Trash is on its own mount");

    // The file is on the root FS; the library places it in the root FS's per-UID trash.
    let verify = c.path_is_file("/.Trash-0/files/target-file").await;
    assert!(verify, "file should be in /.Trash-0/ (the root FS trash)");
    c.exec_ok("grep -Fxq 'Path=target-file' /.Trash-0/info/target-file.trashinfo").await;

    // The home trash mount must remain empty.
    let home_trash_empty = c.exec_cmd("test -z \"$(ls /home/u/.local/share/Trash/files/ 2>/dev/null)\"").await;
    assert_eq!(home_trash_empty, 0, "home Trash mount should be empty");
}

/// A non-root user can delete from a writable directory on a separate mount,
/// but cannot create the mount's per-UID trash. Both files and directories must
/// fall back to the home trash, including the cross-device copy and removal.
#[tokio::test]
#[ignore = "requires a working Docker daemon and privileged containers"]
#[serial]
async fn trash_falls_back_to_home_when_mount_root_is_not_writable() {
    let c = TestContainer::start().await;

    c.exec_ok(
        "mkdir -p /volume /home/u && \
         mount -t tmpfs -o mode=0755 tmpfs /volume && \
         mkdir -p /volume/source/target-dir/nested && \
         printf 'fallback payload\\n' > /volume/source/target-file && \
         cp /volume/source/target-file /volume/source/target-dir/nested/file && \
         chown -R nobody:nogroup /volume/source /home/u",
    )
    .await;

    // The container is privileged; only the delete process must be unprivileged
    // so that creating /volume/.Trash-65534 really fails with PermissionDenied.
    c.exec_ok(
        "runuser -u nobody -- test ! -w /volume && \
         runuser -u nobody -- test -w /volume/source && \
         runuser -u nobody -- test -w /home/u",
    )
    .await;

    for (name, payload_path) in [("target-file", "target-file"), ("target-dir", "target-dir/nested/file")] {
        let source = format!("/volume/source/{name}");
        let code = c
            .exec_cmd(&format!("runuser -u nobody -- env HOME=/home/u XDG_DATA_HOME= {HELPER_PATH} delete {source}"))
            .await;
        assert_eq!(code, 0, "{name}: delete should fall back to the home trash");
        assert!(!c.path_exists(&source).await, "{name}: source must be removed after trashing");

        let contents_match = c
            .exec_cmd(&format!("printf 'fallback payload\\n' | cmp - /home/u/.local/share/Trash/files/{payload_path}"))
            .await;
        assert_eq!(contents_match, 0, "{name}: home trash must preserve the file contents");

        let info_matches =
            c.exec_cmd(&format!("grep -Fxq 'Path={source}' /home/u/.local/share/Trash/info/{name}.trashinfo")).await;
        assert_eq!(info_matches, 0, "{name}: trash metadata must record the absolute original path");
    }

    assert!(!c.path_exists("/volume/.Trash").await, "shared per-volume trash must not be created");
    assert!(!c.path_exists("/volume/.Trash-65534").await, "per-UID trash must not be created on the unwritable root");
}

#[tokio::test]
#[ignore = "requires a working Docker daemon and privileged containers"]
#[serial]
async fn trash_leaves_symlinks_in_place_when_home_trash_is_on_another_filesystem() {
    let c = TestContainer::start().await;

    c.exec_ok(
        "mkdir -p /volume /home/u && \
         mount -t tmpfs -o mode=0755 tmpfs /volume && \
         mkdir -p /volume/source/target-dir && \
         printf 'original contents\\n' > /volume/source/target-file && \
         ln -s target-file /volume/source/file-link && \
         ln -s target-dir /volume/source/dir-link && \
         ln -s missing /volume/source/broken-link && \
         chown -R nobody:nogroup /volume/source /home/u",
    )
    .await;

    for (link, target) in [("file-link", "target-file"), ("dir-link", "target-dir"), ("broken-link", "missing")] {
        let source = format!("/volume/source/{link}");
        let code = c
            .exec_cmd(&format!("runuser -u nobody -- env HOME=/home/u XDG_DATA_HOME= {HELPER_PATH} delete {source}"))
            .await;
        assert_eq!(code, 1, "{link}: cross-filesystem trashing should fail");
        c.exec_ok(&format!("readlink {source} | grep -Fxq {target}")).await;
    }

    c.exec_ok("grep -Fxq 'original contents' /volume/source/target-file && test -d /volume/source/target-dir").await;
    let trash = "/home/u/.local/share/Trash";
    c.exec_ok(&format!(
        "test -d {trash}/files && test -d {trash}/info && \
         test -z \"$(ls -A {trash}/files)\" && test -z \"$(ls -A {trash}/info)\""
    ))
    .await;
}

/// A regular file at the per-UID trash path causes AlreadyExists, not
/// PermissionDenied. Such errors must be returned rather than using home trash.
#[tokio::test]
#[ignore = "requires a working Docker daemon and privileged containers"]
#[serial]
async fn trash_does_not_fall_back_to_home_on_other_mount_trash_errors() {
    let c = TestContainer::start().await;

    c.exec_ok(
        "mkdir -p /volume /home/u && \
         mount -t tmpfs tmpfs /volume && \
         touch /volume/.Trash-0 /volume/target-file",
    )
    .await;

    let code = c.delete(&["HOME=/home/u", "XDG_DATA_HOME="], "/volume/target-file").await;
    assert_eq!(code, 1, "non-permission errors from the per-volume trash must be returned");
    assert!(c.path_is_file("/volume/target-file").await, "source must remain when trashing fails");
    assert!(!c.path_exists("/home/u/.local/share/Trash").await, "home trash must not be used for other errors");
}

/// Complex mount/symlink scenario:
///
/// ```text
///   /foo          — tmpfs mount A
///   /foo/bar      — tmpfs mount B (separate filesystem inside A)
///   /foo/bar/baz  — symlink → /foo/alice   (on mount B)
///   /foo/alice/   — directory on mount A
/// ```
///
/// The file to delete is `/foo/bar/baz/john/doe`.
/// After symlink resolution its canonical path is `/foo/alice/john/doe`,
/// which lives on mount A (`/foo`), **not** on mount B (`/foo/bar`).
///
/// The library must resolve symlinks before looking up the mount point, so the
/// trash should end up in `/foo/.Trash-0/` and *not* in `/foo/bar/.Trash-0/`.
#[tokio::test]
#[ignore = "requires a working Docker daemon and privileged containers"]
#[serial]
async fn trash_complex_mounts_with_symlink() {
    let c = TestContainer::start().await;

    c.exec_ok(
        // Build the described layout step by step.
        "mkdir -p /foo && \
         mount -t tmpfs tmpfs /foo && \
         mkdir -p /foo/bar && \
         mount -t tmpfs tmpfs /foo/bar && \
         mkdir -p /foo/alice/john && \
         ln -s /foo/alice /foo/bar/baz && \
         touch /foo/bar/baz/john/doe",
        // ↑ creates /foo/alice/john/doe through the symlink
    )
    .await;

    // Put the home directory on the root FS so it belongs to a different mount.
    c.exec_ok("mkdir -p /home/u/.local/share/Trash").await;

    let code = c.delete(&["HOME=/home/u"], "/foo/bar/baz/john/doe").await;
    assert_eq!(code, 0, "delete should succeed");

    // Canonical path is /foo/alice/john/doe → mount point is /foo.
    // The trash must be /foo/.Trash-0/files/doe.
    let in_foo_trash = c.path_is_file("/foo/.Trash-0/files/doe").await;
    assert!(in_foo_trash, "file must be trashed under /foo/.Trash-0/ (mount A)");
    c.exec_ok("grep -Fxq 'Path=alice/john/doe' /foo/.Trash-0/info/doe.trashinfo").await;

    // Must NOT appear under mount B's trash.
    let in_bar_trash = c.path_exists("/foo/bar/.Trash-0/files/doe").await;
    assert!(!in_bar_trash, "file must NOT be in /foo/bar/.Trash-0/ (wrong mount)");

    // Must NOT appear in the home trash.
    let in_home_trash = c.path_exists("/home/u/.local/share/Trash/files/doe").await;
    assert!(!in_home_trash, "file must NOT be in home Trash (different mount)");
}

/// Variant of `trash_complex_mounts_with_symlink` where the user's home trash
/// is itself reachable only through the symlink (`XDG_DATA_HOME=/foo/bar/baz/john`).
///
/// Layout (same mounts and symlink as the previous test):
///
/// ```text
///   /foo              — tmpfs mount A
///   /foo/bar          — tmpfs mount B
///   /foo/bar/baz      — symlink → /foo/alice
///   /foo/alice/john/  — directory on mount A
/// ```
///
/// `XDG_DATA_HOME=/foo/bar/baz/john` → home trash = `/foo/bar/baz/john/Trash`
///
/// After symlink resolution that is `/foo/alice/john/Trash`, which lives on
/// mount A — the **same** mount as the deleted file (`/foo/alice/john/doe`).
///
/// Therefore the library should use the home trash directly instead of
/// creating a per-mount `.Trash-0` directory.
#[tokio::test]
#[ignore = "requires a working Docker daemon and privileged containers"]
#[serial]
async fn trash_complex_mounts_home_trash_via_symlink() {
    let c = TestContainer::start().await;

    c.exec_ok(
        "mkdir -p /foo && \
         mount -t tmpfs tmpfs /foo && \
         mkdir -p /foo/bar && \
         mount -t tmpfs tmpfs /foo/bar && \
         mkdir -p /foo/alice/john && \
         ln -s /foo/alice /foo/bar/baz && \
         touch /foo/bar/baz/john/doe",
    )
    .await;

    let code = c.delete(&["XDG_DATA_HOME=/foo/bar/baz/john"], "/foo/bar/baz/john/doe").await;
    assert_eq!(code, 0, "delete should succeed");

    // The home trash canonicalizes to /foo/alice/john/Trash (mount A), which
    // is the same mount as the file.  The file must land there.
    let in_home_trash = c.path_is_file("/foo/bar/baz/john/Trash/files/doe").await;
    assert!(in_home_trash, "file must be in the home trash (/foo/alice/john/Trash)");

    // Must NOT fall back to the per-mount trash on /foo.
    let in_foo_trash = c.path_exists("/foo/.Trash-0/files/doe").await;
    assert!(!in_foo_trash, "file must NOT be in /foo/.Trash-0/");

    // Must NOT land in /foo/bar's trash (wrong mount).
    let in_bar_trash = c.path_exists("/foo/bar/.Trash-0/files/doe").await;
    assert!(!in_bar_trash, "file must NOT be in /foo/bar/.Trash-0/");
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ComplexMount {
    A,
    B,
}

impl ComplexMount {
    const fn label(self) -> &'static str {
        match self {
            Self::A => "mount_a",
            Self::B => "mount_b",
        }
    }

    const fn direct_home(self) -> &'static str {
        match self {
            Self::A => "/foo/alice/john",
            Self::B => "/foo/bar/beth/john",
        }
    }

    const fn symlink_home(self) -> &'static str {
        match self {
            Self::A => "/foo/bar/baz/john",
            Self::B => "/foo/bridge/john",
        }
    }

    const fn trash_dir(self) -> &'static str {
        match self {
            Self::A => "/foo/.Trash-0",
            Self::B => "/foo/bar/.Trash-0",
        }
    }

    const fn other(self) -> Self {
        match self {
            Self::A => Self::B,
            Self::B => Self::A,
        }
    }

    fn home(self, access: AccessPath) -> &'static str {
        match access {
            AccessPath::Direct => self.direct_home(),
            AccessPath::ViaSymlink => self.symlink_home(),
        }
    }

    fn file_path(self, access: AccessPath, file_name: &str) -> String {
        format!("{}/{file_name}", self.home(access))
    }
}

#[derive(Clone, Copy, Debug)]
enum AccessPath {
    Direct,
    ViaSymlink,
}

impl AccessPath {
    const fn label(self) -> &'static str {
        match self {
            Self::Direct => "direct",
            Self::ViaSymlink => "via_symlink",
        }
    }
}

async fn setup_complex_mount_permutation_layout(container: &TestContainer) {
    container
        .exec_ok(
            "mkdir -p /foo && \
         mount -t tmpfs tmpfs /foo && \
         mkdir -p /foo/bar && \
         mount -t tmpfs tmpfs /foo/bar && \
         mkdir -p /foo/alice/john && \
         mkdir -p /foo/bar/beth/john && \
         ln -s /foo/alice /foo/bar/baz && \
         ln -s /foo/bar/beth /foo/bridge",
        )
        .await;
}

async fn assert_complex_mount_permutation(
    container: &TestContainer,
    file_mount: ComplexMount,
    file_access: AccessPath,
    home_mount: ComplexMount,
    home_access: AccessPath,
) {
    let case_name = format!(
        "file_{}_{}_home_{}_{}",
        file_mount.label(),
        file_access.label(),
        home_mount.label(),
        home_access.label(),
    );
    let file_name = format!("doe-{case_name}");
    let file_path = file_mount.file_path(file_access, &file_name);
    let home_data_dir = home_mount.home(home_access);

    container.exec_ok(&format!("touch {file_path}")).await;

    let env = format!("XDG_DATA_HOME={home_data_dir}");
    let code = container.delete(&[env.as_str()], &file_path).await;
    assert_eq!(code, 0, "{case_name}: delete should succeed");

    let in_home_trash = container.path_is_file(&format!("{home_data_dir}/Trash/files/{file_name}")).await;
    let in_file_mount_trash = container.path_exists(&format!("{}/files/{file_name}", file_mount.trash_dir())).await;
    let in_other_mount_trash =
        container.path_exists(&format!("{}/files/{file_name}", file_mount.other().trash_dir())).await;

    if file_mount == home_mount {
        assert!(in_home_trash, "{case_name}: file must be in the home trash");
        assert!(!in_file_mount_trash, "{case_name}: file must not fall back to the file mount trash");
    } else {
        assert!(!in_home_trash, "{case_name}: file must not land in the home trash");
        assert!(in_file_mount_trash, "{case_name}: file must land in the file mount trash");
    }

    assert!(!in_other_mount_trash, "{case_name}: file must not land in the unrelated mount trash");
}

#[tokio::test]
#[ignore = "requires a working Docker daemon and privileged containers"]
#[serial]
async fn trash_complex_mounts_home_trash_permutations() {
    let c = TestContainer::start().await;
    setup_complex_mount_permutation_layout(&c).await;

    for mount in [ComplexMount::A, ComplexMount::B] {
        for file_access in [AccessPath::Direct, AccessPath::ViaSymlink] {
            for home_access in [AccessPath::Direct, AccessPath::ViaSymlink] {
                assert_complex_mount_permutation(&c, mount, file_access, mount, home_access).await;
            }
        }
    }
}

#[tokio::test]
#[ignore = "requires a working Docker daemon and privileged containers"]
#[serial]
async fn trash_complex_mounts_per_mount_trash_permutations() {
    let c = TestContainer::start().await;
    setup_complex_mount_permutation_layout(&c).await;

    for file_mount in [ComplexMount::A, ComplexMount::B] {
        let home_mount = file_mount.other();
        for file_access in [AccessPath::Direct, AccessPath::ViaSymlink] {
            for home_access in [AccessPath::Direct, AccessPath::ViaSymlink] {
                assert_complex_mount_permutation(&c, file_mount, file_access, home_mount, home_access).await;
            }
        }
    }
}
