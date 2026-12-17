//! 宿主机本地 OCR 调用：只通过受信任配置的程序与参数模板执行，不经过 shell。

use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::config::OcrConfig;
use crate::error::AppError;
use crate::sanitize::{random_hex, sanitize_untrusted_text};

const CREATE_NO_WINDOW_FLAG: u32 = 0x0800_0000;
const MAX_OCR_OUTPUT_BYTES: u64 = 4 * 1024 * 1024;
const MAX_OCR_TEXT_CHARS: usize = 16_000;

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

/// 将 PNG 写入状态目录下的临时文件，执行配置的本地 OCR 程序并返回清洗后的文本。
pub fn run_ocr(cfg: &OcrConfig, state_dir: &Path, png: &[u8]) -> Result<String, AppError> {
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

    let mut png_path = tmp_dir.join(format!("vmferry-ocr-{}.png", random_hex(12)));
    for _ in 0..8 {
        match OpenOptions::new().write(true).create_new(true).open(&png_path) {
            Ok(mut f) => {
                f.write_all(png)
                    .map_err(|_| ocr_failed("无法写入 OCR 临时图片"))?;
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                png_path = tmp_dir.join(format!("vmferry-ocr-{}.png", random_hex(12)));
            }
            Err(_) => return Err(ocr_failed("无法创建 OCR 临时图片")),
        }
    }
    if !png_path.is_file() {
        return Err(ocr_failed("无法创建 OCR 临时图片"));
    }
    let out_path = tmp_dir.join(format!("vmferry-ocr-{}.txt", random_hex(12)));
    let _cleanup = TempCleanup {
        paths: vec![png_path.clone(), out_path.clone()],
    };
    if out_path.exists() {
        return Err(ocr_failed("OCR 临时输出路径冲突"));
    }
    let png_string = png_path.to_string_lossy().into_owned();
    let out_string = out_path.to_string_lossy().into_owned();
    let mut args = Vec::with_capacity(cfg.args.len());
    for template in &cfg.args {
        args.push(
            template
                .replace("{image}", &png_string)
                .replace("{language}", &cfg.language)
                .replace("{output}", &out_string),
        );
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
    fs::File::open(&out_path)
        .and_then(|mut f| f.read_to_end(&mut bytes))
        .map_err(|_| ocr_failed("读取 OCR 结果文件失败"))?;
    let raw = String::from_utf8_lossy(&bytes);
    let text = sanitize_untrusted_text(&raw, MAX_OCR_TEXT_CHARS);
    Ok(text)
}
