//! Native NTFS contract probe, independent of the Unix sync engine.
use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, Read, Write};
use std::mem::size_of;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::path::Path;
use std::process::{Command, Stdio};
use std::ptr::{null, null_mut};
use std::time::Duration;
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

// Only fixed fixture names. Pin directories by withholding delete sharing.
#[derive(Clone, Copy)]
enum Entry {
    Parent,
    Destination,
    Stage,
}

fn open(dir: &File, entry: Entry) -> io::Result<File> {
    let (name, access, disposition, kind, share) = match entry {
        Entry::Parent => (
            "parent",
            FILE_LIST_DIRECTORY | FILE_TRAVERSE,
            nt::FILE_OPEN,
            nt::FILE_DIRECTORY_FILE,
            SHARE,
        ),
        Entry::Destination => (
            "d",
            0,
            nt::FILE_OPEN,
            nt::FILE_NON_DIRECTORY_FILE,
            SHARE | FILE_SHARE_DELETE,
        ),
        Entry::Stage => (
            "stage",
            FILE_WRITE_DATA | DELETE,
            nt::FILE_CREATE,
            nt::FILE_NON_DIRECTORY_FILE,
            SHARE,
        ),
    };
    let mut units: Vec<_> = name.encode_utf16().collect();
    let len = (units.len() * 2) as u16;
    let mut name = UNICODE_STRING {
        Length: len,
        MaximumLength: len,
        Buffer: units.as_mut_ptr(),
    };
    let attrs = OBJECT_ATTRIBUTES {
        Length: size_of::<OBJECT_ATTRIBUTES>() as u32,
        RootDirectory: dir.as_raw_handle(),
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

#[derive(Debug, PartialEq)]
struct Stamp(u64, [u8; 16], u64, u64);

fn observe(parent: &File) -> io::Result<Stamp> {
    let file = open(parent, Entry::Destination)?;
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
    let m = file.metadata()?;
    Ok(Stamp(
        id.VolumeSerialNumber,
        id.FileId.Identifier,
        m.len(),
        m.last_write_time(),
    ))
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

fn publish(parent: &File, stage: &File, expected: &Stamp, posix: bool) -> io::Result<()> {
    if observe(parent)? != *expected {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "stale destination",
        ));
    }
    // One UTF-16 unit fits the inline array. Revalidation and rename aren't atomic.
    let mut info = nt::FILE_RENAME_INFORMATION::default();
    let class = if posix {
        info.Anonymous.Flags = nt::FILE_RENAME_REPLACE_IF_EXISTS | nt::FILE_RENAME_POSIX_SEMANTICS;
        nt::FileRenameInformationEx
    } else {
        info.Anonymous.ReplaceIfExists = true;
        nt::FileRenameInformation
    };
    info.RootDirectory = parent.as_raw_handle();
    info.FileNameLength = 2;
    info.FileName = [b'd' as u16];
    // SAFETY: both handles and the complete rename record live through synchronous I/O.
    unsafe {
        check(nt::NtSetInformationFile(
            stage.as_raw_handle(),
            &mut Default::default(),
            (&info as *const nt::FILE_RENAME_INFORMATION).cast(),
            size_of::<nt::FILE_RENAME_INFORMATION>() as u32,
            class,
        ))
    }
}

fn helper(mode: &str) -> io::Result<()> {
    let path = "parent/d";
    match mode {
        "swap" | "edit" => {
            let time = fs::metadata(path)?.modified()?;
            if mode == "swap" {
                fs::write("other", "alt")?;
                File::options()
                    .write(true)
                    .open("other")?
                    .set_modified(time)?;
                fs::rename("other", path)?;
            } else {
                let mut file = File::options().write(true).open(path)?;
                file.write_all(b"alt")?;
                file.set_modified(time + Duration::from_secs(2))?;
            }
        }
        "pin" => {
            let err = fs::rename("parent", "moved").expect_err("open parent was movable");
            println!("parent swap refused: {err}");
            assert!(matches!(err.raw_os_error(), Some(5 | 32)));
        }
        "deny" | "share" | "posix-deny" | "posix-share" => {
            let share = if mode.ends_with("share") {
                SHARE | FILE_SHARE_DELETE
            } else {
                SHARE
            };
            let mut held = OpenOptions::new().read(true).share_mode(share).open(path)?;
            println!("ready");
            io::stdout().flush()?;
            io::stdin().read_exact(&mut [0])?;
            let mut original = String::new();
            held.read_to_string(&mut original)?;
            assert_eq!(original, "old");
        }
        _ => panic!("unknown helper"),
    }
    Ok(())
}

fn run(root: &File, mode: &str) -> io::Result<()> {
    fs::write("parent/d", "old")?;
    let parent = open(root, Entry::Parent)?;
    let expected = observe(&parent)?;
    let mut stage = open(&parent, Entry::Stage)?;
    stage.write_all(b"complete")?;
    let mut cmd = Command::new(env::current_exe()?);
    cmd.env("SY_NTFS_PROBE_HELPER", mode);
    let mut holder = None;
    match mode {
        "share" | "deny" | "posix-share" | "posix-deny" => {
            let mut child = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).spawn()?;
            let mut line = String::new();
            io::BufReader::new(child.stdout.take().unwrap()).read_line(&mut line)?;
            assert_eq!(line.trim(), "ready");
            holder = Some(child);
        }
        "cancel" | "normal" => (),
        _ => assert!(cmd.status()?.success()),
    }
    let current = observe(&parent)?;
    match mode {
        "swap" => {
            assert_ne!(current.1, expected.1);
            assert_eq!((current.2, current.3), (expected.2, expected.3));
        }
        "edit" => {
            assert_eq!(current.1, expected.1);
            assert_ne!(current.3, expected.3);
        }
        _ => assert_eq!(current, expected),
    }
    let result = if mode == "cancel" {
        Err(io::ErrorKind::Interrupted.into())
    } else {
        publish(&parent, &stage, &expected, mode.starts_with("posix-"))
    };
    println!("{mode}: {result:?}");
    if let Some(mut child) = holder {
        if result.is_ok() {
            assert_eq!(fs::read_to_string("parent/d")?, "complete");
        }
        child.stdin.take().unwrap().write_all(&[1])?;
        assert!(child.wait()?.success());
    }
    if result.is_err() {
        discard(&stage)?;
    }
    drop(stage);
    assert!(!Path::new("parent/stage").try_exists()?);
    let bytes = fs::read_to_string("parent/d")?;
    match (mode, result) {
        ("swap" | "edit", Err(e)) if e.kind() == io::ErrorKind::InvalidData => {
            assert_eq!(bytes, "alt")
        }
        ("deny" | "share" | "posix-deny", Err(e)) if matches!(e.raw_os_error(), Some(5 | 32)) => {
            assert_eq!(bytes, "old")
        }
        ("cancel", Err(_)) => assert_eq!(bytes, "old"),
        ("normal" | "share" | "posix-share" | "pin", Ok(())) => assert_eq!(bytes, "complete"),
        (_, other) => panic!("{mode}: unexpected {other:?}"),
    }
    Ok(())
}

fn probe() -> io::Result<()> {
    let root = OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(".")?;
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
    assert_eq!(&fs_name[..5], &[78, 84, 70, 83, 0]);
    println!("NTFS verified");
    fs::create_dir("outside")?;
    fs::write("outside/d", "untouched")?;
    assert!(Command::new("cmd.exe")
        .args(["/d", "/c", "mklink", "/J", "parent", "outside"])
        .status()?
        .success());
    assert_eq!(
        open(&root, Entry::Parent).unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
    fs::remove_dir("parent")?;
    fs::create_dir("parent")?;
    for mode in [
        "normal",
        "cancel",
        "swap",
        "edit",
        "deny",
        "share",
        "pin",
        "posix-share",
        "posix-deny",
    ] {
        run(&root, mode)?;
    }
    assert_eq!(fs::read_to_string("outside/d")?, "untouched");
    assert_eq!(fs::read_dir("outside")?.count(), 1);
    Ok(())
}

fn main() -> io::Result<()> {
    if let Ok(mode) = env::var("SY_NTFS_PROBE_HELPER") {
        return helper(&mode);
    }
    let fixture = tempfile::tempdir()?;
    let cwd = env::current_dir()?;
    env::set_current_dir(fixture.path())?;
    let result = probe();
    env::set_current_dir(cwd)?;
    fixture.close()?;
    result
}
