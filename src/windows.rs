use crate::{Error, TrashContext, TrashItem, TrashItemMetadata, TrashItemSize};
use std::{
    borrow::Borrow,
    cell::OnceCell,
    ffi::{c_void, OsStr, OsString},
    os::windows::{ffi::OsStrExt, prelude::*},
    path::{Component, Path, PathBuf, Prefix},
};

use windows::Win32::{
    Foundation::*, Storage::EnhancedStorage::*, System::Com::*, System::SystemServices::*, UI::Shell::*,
};
use windows::{
    core::{Interface, BOOL, HRESULT, PCWSTR, PWSTR},
    Win32::System::Com::StructuredStorage::PropVariantToBSTR,
};

const SCID_ORIGINAL_LOCATION: PROPERTYKEY = PROPERTYKEY { fmtid: PSGUID_DISPLACED, pid: PID_DISPLACED_FROM };
const SCID_DATE_DELETED: PROPERTYKEY = PROPERTYKEY { fmtid: PSGUID_DISPLACED, pid: PID_DISPLACED_DATE };

impl From<windows::core::Error> for Error {
    fn from(err: windows::core::Error) -> Error {
        let code = err.code();
        let description = match copy_engine_reason(code) {
            Some(reason) => format!("windows error: {reason} ({:#010x})", code.0 as u32),
            None => format!("windows error: {err}"),
        };
        Error::Os { code: code.0, description }
    }
}

/// `FACILITY_SHELL`: the codes of the shell's copy engine (`sherrors.h`).
const FACILITY_SHELL: u32 = 0x27;

/// What a copy engine failure (`COPYENGINE_E_*`, `0x8027xxxx`) means, in the
/// words of `sherrors.h`.
///
/// These are the reasons `IFileOperation` and `ITransferSource` report per
/// item. The system has no message text for them: `FormatMessage` either
/// finds none or one from another facility (`0x80270002` comes out as a
/// Network Access Protection message), so they are spelled out here. `None`
/// for anything that is not a copy engine failure, which the system can
/// describe itself.
fn copy_engine_reason(code: HRESULT) -> Option<&'static str> {
    if code.is_ok() || (code.0 as u32 >> 16) & 0x1FFF != FACILITY_SHELL {
        return None;
    }
    Some(match code {
        COPYENGINE_E_USER_CANCELLED | COPYENGINE_E_CANCELLED => "the operation was cancelled",
        COPYENGINE_E_REQUIRES_ELEVATION => "the operation requires elevation",
        COPYENGINE_E_INVALID_FILES_SRC => "invalid source path",
        COPYENGINE_E_INVALID_FILES_DEST => "invalid destination path",
        COPYENGINE_E_PATH_TOO_DEEP_SRC => "the source path is too long",
        COPYENGINE_E_PATH_TOO_DEEP_DEST => "the destination path would be too long",
        COPYENGINE_E_ROOT_DIR_SRC => "the source is a root directory",
        COPYENGINE_E_ACCESS_DENIED_SRC => "access denied to the source",
        COPYENGINE_E_ACCESS_DENIED_DEST => "access denied to the destination",
        COPYENGINE_E_PATH_NOT_FOUND_SRC => "the source does not exist or is unavailable",
        COPYENGINE_E_PATH_NOT_FOUND_DEST => "the destination does not exist or is unavailable",
        COPYENGINE_E_NET_DISCONNECT_SRC => "the source is on a disconnected network location",
        COPYENGINE_E_NET_DISCONNECT_DEST => "the destination is on a disconnected network location",
        COPYENGINE_E_SHARING_VIOLATION_SRC => "the source is in use by another process",
        COPYENGINE_E_SHARING_VIOLATION_DEST => "the destination is in use by another process",
        COPYENGINE_E_ALREADY_EXISTS_NORMAL
        | COPYENGINE_E_ALREADY_EXISTS_READONLY
        | COPYENGINE_E_ALREADY_EXISTS_SYSTEM
        | COPYENGINE_E_ALREADY_EXISTS_FOLDER => "the destination already exists",
        COPYENGINE_E_DISK_FULL | COPYENGINE_E_DISK_FULL_CLEAN => "the destination is full",
        COPYENGINE_E_CANT_REACH_SOURCE => "the source cannot be reached",
        COPYENGINE_E_RECYCLE_FORCE_NUKE => "the Recycle Bin is not available on this drive",
        COPYENGINE_E_RECYCLE_SIZE_TOO_BIG => "the item is too large for the Recycle Bin",
        COPYENGINE_E_RECYCLE_PATH_TOO_LONG => "the item is too deep for the Recycle Bin",
        COPYENGINE_E_RECYCLE_BIN_NOT_FOUND => "the Recycle Bin could not be found or is unavailable",
        COPYENGINE_E_DIR_NOT_EMPTY => "the directory is not empty",
        COPYENGINE_E_ACCESSDENIED_READONLY => "the item is read-only",
        COPYENGINE_E_CANNOT_MOVE_FROM_RECYCLE_BIN => "the item cannot be moved out of the Recycle Bin",
        COPYENGINE_E_INTERNET_ITEM_STORAGE_PROVIDER_ERROR | COPYENGINE_E_INTERNET_ITEM_STORAGE_PROVIDER_PAUSED => {
            "the storage provider of the item is unavailable"
        }
        COPYENGINE_E_BLOCKED_BY_EDP_POLICY => "blocked by policy",
        _ => "the shell's file operation failed",
    })
}

/// `windows error: <reason> (0x…)` for an item the shell did not process.
fn describe_item_failure(path: &Path, code: HRESULT) -> String {
    let reason = match copy_engine_reason(code) {
        Some(reason) => reason.to_string(),
        None => windows::core::Error::from(code).message(),
    };
    format!("windows error: {}: {reason} ({:#010x})", path.display(), code.0 as u32)
}

fn to_wide_path(path: impl AsRef<OsStr>) -> Vec<u16> {
    path.as_ref().encode_wide().chain(std::iter::once(0)).collect()
}

/// Converts an absolute filesystem path to the ordinary form the Shell accepts.
/// The parent was canonicalized, so it usually has a `\\?\` or `\\?\UNC\` prefix.
/// Do not strip that prefix if the ordinary name could refer to a different item.
fn to_shell_parsing_name(path: &Path) -> Result<Vec<u16>, Error> {
    let invalid_path = || Error::Os {
        code: HRESULT::from_win32(ERROR_INVALID_NAME.0).0,
        description: format!("windows error: cannot safely pass {path:?} to the Shell as an ordinary filesystem path"),
    };
    let mut components = path.components();
    let mut out = OsString::new();
    let Some(Component::Prefix(prefix)) = components.next() else { return Err(invalid_path()) };
    match prefix.kind() {
        Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) => {
            // `C:` without the root separator would address the current directory on C:.
            if !matches!(components.next(), Some(Component::RootDir)) {
                return Err(invalid_path());
            }
            out.push(format!(r"{}:\", letter as char));
        }
        Prefix::UNC(host, share) | Prefix::VerbatimUNC(host, share) => {
            let share_name = share.as_encoded_bytes();
            if !is_ordinary_path_component(host)
                || !is_ordinary_path_component(share)
                || share_name.eq_ignore_ascii_case(b"pipe")
                || share_name.eq_ignore_ascii_case(b"mailslot")
            {
                return Err(invalid_path());
            }
            out.push(r"\\");
            out.push(host);
            out.push(r"\");
            out.push(share);
        }
        _ => return Err(invalid_path()),
    }
    let mut needs_separator = false;
    for component in components {
        match component {
            Component::RootDir => out.push(r"\"),
            Component::Normal(name) if is_ordinary_path_component(name) && !is_dos_device_name(name) => {
                if needs_separator {
                    out.push(r"\");
                }
                out.push(name);
                needs_separator = true;
            }
            _ => return Err(invalid_path()),
        }
    }
    Ok(to_wide_path(out))
}

fn is_ordinary_path_component(name: &OsStr) -> bool {
    let name = name.as_encoded_bytes();
    // Ordinary parsing can trim a final dot/space or interpret `:` as a stream separator.
    !name.is_empty()
        && !matches!(name.last(), Some(b'.' | b' '))
        && !name.iter().any(|&b| matches!(b, 0..=31 | b'<' | b'>' | b':' | b'"' | b'/' | b'\\' | b'|' | b'?' | b'*'))
}

fn is_dos_device_name(name: &OsStr) -> bool {
    // DOS devices remain reserved with an extension or spaces before the first dot.
    let stem = name.as_encoded_bytes().split(|&b| b == b'.').next().unwrap().trim_ascii_end();
    ["CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$"].iter().any(|device| stem.eq_ignore_ascii_case(device.as_bytes()))
        || (stem.len() > 3
            && (stem[..3].eq_ignore_ascii_case(b"COM") || stem[..3].eq_ignore_ascii_case(b"LPT"))
            // Windows also recognizes the ISO-8859-1 superscript digits ¹, ², and ³.
            && matches!(&stem[3..], [b'1'..=b'9'] | b"\xc2\xb9" | b"\xc2\xb2" | b"\xc2\xb3"))
}

#[derive(Clone, Default, Debug)]
pub struct PlatformTrashContext;
impl PlatformTrashContext {
    pub const fn new() -> Self {
        PlatformTrashContext
    }
}
impl TrashContext {
    /// Moves each item into the Recycle Bin with `ITransferSource::RecycleItem`, which only
    /// recycles.
    ///
    /// Not `IFileOperation::DeleteItem`: it deletes an item permanently when it cannot recycle
    /// it. On a network share, which has no Recycle Bin, it does so without asking. For an item
    /// larger than the Recycle Bin may hold, `FOF_WANTNUKEWARNING` makes it ask first, in a modal
    /// dialog that `FOF_NO_UI` does not suppress, so the call blocks until someone answers it,
    /// forever where nobody can see the dialog; without that flag it does not ask either. No
    /// operation flag makes it fail instead. `RecycleItem` leaves such an item where it is and
    /// says why.
    pub(crate) fn delete_specified_canonicalized(&self, full_paths: Vec<PathBuf>) -> Result<(), Error> {
        ensure_com_initialized()?;
        let recycle_bin: IShellItem =
            unsafe { SHGetKnownFolderItem(&FOLDERID_RecycleBinFolder, KF_FLAG_DEFAULT, None) }?;
        // Every path is checked and looked up before anything is recycled, so an ambiguous
        // path or one the Shell cannot parse fails the call with nothing recycled.
        let items = full_paths
            .iter()
            .map(|full_path| {
                let parsing_name = to_shell_parsing_name(full_path)?;
                unsafe { SHCreateItemFromParsingName(PCWSTR(parsing_name.as_ptr()), None) }.map_err(Error::from)
            })
            .collect::<Result<Vec<IShellItem>, Error>>()?;
        // An item that cannot be recycled does not keep the others from being recycled.
        let failures: Vec<_> =
            items.iter().filter_map(|item| recycle(item, &recycle_bin).err().map(|err| (item, err.code()))).collect();

        let Some((item, code)) = failures.first() else {
            return Ok(());
        };
        let path = unsafe { get_display_name(item, SIGDN_FILESYSPATH) }.map(PathBuf::from).unwrap_or_default();
        let mut description = describe_item_failure(&path, *code);
        if failures.len() > 1 {
            description.push_str(&format!(" (and {} more item(s))", failures.len() - 1));
        }
        Err(Error::Os { code: code.0, description })
    }

    /// Removes all files and folder paths recursively.
    pub(crate) fn delete_all_canonicalized(&self, full_paths: Vec<PathBuf>) -> Result<(), Error> {
        self.delete_specified_canonicalized(full_paths)?;
        Ok(())
    }
}

/// Moves `item` into `recycle_bin` through the transfer source of the folder that holds it.
fn recycle(item: &IShellItem, recycle_bin: &IShellItem) -> windows::core::Result<()> {
    let folder = unsafe { item.GetParent() }?;
    let source: ITransferSource = unsafe { folder.BindToHandler(None, &BHID_Transfer) }?;
    unsafe { source.RecycleItem(item, recycle_bin, TSF_NORMAL.0 as u32) }.map(|_recycled| ())
}

pub fn list() -> Result<Vec<TrashItem>, Error> {
    ensure_com_initialized()?;
    unsafe {
        let mut item_vec = Vec::new();

        let recycle_bin: IShellItem = SHGetKnownFolderItem(&FOLDERID_RecycleBinFolder, KF_FLAG_DEFAULT, None)?;

        let pesi: IEnumShellItems = recycle_bin.BindToHandler(None, &BHID_EnumItems)?;

        loop {
            let mut fetched_count: u32 = 0;
            let mut arr = [None];
            pesi.Next(&mut arr, Some(&mut fetched_count as *mut u32))?;

            if fetched_count == 0 {
                break;
            }

            match &arr[0] {
                Some(item) => {
                    let id = get_display_name(item, SIGDN_DESKTOPABSOLUTEPARSING)?;
                    let item2: IShellItem2 = item.cast()?;
                    let name = get_file_name(&item2)?;
                    let original_location_variant = item2.GetProperty(&SCID_ORIGINAL_LOCATION)?;
                    let original_location_bstr = PropVariantToBSTR(&original_location_variant)?;
                    let original_location = OsString::from_wide(&original_location_bstr);
                    let date_deleted = get_date_deleted_unix(&item2)?;

                    // NTFS paths are valid Unicode according to this chart:
                    // https://en.wikipedia.org/wiki/Filename#Comparison_of_filename_limitations
                    // Converting a String back to OsString doesn't do extra work
                    item_vec.push(TrashItem {
                        id,
                        name: name.into_string().map_err(|original| Error::ConvertOsString { original })?.into(),
                        original_parent: PathBuf::from(original_location),
                        time_deleted: date_deleted,
                    });
                }
                None => {
                    break;
                }
            }
        }

        Ok(item_vec)
    }
}

pub fn is_empty() -> Result<bool, Error> {
    ensure_com_initialized()?;
    unsafe {
        let recycle_bin: IShellItem = SHGetKnownFolderItem(&FOLDERID_RecycleBinFolder, KF_FLAG_DEFAULT, None)?;
        let pesi: IEnumShellItems = recycle_bin.BindToHandler(None, &BHID_EnumItems)?;

        let mut count = 0u32;
        let mut items = [None];
        pesi.Next(&mut items, Some(&mut count as *mut u32))?;

        Ok(count == 0)
    }
}

pub fn metadata(item: &TrashItem) -> Result<TrashItemMetadata, Error> {
    ensure_com_initialized()?;
    let id_as_wide = to_wide_path(&item.id);
    let parsing_name = PCWSTR(id_as_wide.as_ptr());
    let item: IShellItem = unsafe { SHCreateItemFromParsingName(parsing_name, None)? };
    let is_dir = unsafe { item.GetAttributes(SFGAO_FOLDER)? } == SFGAO_FOLDER;
    let size = if is_dir {
        let pesi: IEnumShellItems = unsafe { item.BindToHandler(None, &BHID_EnumItems)? };
        let mut size = 0;
        loop {
            let mut fetched_count: u32 = 0;
            let mut arr = [None];
            unsafe { pesi.Next(&mut arr, Some(&mut fetched_count as *mut u32))? };

            if fetched_count == 0 {
                break;
            }

            match &arr[0] {
                Some(_item) => {
                    size += 1;
                }
                None => {
                    break;
                }
            }
        }
        TrashItemSize::Entries(size)
    } else {
        let item2: IShellItem2 = item.cast()?;
        TrashItemSize::Bytes(unsafe { item2.GetUInt64(&PKEY_Size)? })
    };
    Ok(TrashItemMetadata { size })
}

pub fn purge_all<I>(items: I) -> Result<(), Error>
where
    I: IntoIterator,
    <I as IntoIterator>::Item: Borrow<TrashItem>,
{
    ensure_com_initialized()?;
    unsafe {
        let pfo: IFileOperation = CoCreateInstance(&FileOperation as *const _, None, CLSCTX_ALL)?;
        pfo.SetOperationFlags(FOF_NO_UI)?;
        let mut at_least_one = false;
        for item in items {
            at_least_one = true;
            let id_as_wide = to_wide_path(&item.borrow().id);
            let parsing_name = PCWSTR(id_as_wide.as_ptr());
            let trash_item: IShellItem = SHCreateItemFromParsingName(parsing_name, None)?;
            pfo.DeleteItem(&trash_item, None)?;
        }
        if at_least_one {
            perform_operations(&pfo, "purge")?;
        }
        Ok(())
    }
}

pub fn restore_all<I>(items: I) -> Result<(), Error>
where
    I: IntoIterator<Item = TrashItem>,
{
    let items: Vec<_> = items.into_iter().collect();

    // Do a quick and dirty check if the target items already exist at the location
    // and if they do, return all of them, if they don't just go ahead with the processing
    // without giving a damn.
    // Note that this is not 'thread safe' meaning that if a paralell thread (or process)
    // does this operation the exact same time or creates files or folders right after this check,
    // then the files that would collide will not be detected and returned as part of an error.
    // Instead Windows will display a prompt to the user whether they want to replace or skip.
    for item in items.iter() {
        let path = item.original_path();
        if path.exists() {
            return Err(Error::RestoreCollision { path, remaining_items: items });
        }
    }
    ensure_com_initialized()?;
    unsafe {
        let pfo: IFileOperation = CoCreateInstance(&FileOperation as *const _, None, CLSCTX_ALL)?;
        pfo.SetOperationFlags(FOF_NO_UI | FOFX_EARLYFAILURE)?;
        for item in items.iter() {
            let id_as_wide = to_wide_path(&item.id);
            let parsing_name = PCWSTR(id_as_wide.as_ptr());
            let trash_item: IShellItem = SHCreateItemFromParsingName(parsing_name, None)?;
            let parent_path_wide = to_wide_path(&item.original_parent);
            let orig_folder_shi: IShellItem = SHCreateItemFromParsingName(PCWSTR(parent_path_wide.as_ptr()), None)?;
            let name_wstr = to_wide_path(&item.name);

            pfo.MoveItem(&trash_item, &orig_folder_shi, PCWSTR(name_wstr.as_ptr()), None)?;
        }
        if !items.is_empty() {
            perform_operations(&pfo, "restore")?;
        }
        Ok(())
    }
}

fn perform_operations(pfo: &IFileOperation, action: &str) -> Result<(), Error> {
    unsafe {
        pfo.PerformOperations()?;
        // The Shell can return success even if it skipped or aborted some operations.
        check_operations_aborted(pfo.GetAnyOperationsAborted(), action)
    }
}

fn check_operations_aborted(aborted: windows::core::Result<BOOL>, action: &str) -> Result<(), Error> {
    if aborted?.as_bool() {
        return Err(Error::Unknown {
            description: format!(
                "Windows Shell aborted one or more {action} operations; some items may already have been processed"
            ),
        });
    }
    Ok(())
}

/// The file name of a Recycle Bin item as it was before deletion, extension
/// included.
///
/// Not a display name: inside the Recycle Bin folder every `SIGDN_*` name
/// (and `PKEY_ItemNameDisplay`) follows Explorer's "Hide extensions for known
/// file types" setting, which is on by default, so `report.txt` would be
/// listed — and restored — as `report`, and `a.txt` and `a.png` as twins.
/// `PKEY_FileName` is the name itself.
unsafe fn get_file_name(psi: &IShellItem2) -> Result<OsString, Error> {
    let name = psi.GetString(&PKEY_FileName)?;
    let result = wstr_to_os_string(name);
    CoTaskMemFree(Some(name.0 as *const c_void));
    Ok(result)
}

unsafe fn get_display_name(psi: &IShellItem, sigdnname: SIGDN) -> Result<OsString, Error> {
    let name = psi.GetDisplayName(sigdnname)?;
    let result = wstr_to_os_string(name);
    CoTaskMemFree(Some(name.0 as *const c_void));
    Ok(result)
}

unsafe fn wstr_to_os_string(wstr: PWSTR) -> OsString {
    let mut len = 0;
    while *(wstr.0.offset(len)) != 0 {
        len += 1;
    }
    let wstr_slice = std::slice::from_raw_parts(wstr.0, len as usize);
    OsString::from_wide(wstr_slice)
}

unsafe fn get_date_deleted_unix(item: &IShellItem2) -> Result<i64, Error> {
    /// January 1, 1970 as Windows file time
    const EPOCH_AS_FILETIME: u64 = 116444736000000000;
    const HUNDREDS_OF_NANOSECONDS: u64 = 10000000;

    let time = item.GetFileTime(&SCID_DATE_DELETED)?;
    let time_u64 = ((time.dwHighDateTime as u64) << 32) | (time.dwLowDateTime as u64);
    let rel_to_linux_epoch = time_u64 - EPOCH_AS_FILETIME;
    let seconds_since_unix_epoch = rel_to_linux_epoch / HUNDREDS_OF_NANOSECONDS;

    Ok(seconds_since_unix_epoch as i64)
}

struct CoInitializer {}
impl CoInitializer {
    fn new() -> Result<Self, Error> {
        #[cfg(not(any(feature = "coinit_multithreaded", feature = "coinit_apartmentthreaded")))]
        compile_error!("Either the `coinit_multithreaded` or the `coinit_apartmentthreaded` feature must be specified");
        let mut init_mode =
            if cfg!(feature = "coinit_apartmentthreaded") { COINIT_APARTMENTTHREADED } else { COINIT_MULTITHREADED };

        // These flags can be combined with either of coinit_multithreaded or coinit_apartmentthreaded.
        if cfg!(feature = "coinit_disable_ole1dde") {
            init_mode |= COINIT_DISABLE_OLE1DDE;
        }
        if cfg!(feature = "coinit_speed_over_memory") {
            init_mode |= COINIT_SPEED_OVER_MEMORY;
        }
        unsafe { CoInitializeEx(None, init_mode) }.ok().map_err(|err| Error::Os {
            code: err.code().0,
            description: format!("windows error: CoInitializeEx failed: {err}"),
        })?;
        Ok(Self {})
    }
}
impl Drop for CoInitializer {
    fn drop(&mut self) {
        // Balance every successful CoInitializeEx (including S_FALSE) on the calling thread.
        unsafe {
            CoUninitialize();
        }
    }
}
thread_local! {
    static CO_INITIALIZER: OnceCell<CoInitializer> = const { OnceCell::new() };
}
fn ensure_com_initialized() -> Result<(), Error> {
    CO_INITIALIZER.with(|initializer| {
        if initializer.get().is_none() {
            // Cache only success: a caller can release an incompatible apartment and retry.
            let _ = initializer.set(CoInitializer::new()?);
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::{check_operations_aborted, copy_engine_reason, ensure_com_initialized, to_shell_parsing_name, Error};
    use std::path::Path;
    use windows::{
        core::{BOOL, HRESULT},
        Win32::{
            Foundation::{ERROR_INVALID_NAME, E_ACCESSDENIED, RPC_E_CHANGED_MODE},
            System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED, COINIT_MULTITHREADED},
            UI::Shell::{
                COPYENGINE_E_ACCESS_DENIED_SRC, COPYENGINE_E_REQUIRES_ELEVATION, COPYENGINE_S_DONT_PROCESS_CHILDREN,
            },
        },
    };

    #[test]
    fn copy_engine_failures_get_their_own_words() {
        assert_eq!(copy_engine_reason(COPYENGINE_E_REQUIRES_ELEVATION), Some("the operation requires elevation"));
        assert_eq!(copy_engine_reason(COPYENGINE_E_ACCESS_DENIED_SRC), Some("access denied to the source"));
        // Unlisted copy engine failures still are not handed to FormatMessage.
        assert_eq!(copy_engine_reason(HRESULT(0x8027_00FF_u32 as i32)), Some("the shell's file operation failed"));
        // A success code of the copy engine is no failure.
        assert_eq!(copy_engine_reason(COPYENGINE_S_DONT_PROCESS_CHILDREN), None);
        // Other facilities: the system's own message is right.
        assert_eq!(copy_engine_reason(E_ACCESSDENIED), None);
    }

    #[test]
    fn successful_file_operations_can_still_be_aborted() {
        for action in ["restore", "purge"] {
            assert!(check_operations_aborted(Ok(BOOL(0)), action).is_ok());
            assert!(matches!(
                check_operations_aborted(Ok(BOOL(1)), action),
                Err(Error::Unknown { description }) if description.contains(action) && description.contains("aborted")
            ));
        }
        assert!(matches!(
            check_operations_aborted(Err(E_ACCESSDENIED.into()), "restore"),
            Err(Error::Os { code, .. }) if code == E_ACCESSDENIED.0
        ));
    }

    #[test]
    fn incompatible_com_apartment_returns_an_error_without_preventing_retry() {
        std::thread::spawn(|| {
            let other_mode = if cfg!(feature = "coinit_apartmentthreaded") {
                COINIT_MULTITHREADED
            } else {
                COINIT_APARTMENTTHREADED
            };
            {
                unsafe { CoInitializeEx(None, other_mode) }.ok().unwrap();
                scopeguard::defer!(unsafe { CoUninitialize() });
                for _ in 0..2 {
                    assert!(
                        matches!(ensure_com_initialized(), Err(Error::Os { code, .. }) if code == RPC_E_CHANGED_MODE.0)
                    );
                }
            }
            ensure_com_initialized().unwrap();
            ensure_com_initialized().unwrap();
        })
        .join()
        .unwrap();
    }

    fn convert(path: &str) -> String {
        let wide = to_shell_parsing_name(Path::new(path)).unwrap();
        assert_eq!(wide.last(), Some(&0));
        String::from_utf16(&wide[..wide.len() - 1]).unwrap()
    }

    fn assert_rejected(path: &str) {
        let result = to_shell_parsing_name(Path::new(path));
        assert!(
            matches!(result, Err(Error::Os { code, .. }) if code == HRESULT::from_win32(ERROR_INVALID_NAME.0).0),
            "{path:?}: {result:?}"
        );
    }

    #[test]
    fn verbatim_disk_becomes_plain_disk() {
        assert_eq!(convert(r"\\?\C:\dir\file.txt"), r"C:\dir\file.txt");
    }

    #[test]
    fn verbatim_unc_becomes_plain_unc() {
        // What `canonicalize` returns for a mapped drive or a UNC path.
        // Before the fix this came out as `UNC\host\share\dir\file.txt`,
        // which the shell reads as a relative path (issue #55).
        assert_eq!(convert(r"\\?\UNC\host\share\dir\file.txt"), r"\\host\share\dir\file.txt");
    }

    #[test]
    fn ordinary_absolute_paths_are_unchanged() {
        assert_eq!(convert(r"C:\dir\file.txt"), r"C:\dir\file.txt");
        assert_eq!(convert(r"\\host\share\dir\file.txt"), r"\\host\share\dir\file.txt");
    }

    #[test]
    fn drive_root_keeps_its_backslash() {
        // `C:` alone would mean the current directory on C:, not the root.
        assert_eq!(convert(r"\\?\C:\"), r"C:\");
        assert_eq!(convert(r"C:\"), r"C:\");
    }

    #[test]
    fn share_root_with_and_without_trailing_backslash() {
        assert_eq!(convert(r"\\?\UNC\host\share"), r"\\host\share");
        assert_eq!(convert(r"\\?\UNC\host\share\"), r"\\host\share\");
    }

    #[test]
    fn relative_and_device_paths_are_rejected() {
        for path in [
            "",
            r"dir\file.txt",
            r"\dir\file.txt",
            r"C:stream",
            r"\\?\C:",
            r"\\?\pictures\file.txt",
            r"\\.\pipe\name",
            r"\\?\UNC\host\PiPe\name",
            r"\\?\UNC\host\mailslot\name",
        ] {
            assert_rejected(path);
        }
    }

    #[test]
    fn ambiguous_names_are_rejected_before_shell_lookup() {
        for path in [
            r"\\?\C:\dir\file.txt.",
            r"\\?\C:\dir\file.txt ",
            r"\\?\C:\dir.\file.txt",
            r"\\?\C:\dir \file.txt",
            r"\\?\C:\dir\..\file.txt",
            r"\\?\C:\dir\file.txt:stream",
            r"\\?\C:\dir\file.txt::$DATA",
            r"\\?\C:\dir/subdir\file.txt",
            "\\\\?\\C:\\dir\\file.txt\0suffix",
            r"\\?\UNC\host\share\file.txt ",
            r"\\?\UNC\host\share.\file.txt",
            r"\\?\UNC\.\share\file.txt",
        ] {
            assert_rejected(path);
        }
    }

    #[test]
    fn dos_device_names_are_rejected_but_similar_filenames_are_not() {
        for name in [
            "CoN.txt",
            "PRN",
            "AUX .txt",
            "NUL.tar.gz",
            "CONIN$",
            "CONOUT$.txt",
            "com1.txt",
            "LPT9",
            "COM².txt",
            "lpt¹",
        ] {
            assert_rejected(&format!(r"\\?\C:\dir\{name}"));
        }
        for name in ["COM10.txt", "AUXiliary.txt", "LPT²extra", ".nul", "space .txt"] {
            assert_eq!(convert(&format!(r"\\?\C:\dir\{name}")), format!(r"C:\dir\{name}"));
        }
    }

    #[test]
    fn spaces_dots_and_non_ascii_names_survive() {
        assert_eq!(
            convert(r"\\?\UNC\nas-01\My Photos\2026.09 trip\日本語 ファイル.jpg"),
            r"\\nas-01\My Photos\2026.09 trip\日本語 ファイル.jpg"
        );
        assert_eq!(convert(r"\\?\C:\a.b\c..d\file.tar.gz"), r"C:\a.b\c..d\file.tar.gz");
    }

    #[test]
    fn trailing_and_doubled_separators_are_dropped() {
        // `components()` normalizes these; the shell accepts either form.
        assert_eq!(convert(r"\\?\C:\dir\"), r"C:\dir");
        assert_eq!(convert(r"\\?\C:\dir\\file.txt"), r"C:\dir\file.txt");
        assert_eq!(convert(r"\\?\UNC\host\share\dir\\file.txt"), r"\\host\share\dir\file.txt");
    }

    #[test]
    fn long_paths_are_not_truncated() {
        let deep = (0..40).map(|i| format!("folder{i:02}")).collect::<Vec<_>>().join(r"\");
        let input = format!(r"\\?\UNC\host\share\{deep}\file.txt");
        let expected = format!(r"\\host\share\{deep}\file.txt");
        assert!(input.len() > 260);
        assert_eq!(convert(&input), expected);
    }
}
