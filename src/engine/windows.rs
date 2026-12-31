//! Native operations for local NTFS. Every descendant lookup is a single
//! component relative to an open directory, never a reconstructed Win32 path.
use super::*;
use std::fs::OpenOptions;
use std::mem::{offset_of, size_of};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::ptr::{null, null_mut};
use windows_sys::Wdk::Foundation::OBJECT_ATTRIBUTES;
use windows_sys::Wdk::Storage::FileSystem as nt;
use windows_sys::Win32::Foundation::{RtlNtStatusToDosError, UNICODE_STRING};
use windows_sys::Win32::Storage::FileSystem::*;

const SHARE: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE;

fn check(status: i32) -> io::Result<()> {
    if status < 0 {
        // SAFETY: pure translation of the returned NTSTATUS.
        return Err(io::Error::from_raw_os_error(
            unsafe { RtlNtStatusToDosError(status) } as i32,
        ));
    }
    Ok(())
}
const ALL_SHARE: u32 = SHARE | FILE_SHARE_DELETE;

fn unsupported(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, reason)
}

pub(super) fn validate_options(o: &Options, root: &Path) -> Result<(), SyncError> {
    if o.preserve_permissions
        || o.preserve_hardlinks
        || o.preserve_xattrs
        || o.preserve_acls
        || o.backup
        || o.backup_dir.is_some()
        || o.remove_source_files
        || o.delete
        || o.delete_excluded
        || o.max_delete.is_some()
        || o.compress
    {
        return Err(SyncError::at(root,"Windows local sync does not support archive, Unix metadata, links, backups, deletion or compression; use -t for timestamps"));
    }
    Ok(())
}

fn component(name: &OsStr) -> io::Result<Vec<u16>> {
    let s = name
        .to_str()
        .ok_or_else(|| unsupported("invalid UTF-16 name"))?;
    let base = s
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_ascii_uppercase();
    if s.is_empty()
        || s.ends_with([' ', '.'])
        || s.chars().any(|c| c < ' ' || r#"<>:"/\|?*"#.contains(c))
        || matches!(
            base.as_str(),
            "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
        )
        || (base.starts_with("COM") || base.starts_with("LPT"))
            && matches!(
                &base[3..],
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
    {
        return Err(unsupported("unsafe Windows path component"));
    }
    let units: Vec<_> = name.encode_wide().collect();
    if units.len() > 255 {
        return Err(unsupported("NTFS component too long"));
    }
    Ok(units)
}

fn open(
    dir: &File,
    name: &OsStr,
    access: u32,
    disposition: u32,
    kind: u32,
    share: u32,
) -> io::Result<File> {
    let mut units = component(name)?;
    let len = (units.len() * 2) as u16;
    let mut name = UNICODE_STRING {
        Length: len,
        MaximumLength: len,
        Buffer: units.as_mut_ptr(),
    };
    let attrs = OBJECT_ATTRIBUTES {
        Length: size_of::<OBJECT_ATTRIBUTES>() as u32,
        RootDirectory: dir.as_raw_handle(),
        Attributes: 0x40, // OBJ_CASE_INSENSITIVE
        ObjectName: &mut name,
        ..Default::default()
    };
    let mut handle = null_mut();
    // SAFETY: the directory, name and output buffers live through this synchronous call.
    unsafe {
        check(nt::NtCreateFile(
            &mut handle,
            access | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
            &attrs,
            &mut Default::default(),
            null(),
            FILE_ATTRIBUTE_NORMAL,
            share,
            disposition,
            kind | nt::FILE_OPEN_REPARSE_POINT | nt::FILE_SYNCHRONOUS_IO_NONALERT,
            null(),
            0,
        ))?;
    }
    // SAFETY: successful creation transfers one owned handle.
    let file = unsafe { File::from_raw_handle(handle) };
    if file.metadata()?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "reparse point"));
    }
    Ok(file)
}

fn query(file: &File, class: FILE_INFO_BY_HANDLE_CLASS, buffer: &mut [u64]) -> io::Result<()> {
    // SAFETY: each caller supplies an aligned writable buffer for this class.
    if unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            class,
            buffer.as_mut_ptr().cast(),
            std::mem::size_of_val(buffer) as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn checked_dir(file: File) -> io::Result<File> {
    let mut flags = [0u64];
    query(&file, FileCaseSensitiveInfo, &mut flags)?;
    if flags[0] != 0 {
        return Err(unsupported("case-sensitive NTFS directory"));
    }
    Ok(file)
}

fn root_dir(path: &Path, create: bool, extra: u32) -> io::Result<File> {
    let absolute = std::path::absolute(path)?;
    let mut parts = absolute.components();
    let Some(Component::Prefix(prefix)) = parts.next() else {
        return Err(unsupported("expected drive path"));
    };
    let std::path::Prefix::Disk(letter) = prefix.kind() else {
        return Err(unsupported("expected local drive"));
    };
    if parts.next() != Some(Component::RootDir) {
        return Err(unsupported("expected absolute path"));
    }
    let drive = format!("{}:\\", letter as char);
    let wide: Vec<_> = drive.encode_utf16().chain([0]).collect();
    // SAFETY: drive is a terminated absolute drive root.
    if unsafe { GetDriveTypeW(wide.as_ptr()) } != 3 {
        return Err(unsupported("expected fixed local drive"));
    }
    let root = OpenOptions::new()
        .access_mode(FILE_TRAVERSE | FILE_READ_ATTRIBUTES | SYNCHRONIZE)
        .share_mode(SHARE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(drive)?;
    let mut fs_name = [0u16; 32];
    // SAFETY: only the filesystem-name output is requested, in UTF-16 units.
    if unsafe {
        GetVolumeInformationByHandleW(
            root.as_raw_handle(),
            null_mut(),
            0,
            null_mut(),
            null_mut(),
            null_mut(),
            fs_name.as_mut_ptr(),
            fs_name.len() as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    if fs_name[..5] != [78, 84, 70, 83, 0] {
        return Err(unsupported("expected NTFS"));
    }
    let mut dir = root;
    let names = parts
        .map(|p| match p {
            Component::Normal(name) => {
                component(name)?;
                Ok(name)
            }
            _ => Err(unsupported("unexpected path component")),
        })
        .collect::<io::Result<Vec<_>>>()?;
    for (i, name) in names.iter().enumerate() {
        let access = FILE_TRAVERSE
            | if i + 1 == names.len() {
                FILE_LIST_DIRECTORY | extra
            } else {
                0
            };
        dir = checked_dir(open(
            &dir,
            name,
            access,
            if create {
                nt::FILE_OPEN_IF
            } else {
                nt::FILE_OPEN
            },
            nt::FILE_DIRECTORY_FILE,
            SHARE,
        )?)?;
    }
    if names.is_empty() {
        return Err(unsupported("drive root sync is not supported"));
    }
    Ok(dir)
}

pub(super) fn open_root_fd(path: &Path) -> io::Result<File> {
    root_dir(path, false, 0)
}
pub(super) fn create_root(path: &Path) -> io::Result<()> {
    root_dir(path, true, 0).map(drop)
}
pub(super) fn open_directory_at(dir: &File, name: &OsStr) -> io::Result<File> {
    if name == "." {
        return dir.try_clone();
    }
    checked_dir(open(
        dir,
        name,
        FILE_LIST_DIRECTORY | FILE_TRAVERSE,
        nt::FILE_OPEN,
        nt::FILE_DIRECTORY_FILE,
        SHARE,
    )?)
}
pub(super) fn create_directory_at(dir: &File, name: &OsStr, _: u32) -> io::Result<()> {
    open(
        dir,
        name,
        FILE_TRAVERSE,
        nt::FILE_CREATE,
        nt::FILE_DIRECTORY_FILE,
        SHARE,
    )
    .map(drop)
}
pub(super) fn open_read_at(dir: &File, name: &OsStr) -> io::Result<File> {
    let f = open(
        dir,
        name,
        FILE_READ_DATA,
        nt::FILE_OPEN,
        nt::FILE_NON_DIRECTORY_FILE,
        ALL_SHARE,
    )?;
    streams(&f, false)?;
    Ok(f)
}
pub(super) use open_read_at as open_for_inspection;

pub(super) fn file_identity(file: &File, _: &fs::Metadata) -> io::Result<FileIdentity> {
    let mut id = FILE_ID_INFO::default();
    // SAFETY: class, writable buffer and size all describe FILE_ID_INFO.
    if unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileIdInfo,
            (&mut id as *mut FILE_ID_INFO).cast(),
            size_of::<FILE_ID_INFO>() as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(FileIdentity(id.VolumeSerialNumber, id.FileId.Identifier))
}
fn discard(stage: &File) -> io::Result<()> {
    let info = FILE_DISPOSITION_INFO { DeleteFile: true };
    // SAFETY: the disposition buffer matches the class and stays live until return.
    if unsafe {
        SetFileInformationByHandle(
            stage.as_raw_handle(),
            FileDispositionInfo,
            (&info as *const FILE_DISPOSITION_INFO).cast(),
            size_of::<FILE_DISPOSITION_INFO>() as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn bytes(words: &[u64]) -> &[u8] {
    // SAFETY: the entire backing allocation is initialized, with no padding.
    unsafe { std::slice::from_raw_parts(words.as_ptr().cast(), std::mem::size_of_val(words)) }
}
fn field(record: &[u8], offset: usize) -> io::Result<usize> {
    let b = record
        .get(offset..offset + 4)
        .ok_or_else(|| unsupported("short directory record"))?;
    Ok(u32::from_le_bytes(b.try_into().unwrap()) as usize)
}
fn wide(record: &[u8], offset: usize, len: usize) -> io::Result<OsString> {
    let b = record
        .get(offset..offset + len)
        .filter(|_| len % 2 == 0 && len <= 510)
        .ok_or_else(|| unsupported("invalid information record"))?;
    let units: Vec<_> = b
        .as_chunks::<2>()
        .0
        .iter()
        .copied()
        .map(u16::from_le_bytes)
        .collect();
    Ok(OsString::from_wide(&units))
}

fn streams(file: &File, directory: bool) -> io::Result<()> {
    let mut buf = [0u64; 128];
    match query(file, FileStreamInfo, &mut buf) {
        // Directories have no unnamed data stream (ERROR_HANDLE_EOF).
        Err(e) if directory && e.raw_os_error() == Some(38) => return Ok(()),
        result => result?,
    }
    let record = bytes(&buf);
    let len = field(record, offset_of!(FILE_STREAM_INFO, StreamNameLength))?;
    if directory && len == 0 && field(record, 0)? == 0 {
        return Ok(());
    }
    if field(record, 0)? != 0
        || wide(record, offset_of!(FILE_STREAM_INFO, StreamName), len)? != "::$DATA"
    {
        return Err(unsupported("named NTFS streams are not supported"));
    }
    Ok(())
}

impl Observed {
    pub(super) fn from_metadata(name: OsString, m: &fs::Metadata) -> Self {
        let (modified_seconds, modified_nanoseconds) =
            time_parts(m.modified().unwrap_or(UNIX_EPOCH));
        Self {
            name,
            kind: if m.is_dir() {
                Kind::Directory
            } else {
                Kind::File
            },
            size: m.len(),
            modified_seconds,
            modified_nanoseconds,
            mode: permission_bits(m),
            nlink: 1,
            xattrs: Vec::new(),
            identity: None,
        }
    }
}

pub(super) fn observe_file(f: &File) -> io::Result<Observed> {
    let m = f.metadata()?;
    streams(f, m.is_dir())?;
    let mut obs = Observed::from_metadata(OsString::new(), &m);
    obs.identity = Some(file_identity(f, &m)?);
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: info is a writable handle information record.
    if unsafe { GetFileInformationByHandle(f.as_raw_handle(), &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    obs.nlink = info.nNumberOfLinks.into();
    Ok(obs)
}
// Use the same equivalence for sibling preflight and spelling changes.
// This is conservative: actual lookup still belongs to the volume.
pub(super) fn ordinal(a: &OsStr, b: &OsStr) -> std::cmp::Ordering {
    let a: Vec<_> = a.encode_wide().collect();
    let b: Vec<_> = b.encode_wide().collect();
    // SAFETY: lengths describe the live UTF-16 slices, in code units.
    let result = unsafe {
        windows_sys::Win32::Globalization::CompareStringOrdinal(
            a.as_ptr(),
            a.len() as i32,
            b.as_ptr(),
            b.len() as i32,
            1,
        )
    };
    assert_ne!(
        result,
        0,
        "CompareStringOrdinal: {}",
        io::Error::last_os_error()
    );
    result.cmp(&windows_sys::Win32::Globalization::CSTR_EQUAL)
}

// NTFS case mappings vary with the volume. Resolve selected names against
// the actual parent, then ask the handle for the stored long spelling.
pub(super) fn lookup(dir: &File, name: &OsStr) -> io::Result<Option<Observed>> {
    let file = match open(dir, name, 0, nt::FILE_OPEN, 0, ALL_SHARE) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        result => result?,
    };
    let mut entry = observe_file(&file)?;
    let mut buf = [0u64; 512];
    let mut long;
    let record = match query(&file, FileNormalizedNameInfo, &mut buf) {
        Ok(()) => bytes(&buf),
        Err(e) if matches!(e.raw_os_error(), Some(234 | 122)) => {
            long = vec![0u64; 8193];
            query(&file, FileNormalizedNameInfo, &mut long)?;
            bytes(&long)
        }
        Err(e) => return Err(e),
    };
    let len = field(record, 0)?;
    let path = record
        .get(4..4 + len)
        .ok_or_else(|| unsupported("invalid normalized path"))?;
    let start = path
        .as_chunks::<2>()
        .0
        .iter()
        .rposition(|b| *b == [b'\\', 0])
        .map_or(0, |i| (i + 1) * 2);
    entry.name = wide(path, start, len - start)?;
    component(&entry.name)?;
    // A DOS short name isn't permission to rename the long name.
    if entry.name != name && !ordinal(&entry.name, name).is_eq() {
        return Err(unsupported("destination aliases a different long name"));
    }
    Ok(Some(entry))
}

pub(super) fn inspect_at(dir: &File, name: &OsStr) -> io::Result<Observed> {
    let f = open(dir, name, 0, nt::FILE_OPEN, 0, ALL_SHARE)?;
    observe_file(&f)
}
pub(super) fn observe_dir_fd(
    dir: &File,
    rel: &Path,
    _: bool,
    _: bool,
) -> Result<Observed, SyncError> {
    observe_file(dir).map_err(|e| sync_io_error(rel, "cannot inspect directory", &e))
}
pub(super) fn observe_entry_fd(
    root: &File,
    rel: &Path,
    _: bool,
    _: bool,
) -> Result<Option<Observed>, SyncError> {
    let (parent, name) = open_rel_parent_and_name(root, rel)?;
    match inspect_at(&parent, &name) {
        Ok(mut entry) => {
            entry.name = name;
            Ok(Some(entry))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(sync_io_error(rel, "cannot inspect entry", &e)),
    }
}
pub(super) fn read_dir_fd(
    dir: &File,
    rel: &Path,
    _: bool,
    _: bool,
    cancelled: &AtomicBool,
) -> Result<Listing, SyncError> {
    selected_listing(dir, rel, cancelled, &|_, _| false)
}

pub(super) fn selected_listing(
    dir: &File,
    rel: &Path,
    cancelled: &AtomicBool,
    exclude: &dyn Fn(&Path, bool) -> bool,
) -> Result<Listing, SyncError> {
    let mut entries = Sorter::default();
    let mut buf = vec![0u64; 8192];
    let mut class = FileIdBothDirectoryRestartInfo;
    let err = |e: io::Error| sync_io_error(rel, "cannot list NTFS directory", &e);
    loop {
        match query(dir, class, &mut buf) {
            Err(e) if e.raw_os_error() == Some(18) => break, // ERROR_NO_MORE_FILES
            result => result.map_err(err)?,
        }
        class = FileIdBothDirectoryInfo;
        let mut record = bytes(&buf);
        loop {
            if cancelled.load(Ordering::Acquire) {
                return Err(SyncError::at(rel, "cancelled"));
            }
            let len =
                field(record, offset_of!(FILE_ID_BOTH_DIR_INFO, FileNameLength)).map_err(err)?;
            let name =
                wide(record, offset_of!(FILE_ID_BOTH_DIR_INFO, FileName), len).map_err(err)?;
            let attrs = field(record, offset_of!(FILE_ID_BOTH_DIR_INFO, FileAttributes))
                .map_err(err)? as u32;
            if name != "."
                && name != ".."
                && !exclude(&rel.join(&name), attrs & FILE_ATTRIBUTE_DIRECTORY != 0)
            {
                let mut obs = inspect_at(dir, &name).map_err(|e| {
                    sync_io_error(&rel.join(&name), "cannot inspect NTFS entry", &e)
                })?;
                obs.name = name;
                entries.push(obs, cancelled)?;
            }
            let next = field(record, 0).map_err(err)?;
            if next == 0 {
                break;
            }
            record = record
                .get(next..)
                .ok_or_else(|| SyncError::at(rel, "invalid NTFS directory offset"))?;
        }
    }
    entries.finish(cancelled)
}

pub(super) struct Stage<'a> {
    parent: &'a File,
    file: File,
    published: bool,
}
impl<'a> Stage<'a> {
    pub(super) fn file(parent: &'a File, counter: &mut u64) -> io::Result<(Self, File)> {
        loop {
            let name = format!(".sy-stage-{}-{counter}", std::process::id());
            *counter += 1;
            match open(
                parent,
                OsStr::new(&name),
                FILE_WRITE_DATA | FILE_WRITE_ATTRIBUTES | DELETE,
                nt::FILE_CREATE,
                nt::FILE_NON_DIRECTORY_FILE,
                SHARE,
            ) {
                Ok(file) => {
                    let stage = Self {
                        parent,
                        file,
                        published: false,
                    };
                    let writer = stage.file.try_clone()?;
                    return Ok((stage, writer));
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
    }
    pub(super) fn publish(mut self, destination: &OsStr) -> io::Result<()> {
        rename_handle(
            &self.file,
            self.parent,
            destination,
            nt::FILE_RENAME_REPLACE_IF_EXISTS | nt::FILE_RENAME_POSIX_SEMANTICS,
        )?;
        self.published = true;
        Ok(())
    }
    pub(super) fn hardlink(_: &'a File, _: &mut u64, _: &File, _: &OsStr) -> io::Result<Self> {
        Err(unsupported("hardlinks"))
    }
    pub(super) fn symlink(_: &'a File, _: &mut u64, _: &Path) -> io::Result<Self> {
        Err(unsupported("symlinks"))
    }
    pub(super) fn name(&self) -> &OsStr {
        unreachable!("symlink stages not supported")
    }
}
impl Drop for Stage<'_> {
    fn drop(&mut self) {
        if !self.published {
            let _ = discard(&self.file);
        }
    }
}

pub(super) fn open_metadata_at(parent: &File, name: &OsStr) -> io::Result<File> {
    open(
        parent,
        name,
        FILE_WRITE_ATTRIBUTES,
        nt::FILE_OPEN,
        nt::FILE_NON_DIRECTORY_FILE,
        ALL_SHARE,
    )
}

pub(super) fn timestamp_dir(root: &Path, rel: &Path, pinned: &File) -> io::Result<File> {
    // ReOpenFile cannot upgrade these directory handles on NTFS. Walk the
    // components again and check the resulting identity against the pinned
    // directory before changing its timestamp.
    let writable = root_dir(&root.join(rel), false, FILE_WRITE_ATTRIBUTES)?;
    if file_identity(&writable, &writable.metadata()?)?
        != file_identity(pinned, &pinned.metadata()?)?
    {
        return Err(io::Error::other(
            "destination directory changed before timestamp update",
        ));
    }
    Ok(writable)
}

impl Filesystem {
    pub(super) fn detect(_: &File) -> Self {
        Self::Other
    }
    pub(super) fn name_order(self, _: &File) -> NameOrder {
        NameOrder::Raw
    }
}
pub(super) fn current_umask() -> u32 {
    0
}
pub(super) fn permission_bits(m: &fs::Metadata) -> u32 {
    if m.is_dir() {
        0o777
    } else {
        0o666
    }
}
pub(super) fn set_mode(_: &File, _: u32, _: &Path) -> Result<(), SyncError> {
    Ok(())
}
pub(super) fn set_mode_at(_: &File, _: &OsStr, _: u32, _: &Path) -> Result<(), SyncError> {
    Ok(())
}
pub(super) fn sync_xattrs_fd(
    _: &File,
    _: &[(OsString, Vec<u8>)],
    x: bool,
    a: bool,
    rel: &Path,
) -> Result<(), SyncError> {
    if x || a {
        return Err(SyncError::at(rel, "Unix metadata unsupported"));
    }
    Ok(())
}
fn rename_handle(file: &File, parent: &File, destination: &OsStr, flags: u32) -> io::Result<()> {
    let name = component(destination)?;
    // A variable-length FILE_RENAME_INFORMATION, aligned like the header.
    let mut buf = [0u64; 68];
    let len = name.len() * 2;
    let offset = offset_of!(nt::FILE_RENAME_INFORMATION, FileName);
    assert!(offset + len <= std::mem::size_of_val(&buf));
    let ptr = buf.as_mut_ptr().cast::<nt::FILE_RENAME_INFORMATION>();
    // SAFETY: buf holds an aligned, zeroed header plus all UTF-16 units.
    // The parent and file remain open through this synchronous rename.
    unsafe {
        (*ptr).Anonymous.Flags = flags;
        (*ptr).RootDirectory = parent.as_raw_handle();
        (*ptr).FileNameLength = len as u32;
        std::ptr::copy_nonoverlapping(name.as_ptr(), ptr.byte_add(offset).cast(), name.len());
        check(nt::NtSetInformationFile(
            file.as_raw_handle(),
            &mut Default::default(),
            ptr.cast(),
            (offset + len).max(size_of::<nt::FILE_RENAME_INFORMATION>()) as u32,
            nt::FileRenameInformationEx,
        ))?;
    }
    Ok(())
}

// An existing entry may only change spelling, never replace another object.
pub(super) fn rename_spelling(
    parent: &File,
    old: &OsStr,
    new: &OsStr,
    expected: &Observed,
) -> io::Result<()> {
    let file = open(parent, old, DELETE, nt::FILE_OPEN, 0, SHARE)?;
    let current = observe_file(&file)?;
    if DestinationStamp::capture(&current) != DestinationStamp::capture(expected) {
        return Err(io::Error::other("destination changed before rename"));
    }
    rename_handle(&file, parent, new, 0)
}
pub(super) fn rename_at(_: &File, _: &OsStr, _: &File, _: &OsStr) -> io::Result<()> {
    Err(unsupported("backup rename not supported"))
}
pub(super) fn remove_at(_: &File, _: &OsStr, _: Kind) -> io::Result<()> {
    Err(unsupported("deletion not supported"))
}
pub(super) fn read_link_at(_: &File, _: &OsStr, rel: &Path) -> Result<PathBuf, SyncError> {
    Err(SyncError::at(rel, "links unsupported"))
}
pub(super) fn set_modified_at(
    _: &File,
    _: &OsStr,
    _: SystemTime,
    rel: &Path,
) -> Result<(), SyncError> {
    Err(SyncError::at(rel, "links unsupported"))
}
