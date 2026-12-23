use crate::storage::{FileIdentity, MoveJournal};
use std::{
    ffi::c_void,
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    mem::{offset_of, size_of, MaybeUninit},
    os::windows::{
        ffi::OsStrExt,
        fs::{MetadataExt, OpenOptionsExt},
        io::AsRawHandle,
    },
    path::{Component, Path, PathBuf, Prefix},
    ptr::{null, null_mut},
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

const SHARE_READ: u32 = 1;
const SHARE_WRITE: u32 = 2;
const DELETE: u32 = 0x0001_0000;
const GENERIC_READ: u32 = 0x8000_0000;
const GENERIC_WRITE: u32 = 0x4000_0000;
const BACKUP_SEMANTICS: u32 = 0x0200_0000;
const OPEN_REPARSE_POINT: u32 = 0x0020_0000;
const REPARSE_POINT: u32 = 0x400;
const BUFFER_SIZE: usize = 1024 * 1024;

pub fn prepare_move(source: &Path, folder: &Path) -> Result<MoveJournal, String> {
    let source = canonical_file(source)?;
    let folder = canonical_folder(folder)?;
    let source_file = open_file(&source, false)?;
    let length = source_file
        .metadata()
        .map_err(|e| io_error("无法读取源文件", e))?
        .len();
    let identity = identity_from_handle(&source_file)?;
    let source_folder = source.parent().ok_or("无法确定源文件目录。")?;
    let destination_folder = identity_from_handle(&open_folder(&folder)?)?;
    if identity_from_handle(&open_folder(source_folder)?)? == destination_folder {
        return Err("目标与源文件位于同一目录。".into());
    }
    let destination = folder.join(source.file_name().ok_or("无法确定源文件名。")?);
    ensure_absent(&destination, "目标已有同名文件，已跳过。")?;
    let same_volume = identity.volume == destination_folder.volume;
    let staging = if same_volume {
        None
    } else {
        let path = unique_stage(&folder);
        ensure_absent(&path, "目标临时文件已存在，请重试。")?;
        Some(path)
    };
    Ok(MoveJournal {
        source,
        destination,
        staging,
        same_volume,
        published: false,
        length,
        identity: Some(identity),
        destination_identity: None,
        references: Vec::new(),
    })
}

pub fn publish_move(
    journal: &MoveJournal,
    mut progress: impl FnMut(u64),
) -> Result<FileIdentity, String> {
    if journal.published {
        return Err("此移动已发布。".into());
    }
    let source = canonical_file(&journal.source)?;
    let destination = &journal.destination;
    let destination_parent = destination.parent().ok_or("目标目录无效。")?;
    let folder = canonical_folder(destination_parent)?;
    let dest_name = destination.file_name().ok_or("目标文件名无效。")?;
    if folder != destination_parent || source.file_name() != Some(dest_name) {
        return Err("源文件或目标目录已变化。".into());
    }
    let dest_dir_handle = open_folder(&folder)?;
    let dest_dir_id = identity_from_handle(&dest_dir_handle)?;
    if identity_from_handle(&open_folder(source.parent().ok_or("源目录无效。")?)?)? == dest_dir_id
    {
        return Err("目标与源文件位于同一目录。".into());
    }
    let mut source_file = checked_source(journal, &source, journal.same_volume)?;
    ensure_absent(destination, "目标已有同名文件，已跳过。")?;

    if journal.same_volume {
        rename_no_replace(&source_file, destination)?;
        progress(journal.length);
        return identity_from_handle(&source_file);
    }

    let staging = journal.staging.as_ref().ok_or("缺少跨盘移动的临时路径。")?;
    if staging.parent() != Some(folder.as_path())
        || staging == destination
        || !staging.extension().is_some_and(|ext| ext == "part")
    {
        return Err("临时文件路径无效。".into());
    }
    if available_space(&folder)? < journal.length {
        return Err("目标磁盘可用空间不足。".into());
    }
    let mut stage_file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .access_mode(GENERIC_READ | GENERIC_WRITE | DELETE)
        .share_mode(0)
        .custom_flags(OPEN_REPARSE_POINT)
        .open(staging)
        .map_err(|e| io_error("无法创建目标临时文件", e))?;

    let result = (|| -> Result<(), String> {
        copy_and_verify(
            &mut source_file,
            &mut stage_file,
            journal.length,
            &mut progress,
        )?;
        rename_no_replace(&stage_file, destination)
    })();
    if result.is_err() {
        // The handle refers to the exact file created above, even if the path changes.
        let _ = mark_for_deletion(&stage_file);
    }
    result?;
    identity_from_handle(&stage_file)
}

// Call after the new path and published journal have both been persisted.
pub fn remove_copied_source(journal: &MoveJournal) -> Result<(), String> {
    if journal.same_volume || !journal.published {
        return Err("移动的新位置尚未确认保存。".into());
    }
    let source_path = canonical_file(&journal.source)?;
    let destination_path = canonical_file(&journal.destination)?;
    let mut source = checked_source(journal, &source_path, true)?;
    let mut destination = open_file(&destination_path, false)?;
    let destination_identity = identity_from_handle(&destination)?;
    if identity_from_handle(&source)? == destination_identity
        || journal
            .destination_identity
            .is_some_and(|expected| expected != destination_identity)
        || !compare_files(&mut source, &mut destination)
            .map_err(|e| io_error("无法重新核对原文件和新文件", e))?
    {
        return Err("原文件和新文件未通过内容核对，已保留原文件。".into());
    }
    mark_for_deletion(&source).map_err(|e| io_error("无法移除原位置的副本", e))
}

pub fn file_identity(path: &Path) -> Result<FileIdentity, String> {
    identity_from_handle(&open_file(&canonical_file(path)?, false)?)
}

pub fn files_match(source: &Path, destination: &Path) -> Result<bool, String> {
    let mut source = open_file(&canonical_file(source)?, false)?;
    let mut destination = open_file(&canonical_file(destination)?, false)?;
    compare_files(&mut source, &mut destination).map_err(|e| io_error("无法核对两处文件的内容", e))
}

pub fn available_space(folder: &Path) -> Result<u64, String> {
    let folder = canonical_folder(folder)?;
    let mut path: Vec<u16> = folder.as_os_str().encode_wide().collect();
    if path.last() != Some(&u16::from(b'\\')) {
        path.push(u16::from(b'\\'));
    }
    path.push(0);
    let mut available = 0;
    if unsafe { GetDiskFreeSpaceExW(path.as_ptr(), &mut available, null_mut(), null_mut()) } == 0 {
        return Err(io_error(
            "无法读取目标磁盘的可用空间",
            io::Error::last_os_error(),
        ));
    }
    Ok(available)
}

pub fn reveal_file(path: &Path) -> Result<(), String> {
    let path = canonical_file(path)?;
    // Explorer's shell APIs select a filesystem item directly, without command-line parsing.
    std::thread::Builder::new()
        .name("reveal-media-file".into())
        .spawn(move || select_in_explorer(&path))
        .map_err(|e| io_error("无法启动资源管理器定位", e))?
        .join()
        .map_err(|_| "资源管理器定位任务已中断。".to_owned())?
}

fn unique_stage(folder: &Path) -> PathBuf {
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    let time = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let seq = SEQUENCE.fetch_add(1, Ordering::Relaxed);
    folder.join(format!(
        ".playlist-monitor-{}-{time}-{seq}.part",
        std::process::id()
    ))
}

fn canonical_file(path: &Path) -> Result<PathBuf, String> {
    if !path.is_absolute() {
        return Err("需要完整的本地文件路径。".into());
    }
    let meta = fs::symlink_metadata(path).map_err(|e| io_error("无法访问文件", e))?;
    if !meta.is_file() || meta.len() == 0 || meta.file_attributes() & REPARSE_POINT != 0 {
        return Err("请选择存在、非空的普通文件。".into());
    }
    path.canonicalize()
        .map_err(|e| io_error("无法解析文件的实际位置", e))
}

fn canonical_folder(path: &Path) -> Result<PathBuf, String> {
    if !path.is_absolute() {
        return Err("需要完整的目标目录路径。".into());
    }
    let resolved = path
        .canonicalize()
        .map_err(|e| io_error("无法访问目标目录", e))?;
    if !resolved.is_dir() {
        return Err("目标位置不是目录。".into());
    }
    Ok(resolved)
}

fn open_folder(path: &Path) -> Result<File, String> {
    let dir = OpenOptions::new()
        .read(true)
        .share_mode(SHARE_READ | SHARE_WRITE)
        .custom_flags(BACKUP_SEMANTICS | OPEN_REPARSE_POINT)
        .open(path)
        .map_err(|e| io_error("无法打开目录", e))?;
    let meta = dir
        .metadata()
        .map_err(|e| io_error("无法读取目录信息", e))?;
    if !meta.is_dir() || meta.file_attributes() & REPARSE_POINT != 0 {
        return Err("目录的实际位置已变化。".into());
    }
    Ok(dir)
}

fn open_file(path: &Path, allow_delete: bool) -> Result<File, String> {
    let access = if allow_delete {
        GENERIC_READ | DELETE
    } else {
        GENERIC_READ
    };
    let file = OpenOptions::new()
        .access_mode(access)
        .share_mode(SHARE_READ)
        .custom_flags(OPEN_REPARSE_POINT)
        .open(path)
        .map_err(|e| io_error("无法打开文件", e))?;
    let meta = file
        .metadata()
        .map_err(|e| io_error("无法读取文件信息", e))?;
    if !meta.is_file() || meta.len() == 0 || meta.file_attributes() & REPARSE_POINT != 0 {
        return Err("文件已变化或不可用。".into());
    }
    Ok(file)
}

fn checked_source(journal: &MoveJournal, path: &Path, allow_delete: bool) -> Result<File, String> {
    let file = open_file(path, allow_delete)?;
    let length = file
        .metadata()
        .map_err(|e| io_error("无法读取源文件信息", e))?
        .len();
    if journal.identity != Some(identity_from_handle(&file)?) || journal.length != length {
        return Err("源文件在准备移动后发生了变化。".into());
    }
    Ok(file)
}

fn ensure_absent(path: &Path, conflict: &str) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(_) => Err(conflict.into()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(io_error("无法检查目标路径", error)),
    }
}

fn copy_and_verify(
    source: &mut File,
    staging: &mut File,
    length: u64,
    progress: &mut impl FnMut(u64),
) -> Result<(), String> {
    let mut buffer = vec![0; BUFFER_SIZE];
    let mut copied = 0;
    let mut last_reported = 0;
    while copied < length {
        let size = (length - copied).min(buffer.len() as u64) as usize;
        source
            .read_exact(&mut buffer[..size])
            .map_err(|e| io_error("无法读取源文件", e))?;
        staging
            .write_all(&buffer[..size])
            .map_err(|e| io_error("无法写入目标临时文件", e))?;
        copied += size as u64;
        if copied == length || copied - last_reported >= 4 * BUFFER_SIZE as u64 {
            progress(copied);
            last_reported = copied;
        }
    }
    staging
        .sync_all()
        .map_err(|e| io_error("无法将目标文件写入磁盘", e))?;
    if !compare_files(source, staging).map_err(|e| io_error("无法校验复制内容", e))? {
        return Err("复制后的字节与原文件不一致。".into());
    }
    Ok(())
}

fn compare_files(source: &mut File, other: &mut File) -> io::Result<bool> {
    let length = source.metadata()?.len();
    if length != other.metadata()?.len() {
        return Ok(false);
    }
    source.seek(SeekFrom::Start(0))?;
    other.seek(SeekFrom::Start(0))?;
    let (mut first, mut second) = (vec![0; BUFFER_SIZE], vec![0; BUFFER_SIZE]);
    let mut remaining = length;
    while remaining > 0 {
        let size = remaining.min(first.len() as u64) as usize;
        source.read_exact(&mut first[..size])?;
        other.read_exact(&mut second[..size])?;
        if first[..size] != second[..size] {
            return Ok(false);
        }
        remaining -= size as u64;
    }
    Ok(true)
}

fn io_error(action: &str, error: io::Error) -> String {
    format!("{action}。{error}")
}

type Handle = *mut c_void;

#[repr(C)]
struct FileInformation {
    attributes: u32,
    creation_time: [u32; 2],
    last_access_time: [u32; 2],
    last_write_time: [u32; 2],
    volume_serial: u32,
    size_high: u32,
    size_low: u32,
    links: u32,
    index_high: u32,
    index_low: u32,
}

#[repr(C)]
struct RenameInformation {
    flags: u32,
    root_directory: Handle,
    name_length: u32,
    name: [u16; 1],
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetFileInformationByHandle(file: Handle, info: *mut FileInformation) -> i32;
    fn SetFileInformationByHandle(file: Handle, class: i32, info: *const c_void, size: u32) -> i32;
    fn GetDiskFreeSpaceExW(
        path: *const u16,
        available: *mut u64,
        total: *mut u64,
        free: *mut u64,
    ) -> i32;
}

fn identity_from_handle(file: &File) -> Result<FileIdentity, String> {
    let mut info = MaybeUninit::<FileInformation>::uninit();
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), info.as_mut_ptr()) } == 0 {
        return Err(io_error("无法核对文件身份", io::Error::last_os_error()));
    }
    let info = unsafe { info.assume_init() };
    Ok(FileIdentity {
        volume: u64::from(info.volume_serial),
        file: u64::from(info.index_high) << 32 | u64::from(info.index_low),
    })
}

fn rename_no_replace(file: &File, destination: &Path) -> Result<(), String> {
    const FILE_RENAME_INFO: i32 = 3;
    let name: Vec<u16> = destination.as_os_str().encode_wide().collect();
    let bytes = name.len() * size_of::<u16>();
    let length = offset_of!(RenameInformation, name) + bytes + size_of::<u16>();
    let length = length.max(size_of::<RenameInformation>());
    let mut buffer = vec![0_usize; length.div_ceil(size_of::<usize>())];
    let info = buffer.as_mut_ptr().cast::<RenameInformation>();
    // FILE_RENAME_INFO contains variable-length UTF-16 after the fixed header.
    let result = unsafe {
        (*info).flags = 0;
        (*info).root_directory = null_mut();
        (*info).name_length = bytes as u32;
        std::ptr::copy_nonoverlapping(name.as_ptr(), (*info).name.as_mut_ptr(), name.len());
        SetFileInformationByHandle(
            file.as_raw_handle(),
            FILE_RENAME_INFO,
            info.cast(),
            length as u32,
        )
    };
    if result == 0 {
        return Err(io_error(
            "无法发布目标文件，原有文件未被覆盖",
            io::Error::last_os_error(),
        ));
    }
    Ok(())
}

fn mark_for_deletion(file: &File) -> io::Result<()> {
    const FILE_DISPOSITION_INFO: i32 = 4;
    let delete = 1_u8;
    if unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle(),
            FILE_DISPOSITION_INFO,
            (&delete as *const u8).cast(),
            1,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[link(name = "ole32")]
unsafe extern "system" {
    fn CoInitializeEx(reserved: *const c_void, apartment: u32) -> i32;
    fn CoUninitialize();
    fn CoTaskMemFree(memory: *mut c_void);
}

#[link(name = "shell32")]
unsafe extern "system" {
    fn SHParseDisplayName(
        path: *const u16,
        context: *const c_void,
        item: *mut *mut c_void,
        attributes: u32,
        result_attributes: *mut u32,
    ) -> i32;
    fn SHOpenFolderAndSelectItems(
        item: *const c_void,
        count: u32,
        items: *const *const c_void,
        flags: u32,
    ) -> i32;
}

fn select_in_explorer(path: &Path) -> Result<(), String> {
    let path = explorer_path(path);
    let initialized = unsafe { CoInitializeEx(null(), 2) }; // COINIT_APARTMENTTHREADED
    if initialized < 0 {
        return Err(format!(
            "无法初始化资源管理器定位（0x{:08X}）。",
            initialized as u32
        ));
    }
    let mut item = null_mut();
    let mut result = unsafe { SHParseDisplayName(path.as_ptr(), null(), &mut item, 0, null_mut()) };
    if result >= 0 && !item.is_null() {
        // A zero count with a full item PIDL opens its parent and selects the item.
        result = unsafe { SHOpenFolderAndSelectItems(item, 0, null(), 0) };
    } else if result >= 0 {
        result = 0x8000_4005_u32 as i32; // E_FAIL
    }
    unsafe {
        if !item.is_null() {
            CoTaskMemFree(item);
        }
        CoUninitialize();
    }
    if result < 0 {
        return Err(format!(
            "无法在资源管理器中定位文件（0x{:08X}）。",
            result as u32
        ));
    }
    Ok(())
}

fn explorer_path(path: &Path) -> Vec<u16> {
    let units: Vec<u16> = path.as_os_str().encode_wide().collect();
    let mut result = match path.components().next() {
        Some(Component::Prefix(prefix)) => match prefix.kind() {
            Prefix::VerbatimDisk(_) => units[4..].to_vec(),
            Prefix::VerbatimUNC(_, _) => [u16::from(b'\\'), u16::from(b'\\')]
                .into_iter()
                .chain(units[8..].iter().copied())
                .collect(),
            _ => units,
        },
        _ => units,
    };
    result.push(0);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("031 - 音频, 彩蛋 [TESTVIDEO01].mkv");
        let folder = temp.path().join("归档, 第一期");
        fs::write(&source, b"A sample with video and audio bytes").unwrap();
        fs::create_dir(&folder).unwrap();
        (temp, source, folder)
    }

    #[test]
    fn same_volume_move_preserves_identity_and_handles_unicode_comma_names() {
        let (_temp, source, folder) = fixture();
        assert!(prepare_move(&source, source.parent().unwrap()).is_err());
        let journal = prepare_move(&source, &folder).unwrap();
        assert!(journal.same_volume);
        assert!(journal.staging.is_none());
        let mut reported = 0;
        let identity = publish_move(&journal, |bytes| reported = bytes).unwrap();
        assert_eq!(reported, journal.length);
        assert!(!source.exists());
        assert_eq!(
            file_identity(&journal.destination).unwrap(),
            journal.identity.unwrap()
        );
        assert_eq!(identity, journal.identity.unwrap());
        assert!(available_space(&folder).unwrap() > 0);
    }

    #[test]
    fn copy_publish_keeps_source_until_explicit_durable_cleanup() {
        let (_temp, source, folder) = fixture();
        let mut journal = prepare_move(&source, &folder).unwrap();
        journal.same_volume = false;
        journal.staging = Some(journal.destination.with_extension("test.part"));
        let mut reported = 0;
        let identity = publish_move(&journal, |bytes| reported = bytes).unwrap();
        assert_eq!(reported, journal.length);
        assert!(files_match(&source, &journal.destination).unwrap());
        assert_eq!(file_identity(&journal.destination).unwrap(), identity);
        assert_ne!(identity, journal.identity.unwrap());
        assert!(!journal.staging.as_ref().unwrap().exists());
        assert!(remove_copied_source(&journal).is_err());
        assert!(source.exists());
        journal.published = true;
        journal.destination_identity = Some(identity);
        remove_copied_source(&journal).unwrap();
        assert!(!source.exists());
        assert!(journal.destination.exists());
    }

    #[test]
    fn existing_destinations_and_unowned_staging_are_preserved() {
        let (_temp, source, folder) = fixture();
        let mut journal = prepare_move(&source, &folder).unwrap();
        fs::write(&journal.destination, b"existing file").unwrap();
        assert!(prepare_move(&source, &folder).is_err());
        assert!(publish_move(&journal, |_| {}).is_err());
        assert!(source.exists());
        assert_eq!(fs::read(&journal.destination).unwrap(), b"existing file");
        fs::remove_file(&journal.destination).unwrap();
        journal.same_volume = false;
        let staging = journal.destination.with_extension("test.part");
        fs::write(&staging, b"unowned staging file").unwrap();
        journal.staging = Some(staging.clone());
        assert!(publish_move(&journal, |_| {}).is_err());
        assert!(source.exists());
        assert_eq!(fs::read(&staging).unwrap(), b"unowned staging file");
    }

    #[test]
    fn collision_at_copy_commit_never_overwrites_and_cleans_owned_staging() {
        let (_temp, source, folder) = fixture();
        let mut journal = prepare_move(&source, &folder).unwrap();
        journal.same_volume = false;
        let staging = journal.destination.with_extension("test.part");
        journal.staging = Some(staging.clone());
        assert!(publish_move(&journal, |_| fs::write(
            &journal.destination,
            b"late collision"
        )
        .unwrap())
        .is_err());
        assert!(!staging.exists());
        assert_eq!(fs::read(&journal.destination).unwrap(), b"late collision");
        assert!(source.exists());
    }

    #[test]
    fn changed_contents_after_publication_prevent_source_cleanup() {
        let (_temp, source, folder) = fixture();
        let mut journal = prepare_move(&source, &folder).unwrap();
        journal.same_volume = false;
        journal.staging = Some(journal.destination.with_extension("test.part"));
        publish_move(&journal, |_| {}).unwrap();
        journal.published = true;
        fs::write(&source, vec![b'S'; journal.length as usize]).unwrap();
        assert!(remove_copied_source(&journal).is_err());
        assert!(source.exists());
    }

    #[test]
    fn replaced_destination_identity_prevents_cleanup_even_for_equal_bytes() {
        let (_temp, source, folder) = fixture();
        let mut journal = prepare_move(&source, &folder).unwrap();
        journal.same_volume = false;
        journal.staging = Some(journal.destination.with_extension("test.part"));
        journal.destination_identity = Some(publish_move(&journal, |_| {}).unwrap());
        journal.published = true;
        fs::rename(
            &journal.destination,
            journal.destination.with_extension("keep"),
        )
        .unwrap();
        fs::copy(&source, &journal.destination).unwrap();
        assert!(remove_copied_source(&journal).is_err());
        assert!(source.exists());
    }
}
