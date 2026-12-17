//! Windows 外网来源标记（Mark of the Web）与不可覆盖的原子发布。

use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};

const MOTW_STREAM_SUFFIX: &str = ":Zone.Identifier";

fn motw_stream_path(path: &Path) -> PathBuf {
    let mut os = OsString::from(path.as_os_str());
    os.push(MOTW_STREAM_SUFFIX);
    PathBuf::from(os)
}

fn motw_content() -> &'static str {
    "[ZoneTransfer]\r\nZoneId=3\r\nHostUrl=about:internet\r\nReferrerUrl=vmferry://guest\r\n"
}

/// 为目标文件写入并回读验证 Zone.Identifier 备用数据流。必须位于支持 ADS 的 NTFS/ReFS。
pub fn write_and_verify_motw(path: &Path) -> io::Result<()> {
    let stream_path = motw_stream_path(path);
    {
        let mut f = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&stream_path)?;
        f.write_all(motw_content().as_bytes())?;
        f.sync_all()?;
    }
    let readback = fs::read_to_string(&stream_path)?;
    if !readback.contains("ZoneId=3") || !readback.contains("[ZoneTransfer]") {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "MOTW 回读校验失败",
        ));
    }
    Ok(())
}

/// 读取并验证文件是否带有所需的外网来源标记；回读内容仅用于断言，不进入任何输出。
pub fn has_valid_motw(path: &Path) -> bool {
    match fs::read_to_string(motw_stream_path(path)) {
        Ok(s) => s.contains("[ZoneTransfer]") && s.contains("ZoneId=3"),
        Err(_) => false,
    }
}

fn wide(path: &Path) -> Vec<u16> {
    path.as_os_str().encode_wide().chain(Some(0)).collect()
}

/// 仅当目标不存在时原子改名；目标已存在时返回 `AlreadyExists`，绝不覆盖已有文件。
pub fn publish_no_replace(temp: &Path, destination: &Path) -> io::Result<()> {
    let src = wide(temp);
    let dst = wide(destination);
    let result = unsafe {
        windows_sys::Win32::Storage::FileSystem::MoveFileExW(src.as_ptr(), dst.as_ptr(), 0)
    };
    if result != 0 {
        return Ok(());
    }
    let err = io::Error::last_os_error();
    if matches!(err.raw_os_error(), Some(80) | Some(183)) {
        return Err(io::Error::new(io::ErrorKind::AlreadyExists, "目标文件已存在"));
    }
    Err(err)
}
