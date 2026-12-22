//! 不可信输入的清洗、类型归类与短 ID 生成。
//!
//! 这里的所有函数都不依赖调用方先做校验：来自虚拟机或网络的字符串一律视为恶意输入。

use rand::rngs::OsRng;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const ID_ALPHABET: &[u8; 32] = b"abcdefghijklmnopqrstuvwxyz234567";
const ID_BODY_LEN: usize = 8;

/// 不可见的双向控制符与零宽字符，均不允许进入落盘文件名或展示文本。
fn is_invisible_format(c: char) -> bool {
    matches!(
        c as u32,
        0x00AD
            | 0x061C
            | 0x180E
            | 0x200B..=0x200F
            | 0x202A..=0x202E
            | 0x2060..=0x2064
            | 0x2066..=0x206F
            | 0xFEFF
            | 0xFFF9..=0xFFFB
            | 0xE0001
            | 0xE0020..=0xE007F
    )
}

fn safe_punctuation(c: char) -> bool {
    matches!(
        c,
        ' ' | '.' | '-' | '_' | '(' | ')' | '[' | ']' | '+' | '&' | ',' | ';' | '=' | '@'
            | '#' | '!' | '$' | '%' | '^' | '~'
    )
}

fn reserved_device_name(segment: &str) -> bool {
    let trimmed = segment.trim();
    let upper = trimmed.to_ascii_uppercase();
    if matches!(
        upper.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$" | "CLOCK$"
    ) {
        return true;
    }
    let mut chars = upper.chars();
    let prefix: String = chars.by_ref().take(3).collect();
    if matches!(prefix.as_str(), "COM" | "LPT") {
        if let (Some(digit), None) = (chars.next(), chars.next()) {
            if matches!(digit, '1'..='9' | '¹' | '²' | '³') {
                return true;
            }
        }
    }
    false
}

pub(crate) fn split_extension(s: &str) -> (&str, Option<&str>) {
    if let Some(pos) = s.rfind('.') {
        if pos > 0 {
            let ext = &s[pos + 1..];
            if !ext.is_empty()
                && ext.chars().count() <= 16
                && ext.chars().all(|c| c.is_ascii_alphanumeric())
            {
                return (&s[..pos], Some(ext));
            }
        }
    }
    (s, None)
}

/// 将任意不可信字符串清洗为单个安全的 Windows 文件名片段。
///
/// - 只保留最后一个路径分量，路径分隔符不可能进入结果；
/// - 删除控制符、双向控制符、零宽字符；空白折叠为单个空格；
/// - 不安全字符替换为 `_`，保留 Unicode 字母数字与少量标点；
/// - 去除首尾空白与点，扩展名只允许 1..=16 位 ASCII 字母数字；
/// - 规避 CON/NUL/COM1/LPT1 等保留设备名，结果不会为空。
pub fn sanitize_filename(raw: &str, max_chars: usize) -> String {
    let max_chars = max_chars.max(16);
    let base = raw.rsplit(['/', '\\']).next().unwrap_or("");
    let mut cleaned = String::new();
    let mut previous_space = false;
    for ch in base.chars() {
        if ch.is_control() || is_invisible_format(ch) {
            continue;
        }
        if ch.is_whitespace() {
            if !previous_space && !cleaned.is_empty() {
                cleaned.push(' ');
                previous_space = true;
            }
            continue;
        }
        previous_space = false;
        if ch.is_alphanumeric() || safe_punctuation(ch) {
            cleaned.push(ch);
        } else {
            cleaned.push('_');
        }
    }
    let trimmed = cleaned
        .trim_matches(|c: char| c == ' ' || c == '.')
        .to_string();
    if trimmed.is_empty() {
        return "download.bin".to_string();
    }
    let (stem, extension) = split_extension(&trimmed);
    let ext_chars = extension.map(|e| e.chars().count()).unwrap_or(0);
    let dot = usize::from(extension.is_some());
    // 预留 1 个字符，用于必要时给保留设备名加下划线前缀。
    let core_limit = max_chars.saturating_sub(ext_chars + dot + 1).max(1);
    let mut core: String = stem.chars().take(core_limit).collect();
    while core.ends_with([' ', '.']) {
        core.pop();
    }
    let core = core.trim_matches(|c: char| c == ' ' || c == '.');
    let mut core = if core.is_empty() {
        "download".to_string()
    } else {
        core.to_string()
    };
    let first_segment = core.split('.').next().unwrap_or("").trim();
    if reserved_device_name(first_segment) {
        core.insert(0, '_');
    }
    let mut result = core;
    if let Some(ext) = extension {
        result.push('.');
        result.push_str(ext);
    }
    if result.trim_matches('.').is_empty() {
        "download.bin".to_string()
    } else {
        result
    }
}

/// 把本地可信来源的展示文本裁剪为固定长度；该函数不用于生成落盘路径。
pub fn truncate_chars(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

/// 清洗 OCR 结果等“人类可读但来源不可信”的文本：保留换行，去除控制符与双向控制符。
pub fn sanitize_untrusted_text(raw: &str, max_chars: usize) -> String {
    let mut out = String::new();
    let mut count = 0usize;
    let mut last_was_newline = false;
    for ch in raw.chars() {
        if count >= max_chars {
            break;
        }
        if ch == '\r' {
            continue;
        }
        if ch == '\n' {
            if !last_was_newline && !out.is_empty() {
                out.push('\n');
                count += 1;
                last_was_newline = true;
            }
            continue;
        }
        if ch == '\t' {
            out.push(' ');
            count += 1;
            last_was_newline = false;
            continue;
        }
        if ch.is_control() || is_invisible_format(ch) {
            continue;
        }
        out.push(ch);
        count += 1;
        last_was_newline = false;
    }
    out.trim().to_string()
}

/// 只允许出现在 MCP / 协议结果中的文件大类。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileCategory {
    Video,
    Audio,
    Image,
    Archive,
    Document,
    Program,
    Other,
}

impl FileCategory {
    pub fn zh(self) -> &'static str {
        match self {
            Self::Video => "视频",
            Self::Audio => "音频",
            Self::Image => "图片",
            Self::Archive => "压缩包或镜像",
            Self::Document => "文档",
            Self::Program => "程序或脚本",
            Self::Other => "其他",
        }
    }
}

/// 由扩展名白名单映射出固定枚举值，不把扩展名原文带入 MCP 输出。
pub fn file_category(name: &str) -> FileCategory {
    let ext = name
        .rsplit('.')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "mp4" | "mkv" | "avi" | "mov" | "wmv" | "flv" | "webm" | "m4v" | "ts" | "mpg"
        | "mpeg" | "rmvb" | "m2ts" => FileCategory::Video,
        "mp3" | "flac" | "wav" | "aac" | "m4a" | "ogg" | "wma" | "ape" | "opus" => FileCategory::Audio,
        "jpg" | "jpeg" | "png" | "gif" | "bmp" | "webp" | "tif" | "tiff" | "heic" | "ico" => {
            FileCategory::Image
        }
        "zip" | "7z" | "rar" | "tar" | "gz" | "tgz" | "bz2" | "xz" | "zst" | "iso" | "cab" => {
            FileCategory::Archive
        }
        "pdf" | "doc" | "docx" | "xls" | "xlsx" | "ppt" | "pptx" | "txt" | "md" | "epub"
        | "mobi" | "csv" | "rtf" => FileCategory::Document,
        "exe" | "msi" | "msix" | "appx" | "bat" | "cmd" | "ps1" | "vbs" | "js" | "lnk"
        | "com" | "scr" | "jar" => FileCategory::Program,
        _ => FileCategory::Other,
    }
}

pub fn sha256_hex(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    hex::encode(digest)
}

pub fn is_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

pub fn random_hex(bytes: usize) -> String {
    let mut data = vec![0u8; bytes];
    OsRng.fill_bytes(&mut data);
    hex::encode(data)
}

/// 生成形如 `d-abcdefgh` 的无意义短 ID（40 位随机量，Crockford 风格小写 base32 字母表）。
pub fn random_short_id(prefix: &str) -> String {
    let mut bytes = [0u8; 5];
    OsRng.fill_bytes(&mut bytes);
    let mut value = 0u64;
    for byte in bytes {
        value = (value << 8) | u64::from(byte);
    }
    let mut body = String::with_capacity(ID_BODY_LEN);
    for i in 0..ID_BODY_LEN {
        let shift = 35 - i * 5;
        body.push(ID_ALPHABET[((value >> shift) & 0x1F) as usize] as char);
    }
    format!("{prefix}-{body}")
}

pub fn is_valid_short_id(s: &str, prefix: &str) -> bool {
    let Some((p, body)) = s.split_once('-') else {
        return false;
    };
    p == prefix
        && body.len() == ID_BODY_LEN
        && body.bytes().all(|b| ID_ALPHABET.contains(&b))
}

pub fn is_valid_downloader_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 32
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

pub fn is_valid_scheme(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.is_empty() || bytes.len() > 16 || !bytes[0].is_ascii_alphabetic() {
        return false;
    }
    bytes
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
}

/// 校验下载链接并返回小写 scheme。任何控制符、空白、无 scheme 或空负载都被拒绝。
pub fn validate_link(raw: &str, max_url_bytes: usize) -> Result<String, &'static str> {
    if raw.is_empty() {
        return Err("链接为空");
    }
    if raw.len() > max_url_bytes || raw.len() > 8192 {
        return Err("链接超过长度上限");
    }
    if raw
        .chars()
        .any(|c| c.is_control() || c.is_whitespace() || is_invisible_format(c))
    {
        return Err("链接包含空白或不可见控制字符");
    }
    let Some(colon) = raw.find(':') else {
        return Err("链接缺少协议前缀");
    };
    let scheme = raw[..colon].to_ascii_lowercase();
    if !is_valid_scheme(&scheme) {
        return Err("链接协议前缀无效");
    }
    if raw.len() <= colon + 1 {
        return Err("链接缺少协议后的内容");
    }
    Ok(scheme)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizes_traversal_and_absolute_names() {
        assert_eq!(sanitize_filename("..\\..\\evil.txt", 100), "evil.txt");
        assert_eq!(sanitize_filename("../../evil.txt", 100), "evil.txt");
        assert_eq!(sanitize_filename("C:\\Windows\\System32\\x.dll", 100), "x.dll");
        assert_eq!(sanitize_filename("\\\\server\\share\\a.bin", 100), "a.bin");
        assert_eq!(sanitize_filename("..", 100), "download.bin");
        assert_eq!(sanitize_filename("", 100), "download.bin");
        assert_eq!(sanitize_filename("folder/", 100), "download.bin");
    }

    #[test]
    fn strips_ads_colons_and_control_characters() {
        let name = sanitize_filename("report.txt:Zone.Identifier", 100);
        assert_eq!(name, "report.txt_Zone.Identifier");
        assert!(!name.contains(':'));
        let name = sanitize_filename("a\u{202E}gpj.exe", 100);
        assert_eq!(name, "agpj.exe");
        let name = sanitize_filename("bad\u{0000}\nname.txt", 100);
        assert_eq!(name, "badname.txt");
        let name = sanitize_filename("a<b>c|d?e*f\"g.txt", 100);
        assert_eq!(name, "a_b_c_d_e_f_g.txt");
    }

    #[test]
    fn avoids_reserved_windows_device_names() {
        assert_eq!(sanitize_filename("CON.txt", 100), "_CON.txt");
        assert_eq!(sanitize_filename("nul", 100), "_nul");
        assert_eq!(sanitize_filename("COM1.log", 100), "_COM1.log");
        assert_eq!(sanitize_filename("LPT9", 100), "_LPT9");
        assert_eq!(sanitize_filename("COM0.txt", 100), "COM0.txt");
    }

    #[test]
    fn enforces_length_and_keeps_unicode() {
        let raw = format!("中文下载文件_{}.mp4", "a".repeat(300));
        let name = sanitize_filename(&raw, 100);
        assert!(name.chars().count() <= 100);
        assert!(name.starts_with("中文下载文件_"));
        assert!(name.ends_with(".mp4"));
        let raw = format!("{}.{}", "x".repeat(300), "y".repeat(40));
        let name = sanitize_filename(&raw, 100);
        assert!(name.chars().count() <= 100);
        assert!(!name.contains('.'));
        assert_eq!(sanitize_filename("... . .", 100), "download.bin");
    }

    #[test]
    fn short_ids_have_expected_shape_and_prefix() {
        for _ in 0..100 {
            let id = random_short_id("d");
            assert!(is_valid_short_id(&id, "d"));
            assert!(!is_valid_short_id(&id, "i"));
            assert_eq!(id.len(), 10);
        }
        assert!(!is_valid_short_id("d-ABCDEFGH", "d"));
        assert!(!is_valid_short_id("d-abc", "d"));
        assert!(!is_valid_short_id("d-abcdefg1", "d"));
    }

    #[test]
    fn link_validation_rejects_whitespace_and_control() {
        assert_eq!(validate_link("HTTPS://example.com/a", 8192).unwrap(), "https");
        assert_eq!(validate_link("magnet:?xt=urn:btih:abc", 8192).unwrap(), "magnet");
        assert!(validate_link("https://example.com/a b", 8192).is_err());
        assert!(validate_link("https://example.com/a\nInjected: yes", 8192).is_err());
        assert!(validate_link("javascript:alert(1)\r\n", 8192).is_err());
        assert!(validate_link("not a link", 8192).is_err());
        assert!(validate_link("-https://x", 8192).is_err());
        assert!(validate_link("https:", 8192).is_err());
        assert!(validate_link(&format!("https://{}", "a".repeat(8192)), 8192).is_err());
    }

    #[test]
    fn category_is_whitelisted_enum() {
        assert_eq!(file_category("movie.MKV"), FileCategory::Video);
        assert_eq!(file_category("setup.exe"), FileCategory::Program);
        assert_eq!(file_category("x.unknownext"), FileCategory::Other);
        assert_eq!(file_category("no_extension"), FileCategory::Other);
    }

    #[test]
    fn untrusted_text_removes_bidi_and_controls() {
        let s = sanitize_untrusted_text("下\u{202E}载\r\n进度 50%\u{0007}\n\n\n完成", 100);
        assert_eq!(s, "下载\n进度 50%\n完成");
    }
}
