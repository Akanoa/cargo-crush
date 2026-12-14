use std::fs::{File, Metadata, OpenOptions};
use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
use std::path::Path;
use windows_sys::Win32::Storage::FileSystem::{
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_ID_INFO, FILE_STANDARD_INFO, FileIdInfo, FileStandardInfo,
    GetFileInformationByHandleEx,
};

pub(crate) fn is_executable(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
}

fn open_metadata(path: &Path, flags: u32) -> Option<File> {
    OpenOptions::new()
        .access_mode(0)
        .custom_flags(flags)
        .open(path)
        .ok()
}

pub(crate) fn file_id(path: &Path, _: &Metadata) -> Option<(u64, [u8; 16])> {
    let file = open_metadata(path, 0)?;
    let mut info = FILE_ID_INFO::default();
    // SAFETY: FileIdInfo writes a FILE_ID_INFO and the handle stays open throughout.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileIdInfo,
            (&raw mut info).cast(),
            size_of_val(&info) as u32,
        )
    };
    (ok != 0 && info.FileId.Identifier != [0; 16])
        .then_some((info.VolumeSerialNumber, info.FileId.Identifier))
}

pub(crate) fn reclaimable_bytes(path: &Path, meta: &Metadata) -> u64 {
    if !meta.is_file() {
        return 0;
    }
    let Some(file) = open_metadata(path, FILE_FLAG_OPEN_REPARSE_POINT) else {
        return 0;
    };
    let mut info = FILE_STANDARD_INFO::default();
    // SAFETY: FileStandardInfo writes a FILE_STANDARD_INFO into this live buffer.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileStandardInfo,
            (&raw mut info).cast(),
            size_of_val(&info) as u32,
        )
    };
    if ok != 0 && info.NumberOfLinks == 1 {
        info.AllocationSize.try_into().unwrap_or(0)
    } else {
        0
    }
}

pub(crate) fn is_link(meta: &Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
    meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}
