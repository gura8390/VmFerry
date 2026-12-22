//! 零信任落盘：文件名清洗、禁止覆盖、MOTW 强制写入、流式哈希与本地台账。

use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::AppError;
use crate::protocol::{now_unix_ms, FileEnd};
use crate::sanitize::{
    constant_time_eq, file_category, is_sha256_hex, is_valid_short_id, random_hex, random_short_id,
    sanitize_filename, split_extension, FileCategory,
};
use crate::win::motw::{has_valid_motw, publish_no_replace, write_and_verify_motw};

pub const HOST_MAX_FILENAME_CHARS: usize = 100;
pub const MAX_LEDGER_RECORDS: usize = 100_000;
const MAX_NAME_COLLISION_ATTEMPTS: usize = 10_000;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InboxRecord {
    pub inbox_id: String,
    /// 已清洗的物理文件名；只在本地台账与 CLI 显式揭示时使用，MCP 永不输出。
    pub file_name: String,
    pub size_bytes: u64,
    pub sha256: String,
    pub motw_verified: bool,
    pub created_unix_ms: u64,
    pub category: FileCategory,
    #[serde(default)]
    pub source_id: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct LedgerFile {
    version: u32,
    records: Vec<InboxRecord>,
}

fn ledger_path(state_dir: &Path) -> PathBuf {
    state_dir.join("ledger.json")
}

fn ledger_error() -> AppError {
    AppError::new("ledger_error", "本地收件箱台账损坏或格式无效")
}

fn valid_landed_name(name: &str) -> bool {
    !name.is_empty()
        && !name.contains(['/', '\\', ':', '\0'])
        && sanitize_filename(name, HOST_MAX_FILENAME_CHARS) == name
}

pub fn load_ledger(state_dir: &Path) -> Result<Vec<InboxRecord>, AppError> {
    let path = ledger_path(state_dir);
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(AppError::io("读取收件箱台账", &e)),
    };
    let ledger: LedgerFile = serde_json::from_str(&text).map_err(|_| ledger_error())?;
    if ledger.version != 1 || ledger.records.len() > MAX_LEDGER_RECORDS {
        return Err(ledger_error());
    }
    let mut ids = HashSet::new();
    let mut names = HashSet::new();
    for rec in &ledger.records {
        if !is_valid_short_id(&rec.inbox_id, "i")
            || !valid_landed_name(&rec.file_name)
            || !is_sha256_hex(&rec.sha256)
            || !rec.motw_verified
            || !names.insert(rec.file_name.as_str())
            || !ids.insert(rec.inbox_id.as_str())
            || !(rec.source_id.is_empty() || is_valid_short_id(&rec.source_id, "f"))
        {
            return Err(ledger_error());
        }
    }
    Ok(ledger.records)
}

pub fn save_ledger_atomic(state_dir: &Path, records: &[InboxRecord]) -> Result<(), AppError> {
    if records.len() > MAX_LEDGER_RECORDS {
        return Err(AppError::config("收件箱台账记录数超过上限"));
    }
    let ledger = LedgerFile {
        version: 1,
        records: records.to_vec(),
    };
    let text = serde_json::to_string_pretty(&ledger)
        .map_err(|_| AppError::new("ledger_error", "无法序列化收件箱台账"))?;
    let tmp = state_dir.join(format!(".vmferry-ledger-{}.tmp", random_hex(8)));
    let write_result = (|| -> io::Result<()> {
        let mut f = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(e) = write_result {
        let _ = fs::remove_file(&tmp);
        return Err(AppError::io("写入收件箱台账临时文件", &e));
    }
    if let Err(e) = fs::rename(&tmp, ledger_path(state_dir)) {
        let _ = fs::remove_file(&tmp);
        return Err(AppError::io("替换收件箱台账", &e));
    }
    Ok(())
}

fn extension_lower(name: &str) -> Option<String> {
    let (_, ext) = name.rsplit_once('.')?;
    if ext.is_empty() {
        return None;
    }
    Some(format!(".{}", ext.to_ascii_lowercase()))
}

fn collision_blocked(name: &str, blocked: &[String]) -> bool {
    match extension_lower(name) {
        Some(ext) => blocked.iter().any(|b| b.eq_ignore_ascii_case(&ext)),
        None => false,
    }
}

/// 在保持扩展名与长度上限的前提下追加 ` (n)` 冲突后缀。
fn candidate_name(base: &str, attempt: usize) -> String {
    if attempt == 0 {
        return base.to_string();
    }
    let suffix = format!(" ({attempt})");
    let (stem, ext_str) = match split_extension(base) {
        (stem, Some(ext)) => (stem, format!(".{ext}")),
        (stem, None) => (stem, String::new()),
    };
    // `sanitize_filename` 会为规避保留设备名预留 1 个字符；冲突后缀也留出这一格，
    // 保证生成的名字再次经过清洗函数时保持原样。
    let budget = HOST_MAX_FILENAME_CHARS
        .saturating_sub(1 + suffix.chars().count() + ext_str.chars().count())
        .max(1);
    let mut short_stem: String = stem.chars().take(budget).collect();
    while short_stem.ends_with([' ', '.']) {
        short_stem.pop();
    }
    if short_stem.is_empty() {
        short_stem.push_str("download");
    }
    format!("{short_stem}{suffix}{ext_str}")
}

#[derive(Debug, Clone)]
pub struct PublishedFile {
    pub path: PathBuf,
    pub file_name: String,
    pub size_bytes: u64,
    pub sha256: String,
    pub category: FileCategory,
}

/// 一个正在写入的临时落盘事务。任何未成功完成的路径都会在 Drop 中删除临时文件。
pub struct LandingTxn {
    inbox_dir: PathBuf,
    tmp_path: PathBuf,
    file: Option<File>,
    hasher: Sha256,
    base_name: String,
    declared_size: u64,
    declared_sha256: String,
    written: u64,
    finished: bool,
}

impl LandingTxn {
    /// 创建临时文件并启动流式哈希；此时尚未向收件箱发布任何可见文件。
    pub fn begin(
        inbox_dir: &Path,
        max_size_bytes: u64,
        raw_name: &str,
        declared_size: u64,
        declared_sha256: &str,
        blocked_extensions: &[String],
    ) -> Result<Self, AppError> {
        if declared_size > max_size_bytes {
            return Err(AppError::new(
                "file_too_large",
                "虚拟机端声明的文件大小超过宿主机允许上限",
            ));
        }
        if !is_sha256_hex(declared_sha256) {
            return Err(AppError::new("protocol_error", "虚拟机端返回了无效的 SHA-256 摘要"));
        }
        let base_name = sanitize_filename(raw_name, HOST_MAX_FILENAME_CHARS);
        if collision_blocked(&base_name, blocked_extensions) {
            return Err(AppError::new(
                "blocked_file_type",
                "该文件扩展名被宿主机 blocked_extensions 策略禁止落盘",
            ));
        }
        let (tmp_path, file) = loop {
            let candidate = inbox_dir.join(format!(".vmferry-{}.part", random_hex(12)));
            match OpenOptions::new().write(true).create_new(true).open(&candidate) {
                Ok(file) => break (candidate, file),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(AppError::io("创建收件箱临时文件", &e)),
            }
        };
        Ok(Self {
            inbox_dir: inbox_dir.to_path_buf(),
            tmp_path,
            file: Some(file),
            hasher: Sha256::new(),
            base_name,
            declared_size,
            declared_sha256: declared_sha256.to_ascii_lowercase(),
            written: 0,
            finished: false,
        })
    }

    pub fn write_chunk(&mut self, data: &[u8]) -> Result<(), AppError> {
        if self.finished {
            return Err(AppError::new("protocol_error", "落盘事务已结束"));
        }
        let next = self.written.checked_add(data.len() as u64).ok_or_else(|| {
            AppError::new("file_too_large", "虚拟机端发送的数据长度溢出")
        })?;
        if next > self.declared_size {
            return Err(AppError::new(
                "protocol_error",
                "虚拟机端发送的数据超过其声明大小",
            ));
        }
        let file = self
            .file
            .as_mut()
            .ok_or_else(|| AppError::new("internal_error", "落盘事务缺少文件句柄"))?;
        file.write_all(data)
            .map_err(|e| AppError::io("写入收件箱临时文件", &e))?;
        self.hasher.update(data);
        self.written = next;
        Ok(())
    }

    pub fn finish(mut self, end: &FileEnd) -> Result<PublishedFile, AppError> {
        let end_hash = end.sha256.to_ascii_lowercase();
        let computed = hex::encode(self.hasher.clone().finalize());
        let size_ok = end.size == self.declared_size && self.written == self.declared_size;
        let end_hash_ok = is_sha256_hex(&end_hash)
            && constant_time_eq(end_hash.as_bytes(), self.declared_sha256.as_bytes());
        let computed_ok = constant_time_eq(computed.as_bytes(), self.declared_sha256.as_bytes());
        if !size_ok || !end_hash_ok || !computed_ok {
            return Err(AppError::new(
                "integrity_failed",
                "下载文件的大小或 SHA-256 校验失败，临时文件已丢弃",
            ));
        }
        let mut file = self
            .file
            .take()
            .ok_or_else(|| AppError::new("internal_error", "落盘事务缺少文件句柄"))?;
        file.flush()
            .and_then(|_| file.sync_all())
            .map_err(|e| AppError::io("同步收件箱临时文件", &e))?;
        drop(file);
        write_and_verify_motw(&self.tmp_path).map_err(|e| {
            eprintln!("[vmferry-host] MOTW 写入失败：{:?}", e.kind());
            AppError::new(
                "motw_failed",
                "写入外网来源标记失败；收件箱必须位于支持备用数据流的 NTFS/ReFS 卷",
            )
        })?;

        let mut published: Option<PathBuf> = None;
        for attempt in 0..MAX_NAME_COLLISION_ATTEMPTS {
            let name = candidate_name(&self.base_name, attempt);
            let destination = self.inbox_dir.join(&name);
            if destination.parent() != Some(self.inbox_dir.as_path()) {
                return Err(AppError::new("path_denied", "拒绝越出收件箱的发布路径"));
            }
            match publish_no_replace(&self.tmp_path, &destination) {
                Ok(()) => {
                    published = Some(destination);
                    break;
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(AppError::io("发布收件箱文件", &e)),
            }
        }
        let Some(destination) = published else {
            return Err(AppError::new("already_exists", "收件箱中同名冲突过多，无法发布"));
        };
        let file_name = destination
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        // 发布后再次核对：路径确实在收件箱内、是普通文件且带有效 MOTW。
        let meta_ok = fs::symlink_metadata(&destination)
            .map(|m| m.is_file() && !m.file_type().is_symlink())
            .unwrap_or(false);
        if !valid_landed_name(&file_name) || !meta_ok || !has_valid_motw(&destination) {
            let _ = fs::remove_file(&destination);
            return Err(AppError::new(
                "integrity_failed",
                "落盘后复核失败：文件名、文件类型或外网来源标记不符合要求",
            ));
        }
        self.finished = true;
        let sha256 = computed;
        let category = file_category(&file_name);
        Ok(PublishedFile {
            path: destination,
            file_name,
            size_bytes: self.written,
            sha256,
            category,
        })
    }
}

impl Drop for LandingTxn {
    fn drop(&mut self) {
        if !self.finished {
            // 文件句柄先关闭，再删除临时文件（含可能已写入的 ADS）。
            self.file.take();
            let _ = fs::remove_file(&self.tmp_path);
        }
    }
}

/// 为已发布文件生成台账记录并持久化；台账写入失败时撤销本次落盘，保持账实一致。
pub fn record_and_persist(
    state_dir: &Path,
    records: &mut Vec<InboxRecord>,
    published: &PublishedFile,
    source_id: &str,
) -> Result<InboxRecord, AppError> {
    let existing: HashSet<&str> = records.iter().map(|r| r.inbox_id.as_str()).collect();
    let inbox_id = loop {
        let candidate = random_short_id("i");
        if !existing.contains(candidate.as_str()) {
            break candidate;
        }
    };
    let record = InboxRecord {
        inbox_id,
        file_name: published.file_name.clone(),
        size_bytes: published.size_bytes,
        sha256: published.sha256.clone(),
        motw_verified: true,
        created_unix_ms: now_unix_ms(),
        category: published.category,
        source_id: source_id.to_string(),
    };
    records.push(record.clone());
    if let Err(e) = save_ledger_atomic(state_dir, records) {
        // 撤销已发布文件（只可能是刚由本次事务发布的路径）。
        records.pop();
        let _ = fs::remove_file(&published.path);
        return Err(e);
    }
    Ok(record)
}

/// 将本地台账记录解析为收件箱内的真实路径；加载时已经验证过文件名安全。
pub fn resolve_record_path(inbox_dir: &Path, record: &InboxRecord) -> Result<PathBuf, AppError> {
    if !valid_landed_name(&record.file_name) {
        return Err(ledger_error());
    }
    let path = inbox_dir.join(&record.file_name);
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collision_suffix_preserves_length_and_extension() {
        let long = format!("{}.mp4", "长".repeat(98 - 4));
        let base = sanitize_filename(&long, HOST_MAX_FILENAME_CHARS);
        for attempt in [1usize, 9, 10, 9999] {
            let name = candidate_name(&base, attempt);
            assert!(name.chars().count() <= HOST_MAX_FILENAME_CHARS, "{name}");
            assert!(name.ends_with(".mp4"));
            assert!(name.contains(&format!(" ({attempt})")));
            assert!(valid_landed_name(&name), "{name}");
        }
    }

    #[test]
    fn valid_landed_name_rejects_traversal_and_ads() {
        assert!(valid_landed_name("正常文件 (1).mp4"));
        assert!(!valid_landed_name("..\\evil.txt"));
        assert!(!valid_landed_name("a/b.txt"));
        assert!(!valid_landed_name("a.txt:Zone.Identifier"));
        assert!(!valid_landed_name("CON.txt"));
        assert!(!valid_landed_name("bad\u{202E}.txt"));
    }
}
