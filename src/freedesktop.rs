//! This implementation will manage the trash according to the Freedesktop Trash specification,
//! version 1.0 found at <https://specifications.freedesktop.org/trash-spec/trashspec-1.0.html>
//!
//! Most -if not all- Linux based desktop operating systems implement the Trash according to this specification.
//! In other words: I looked, but I could not find any Linux based desktop OS that used anything else than the
//! Freedesktop Trash specification.
//!

use std::{
    borrow::{Borrow, Cow},
    collections::HashSet,
    ffi::{OsStr, OsString},
    fs::{self, File, OpenOptions},
    io::{BufRead, BufReader, ErrorKind, Write},
    os::unix::{
        ffi::{OsStrExt, OsStringExt},
        fs::PermissionsExt,
    },
    path::{Component, Path, PathBuf},
};

use log::{debug, warn};

use crate::{Error, TrashContext, TrashItem, TrashItemMetadata, TrashItemSize};

type FsError = (PathBuf, std::io::Error);

#[derive(Clone, Default, Debug)]
pub struct PlatformTrashContext;
impl PlatformTrashContext {
    pub const fn new() -> Self {
        PlatformTrashContext
    }
}
impl TrashContext {
    pub(crate) fn delete_all_canonicalized(&self, full_paths: Vec<PathBuf>) -> Result<(), Error> {
        let home_trash = canonicalize_path_or_parents(home_trash()?.as_path())?;
        let sorted_mount_points = get_sorted_mount_points()?;
        let home_trash_topdir = get_first_topdir_containing_path(&home_trash, &sorted_mount_points);
        debug!("The 'home trash' topdir is {:?}", home_trash_topdir);
        let uid = unsafe { libc::getuid() };
        for path in full_paths {
            debug!("Deleting {:?}", path);
            let topdir = get_first_topdir_containing_path(&path, &sorted_mount_points);
            debug!("The topdir of this file is {:?}", topdir);
            if topdir == home_trash_topdir {
                debug!("The topdir was identical to the 'home trash' topdir, so moving to the home trash.");
                // Note that the following function creates the trash folder
                // and its required subfolders in case they don't exist.
                move_to_trash(path, &home_trash, None).map_err(|(p, e)| fs_error(p, e))?;
            } else {
                // Try the per-volume trash first ($topdir/.Trash/$uid or
                // $topdir/.Trash-$uid).  When that fails because the
                // mount-point root is not writable, fall back to the home
                // trash - the spec says an implementation "MUST either
                // trash the file into the user's home trash or refuse to
                // trash it" when per-volume trash is unavailable.
                match execute_on_mounted_trash_folders(uid, topdir, true, true, |trash_path| {
                    move_to_trash(&path, trash_path, Some(topdir))
                }) {
                    Ok(()) => {}
                    Err((_, ref e)) if e.kind() == ErrorKind::PermissionDenied => {
                        debug!("Per-volume trash on {:?} failed ({}), falling back to home trash.", topdir, e);
                        move_to_trash(path, &home_trash, None).map_err(|(p, e)| fs_error(p, e))?;
                    }
                    Err((p, e)) => return Err(fs_error(p, e)),
                }
            }
        }
        Ok(())
    }
}

pub fn list() -> Result<Vec<TrashItem>, Error> {
    let EvaluatedTrashFolders { trash_folders, home_error, sorted_mount_points } = eval_trash_folders()?;

    if trash_folders.is_empty() {
        warn!("No trash folder was found. The error when looking for the 'home trash' was: {:?}", home_error);
        return Ok(vec![]);
    }
    let home = home_trash().ok();
    // List all items from the set of trash folders
    let mut result = Vec::new();
    for folder in &trash_folders {
        // Read the info files for every file
        let top_dir = if home.as_ref() == Some(folder) {
            folder.parent().expect("home trash has a data directory")
        } else {
            get_first_topdir_containing_path(folder, &sorted_mount_points)
        };
        let info_folder = folder.join("info");
        if !info_folder.is_dir() {
            warn!("The path {:?} did not point to a directory, skipping this trash folder.", info_folder);
            continue;
        }
        let read_dir = match std::fs::read_dir(&info_folder) {
            Ok(d) => d,
            Err(e) => {
                // After all the earlier checks, it's still possible that the directory does not exist at this point (or is not readable)
                // because another process may have deleted it or modified its access rights in the meantime.
                // So let's just pring a warning and continue to the rest of the folders
                warn!("The trash info folder {:?} could not be read. Error was {:?}", info_folder, e);
                continue;
            }
        };
        'trash_item: for entry in read_dir {
            let info_entry = match entry {
                Ok(entry) => entry,
                Err(e) => {
                    // Another thread or process may have removed that entry by now
                    debug!("Tried resolving the trash info `DirEntry` but it failed with: '{}'", e);
                    continue;
                }
            };
            // Entrty should really be an info file but better safe than sorry
            let file_type = match info_entry.file_type() {
                Ok(f_type) => f_type,
                Err(e) => {
                    // Another thread or process may have removed that entry by now
                    debug!("Tried getting the file type of the trash info `DirEntry` but failed with: {}", e);
                    continue;
                }
            };
            let info_path = info_entry.path();
            if !file_type.is_file() {
                warn!("Found an item that's not a file, among the trash info files. This is unexpected. The path to the item is: '{:?}'", info_path);
                continue;
            }
            let info_file = match File::open(&info_path) {
                Ok(file) => file,
                Err(e) => {
                    // Another thread or process may have removed that entry by now
                    debug!("Tried opening the trash info '{:?}' but failed with: {}", info_path, e);
                    continue;
                }
            };
            let id = info_path.clone().into();
            let mut name = None;
            let mut original_parent: Option<PathBuf> = None;
            #[cfg_attr(not(feature = "jiff"), allow(unused_mut))]
            let mut time_deleted = None;
            let mut path_seen = false;
            let mut date_seen = false;

            let info_reader = BufReader::new(info_file);
            // The first line must be "[Trash Info]".
            let mut lines = info_reader.lines();
            if !matches!(lines.next(), Some(Ok(header)) if header.trim() == "[Trash Info]") {
                warn!("Invalid trash info header: {:?}", info_path);
                continue;
            }
            for line_result in lines {
                let line = match line_result {
                    Ok(line) => line,
                    Err(error) => {
                        warn!("Cannot read trash info {:?}: {}", info_path, error);
                        continue 'trash_item;
                    }
                };
                // Trash specification §6: extra lines are ignored and the first
                // occurrence of each key wins. Split once: '=' is valid in paths.
                let Some((key, value)) = line.split_once('=') else { continue };
                let key = key.trim();
                if key == "Path" && !path_seen {
                    path_seen = true;
                    // Ignore surrounding whitespace before decoding filename bytes.
                    let value = value.trim();
                    let path = decode_uri_path(Path::new(value));
                    if path.file_name().is_none()
                        || path.as_os_str().as_bytes().contains(&0)
                        || (path.is_relative() && path.components().any(|c| c == Component::ParentDir))
                    {
                        warn!("Invalid original path in {:?}", info_path);
                        continue 'trash_item;
                    }
                    let path = if path.is_relative() { top_dir.join(path) } else { path };
                    name = path.file_name().map(OsStr::to_owned);
                    original_parent = path.parent().map(Path::to_owned);
                } else if key == "DeletionDate" && !date_seen {
                    date_seen = true;
                    #[cfg(feature = "jiff")]
                    {
                        use jiff::civil::DateTime;
                        let value = value.trim();
                        let parsed_time = DateTime::strptime("%Y-%m-%dT%H:%M:%S", value);
                        let naive_local = match parsed_time {
                            Ok(t) => t,
                            Err(e) => {
                                log::error!("Failed to parse the deletion date of the trash item {:?}. The deletion date was '{}'. Parse error was: {:?}", name, value, e);
                                continue 'trash_item;
                            }
                        };
                        match deletion_timestamp(naive_local, &local_timezone()) {
                            Some(time) => time_deleted = Some(time),
                            None => {
                                log::error!(
                                    "Failed to convert the local time to a UTC time. Local time was {:?}",
                                    naive_local
                                );
                                continue 'trash_item;
                            }
                        }
                    }
                }
            }
            if let Some(name) = name {
                if let Some(original_parent) = original_parent {
                    if time_deleted.is_none() {
                        warn!("Could not determine the deletion time of the trash item. (The `DeletionDate` field is probably missing from the info file.) The info file path is: '{:?}'", info_path);
                    }
                    result.push(TrashItem { id, name, original_parent, time_deleted: time_deleted.unwrap_or(-1) });
                } else {
                    warn!("Could not determine the original parent folder of the trash item. (The `Path` field is probably missing from the info file.) The info file path is: '{:?}'", info_path);
                }
            } else {
                warn!("Could not determine the name of the trash item. (The `Path` field is probably missing from the info file.) The info file path is: '{:?}'", info_path);
            }
        }
    }
    Ok(result)
}

pub fn is_empty() -> Result<bool, Error> {
    let trash_folders = trash_folders()?;

    if trash_folders.is_empty() {
        return Ok(true);
    }

    for folder in trash_folders {
        // We're only concerned if the trash contains any files
        // Therefore, we only need to check if the bin itself is empty
        let bin = folder.join("files");
        match bin.read_dir() {
            Ok(mut entries) => {
                if let Some(Ok(_)) = entries.next() {
                    return Ok(false);
                }
            }
            Err(e) => {
                warn!("The trash files folder {:?} could not be read. Error was {:?}", bin, e);
            }
        }
    }

    Ok(true)
}

pub fn trash_folders() -> Result<HashSet<PathBuf>, Error> {
    let EvaluatedTrashFolders { trash_folders, home_error, .. } = eval_trash_folders()?;

    if trash_folders.is_empty() {
        return match home_error {
            Some(e) => Err(e),
            None => Err(Error::Unknown {
                description: "Could not find a valid 'home trash' nor valid trashes on other mount points".into(),
            }),
        };
    }

    Ok(trash_folders)
}

struct EvaluatedTrashFolders {
    trash_folders: HashSet<PathBuf>,
    home_error: Option<Error>,
    sorted_mount_points: Vec<MountPoint>,
}

fn eval_trash_folders() -> Result<EvaluatedTrashFolders, Error> {
    let mut trash_folders = HashSet::new();
    // Get home trash folder and add it to the set of trash folders.
    // It may not exist and that's completely fine as long as there are other trash folders.
    let home_error;
    match home_trash() {
        Ok(home_trash) => {
            if !home_trash.is_dir() {
                home_error = Some(Error::Unknown {
                    description:
                        "The 'home trash' either does not exist or is not a directory (or a link pointing to a dir)"
                            .into(),
                });
            } else {
                trash_folders.insert(home_trash);
                home_error = None;
            }
        }
        Err(e) => {
            home_error = Some(e);
        }
    }

    // Get all mount-points and attempt to find a trash folder in each adding them to the SET of
    // trash folders when found one.
    let uid = unsafe { libc::getuid() };
    let sorted_mount_points = get_sorted_mount_points()?;
    for mount in &sorted_mount_points {
        execute_on_mounted_trash_folders(uid, &mount.mnt_dir, false, false, |trash_path| {
            trash_folders.insert(trash_path);
            Ok(())
        })
        .map_err(|(p, e)| fs_error(p, e))?;
    }

    Ok(EvaluatedTrashFolders { trash_folders, home_error, sorted_mount_points })
}
pub fn metadata(item: &TrashItem) -> Result<TrashItemMetadata, Error> {
    // When purging an item the "in-trash" filename must be parsed from the trashinfo filename
    // which is the filename in the `id` field.
    let info_file = &item.id;

    let file = restorable_file_in_trash_from_info_file(info_file);
    ensure_virtually_exists(&file)?;
    let metadata = fs::symlink_metadata(&file).map_err(|e| fs_error(&file, e))?;
    let is_dir = metadata.is_dir();
    let size = if is_dir {
        TrashItemSize::Entries(fs::read_dir(&file).map_err(|e| fs_error(&file, e))?.count())
    } else {
        TrashItemSize::Bytes(metadata.len())
    };
    Ok(TrashItemMetadata { size })
}

/// The path points to:
/// - existing file | directory | symlink => Ok(true)
/// - broken symlink => Ok(true)
/// - nothing => Ok(false)
/// - I/O Error => Err(Io)
#[inline]
fn virtually_exists(path: &Path) -> std::io::Result<bool> {
    Ok(path.try_exists()? || path.is_symlink())
}

const MISSING_TRASH_FILE: &str = "trash item referenced by .trashinfo is missing from trash/files";

/// Ensures the path virtually exists, returning an error if it does not.
/// This is used instead of `assert!` to gracefully handle cases where the trash file
/// referenced by a `.trashinfo` file is missing from the `files` directory.
#[inline]
fn ensure_virtually_exists(path: &Path) -> Result<(), Error> {
    if virtually_exists(path).map_err(|e| fs_error(path, e))? {
        Ok(())
    } else {
        Err(fs_error(path, std::io::Error::new(std::io::ErrorKind::NotFound, MISSING_TRASH_FILE)))
    }
}

pub fn purge_all<I>(items: I) -> Result<(), Error>
where
    I: IntoIterator,
    <I as IntoIterator>::Item: Borrow<TrashItem>,
{
    for item in items.into_iter() {
        // When purging an item the "in-trash" filename must be parsed from the trashinfo filename
        // which is the filename in the `id` field.
        let info_file = &item.borrow().id;

        // A bunch of unwraps here. This is fine because if any of these fail that means
        // that either there's a bug in this code or the target system didn't follow
        // the specification.
        let file = restorable_file_in_trash_from_info_file(info_file);
        if file.is_dir() {
            std::fs::remove_dir_all(&file).map_err(|e| fs_error(&file, e))?;
        // TODO Update directory size cache if there's one.
        } else {
            // Ignore the error if the file is already missing.
            match std::fs::remove_file(&file) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(fs_error(&file, e)),
            }
        }
        std::fs::remove_file(info_file).map_err(|e| fs_error(info_file, e))?;
    }

    Ok(())
}

fn restorable_file_in_trash_from_info_file(info_file: impl AsRef<std::ffi::OsStr>) -> PathBuf {
    let info_file = info_file.as_ref();
    let trash_folder = Path::new(info_file).parent().unwrap().parent().unwrap();
    let name_in_trash = Path::new(info_file).file_stem().unwrap();
    trash_folder.join("files").join(name_in_trash)
}

pub fn restore_all<I>(items: I) -> Result<(), Error>
where
    I: IntoIterator<Item = TrashItem>,
{
    // Simply read the items' original location from the infofile and attemp to move the items there
    // and delete the infofile if the move operation was sucessful.

    let mut iter = items.into_iter();
    while let Some(item) = iter.next() {
        // The "in-trash" filename must be parsed from the trashinfo filename
        // which is the filename in the `id` field.
        let info_file = &item.id;

        // A bunch of unwraps here. This is fine because if any of these fail that means
        // that either there's a bug in this code or the target system didn't follow
        // the specification.
        let file = restorable_file_in_trash_from_info_file(info_file);
        ensure_virtually_exists(&file)?;
        // TODO add option to forcefully replace any target at the restore location
        // if it already exists.
        let original_path = item.original_path();
        // Make sure the parent exists so that `create_dir` doesn't faile due to that.
        std::fs::create_dir_all(&item.original_parent).map_err(|e| fs_error(&item.original_parent, e))?;
        let mut collision = false;
        if file.is_dir() {
            // NOTE create_dir_all succeeds when the path already exist but create_dir
            // fails with `std::io::ErrorKind::AlreadyExists`.
            if let Err(e) = std::fs::create_dir(&original_path) {
                if e.kind() == std::io::ErrorKind::AlreadyExists {
                    collision = true;
                } else {
                    return Err(fs_error(&original_path, e));
                }
            }
        } else {
            // File or symlink
            if let Err(e) = OpenOptions::new().create_new(true).write(true).open(&original_path) {
                if e.kind() == std::io::ErrorKind::AlreadyExists {
                    collision = true;
                } else {
                    return Err(fs_error(&original_path, e));
                }
            }
        }
        if collision {
            let remaining: Vec<_> = std::iter::once(item).chain(iter).collect();
            return Err(Error::RestoreCollision { path: original_path, remaining_items: remaining });
        }
        std::fs::rename(&file, &original_path).map_err(|e| fs_error(&file, e))?;
        std::fs::remove_file(info_file).map_err(|e| fs_error(info_file, e))?;
    }
    Ok(())
}

/// According to the specification (see at the top of the file) there are two kinds of
/// trash-folders for a mounted drive or partition.
/// 1, .Trash/uid
/// 2, .Trash-uid
///
/// This function executes `op` providing it with a
/// trash-folder path that's associated with the partition mounted at `topdir`.
///
fn execute_on_mounted_trash_folders<F: FnMut(PathBuf) -> Result<(), FsError>>(
    uid: u32,
    topdir: impl AsRef<Path>,
    first_only: bool,
    create_folder: bool,
    mut op: F,
) -> Result<(), FsError> {
    // See if there's a ".Trash" directory at the mounted location
    let topdir = topdir.as_ref();
    let trash_path = topdir.join(".Trash");
    if trash_path.is_dir() {
        let validity = folder_validity(&trash_path)?;
        if validity == TrashValidity::Valid {
            let users_trash_path = trash_path.join(uid.to_string());
            if users_trash_path.exists() && users_trash_path.is_dir() {
                op(users_trash_path)?;
                if first_only {
                    return Ok(());
                }
            }
        } else {
            warn!("A Trash folder was found at '{:?}', but it's invalid because it's {:?}", trash_path, validity);
        }
    }
    // See if there's a ".Trash-$UID" directory at the mounted location
    let trash_path = topdir.join(format!(".Trash-{uid}"));
    let should_execute;
    if !trash_path.exists() || !trash_path.is_dir() {
        if create_folder {
            std::fs::create_dir(&trash_path).map_err(|e| (trash_path.to_owned(), e))?;
            should_execute = true;
        } else {
            should_execute = false;
        }
    } else {
        should_execute = true;
    }
    if should_execute {
        op(trash_path)?;
    }
    Ok(())
}

fn move_to_trash(
    src: impl AsRef<Path>,
    trash_folder: impl AsRef<Path>,
    relative_to: Option<&Path>,
) -> Result<(), FsError> {
    let src = src.as_ref();
    let original_path = match relative_to {
        Some(topdir) => src.strip_prefix(topdir).ok().filter(|path| !path.as_os_str().is_empty()).ok_or_else(|| {
            (src.to_owned(), std::io::Error::new(ErrorKind::InvalidInput, "source must be below its mount point"))
        })?,
        None => src,
    };
    let encoded_path = encode_uri_path(original_path);
    let trash_folder = trash_folder.as_ref();
    let files_folder = trash_folder.join("files");
    let info_folder = trash_folder.join("info");

    // Ensure the `files` and `info` folders exist
    std::fs::create_dir_all(&files_folder).map_err(|e| (files_folder.to_owned(), e))?;
    std::fs::create_dir_all(&info_folder).map_err(|e| (info_folder.to_owned(), e))?;

    // This kind of validity must only apply ot administrator style trash folders
    // See Trash directories, (1) at https://specifications.freedesktop.org/trash-spec/trashspec-1.0.html
    //assert_eq!(folder_validity(trash_folder)?, TrashValidity::Valid);

    // When trashing a file one must make sure that every trashed item is uniquely named.
    // However the `rename` function -that is used in *nix systems to move files- by default
    // overwrites the destination. Therefore when multiple threads are removing items with identical
    // names, an implementation might accidently overwrite an item that was just put into the trash
    // if it's not careful enough.
    //
    // The strategy here is to use the `create_new` parameter of `OpenOptions` to
    // try creating a placeholder file in the trash but don't do so if one with an identical name
    // already exist. This newly created empty file can then be safely overwritten by the src file
    // using the `rename` function.
    let filename = src.file_name().unwrap();
    let mut appendage = 0usize;
    loop {
        appendage += 1;
        let in_trash_name: Cow<'_, OsStr> = if appendage > 1 {
            let mut trash_name = filename.to_owned();
            trash_name.push(format!(".{appendage}"));
            trash_name.into()
        } else {
            filename.into()
        };
        // Length of name + length of '.trashinfo'
        let mut info_name = OsString::with_capacity(in_trash_name.len() + 10);
        info_name.push(&in_trash_name);
        info_name.push(".trashinfo");
        let info_file_path = info_folder.join(&info_name);
        let info_result = OpenOptions::new().create_new(true).write(true).open(&info_file_path);
        match info_result {
            Err(error) => {
                if error.kind() == std::io::ErrorKind::AlreadyExists {
                    continue;
                } else {
                    debug!("Failed to create the new file {:?}", info_file_path);
                    return Err((info_file_path, error));
                }
            }
            Ok(mut file) => {
                debug!("Successfully created {:?}", info_file_path);
                // Write the info file before actually moving anything
                writeln!(file, "[Trash Info]")
                    .and_then(|_| {
                        writeln!(file, "Path={encoded_path}")?;
                        #[cfg(feature = "jiff")]
                        {
                            let now = jiff::Timestamp::now().to_zoned_datetime(local_timezone());
                            writeln!(file, "DeletionDate={}", now.strftime("%Y-%m-%dT%H:%M:%S"))
                        }
                        #[cfg(not(feature = "jiff"))]
                        {
                            Ok(())
                        }
                    })
                    .map_err(|e| (info_file_path.to_owned(), e))?;
            }
        }
        let path = files_folder.join(&in_trash_name);
        match move_items_no_replace(src, &path) {
            Err((path, error)) => {
                debug!("Failed moving item to the trash (this is usually OK). {:?}", error);
                // Try to delete the info file
                if let Err(info_err) = std::fs::remove_file(info_file_path) {
                    warn!("Created the trash info file, then failed to move the item to the trash. So far it's OK, but then failed remove the initial info file. There's either a bug in this program or another faulty program is manupulating the Trash. The error was: {:?}", info_err);
                }
                if error.kind() == std::io::ErrorKind::AlreadyExists {
                    continue;
                } else {
                    return Err((path, error));
                }
            }
            Ok(_) => {
                // We did it!
                break;
            }
        }
    }

    Ok(())
}

/// An error may mean that a collision was found.
fn move_items_no_replace(src: impl AsRef<Path>, dst: impl AsRef<Path>) -> Result<(), FsError> {
    let src = src.as_ref();
    let dst = dst.as_ref();

    try_creating_placeholders(src, dst)?;

    // Try to rename first (fastest option for same filesystem)
    let Err(e) = std::fs::rename(src, dst) else { return Ok(()) };

    let needs_cross_device_copy = e.kind() == ErrorKind::CrossesDevices;
    if !needs_cross_device_copy {
        return Err((src.to_owned(), e));
    }

    debug!("Cross-device move detected, falling back to copy+delete for {:?}", src);

    // Copy the file/directory
    if src.is_dir() {
        copy_dir_all(src, dst)?;
    } else {
        std::fs::copy(src, dst).map_err(|e| (src.to_owned(), e))?;
    }

    // Remove the source
    if src.is_dir() {
        std::fs::remove_dir_all(src).map_err(|e| (src.to_owned(), e))?;
    } else {
        std::fs::remove_file(src).map_err(|e| (src.to_owned(), e))?;
    }

    Ok(())
}

fn try_creating_placeholders(src: impl AsRef<Path>, dst: impl AsRef<Path>) -> Result<(), FsError> {
    let src = src.as_ref();
    let dst = dst.as_ref();
    let metadata = src.symlink_metadata().map_err(|e| (src.to_owned(), e))?;
    if metadata.is_dir() {
        // NOTE create_dir fails if the directory already exists
        std::fs::create_dir(dst).map_err(|e| (dst.to_owned(), e))?;
    } else {
        // Symlink or file
        OpenOptions::new().create_new(true).write(true).open(dst).map_err(|e| (dst.to_owned(), e))?;
    }
    Ok(())
}

/// Helper function to recursively copy a directory
fn copy_dir_all(src: impl AsRef<Path>, dst: impl AsRef<Path>) -> Result<(), FsError> {
    let src = src.as_ref();
    let dst = dst.as_ref();

    std::fs::create_dir_all(dst).map_err(|e| (dst.to_owned(), e))?;

    for entry in std::fs::read_dir(src).map_err(|e| (src.to_owned(), e))? {
        let entry = entry.map_err(|e| (src.to_owned(), e))?;
        let file_type = entry.file_type().map_err(|e| (entry.path(), e))?;
        let src_path = entry.path();
        let dst_path = dst.join(entry.file_name());

        if file_type.is_dir() {
            copy_dir_all(&src_path, &dst_path)?;
        } else if file_type.is_symlink() {
            // Handle symlinks by copying the symlink itself, not the target
            let target = std::fs::read_link(&src_path).map_err(|e| (src_path.clone(), e))?;
            std::os::unix::fs::symlink(&target, &dst_path).map_err(|e| (dst_path.clone(), e))?;
        } else {
            std::fs::copy(&src_path, &dst_path).map_err(|e| (src_path.clone(), e))?;
        }
    }

    Ok(())
}

fn decode_uri_path(path: impl AsRef<Path>) -> PathBuf {
    // Decode all bytes together: pushing a component beginning with an encoded
    // slash onto a PathBuf would discard the preceding path. Keep non-UTF-8 bytes.
    OsString::from_vec(urlencoding::decode_binary(path.as_ref().as_os_str().as_bytes()).into_owned()).into()
}

fn encode_uri_path(path: impl AsRef<Path>) -> String {
    // `iter()` cannot be used here because it yields '/' in certain situations, such as
    // for root directories.
    // Slashes would be encoded and thus mess up the path
    let path: PathBuf = path
        .as_ref()
        .components()
        .map(|component| {
            // Only encode names and not '/', 'C:\', et cetera
            if let Component::Normal(part) = component {
                urlencoding::encode_binary(part.as_bytes()).to_string()
            } else {
                component.as_os_str().to_str().expect("Path components such as '/' are valid Unicode").to_owned()
            }
        })
        .collect();

    path.to_str().expect("URL encoded bytes is valid Unicode").to_owned()
}

#[derive(Eq, PartialEq, Debug)]
enum TrashValidity {
    Valid,
    InvalidSymlink,
    InvalidNotSticky,
}

fn folder_validity(path: impl AsRef<Path>) -> Result<TrashValidity, FsError> {
    /// Mask for the sticky bit
    /// Taken from: http://man7.org/linux/man-pages/man7/inode.7.html
    const S_ISVTX: u32 = 0o1000;

    let path = path.as_ref();
    let metadata = path.symlink_metadata().map_err(|e| (path.to_owned(), e))?;
    if metadata.file_type().is_symlink() {
        return Ok(TrashValidity::InvalidSymlink);
    }
    let mode = metadata.permissions().mode();
    let no_sticky_bit = (mode & S_ISVTX) == 0;
    if no_sticky_bit {
        return Ok(TrashValidity::InvalidNotSticky);
    }
    Ok(TrashValidity::Valid)
}

/// Corresponds to the definition of "home_trash" from
/// https://specifications.freedesktop.org/trash-spec/trashspec-1.0.html
fn home_trash() -> Result<PathBuf, Error> {
    if let Some(data_home) = std::env::var_os("XDG_DATA_HOME") {
        if !data_home.is_empty() {
            let data_home_path = AsRef::<Path>::as_ref(data_home.as_os_str());
            return Ok(data_home_path.join("Trash"));
        }
    }
    if let Some(home) = std::env::var_os("HOME") {
        if !home.is_empty() {
            let home_path = AsRef::<Path>::as_ref(home.as_os_str());
            return Ok(home_path.join(".local/share/Trash"));
        }
    }
    Err(Error::Unknown { description: "Neither the XDG_DATA_HOME nor the HOME environment variable was found".into() })
}

fn get_first_topdir_containing_path<'a>(path: &Path, mnt_points: &'a [MountPoint]) -> &'a Path {
    let root: &'static Path = Path::new("/");
    mnt_points.iter().map(|mp| mp.mnt_dir.as_path()).find(|mount_path| path.starts_with(mount_path)).unwrap_or(root)
}

/// Canonicalize a path. If the path doesn't exist, the canonical form of the
/// path is determined by looking at its parent directories.
fn canonicalize_path_or_parents(mut path: &Path) -> Result<PathBuf, Error> {
    let mut popped_path_components = vec![];

    loop {
        match path.canonicalize() {
            Ok(canonical) => {
                return Ok(popped_path_components.iter().rev().fold(canonical, |acc, component| acc.join(component)));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let file_name = path.file_name().ok_or(Error::CanonicalizePath { original: path.to_owned() })?;
                popped_path_components.push(file_name.to_owned());
                path = path.parent().ok_or(Error::CanonicalizePath { original: path.to_owned() })?;
            }
            Err(e) => return Err(Error::FileSystem { path: path.to_owned(), source: e }),
        }
    }
}

struct MountPoint {
    mnt_dir: PathBuf,
    _mnt_type: String,
    _mnt_fsname: String,
}

/// Sorted by longest path first
fn get_sorted_mount_points() -> Result<Vec<MountPoint>, Error> {
    let mut mount_points = get_mount_points()?;
    mount_points.sort_unstable_by(|a, b| {
        let a = a.mnt_dir.as_os_str().as_bytes().len();
        let b = b.mnt_dir.as_os_str().as_bytes().len();
        a.cmp(&b).reverse()
    });
    Ok(mount_points)
}

#[cfg(target_os = "linux")]
fn get_mount_points() -> Result<Vec<MountPoint>, Error> {
    use once_cell::sync::Lazy;
    use scopeguard::defer;
    use std::ffi::{CStr, CString};
    use std::sync::Mutex;

    // The getmntinfo() function writes the array of structures to an internal
    // static object and returns a pointer to that object.  Subsequent calls to
    // getmntent() will modify the same object. This means that the function is
    // not threadsafe. To help prevent multiple threads using it concurrently
    // via get_mount_points a Mutex is used.
    // We understand that threads can still call `libc::getmntent(…)` directly
    // to bypass the lock and trigger UB.
    static LOCK: Lazy<Mutex<()>> = Lazy::new(|| Mutex::new(()));
    let _lock = LOCK.lock().unwrap();

    //let file;
    let read_arg = CString::new("r").unwrap();
    let mounts_path = CString::new("/proc/mounts").unwrap();
    let mut file = unsafe { libc::fopen(mounts_path.as_c_str().as_ptr(), read_arg.as_c_str().as_ptr()) };
    if file.is_null() {
        let mtab_path = CString::new("/etc/mtab").unwrap();
        file = unsafe { libc::fopen(mtab_path.as_c_str().as_ptr(), read_arg.as_c_str().as_ptr()) };
    }
    if file.is_null() {
        return Err(Error::Unknown { description: "Neither '/proc/mounts' nor '/etc/mtab' could be opened.".into() });
    }
    defer! { unsafe { libc::fclose(file); } }
    let mut result = Vec::new();
    loop {
        let mntent = unsafe { libc::getmntent(file) };
        if mntent.is_null() {
            break;
        }
        let dir = unsafe { CStr::from_ptr((*mntent).mnt_dir).to_str().unwrap() };
        if dir.is_empty() {
            continue;
        }
        let mount_point = unsafe {
            MountPoint {
                mnt_dir: dir.into(),
                _mnt_fsname: CStr::from_ptr((*mntent).mnt_fsname).to_str().unwrap().into(),
                _mnt_type: CStr::from_ptr((*mntent).mnt_type).to_str().unwrap().into(),
            }
        };
        result.push(mount_point);
    }
    if result.is_empty() {
        return Err(Error::Unknown {
            description: "A mount points file could be opened, but the call to `getmntent` returned NULL.".into(),
        });
    }
    Ok(result)
}

#[cfg(any(target_os = "dragonfly", target_os = "freebsd", target_os = "openbsd"))]
fn get_mount_points() -> Result<Vec<MountPoint>, Error> {
    use once_cell::sync::Lazy;
    use std::sync::Mutex;

    // The getmntinfo() function writes the array of structures to an internal
    // static object and returns a pointer to that object.  Subsequent calls to
    // getmntinfo() will modify the same object. This means that the function is
    // not threadsafe. To help prevent multiple threads using it concurrently
    // via get_mount_points a Mutex is used.
    // We understand that threads can still call `libc::getmntinfo(…)` directly
    // to bypass the lock and trigger UB.
    static LOCK: Lazy<Mutex<()>> = Lazy::new(|| Mutex::new(()));
    let _lock = LOCK.lock().unwrap();

    fn c_buf_to_str(buf: &[libc::c_char]) -> Option<&str> {
        let buf: &[u8] = unsafe { std::slice::from_raw_parts(buf.as_ptr() as _, buf.len()) };
        if let Some(pos) = buf.iter().position(|x| *x == 0) {
            // Shrink buffer to omit the null bytes
            std::str::from_utf8(&buf[..pos]).ok()
        } else {
            std::str::from_utf8(buf).ok()
        }
    }
    let mut fs_infos: *mut libc::statfs = std::ptr::null_mut();
    let count = unsafe { libc::getmntinfo(&mut fs_infos, libc::MNT_WAIT) };
    if count < 1 {
        return Ok(Vec::new());
    }
    let fs_infos: &[libc::statfs] = unsafe { std::slice::from_raw_parts(fs_infos as _, count as _) };

    let mut result = Vec::new();
    for fs_info in fs_infos {
        if fs_info.f_mntfromname[0] == 0 || fs_info.f_mntonname[0] == 0 {
            // If we have missing information, no need to look any further...
            continue;
        }
        let fs_type = c_buf_to_str(&fs_info.f_fstypename).unwrap_or_default();
        let mount_to = match c_buf_to_str(&fs_info.f_mntonname) {
            Some(m) => m,
            None => {
                debug!("Cannot get disk mount point, ignoring it.");
                continue;
            }
        };
        let mount_from = c_buf_to_str(&fs_info.f_mntfromname).unwrap_or_default();

        let mount_point =
            MountPoint { mnt_dir: mount_to.into(), _mnt_fsname: mount_from.into(), _mnt_type: fs_type.into() };
        result.push(mount_point);
    }
    Ok(result)
}

#[cfg(target_os = "netbsd")]
fn get_mount_points() -> Result<Vec<MountPoint>, Error> {
    use once_cell::sync::Lazy;
    use std::sync::Mutex;

    // The getmntinfo() function writes the array of structures to an internal
    // static object and returns a pointer to that object.  Subsequent calls to
    // getmntinfo() will modify the same object. This means that the function is
    // not threadsafe. To help prevent multiple threads using it concurrently
    // via get_mount_points a Mutex is used.
    // We understand that threads can still call `libc::getmntinfo(…)` directly
    // to bypass the lock and trigger UB.
    // NetBSD does not support statfs since 2005, so we need to use statvfs instead.
    static LOCK: Lazy<Mutex<()>> = Lazy::new(|| Mutex::new(()));
    let _lock = LOCK.lock().unwrap();

    fn c_buf_to_str(buf: &[libc::c_char]) -> Option<&str> {
        let buf: &[u8] = unsafe { std::slice::from_raw_parts(buf.as_ptr() as _, buf.len()) };
        if let Some(pos) = buf.iter().position(|x| *x == 0) {
            // Shrink buffer to omit the null bytes
            std::str::from_utf8(&buf[..pos]).ok()
        } else {
            std::str::from_utf8(buf).ok()
        }
    }
    let mut fs_infos: *mut libc::statvfs = std::ptr::null_mut();
    let count = unsafe { libc::getmntinfo(&mut fs_infos, libc::MNT_WAIT) };
    if count < 1 {
        return Ok(Vec::new());
    }
    let fs_infos: &[libc::statvfs] = unsafe { std::slice::from_raw_parts(fs_infos as _, count as _) };

    let mut result = Vec::new();
    for fs_info in fs_infos {
        if fs_info.f_mntfromname[0] == 0 || fs_info.f_mntonname[0] == 0 {
            // If we have missing information, no need to look any further...
            continue;
        }
        let fs_type = c_buf_to_str(&fs_info.f_fstypename).unwrap_or_default();
        let mount_to = match c_buf_to_str(&fs_info.f_mntonname) {
            Some(m) => m,
            None => {
                debug!("Cannot get disk mount point, ignoring it.");
                continue;
            }
        };
        let mount_from = c_buf_to_str(&fs_info.f_mntfromname).unwrap_or_default();

        let mount_point =
            MountPoint { mnt_dir: mount_to.into(), _mnt_fsname: mount_from.into(), _mnt_type: fs_type.into() };
        result.push(mount_point);
    }
    Ok(result)
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "dragonfly",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd"
)))]
fn get_mount_points() -> Result<Vec<MountPoint>, Error> {
    // On platforms that don't have support yet, return an error
    Err(Error::Unknown { description: "Mount points cannot be determined on this operating system".into() })
}

#[cfg(feature = "jiff")]
fn local_timezone() -> jiff::tz::TimeZone {
    jiff::tz::TimeZone::try_system().unwrap_or_else(|error| {
        // Chrono also consulted /etc/timezone when /etc/localtime could not be read.
        #[cfg(target_os = "linux")]
        if let Some(tz) = timezone_from_file(Path::new("/etc/timezone")) {
            return tz;
        }
        warn!("Cannot determine the local time zone; using UTC: {error}");
        jiff::tz::TimeZone::unknown()
    })
}

#[cfg(all(feature = "jiff", target_os = "linux"))]
fn timezone_from_file(path: &Path) -> Option<jiff::tz::TimeZone> {
    let name = fs::read_to_string(path).ok()?;
    jiff::tz::TimeZone::get(name.trim()).ok()
}

#[cfg(feature = "jiff")]
fn deletion_timestamp(local: jiff::civil::DateTime, tz: &jiff::tz::TimeZone) -> Option<i64> {
    let ambiguous = tz.to_ambiguous_timestamp(local);
    match ambiguous.offset() {
        jiff::tz::AmbiguousOffset::Gap { .. } => None,
        _ => ambiguous.earlier().ok().map(jiff::Timestamp::as_second),
    }
}

#[cfg(test)]
mod tests {
    use defer::defer;
    use serial_test::serial;
    use std::{
        collections::{hash_map::Entry, HashMap},
        env,
        ffi::{OsStr, OsString},
        fmt,
        fs::File,
        io::ErrorKind,
        os::unix::{self, ffi::OsStringExt, fs::PermissionsExt},
        path::{Path, PathBuf},
        process::Command,
    };

    use log::warn;

    use crate::{
        canonicalize_paths, delete, delete_all,
        os_limited::{list, purge_all, restore_all},
        platform::encode_uri_path,
        tests::get_unique_name,
        Error,
    };

    use super::{canonicalize_path_or_parents, decode_uri_path};

    #[cfg(all(feature = "jiff", target_os = "linux"))]
    #[test]
    fn timezone_file_preserves_local_deletion_dates() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("timezone");
        std::fs::write(&path, "Europe/Berlin\n").unwrap();
        let tz = super::timezone_from_file(&path).unwrap();

        for (utc, local) in
            [("2026-01-02T02:04:05Z", "2026-01-02T03:04:05"), ("2026-07-02T01:04:05Z", "2026-07-02T03:04:05")]
        {
            let timestamp: jiff::Timestamp = utc.parse().unwrap();
            let zoned = timestamp.to_zoned_datetime(tz.clone());
            assert_eq!(zoned.strftime("%Y-%m-%dT%H:%M:%S").to_string(), local);
            assert_eq!(super::deletion_timestamp(zoned.datetime(), &tz), Some(timestamp.as_second()));
        }

        std::fs::write(&path, "not-a-time-zone\n").unwrap();
        assert!(super::timezone_from_file(&path).is_none());
        assert!(super::timezone_from_file(&root.path().join("missing")).is_none());
    }

    #[cfg(feature = "jiff")]
    #[test]
    fn deletion_timestamp_skips_a_local_time_in_a_dst_gap() {
        let berlin = jiff::tz::TimeZone::posix("CET-1CEST,M3.5.0,M10.5.0/3").unwrap();
        let skipped_hour = jiff::civil::date(2026, 3, 29).at(2, 30, 0, 0);

        let time = super::deletion_timestamp(skipped_hour, &berlin);

        assert_eq!(time, None);
    }

    #[cfg(feature = "jiff")]
    #[test]
    fn deletion_timestamp_takes_the_earlier_instant_in_a_dst_fold() {
        let berlin = jiff::tz::TimeZone::posix("CET-1CEST,M3.5.0,M10.5.0/3").unwrap();
        let repeated_hour = jiff::civil::date(2026, 10, 25).at(2, 30, 0, 0);
        let earlier: jiff::Timestamp = "2026-10-25T00:30:00Z".parse().unwrap();

        let time = super::deletion_timestamp(repeated_hour, &berlin);

        assert_eq!(time, Some(earlier.as_second()));
    }

    #[test]
    fn per_volume_trashinfo_records_an_encoded_path_relative_to_the_mount() {
        let volume = tempfile::tempdir().unwrap();
        let topdir = volume.path().canonicalize().unwrap();
        let docs = topdir.join("docs");
        std::fs::create_dir(&docs).unwrap();
        let name = OsString::from_vec(b"a b%\xff.txt".to_vec());
        let source = docs.join(&name);
        std::fs::write(&source, b"payload").unwrap();
        let trash = topdir.join(".Trash/1000");

        super::move_to_trash(&source, &trash, Some(&topdir)).unwrap();

        let mut info_name = name.clone();
        info_name.push(".trashinfo");
        let info = std::fs::read_to_string(trash.join("info").join(info_name)).unwrap();
        assert_eq!(info.lines().nth(1), Some("Path=docs/a%20b%25%FF.txt"));
        assert_eq!(std::fs::read(trash.join("files").join(name)).unwrap(), b"payload");
        assert!(!source.exists());
    }

    #[test]
    #[serial]
    fn list_trashinfo_records_preserves_paths_and_ignores_invalid_records() {
        let root = tempfile::tempdir().unwrap();
        let data_home = root.path().join("data%20literal");
        let info = data_home.join("Trash/info");
        let files = data_home.join("Trash/files");
        let original = data_home.join("original");
        for directory in [&info, &files, &original] {
            std::fs::create_dir_all(directory).unwrap();
        }
        let previous_data_home = env::var_os("XDG_DATA_HOME");
        env::set_var("XDG_DATA_HOME", &data_home);
        defer! {
            match previous_data_home {
                Some(value) => env::set_var("XDG_DATA_HOME", value),
                None => env::remove_var("XDG_DATA_HOME"),
            }
        }

        let equals = original.join("a=b.txt");
        let first = original.join("first.txt");
        let second = original.join("second.txt");
        let non_unicode = original.join(OsString::from_vec(b"non-unicode-\xff.txt".to_vec()));
        let date = "DeletionDate=2026-01-02T03:04:05\n";
        #[cfg(feature = "jiff")]
        let expected_time = {
            let deleted_at = jiff::civil::date(2026, 1, 2).at(3, 4, 5, 0);
            super::local_timezone().to_ambiguous_timestamp(deleted_at).earlier().unwrap().as_second()
        };
        #[cfg(not(feature = "jiff"))]
        let expected_time = -1;
        let cases = [
            (
                "extensions",
                format!(
                    "[Trash Info]\n\n# comment\nExtensionWithoutEquals\nX-Extension=value=more\nPath={}\n{date}",
                    encode_uri_path(&equals).replace("%3D", "=")
                ),
                Some(equals),
            ),
            (
                "duplicates",
                format!(
                    "[Trash Info]\nPath={}\nPath={}\n{date}DeletionDate=invalid\n",
                    encode_uri_path(&first),
                    encode_uri_path(&second)
                ),
                Some(first.clone()),
            ),
            (
                "duplicate-valid-dates",
                format!("[Trash Info]\nPath={}\n{date}DeletionDate=2026-02-03T04:05:06\n", encode_uri_path(&first)),
                Some(first.clone()),
            ),
            (
                "invalid-first-date",
                format!("[Trash Info]\nPath={}\nDeletionDate=invalid\n{date}", encode_uri_path(&first)),
                if cfg!(feature = "jiff") { None } else { Some(first.clone()) },
            ),
            (
                "path-whitespace",
                format!("[Trash Info]\nPath = \t{} \t\n{date}", encode_uri_path(&first)),
                Some(first.clone()),
            ),
            (
                "date-whitespace",
                format!("[Trash Info]\nPath={}\nDeletionDate = \t2026-01-02T03:04:05 \t\n", encode_uri_path(&first)),
                Some(first.clone()),
            ),
            (
                "encoded-spaces",
                format!("[Trash Info]\nPath={}\n{date}", encode_uri_path(original.join(" leading and trailing "))),
                Some(original.join(" leading and trailing ")),
            ),
            ("invalid-first-path", format!("[Trash Info]\nPath=/\nPath={}\n{date}", encode_uri_path(&first)), None),
            (
                "relative",
                format!("[Trash Info]\nPath=original/relative.txt\n{date}"),
                Some(original.join("relative.txt")),
            ),
            (
                "non-unicode",
                format!("[Trash Info]\nPath=original/non-unicode-%FF.txt\n{date}"),
                Some(non_unicode.clone()),
            ),
            (
                "encoded-separator",
                format!("[Trash Info]\nPath=original/%2Fseparator.txt\n{date}"),
                Some(original.join("separator.txt")),
            ),
            (
                "absolute-encoded-separator",
                format!("[Trash Info]\nPath={}/%2Fseparator.txt\n{date}", encode_uri_path(&original)),
                Some(original.join("separator.txt")),
            ),
            ("encoded-parent-traversal", format!("[Trash Info]\nPath=original/../%2Foutside\n{date}"), None),
            ("parent-traversal", format!("[Trash Info]\nPath=../outside\n{date}"), None),
            ("empty-path", format!("[Trash Info]\nPath=\n{date}"), None),
            ("root-path", format!("[Trash Info]\nPath=/\n{date}"), None),
            ("dot-path", format!("[Trash Info]\nPath=.\n{date}"), None),
            ("dot-slash-path", format!("[Trash Info]\nPath=./\n{date}"), None),
            ("encoded-dot-path", format!("[Trash Info]\nPath=%2E\n{date}"), None),
            ("relative-parent-path", format!("[Trash Info]\nPath=original/..\n{date}"), None),
            ("absolute-parent-path", format!("[Trash Info]\nPath=/tmp/..\n{date}"), None),
            ("encoded-parent-path", format!("[Trash Info]\nPath=/tmp/%2E%2E\n{date}"), None),
            ("nul-path", format!("[Trash Info]\nPath=original/%00.txt\n{date}"), None),
            ("invalid-header", format!("[Other]\nPath=original/other.txt\n{date}"), None),
        ];
        for (id, record, _) in &cases {
            std::fs::write(info.join(format!("{id}.trashinfo")), record).unwrap();
            std::fs::write(files.join(id), b"payload").unwrap();
        }

        let items: HashMap<_, _> = list()
            .unwrap()
            .into_iter()
            .filter(|item| Path::new(&item.id).starts_with(&info))
            .map(|item| (item.id.clone(), item))
            .collect();
        for (id, _, expected) in &cases {
            let receipt = info.join(format!("{id}.trashinfo"));
            match expected {
                Some(expected) => {
                    let item = items.get(receipt.as_os_str()).unwrap_or_else(|| panic!("missing record {id}"));
                    assert_eq!(&item.original_path(), expected, "record {id}");
                    assert_eq!(item.time_deleted, expected_time, "first deletion date must be retained for {id}");
                }
                None => assert!(!items.contains_key(receipt.as_os_str()), "invalid record {id} must be skipped"),
            }
        }

        for (id, expected) in [("non-unicode", non_unicode), ("encoded-separator", original.join("separator.txt"))] {
            let receipt = info.join(format!("{id}.trashinfo"));
            restore_all([items[receipt.as_os_str()].clone()]).unwrap();
            assert_eq!(std::fs::read(expected).unwrap(), b"payload");
            assert!(!receipt.exists());
            assert!(!files.join(id).exists());
        }
    }

    #[test]
    #[serial]
    fn test_list() {
        crate::tests::init_logging();

        let file_name_prefix = get_unique_name();
        let batches: usize = 2;
        let files_per_batch: usize = 3;
        let names: Vec<OsString> = (0..files_per_batch).map(|i| format!("{}#{}", file_name_prefix, i).into()).collect();
        for _ in 0..batches {
            for path in &names {
                File::create_new(path).unwrap();
            }
            // eprintln!("Deleting {:?}", names);
            let result = delete_all_using_system_program(&names);
            if let Err(SystemTrashError::NoTrashProgram) = &result {
                // For example may be the case on build systems that don't have a destop environment
                warn!("No system default trashing utility was found, using this crate's implementation");
                delete_all(&names).unwrap();
            } else {
                result.unwrap();
            }
        }
        let items = list().unwrap();
        let items: HashMap<_, Vec<_>> = items
            .into_iter()
            .filter(|x| x.name.as_encoded_bytes().starts_with(file_name_prefix.as_bytes()))
            .fold(HashMap::new(), |mut map, x| {
                match map.entry(x.name.clone()) {
                    Entry::Occupied(mut entry) => {
                        entry.get_mut().push(x);
                    }
                    Entry::Vacant(entry) => {
                        entry.insert(vec![x]);
                    }
                }
                map
            });
        for name in names {
            match items.get(&name) {
                Some(items) => assert_eq!(items.len(), batches),
                None => panic!("ERROR Could not find '{:?}' in {:#?}", name, items),
            }
        }

        // Let's try to purge all the items we just created but ignore any errors
        // as this test should succeed as long as `list` works properly.
        let _ = purge_all(items.into_values().flatten());
    }

    #[test]
    #[serial]
    fn test_broken_symlinks() {
        crate::tests::init_logging();

        let file_name_prefix = get_unique_name();
        let file_count = 2;
        let names: Vec<OsString> = (0..file_count).map(|i| format!("{}#{}", file_name_prefix, i).into()).collect();
        let symlink_names: Vec<OsString> = names.iter().map(|name| format!("{:?}-symlink", name).into()).collect();

        // Test file symbolic link and directory symbolic link
        File::create_new(&names[0]).unwrap();
        std::fs::create_dir(&names[1]).unwrap();

        for (i, (name, symlink)) in names.iter().zip(&symlink_names).enumerate() {
            // Create symbolic link
            unix::fs::symlink(name, symlink).unwrap();

            // Break the symbolic link
            if i == 0 {
                std::fs::remove_file(name).unwrap();
            } else {
                std::fs::remove_dir(name).unwrap();
            }

            // Delete and Restore it without errors
            delete(symlink).unwrap();
            let items = list().unwrap();
            let item = items.into_iter().find(|it| it.name == *symlink).unwrap();
            restore_all([item.clone()]).expect("The broken symbolic link should be restored successfully.");

            // Delete and Purge it without errors
            delete(symlink).unwrap();
            purge_all([item]).expect("The broken symbolic link should be purged successfully.");
        }
    }

    #[test]
    fn uri_enc_dec_roundtrip() {
        let fake = format!("/tmp/{}", get_unique_name());
        let path = decode_uri_path(&fake);

        assert_eq!(path.to_str().expect("Path is valid Unicode"), fake, "Decoded path shouldn't be different");

        let encoded = encode_uri_path(&path);
        assert_eq!(encoded, fake, "URL encoded alphanumeric String shouldn't change");
    }

    #[test]
    fn uri_enc_dec_roundtrip_invalid_unicode() {
        let base = OsStr::new(&format!("/tmp/{}/", get_unique_name())).to_os_string();

        // Add invalid UTF-8 byte
        let mut bytes = base.into_encoded_bytes();
        bytes.push(168);
        let fake = OsString::from_vec(bytes);
        assert!(fake.to_str().is_none(), "Invalid Unicode cannot be a Rust String");

        let path = decode_uri_path(&fake);
        assert_eq!(path.as_os_str().as_encoded_bytes(), fake.as_encoded_bytes());

        // Shouldn't panic
        encode_uri_path(&path);
    }

    #[test]
    fn test_canonicalize_path_or_parents() {
        enum CanonicalizeFixture<'a> {
            Dir(&'a str),
            File(&'a str),
            Symlink { path: &'a str, target: &'a str },
            Chmod { path: &'a str, mode: u32 },
        }

        enum CanonicalizeExpectation<'a> {
            Canonical(&'a str),
            PermissionDenied,
        }

        struct CanonicalizeCase<'a> {
            name: &'a str,
            setup: &'a [CanonicalizeFixture<'a>],
            input: &'a str,
            expected: CanonicalizeExpectation<'a>,
            teardown: &'a [CanonicalizeFixture<'a>],
        }

        fn resolve(case_root: &Path, relative_path: &str) -> PathBuf {
            case_root.join(relative_path)
        }

        fn apply_fixtures(case_root: &Path, fixtures: &[CanonicalizeFixture<'_>]) {
            for fixture in fixtures {
                match fixture {
                    CanonicalizeFixture::Dir(path) => {
                        std::fs::create_dir_all(resolve(case_root, path)).unwrap();
                    }
                    CanonicalizeFixture::File(path) => {
                        let path = resolve(case_root, path);
                        if let Some(parent) = path.parent() {
                            std::fs::create_dir_all(parent).unwrap();
                        }
                        File::create_new(path).unwrap();
                    }
                    CanonicalizeFixture::Symlink { path, target } => {
                        let path = resolve(case_root, path);
                        if let Some(parent) = path.parent() {
                            std::fs::create_dir_all(parent).unwrap();
                        }
                        unix::fs::symlink(resolve(case_root, target), path).unwrap();
                    }
                    CanonicalizeFixture::Chmod { path, mode } => {
                        std::fs::set_permissions(resolve(case_root, path), std::fs::Permissions::from_mode(*mode))
                            .unwrap();
                    }
                }
            }
        }

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let cases = [
            CanonicalizeCase {
                name: "path exists",
                setup: &[
                    CanonicalizeFixture::Dir("existing-parent"),
                    CanonicalizeFixture::File("existing-parent/existing-file"),
                ],
                input: "existing-parent/existing-file",
                expected: CanonicalizeExpectation::Canonical("existing-parent/existing-file"),
                teardown: &[],
            },
            CanonicalizeCase {
                name: "path doesn't exist",
                setup: &[CanonicalizeFixture::Dir("existing-parent")],
                input: "existing-parent/missing-file",
                expected: CanonicalizeExpectation::Canonical("existing-parent/missing-file"),
                teardown: &[],
            },
            CanonicalizeCase {
                name: "path is symlink",
                setup: &[
                    CanonicalizeFixture::Dir("existing-parent"),
                    CanonicalizeFixture::File("existing-parent/path-symlink-target"),
                    CanonicalizeFixture::Symlink {
                        path: "existing-parent/path-symlink",
                        target: "existing-parent/path-symlink-target",
                    },
                ],
                input: "existing-parent/path-symlink",
                expected: CanonicalizeExpectation::Canonical("existing-parent/path-symlink-target"),
                teardown: &[],
            },
            CanonicalizeCase {
                name: "no perms to path",
                setup: &[
                    CanonicalizeFixture::Dir("no-perms-path-parent/locked-path"),
                    CanonicalizeFixture::Chmod { path: "no-perms-path-parent/locked-path", mode: 0o000 },
                ],
                input: "no-perms-path-parent/locked-path/child",
                expected: CanonicalizeExpectation::PermissionDenied,
                teardown: &[CanonicalizeFixture::Chmod { path: "no-perms-path-parent/locked-path", mode: 0o700 }],
            },
            CanonicalizeCase {
                name: "parent doesn't exist",
                setup: &[CanonicalizeFixture::Dir("parent-missing-grandparent")],
                input: "parent-missing-grandparent/missing-parent/leaf",
                expected: CanonicalizeExpectation::Canonical("parent-missing-grandparent/missing-parent/leaf"),
                teardown: &[],
            },
            CanonicalizeCase {
                name: "parent is symlink",
                setup: &[
                    CanonicalizeFixture::Dir("parent-symlink-target"),
                    CanonicalizeFixture::File("parent-symlink-target/leaf"),
                    CanonicalizeFixture::Dir("parent-symlink-grandparent"),
                    CanonicalizeFixture::Symlink {
                        path: "parent-symlink-grandparent/parent-link",
                        target: "parent-symlink-target",
                    },
                ],
                input: "parent-symlink-grandparent/parent-link/leaf",
                expected: CanonicalizeExpectation::Canonical("parent-symlink-target/leaf"),
                teardown: &[],
            },
            CanonicalizeCase {
                name: "parent is symlink but path doesn't exist",
                setup: &[
                    CanonicalizeFixture::Dir("parent-symlink-target"),
                    CanonicalizeFixture::Dir("parent-symlink-grandparent"),
                    CanonicalizeFixture::Symlink {
                        path: "parent-symlink-grandparent/parent-link",
                        target: "parent-symlink-target",
                    },
                ],
                input: "parent-symlink-grandparent/parent-link/missing-leaf",
                expected: CanonicalizeExpectation::Canonical("parent-symlink-target/missing-leaf"),
                teardown: &[],
            },
            CanonicalizeCase {
                name: "no perms to parent",
                setup: &[
                    CanonicalizeFixture::Dir("no-perms-parent-grandparent/locked-parent"),
                    CanonicalizeFixture::Chmod { path: "no-perms-parent-grandparent/locked-parent", mode: 0o000 },
                ],
                input: "no-perms-parent-grandparent/locked-parent/leaf/child",
                expected: CanonicalizeExpectation::PermissionDenied,
                teardown: &[CanonicalizeFixture::Chmod {
                    path: "no-perms-parent-grandparent/locked-parent",
                    mode: 0o700,
                }],
            },
            CanonicalizeCase {
                name: "grandparent doesn't exist",
                setup: &[],
                input: "missing-grandparent/parent/leaf",
                expected: CanonicalizeExpectation::Canonical("missing-grandparent/parent/leaf"),
                teardown: &[],
            },
            CanonicalizeCase {
                name: "grandparent is symlink",
                setup: &[
                    CanonicalizeFixture::Dir("grandparent-symlink-target/parent"),
                    CanonicalizeFixture::File("grandparent-symlink-target/parent/leaf"),
                    CanonicalizeFixture::Symlink { path: "grandparent-link", target: "grandparent-symlink-target" },
                ],
                input: "grandparent-link/parent/leaf",
                expected: CanonicalizeExpectation::Canonical("grandparent-symlink-target/parent/leaf"),
                teardown: &[],
            },
            CanonicalizeCase {
                name: "grandparent is symlink but path doesn't exist",
                setup: &[
                    CanonicalizeFixture::Dir("grandparent-symlink-target/parent"),
                    CanonicalizeFixture::Symlink { path: "grandparent-link", target: "grandparent-symlink-target" },
                ],
                input: "grandparent-link/parent/missing-leaf",
                expected: CanonicalizeExpectation::Canonical("grandparent-symlink-target/parent/missing-leaf"),
                teardown: &[],
            },
            CanonicalizeCase {
                name: "grandparent is symlink but parent doesn't exist",
                setup: &[
                    CanonicalizeFixture::Dir("grandparent-symlink-target"),
                    CanonicalizeFixture::Symlink { path: "grandparent-link", target: "grandparent-symlink-target" },
                ],
                input: "grandparent-link/missing-parent/leaf",
                expected: CanonicalizeExpectation::Canonical("grandparent-symlink-target/missing-parent/leaf"),
                teardown: &[],
            },
            CanonicalizeCase {
                name: "grandparent is symlink + parent is symlink",
                setup: &[
                    CanonicalizeFixture::Dir("grandparent-symlink-target"),
                    CanonicalizeFixture::Dir("gp-parent-symlink-target"),
                    CanonicalizeFixture::File("gp-parent-symlink-target/leaf"),
                    CanonicalizeFixture::Symlink {
                        path: "grandparent-symlink-target/parent-link",
                        target: "gp-parent-symlink-target",
                    },
                    CanonicalizeFixture::Symlink { path: "grandparent-link", target: "grandparent-symlink-target" },
                ],
                input: "grandparent-link/parent-link/leaf",
                expected: CanonicalizeExpectation::Canonical("gp-parent-symlink-target/leaf"),
                teardown: &[],
            },
            CanonicalizeCase {
                name: "grandparent is symlink + path is symlink",
                setup: &[
                    CanonicalizeFixture::Dir("grandparent-symlink-target/parent"),
                    CanonicalizeFixture::File("gp-path-symlink-target"),
                    CanonicalizeFixture::Symlink {
                        path: "grandparent-symlink-target/parent/path-link",
                        target: "gp-path-symlink-target",
                    },
                    CanonicalizeFixture::Symlink { path: "grandparent-link", target: "grandparent-symlink-target" },
                ],
                input: "grandparent-link/parent/path-link",
                expected: CanonicalizeExpectation::Canonical("gp-path-symlink-target"),
                teardown: &[],
            },
            CanonicalizeCase {
                name: "grandparent is symlink + parent is symlink + path is symlink",
                setup: &[
                    CanonicalizeFixture::Dir("grandparent-symlink-target"),
                    CanonicalizeFixture::Dir("gp-parent-path-parent-target"),
                    CanonicalizeFixture::Dir("gp-parent-path-symlink-target-parent"),
                    CanonicalizeFixture::File("gp-parent-path-symlink-target-parent/leaf-target"),
                    CanonicalizeFixture::Symlink {
                        path: "gp-parent-path-parent-target/path-link",
                        target: "gp-parent-path-symlink-target-parent/leaf-target",
                    },
                    CanonicalizeFixture::Symlink {
                        path: "grandparent-symlink-target/path-parent-link",
                        target: "gp-parent-path-parent-target",
                    },
                    CanonicalizeFixture::Symlink { path: "grandparent-link", target: "grandparent-symlink-target" },
                ],
                input: "grandparent-link/path-parent-link/path-link",
                expected: CanonicalizeExpectation::Canonical("gp-parent-path-symlink-target-parent/leaf-target"),
                teardown: &[],
            },
            CanonicalizeCase {
                name: "no perms to grandparent",
                setup: &[
                    CanonicalizeFixture::Dir("locked-grandparent/parent"),
                    CanonicalizeFixture::Chmod { path: "locked-grandparent", mode: 0o000 },
                ],
                input: "locked-grandparent/parent/leaf/child",
                expected: CanonicalizeExpectation::PermissionDenied,
                teardown: &[CanonicalizeFixture::Chmod { path: "locked-grandparent", mode: 0o700 }],
            },
        ];

        for (index, case) in cases.iter().enumerate() {
            let case_root = root.join(format!("case-{index}"));
            std::fs::create_dir(&case_root).unwrap();
            apply_fixtures(&case_root, case.setup);

            let input = resolve(&case_root, case.input);
            match case.expected {
                CanonicalizeExpectation::Canonical(expected) => {
                    let expected = resolve(&case_root, expected);
                    let canonical = canonicalize_path_or_parents(&input).unwrap_or_else(|err| {
                        panic!("case `{}` unexpectedly failed for {:?}: {:?}", case.name, input, err);
                    });
                    assert_eq!(canonical, expected, "case `{}` produced an unexpected canonical path", case.name);
                }
                CanonicalizeExpectation::PermissionDenied => match canonicalize_path_or_parents(&input).unwrap_err() {
                    Error::FileSystem { path, source } => {
                        assert_eq!(path, input, "case `{}` returned an unexpected failing path", case.name);
                        assert_eq!(
                            source.kind(),
                            ErrorKind::PermissionDenied,
                            "case `{}` returned an unexpected error",
                            case.name
                        );
                    }
                    err => panic!("case `{}` returned an unexpected error for {:?}: {:?}", case.name, input, err),
                },
            }

            apply_fixtures(&case_root, case.teardown);
        }
    }

    //////////////////////////////////////////////////////////////////////////////////////
    /// System
    //////////////////////////////////////////////////////////////////////////////////////

    #[derive(Debug)]
    pub enum SystemTrashError {
        NoTrashProgram,
        Other(Error),
    }
    impl fmt::Display for SystemTrashError {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "SystemTrashError during a `trash` operation: {:?}", self)
        }
    }
    impl std::error::Error for SystemTrashError {}

    fn is_program_in_path(program: &str) -> bool {
        if let Some(path_vars) = std::env::var_os("PATH") {
            for path in std::env::split_paths(&path_vars) {
                let full_path = path.join(program);
                if full_path.is_file() {
                    return true;
                }
            }
        }
        false
    }

    /// This is based on the electron library's implementation.
    /// See: https://github.com/electron/electron/blob/34c4c8d5088fa183f56baea28809de6f2a427e02/shell/common/platform_util_linux.cc#L96
    pub fn delete_all_canonicalized_using_system_program(full_paths: Vec<PathBuf>) -> Result<(), SystemTrashError> {
        static DEFAULT_TRASH: &str = "gio";
        let trash = {
            // Determine desktop environment and set accordingly.
            let desktop_env = get_desktop_environment();
            if desktop_env == DesktopEnvironment::Kde4 || desktop_env == DesktopEnvironment::Kde5 {
                "kioclient5"
            } else if desktop_env == DesktopEnvironment::Kde3 {
                "kioclient"
            } else {
                DEFAULT_TRASH
            }
        };

        let mut argv = Vec::<OsString>::with_capacity(full_paths.len() + 2);

        if trash == "kioclient5" || trash == "kioclient" {
            //argv.push(trash.into());
            argv.push("move".into());
            for full_path in &full_paths {
                argv.push(full_path.into());
            }
            argv.push("trash:/".into());
        } else {
            //argv.push_back(ELECTRON_DEFAULT_TRASH);
            argv.push("trash".into());
            for full_path in &full_paths {
                argv.push(full_path.into());
            }
        }
        if !is_program_in_path(trash) {
            return Err(SystemTrashError::NoTrashProgram);
        }
        // Execute command
        let mut command = Command::new(trash);
        command.args(argv);
        let result = command.output().map_err(|e| {
            SystemTrashError::Other(Error::Unknown {
                description: format!("Tried executing: {:?} - Error was: {}", command, e),
            })
        })?;
        if !result.status.success() {
            let stderr = String::from_utf8_lossy(&result.stderr);
            return Err(SystemTrashError::Other(Error::Unknown {
                description: format!("Used '{}', stderr: {}", trash, stderr),
            }));
        }
        Ok(())
    }

    pub fn delete_all_using_system_program<I, T>(paths: I) -> Result<(), SystemTrashError>
    where
        I: IntoIterator<Item = T>,
        T: AsRef<Path>,
    {
        let full_paths = canonicalize_paths(paths).map_err(SystemTrashError::Other)?;
        delete_all_canonicalized_using_system_program(full_paths)
    }

    #[derive(PartialEq)]
    enum DesktopEnvironment {
        Other,
        Cinnamon,
        Gnome,
        // KDE3, KDE4 and KDE5 are sufficiently different that we count
        // them as different desktop environments here.
        Kde3,
        Kde4,
        Kde5,
        Pantheon,
        Unity,
        Xfce,
    }

    fn env_has_var(name: &str) -> bool {
        env::var_os(name).is_some()
    }

    /// See: https://chromium.googlesource.com/chromium/src/+/dd407d416fa941c04e33d81f2b1d8cab8196b633/base/nix/xdg_util.cc#57
    fn get_desktop_environment() -> DesktopEnvironment {
        static KDE_SESSION_ENV_VAR: &str = "KDE_SESSION_VERSION";
        // XDG_CURRENT_DESKTOP is the newest standard circa 2012.
        if let Ok(xdg_current_desktop) = env::var("XDG_CURRENT_DESKTOP") {
            // It could have multiple values separated by colon in priority order.
            for value in xdg_current_desktop.split(':') {
                let value = value.trim();
                if value.is_empty() {
                    continue;
                }
                match value {
                    "Unity" => {
                        // gnome-fallback sessions set XDG_CURRENT_DESKTOP to Unity
                        // DESKTOP_SESSION can be gnome-fallback or gnome-fallback-compiz
                        if let Ok(desktop_session) = env::var("DESKTOP_SESSION") {
                            if desktop_session.contains("gnome-fallback") {
                                return DesktopEnvironment::Gnome;
                            }
                        }
                        return DesktopEnvironment::Unity;
                    }
                    "GNOME" => {
                        return DesktopEnvironment::Gnome;
                    }
                    "X-Cinnamon" => {
                        return DesktopEnvironment::Cinnamon;
                    }
                    "KDE" => {
                        if let Ok(kde_session) = env::var(KDE_SESSION_ENV_VAR) {
                            if kde_session == "5" {
                                return DesktopEnvironment::Kde5;
                            }
                        }
                        return DesktopEnvironment::Kde4;
                    }
                    "Pantheon" => {
                        return DesktopEnvironment::Pantheon;
                    }
                    "XFCE" => {
                        return DesktopEnvironment::Xfce;
                    }
                    _ => {}
                }
            }
        }

        // DESKTOP_SESSION was what everyone  used in 2010.
        if let Ok(desktop_session) = env::var("DESKTOP_SESSION") {
            match desktop_session.as_str() {
                "gnome" | "mate" => {
                    return DesktopEnvironment::Gnome;
                }
                "kde4" | "kde-plasma" => {
                    return DesktopEnvironment::Kde4;
                }
                "kde" => {
                    // This may mean KDE4 on newer systems, so we have to check.
                    if env_has_var(KDE_SESSION_ENV_VAR) {
                        return DesktopEnvironment::Kde4;
                    }
                    return DesktopEnvironment::Kde3;
                }
                "xubuntu" => {
                    return DesktopEnvironment::Xfce;
                }
                _ => {}
            }
            if desktop_session.contains("xfce") {
                return DesktopEnvironment::Xfce;
            }
        }

        // Fall back on some older environment variables.
        // Useful particularly in the DESKTOP_SESSION=default case.
        if env_has_var("GNOME_DESKTOP_SESSION_ID") {
            return DesktopEnvironment::Gnome;
        } else if env_has_var("KDE_FULL_SESSION") {
            if env_has_var(KDE_SESSION_ENV_VAR) {
                return DesktopEnvironment::Kde4;
            }
            return DesktopEnvironment::Kde3;
        }

        DesktopEnvironment::Other
    }
}

fn fs_error(path: impl Into<PathBuf>, source: std::io::Error) -> Error {
    Error::FileSystem { path: path.into(), source }
}
