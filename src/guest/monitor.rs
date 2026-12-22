//! 虚拟机端下载完工判定。
//!
//! 核心原则：**绝不根据文件大小判定完工**。预分配文件从创建起就可能显示为完整大小。
//! 只有同时满足以下条件才进入 `complete`：
//! 1. 不存在 `.xltd` 等下载器临时/占位标记；
//! 2. 目录事件监听正常工作；
//! 3. 目标文件连续 `settle_secs` 秒没有变化；
//! 4. 配置的下载器进程没有显著磁盘写入，且其 I/O 计数可读。
//! 已确认完工的任务在后续无变化时保持完工，不因无关下载活动反复回退。

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, UNIX_EPOCH};

use crate::config::{is_reparse_attrs, GuestConfig};
use crate::protocol::{
    now_unix_ms, DownloadState, MonitorSnapshot, RemoteTask, TaskReason, MAX_TASK_NAME_CHARS,
};
use crate::sanitize::{file_category, random_short_id, truncate_chars};
use crate::win::process::sample_process_io;
use crate::win::watcher::{normalize_rel_key, ActivityLog};

/// 按最长后缀优先匹配；`.xltd.cfg` 必须先于 `.xltd`。
const MARKER_SUFFIXES: &[&str] = &[
    ".baiduyun.downloading",
    ".qkdownloading",
    ".crdownload",
    ".downloading",
    ".xltd.cfg",
    ".td.cfg",
    ".xltd",
    ".part",
    ".td",
];

fn strip_marker_suffix(name: &str) -> Option<&str> {
    let lower = name.to_ascii_lowercase();
    for suffix in MARKER_SUFFIXES {
        if lower.ends_with(suffix) {
            return Some(&name[..name.len() - suffix.len()]);
        }
    }
    None
}

#[derive(Debug, Clone)]
struct ScannedFile {
    rel: PathBuf,
    name: String,
    size: u64,
    modified_nanos: u128,
}

#[derive(Debug, Clone)]
struct MarkerInfo {
    target_rel: PathBuf,
    target_name: String,
}

#[derive(Debug, Default)]
struct ScanOutcome {
    files: Vec<ScannedFile>,
    markers: HashMap<String, MarkerInfo>,
    truncated: bool,
    entries_seen: usize,
}

#[derive(Debug)]
struct LogicalTask {
    rel_path: PathBuf,
    name: String,
    exists: bool,
    size_bytes: u64,
    modified_nanos: u128,
    has_marker: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FileStamp {
    exists: bool,
    size_bytes: u64,
    modified_nanos: u128,
}

#[derive(Debug)]
struct TaskTrack {
    remote_id: String,
    rel_path: PathBuf,
    stamp: FileStamp,
    last_change: Instant,
    last_applied_event: Option<Instant>,
    last_applied_overflow: Option<Instant>,
    completed: bool,
    had_marker: bool,
    last_seen_generation: u64,
}

pub struct ComputedMonitor {
    pub snapshot: MonitorSnapshot,
    /// 仅虚拟机内部使用：短 ID 到下载根目录内相对路径的映射，绝不发给宿主机。
    pub paths_by_id: HashMap<String, PathBuf>,
}

pub struct MonitorTracker {
    root: PathBuf,
    allowed_processes: Vec<String>,
    activity: Arc<ActivityLog>,
    watcher_active: Arc<AtomicBool>,
    settle_secs: u64,
    stall_secs: u64,
    write_threshold_bps: u64,
    sample_interval: Duration,
    max_list_entries: usize,
    max_scan_entries: usize,
    max_scan_depth: usize,
    tasks: HashMap<String, TaskTrack>,
    generation: u64,
}

impl MonitorTracker {
    pub fn new(
        root: PathBuf,
        cfg: &GuestConfig,
        activity: Arc<ActivityLog>,
        watcher_active: Arc<AtomicBool>,
    ) -> Self {
        Self {
            root,
            allowed_processes: cfg.allowed_process_names(),
            activity,
            watcher_active,
            settle_secs: cfg.settle_secs,
            stall_secs: cfg.stall_secs,
            write_threshold_bps: cfg.write_threshold_bps,
            sample_interval: Duration::from_millis(cfg.sample_interval_ms),
            max_list_entries: cfg.max_list_entries,
            max_scan_entries: cfg.max_scan_entries,
            max_scan_depth: cfg.max_scan_depth,
            tasks: HashMap::new(),
            generation: 0,
        }
    }

    fn walk(
        root: &Path,
        dir: &Path,
        rel_prefix: &Path,
        depth: usize,
        max_entries: usize,
        max_depth: usize,
        out: &mut ScanOutcome,
    ) {
        if out.truncated {
            return;
        }
        let reader = match fs::read_dir(dir) {
            Ok(reader) => reader,
            Err(_) => {
                out.truncated = true;
                return;
            }
        };
        for entry in reader {
            let entry = match entry {
                Ok(entry) => entry,
                Err(_) => {
                    out.truncated = true;
                    continue;
                }
            };
            if out.entries_seen >= max_entries {
                out.truncated = true;
                return;
            }
            out.entries_seen += 1;
            let file_name = entry.file_name();
            let name = file_name.to_string_lossy().into_owned();
            let file_type = match entry.file_type() {
                Ok(t) => t,
                Err(_) => {
                    out.truncated = true;
                    continue;
                }
            };
            if file_type.is_symlink() {
                continue;
            }
            let path = entry.path();
            let meta = match fs::symlink_metadata(&path) {
                Ok(m) => m,
                Err(_) => {
                    out.truncated = true;
                    continue;
                }
            };
            if is_reparse_attrs(&meta) {
                // 符号链接、目录联接、挂载点等一律不跟随。
                continue;
            }
            let rel = rel_prefix.join(&file_name);
            if meta.is_dir() {
                if let Some(stripped) = strip_marker_suffix(&name) {
                    if !stripped.is_empty() {
                        let parent = rel.parent().unwrap_or_else(|| Path::new(""));
                        let target_rel = parent.join(stripped);
                        let target_key = normalize_rel_key(&target_rel.to_string_lossy());
                        out.markers.insert(
                            target_key,
                            MarkerInfo {
                                target_rel,
                                target_name: stripped.to_string(),
                            },
                        );
                    }
                    // 下载器可能把占位目录命名为 xxx.xltd，不进入其中递归。
                    continue;
                }
                if depth >= max_depth {
                    out.truncated = true;
                    continue;
                }
                Self::walk(
                    root,
                    &path,
                    &rel,
                    depth + 1,
                    max_entries,
                    max_depth,
                    out,
                );
                if out.truncated {
                    return;
                }
            } else if meta.is_file() {
                if let Some(stripped) = strip_marker_suffix(&name) {
                    if !stripped.is_empty() {
                        let parent = rel.parent().unwrap_or_else(|| Path::new(""));
                        let target_rel = parent.join(stripped);
                        let target_key = normalize_rel_key(&target_rel.to_string_lossy());
                        out.markers.insert(
                            target_key,
                            MarkerInfo {
                                target_rel,
                                target_name: stripped.to_string(),
                            },
                        );
                    }
                    continue;
                }
                let modified_nanos = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map(|d| d.as_nanos())
                    .unwrap_or(0);
                out.files.push(ScannedFile {
                    rel,
                    name,
                    size: meta.len(),
                    modified_nanos,
                });
            }
        }
        let _ = root;
    }

    fn scan(&self) -> ScanOutcome {
        let mut out = ScanOutcome {
            files: Vec::new(),
            markers: HashMap::new(),
            truncated: false,
            entries_seen: 0,
        };
        Self::walk(
            &self.root,
            &self.root,
            Path::new(""),
            0,
            self.max_scan_entries,
            self.max_scan_depth,
            &mut out,
        );
        out
    }

    fn event_for(&self, key: &str, target_key: &str) -> Option<Instant> {
        let mut latest = self.activity.event_time(target_key);
        for suffix in MARKER_SUFFIXES {
            if let Some(t) = self.activity.event_time(&format!("{target_key}{suffix}")) {
                latest = Some(match latest {
                    Some(cur) if cur >= t => cur,
                    _ => t,
                });
            }
        }
        // key 本身是目标路径（用于兼容调用方直接传入目标键）。
        if let Some(t) = self.activity.event_time(key) {
            latest = Some(match latest {
                Some(cur) if cur >= t => cur,
                _ => t,
            });
        }
        latest
    }

    fn unique_remote_id(&self, used: &mut HashSet<String>) -> String {
        loop {
            let candidate = random_short_id("f");
            if !self
                .tasks
                .values()
                .any(|t| t.remote_id == candidate)
                && used.insert(candidate.clone())
            {
                return candidate;
            }
        }
    }

    /// 计算一次快照。仅在收到宿主机请求时调用；期间做一次 2 点进程 I/O 采样。
    pub fn compute(&mut self, allowed_processes_override: Option<&[String]>) -> ComputedMonitor {
        let proc_names: Vec<String> = match allowed_processes_override {
            Some(names) => names.to_vec(),
            None => self.allowed_processes.clone(),
        };
        let process_samples = sample_process_io(&proc_names, self.sample_interval);
        let scan = self.scan();
        let now = Instant::now();
        let now_unix_ms_value = now_unix_ms();
        let watcher_active = self.watcher_active.load(Ordering::SeqCst);
        let downloader_writing =
            process_samples.downloader_write_bps > self.write_threshold_bps;
        let io_unknown = process_samples.io_unknown_processes;
        let process_monitoring_configured = !proc_names.is_empty();
        let overflow = self.activity.last_overflow();
        let process_activity = downloader_writing || io_unknown > 0;
        self.generation = self.generation.wrapping_add(1);
        let generation = self.generation;

        let mut logical: HashMap<String, LogicalTask> = HashMap::new();
        for f in &scan.files {
            let key = normalize_rel_key(&f.rel.to_string_lossy());
            logical.insert(
                key,
                LogicalTask {
                    rel_path: f.rel.clone(),
                    name: f.name.clone(),
                    exists: true,
                    size_bytes: f.size,
                    modified_nanos: f.modified_nanos,
                    has_marker: false,
                },
            );
        }
        for (key, marker) in &scan.markers {
            logical
                .entry(key.clone())
                .and_modify(|t| t.has_marker = true)
                .or_insert_with(|| LogicalTask {
                    rel_path: marker.target_rel.clone(),
                    name: marker.target_name.clone(),
                    exists: false,
                    size_bytes: 0,
                    modified_nanos: 0,
                    has_marker: true,
                });
        }

        let mut used_ids = HashSet::new();
        let mut snapshot_tasks = Vec::new();
        let mut paths_by_id = HashMap::new();
        let mut stale_keys = Vec::new();

        for (key, task) in &logical {
            let stamp = FileStamp {
                exists: task.exists,
                size_bytes: task.size_bytes,
                modified_nanos: task.modified_nanos,
            };
            let event = self.event_for(key, key);
            let new_remote_id = if self.tasks.contains_key(key) {
                None
            } else {
                Some(self.unique_remote_id(&mut used_ids))
            };
            let track = match self.tasks.get_mut(key) {
                Some(track) => {
                    let stamp_changed = track.stamp != stamp;
                    let marker_changed = track.had_marker != task.has_marker;
                    let new_event = match event {
                        Some(t) if Some(t) != track.last_applied_event => Some(t),
                        _ => None,
                    };
                    let new_overflow = overflow.filter(|t| Some(*t) != track.last_applied_overflow);
                    if stamp_changed || marker_changed || new_event.is_some() {
                        track.completed = false;
                        if stamp_changed || marker_changed {
                            track.last_change = match new_event {
                                Some(t) if t > track.last_change => t.min(now),
                                _ => now,
                            };
                        } else if let Some(t) = new_event {
                            track.last_change = track.last_change.max(t).min(now);
                        }
                        if let Some(t) = event {
                            track.last_applied_event = Some(t);
                        }
                        track.stamp = stamp;
                        track.had_marker = task.has_marker;
                    }
                    if let Some(t) = new_overflow {
                        track.completed = false;
                        if t > track.last_change {
                            track.last_change = t.min(now);
                        }
                        track.last_applied_overflow = Some(t);
                    }
                    track
                }
                None => {
                    let remote_id = new_remote_id.expect("缺失任务在进入匹配前已分配短 ID");
                    self.tasks.insert(
                        key.clone(),
                        TaskTrack {
                            remote_id,
                            rel_path: task.rel_path.clone(),
                            stamp,
                            last_change: match (event, overflow) {
                                (Some(a), Some(b)) => a.max(b).min(now),
                                (Some(a), None) | (None, Some(a)) => a.min(now),
                                (None, None) => now,
                            },
                            last_applied_event: event,
                            last_applied_overflow: overflow,
                            completed: false,
                            had_marker: task.has_marker,
                            last_seen_generation: generation,
                        },
                    );
                    self.tasks.get_mut(key).expect("刚插入的任务必然存在")
                }
            };
            track.rel_path = task.rel_path.clone();
            track.last_seen_generation = generation;
            // 瞬时采样到进程仍在写/无法读取时，对尚未完工的任务重置静默计时；
            // 已完工任务不会因无关下载活动被反复回退。
            if process_activity && !track.completed && now > track.last_change {
                track.last_change = now;
            }
            let quiet = now.saturating_duration_since(track.last_change).as_secs();
            let (state, reason) = if task.has_marker {
                track.completed = false;
                (DownloadState::Downloading, TaskReason::ActiveMarker)
            } else if !watcher_active {
                track.completed = false;
                (DownloadState::Verifying, TaskReason::WatcherUnavailable)
            } else if scan.truncated {
                track.completed = false;
                (DownloadState::Verifying, TaskReason::ScanIncomplete)
            } else if !process_monitoring_configured {
                track.completed = false;
                (DownloadState::Verifying, TaskReason::ProcessMonitoringUnconfigured)
            } else if track.completed {
                (DownloadState::Complete, TaskReason::Settled)
            } else if downloader_writing {
                (DownloadState::Verifying, TaskReason::DownloaderWriting)
            } else if io_unknown > 0 {
                (DownloadState::Verifying, TaskReason::DownloaderIoUnknown)
            } else if quiet < self.settle_secs {
                (DownloadState::Downloading, TaskReason::RecentlyChanged)
            } else {
                track.completed = true;
                (DownloadState::Complete, TaskReason::Settled)
            };
            let stalled = state != DownloadState::Complete
                && quiet >= self.stall_secs
                && !downloader_writing
                && io_unknown == 0
                && matches!(
                    reason,
                    TaskReason::ActiveMarker | TaskReason::RecentlyChanged
                );
            let category = file_category(&task.name);
            let remote_task = RemoteTask {
                remote_id: track.remote_id.clone(),
                name: truncate_chars(&task.name, MAX_TASK_NAME_CHARS),
                state,
                exists: task.exists,
                has_active_marker: task.has_marker,
                size_bytes: task.size_bytes,
                category,
                quiet_secs: quiet,
                stalled,
                reason,
            };
            paths_by_id.insert(track.remote_id.clone(), task.rel_path.clone());
            snapshot_tasks.push((task.modified_nanos, remote_task));
        }

        if !scan.truncated {
            for (key, track) in &self.tasks {
                if !logical.contains_key(key) || track.last_seen_generation != generation {
                    stale_keys.push(key.clone());
                }
            }
            for key in stale_keys {
                self.tasks.remove(&key);
            }
        }

        let total_tasks = snapshot_tasks.len().min(u32::MAX as usize) as u32;
        snapshot_tasks.sort_by(|(mod_a, a), (mod_b, b)| {
            let rank = |s: DownloadState| match s {
                DownloadState::Downloading => 0u8,
                DownloadState::Verifying => 1,
                DownloadState::Complete => 2,
            };
            (
                rank(a.state),
                a.quiet_secs,
                std::cmp::Reverse(*mod_a),
                &a.remote_id,
            )
                .cmp(&(
                    rank(b.state),
                    b.quiet_secs,
                    std::cmp::Reverse(*mod_b),
                    &b.remote_id,
                ))
        });
        let mut snapshot_tasks: Vec<RemoteTask> =
            snapshot_tasks.into_iter().map(|(_, t)| t).collect();
        let truncated = scan.truncated || snapshot_tasks.len() > self.max_list_entries;
        if snapshot_tasks.len() > self.max_list_entries {
            snapshot_tasks.truncate(self.max_list_entries);
        }
        let snapshot = MonitorSnapshot {
            scanned_at_unix_ms: now_unix_ms_value,
            tasks: snapshot_tasks,
            processes: process_samples.processes,
            downloader_write_bps: process_samples.downloader_write_bps,
            downloader_read_bps: process_samples.downloader_read_bps,
            io_unknown_processes: io_unknown,
            watcher_active,
            settle_secs: self.settle_secs,
            total_tasks,
            truncated,
            scan_truncated: scan.truncated,
            process_monitoring_configured,
        };
        ComputedMonitor {
            snapshot,
            paths_by_id,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marker_suffixes_prefer_longest_match() {
        assert_eq!(strip_marker_suffix("movie.mp4.xltd.cfg"), Some("movie.mp4"));
        assert_eq!(strip_marker_suffix("movie.mp4.xltd"), Some("movie.mp4"));
        assert_eq!(strip_marker_suffix("movie.mp4.part"), Some("movie.mp4"));
        assert_eq!(strip_marker_suffix("archive.tar.gz"), None);
        assert_eq!(strip_marker_suffix("X.TD"), Some("X"));
        assert_eq!(strip_marker_suffix("foo.baiduyun.downloading"), Some("foo"));
    }
}
