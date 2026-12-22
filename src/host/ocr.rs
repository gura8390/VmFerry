//! 宿主机本地 OCR 调用：只通过受信任配置的程序与参数模板执行，不经过 shell。
//! 支持纯文本与带坐标文字框（--json）输出、关键词过滤、长度上限以及局部区域裁剪。

use std::fs::{self, OpenOptions};
use std::io::{Cursor, Read, Write};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::config::OcrConfig;
use crate::error::AppError;
use crate::sanitize::{random_hex, sanitize_untrusted_text};

const CREATE_NO_WINDOW_FLAG: u32 = 0x0800_0000;
const MAX_OCR_OUTPUT_BYTES: u64 = 4 * 1024 * 1024;
const MAX_OCR_TEXT_CHARS: usize = 16_000;
const MAX_OCR_BOXES: usize = 400;

struct TempCleanup {
    paths: Vec<PathBuf>,
}

impl Drop for TempCleanup {
    fn drop(&mut self) {
        for p in &self.paths {
            let _ = fs::remove_file(p);
        }
    }
}

fn ocr_failed(message: &'static str) -> AppError {
    AppError::new("ocr_failed", message)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OcrBox {
    pub text: String,
    pub cx: i32,
    pub cy: i32,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub score: Option<f32>,
}

#[derive(Debug, Clone)]
pub struct OcrOutcome {
    pub text: String,
    pub boxes: Vec<OcrBox>,
}

#[derive(Debug, Deserialize)]
struct RawOcrBlock {
    text: String,
    #[serde(default)]
    score: Option<f32>,
    #[serde(rename = "box")]
    points: [[i32; 2]; 4],
}

/// 裁剪 PNG 的局部区域（输入坐标相对于 PNG 左上角），返回裁剪后的 PNG 及实际尺寸。
pub fn crop_png(
    png_bytes: &[u8],
    rx: u32,
    ry: u32,
    rw: u32,
    rh: u32,
) -> Result<(Vec<u8>, u32, u32), AppError> {
    if rw == 0 || rh == 0 {
        return Err(AppError::invalid("region 宽高必须大于 0"));
    }
    let decoder = png::Decoder::new(Cursor::new(png_bytes));
    let mut reader = decoder
        .read_info()
        .map_err(|_| AppError::new("integrity_failed", "无法解码待裁剪的 PNG"))?;
    let info = reader.info();
    let src_w = info.width;
    let src_h = info.height;
    let color_type = info.color_type;
    let bit_depth = info.bit_depth;
    if rx >= src_w || ry >= src_h {
        return Err(AppError::invalid("region 起点超出当前画面范围"));
    }
    let cw = rw.min(src_w - rx);
    let ch = rh.min(src_h - ry);
    if cw == 0 || ch == 0 {
        return Err(AppError::invalid("region 裁剪结果为空"));
    }
    let bpp = match (color_type, bit_depth) {
        (png::ColorType::Rgba, png::BitDepth::Eight) => 4usize,
        (png::ColorType::Rgb, png::BitDepth::Eight) => 3usize,
        _ => return Err(AppError::new("internal_error", "不支持的 PNG 像素格式")),
    };
    let mut buf = vec![0u8; reader.output_buffer_size()];
    let frame = reader
        .next_frame(&mut buf)
        .map_err(|_| AppError::new("integrity_failed", "读取 PNG 像素失败"))?;
    let raw = &buf[..frame.buffer_size()];
    let row_bytes = (src_w as usize) * bpp;
    let crop_row_bytes = (cw as usize) * bpp;
    let mut cropped = vec![0u8; (ch as usize) * crop_row_bytes];
    for row in 0..(ch as usize) {
        let src_start = ((ry as usize) + row) * row_bytes + (rx as usize) * bpp;
        let dst_start = row * crop_row_bytes;
        cropped[dst_start..dst_start + crop_row_bytes]
            .copy_from_slice(&raw[src_start..src_start + crop_row_bytes]);
    }
    let mut out = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut out, cw, ch);
        encoder.set_color(color_type);
        encoder.set_depth(bit_depth);
        let mut writer = encoder
            .write_header()
            .map_err(|_| AppError::new("internal_error", "无法写入裁剪 PNG 头"))?;
        writer
            .write_image_data(&cropped)
            .map_err(|_| AppError::new("internal_error", "无法编码裁剪 PNG"))?;
    }
    Ok((out, cw, ch))
}

fn parse_ocr_boxes(raw: &str, offset_x: i32, offset_y: i32) -> Option<Vec<OcrBox>> {
    let trimmed = raw.trim();
    if !trimmed.starts_with('[') {
        return None;
    }
    let blocks: Vec<RawOcrBlock> =
        if let Ok(nested) = serde_json::from_str::<Vec<Vec<RawOcrBlock>>>(trimmed) {
            nested.into_iter().flatten().collect()
        } else if let Ok(flat) = serde_json::from_str::<Vec<RawOcrBlock>>(trimmed) {
            flat
        } else {
            return None;
        };
    let mut out = Vec::with_capacity(blocks.len().min(MAX_OCR_BOXES));
    for blk in blocks.into_iter().take(MAX_OCR_BOXES) {
        let text = sanitize_untrusted_text(&blk.text, 512);
        if text.is_empty() {
            continue;
        }
        let min_x = blk.points.iter().map(|p| p[0]).min().unwrap_or(0);
        let max_x = blk.points.iter().map(|p| p[0]).max().unwrap_or(min_x);
        let min_y = blk.points.iter().map(|p| p[1]).min().unwrap_or(0);
        let max_y = blk.points.iter().map(|p| p[1]).max().unwrap_or(min_y);
        let width = (i64::from(max_x) - i64::from(min_x)).max(0) as u32;
        let height = (i64::from(max_y) - i64::from(min_y)).max(0) as u32;
        let x = min_x.saturating_add(offset_x);
        let y = min_y.saturating_add(offset_y);
        let cx = x.saturating_add((width / 2) as i32);
        let cy = y.saturating_add((height / 2) as i32);
        out.push(OcrBox {
            text,
            cx,
            cy,
            x,
            y,
            width,
            height,
            score: blk.score.filter(|s| s.is_finite()),
        });
    }
    Some(out)
}

/// 格式化带点击坐标的紧凑文本行：`"立即下载" @(420,310)`
pub fn format_boxes_compact(boxes: &[OcrBox], max_chars: usize) -> String {
    let mut lines = Vec::with_capacity(boxes.len());
    let mut total = 0usize;
    for b in boxes {
        let line = format!("\"{}\" @({},{})", b.text.replace('\n', " "), b.cx, b.cy);
        let len = line.chars().count() + 1;
        if total + len > max_chars && !lines.is_empty() {
            break;
        }
        total += len;
        lines.push(line);
    }
    lines.join("\n")
}

/// 对 OCR 文本按关键词过滤并按最大字符数截断。
pub fn filter_ocr_text(text: &str, grep: Option<&str>, max_chars: Option<usize>) -> String {
    let limit = max_chars.unwrap_or(MAX_OCR_TEXT_CHARS).clamp(64, MAX_OCR_TEXT_CHARS);
    let filtered = match grep.map(str::trim).filter(|g| !g.is_empty()) {
        Some(needle) => {
            let needle_lower = needle.to_ascii_lowercase();
            text.lines()
                .filter(|line| line.to_ascii_lowercase().contains(&needle_lower))
                .collect::<Vec<_>>()
                .join("\n")
        }
        None => text.to_string(),
    };
    if filtered.chars().count() <= limit {
        filtered
    } else {
        filtered.chars().take(limit).collect()
    }
}

/// 将 PNG 写入状态目录下的临时文件，执行配置的本地 OCR 程序并返回清洗后的文本与可选文字框坐标。
pub fn run_ocr_detailed(
    cfg: &OcrConfig,
    state_dir: &Path,
    png: &[u8],
    want_boxes: bool,
    coord_offset: (i32, i32),
) -> Result<OcrOutcome, AppError> {
    if !cfg.enabled {
        return Err(AppError::new(
            "ocr_disabled",
            "OCR 未启用；请先在宿主机配置中将 ocr.enabled 设为 true",
        ));
    }
    let program = Path::new(&cfg.program);
    if cfg.program.is_empty() || !program.is_file() {
        return Err(ocr_failed("配置的 OCR 程序不存在"));
    }
    if png.is_empty() || !png.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Err(ocr_failed("待识别数据不是有效 PNG"));
    }
    let tmp_dir = state_dir.join("tmp");
    fs::create_dir_all(&tmp_dir).map_err(|_| ocr_failed("无法创建 OCR 临时目录"))?;

    let mut cleanup = TempCleanup { paths: Vec::new() };
    let mut png_path = tmp_dir.join(format!("vmferry-ocr-{}.png", random_hex(12)));
    let mut created = false;
    for _ in 0..8 {
        match OpenOptions::new().write(true).create_new(true).open(&png_path) {
            Ok(mut f) => {
                cleanup.paths.push(png_path.clone());
                f.write_all(png)
                    .map_err(|_| ocr_failed("无法写入 OCR 临时图片"))?;
                created = true;
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                png_path = tmp_dir.join(format!("vmferry-ocr-{}.png", random_hex(12)));
            }
            Err(_) => return Err(ocr_failed("无法创建 OCR 临时图片")),
        }
    }
    if !created || !png_path.is_file() {
        return Err(ocr_failed("无法创建 OCR 临时图片"));
    }
    let out_ext = if want_boxes { "json" } else { "txt" };
    let out_path = tmp_dir.join(format!("vmferry-ocr-{}.{out_ext}", random_hex(12)));
    if out_path.exists() {
        return Err(ocr_failed("OCR 临时输出路径冲突"));
    }
    cleanup.paths.push(out_path.clone());

    let png_string = png_path.to_string_lossy().into_owned();
    let out_string = out_path.to_string_lossy().into_owned();
    let mut args = Vec::with_capacity(cfg.args.len() + 1);
    let mut has_json_flag = false;
    for template in &cfg.args {
        let resolved = template
            .replace("{image}", &png_string)
            .replace("{language}", &cfg.language)
            .replace("{output}", &out_string);
        if resolved == "--json" {
            has_json_flag = true;
        }
        args.push(resolved);
    }
    if want_boxes && !has_json_flag {
        args.push("--json".to_string());
    }
    let mut child = Command::new(program)
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW_FLAG)
        .spawn()
        .map_err(|_| ocr_failed("无法启动本地 OCR 程序"))?;
    let deadline = Instant::now() + Duration::from_secs(cfg.timeout_secs);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(ocr_failed("本地 OCR 执行超时"));
                }
                std::thread::sleep(Duration::from_millis(40));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(ocr_failed("等待本地 OCR 进程失败"));
            }
        }
    };
    if !status.success() {
        return Err(ocr_failed("本地 OCR 程序返回非零退出码"));
    }
    let meta = fs::metadata(&out_path).map_err(|_| ocr_failed("OCR 程序未生成结果文件"))?;
    if !meta.is_file() || meta.len() > MAX_OCR_OUTPUT_BYTES {
        return Err(ocr_failed("OCR 结果文件不存在或超过大小上限"));
    }
    let mut bytes = Vec::new();
    let file = fs::File::open(&out_path).map_err(|_| ocr_failed("读取 OCR 结果文件失败"))?;
    file.take(MAX_OCR_OUTPUT_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| ocr_failed("读取 OCR 结果文件失败"))?;
    if bytes.len() as u64 > MAX_OCR_OUTPUT_BYTES {
        return Err(ocr_failed("OCR 结果文件超过大小上限"));
    }
    let raw = String::from_utf8_lossy(&bytes);
    if want_boxes {
        if let Some(boxes) = parse_ocr_boxes(&raw, coord_offset.0, coord_offset.1) {
            let text = format_boxes_compact(&boxes, MAX_OCR_TEXT_CHARS);
            return Ok(OcrOutcome { text, boxes });
        }
    }
    let text = sanitize_untrusted_text(&raw, MAX_OCR_TEXT_CHARS);
    Ok(OcrOutcome {
        text,
        boxes: Vec::new(),
    })
}

/// 兼容旧调用：返回纯文本。
pub fn run_ocr(cfg: &OcrConfig, state_dir: &Path, png: &[u8]) -> Result<String, AppError> {
    let want_boxes = cfg.output_format == "boxes";
    run_ocr_detailed(cfg, state_dir, png, want_boxes, (0, 0)).map(|o| o.text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_nested_ocr_json_boxes_with_offset() {
        let json = r#"[[{"text":"立即下载","score":0.98,"box":[[100,200],[200,200],[200,240],[100,240]]}]]"#;
        let boxes = parse_ocr_boxes(json, 10, 20).expect("should parse");
        assert_eq!(boxes.len(), 1);
        assert_eq!(boxes[0].text, "立即下载");
        assert_eq!(boxes[0].x, 110);
        assert_eq!(boxes[0].y, 220);
        assert_eq!(boxes[0].cx, 160);
        assert_eq!(boxes[0].cy, 240);
        assert_eq!(format_boxes_compact(&boxes, 200), "\"立即下载\" @(160,240)");
    }

    #[test]
    fn filter_ocr_text_greps_case_insensitively() {
        let input = "进度: 45%\nDownload Ready\n其他行";
        assert_eq!(filter_ocr_text(input, Some("download"), None), "Download Ready");
        assert_eq!(filter_ocr_text(input, Some("45%"), None), "进度: 45%");
    }
}
