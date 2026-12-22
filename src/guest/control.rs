//! 虚拟机端桌面控制引擎：不设应用/窗口白名单，任意可见窗口与桌面均可操作。
//! 通过观察帧 (`frame_id`) 绑定坐标空间，保证动作落到观察时的屏幕/窗口位置。

use std::collections::HashMap;
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::config::GuestConfig;
use crate::protocol::{
    validate_clipboard_set, validate_shell_args, validate_uia_act, ActOutcome, ControlInfo,
    ControlStep, ControlWindowInfo, ErrorCode, MonitorInfo, ObserveMeta, ShellOutput, UiaAction,
    UiaNodeInfo, DEFAULT_SHELL_TIMEOUT_MS, MAX_CONTROL_FRAMES, MAX_CONTROL_SECONDS,
    MAX_CONTROL_STEPS, MAX_CONTROL_TEXT_BYTES, MAX_UIA_NODES, MAX_UIA_NODES_REGISTRY,
    UIA_NODE_TTL_SECS,
};
use crate::sanitize::{is_valid_short_id, random_short_id};
use crate::win::desktop::{self, CaptureImage, WindowGeometry};
use crate::win::{clipboard, input, uia};
use super::uia_worker;

const CONTROL_FRAME_TTL: Duration = Duration::from_secs(crate::protocol::CONTROL_FRAME_TTL_SECS);
const WINDOW_TOKEN_TTL: Duration = Duration::from_secs(crate::protocol::CONTROL_FRAME_TTL_SECS);
const UIA_NODE_TTL: Duration = Duration::from_secs(UIA_NODE_TTL_SECS);
const WINDOW_TOKEN_LIMIT: usize = 1024;
const CREATE_NEW_PROCESS_GROUP_FLAG: u32 = 0x0000_0200;

pub struct ControlObservation {
    pub png: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub meta: ObserveMeta,
}

#[derive(Debug, Clone)]
struct WindowTokenEntry {
    token: String,
    last_seen: Instant,
}

#[derive(Debug, Default)]
struct WindowRegistry {
    by_key: HashMap<(usize, u32), WindowTokenEntry>,
    by_token: HashMap<String, (usize, u32)>,
}

impl WindowRegistry {
    fn rebuild_reverse(&mut self) {
        self.by_token = self
            .by_key
            .iter()
            .map(|(key, entry)| (entry.token.clone(), *key))
            .collect();
    }

    fn prune(&mut self, now: Instant) {
        self.by_key
            .retain(|_, entry| now.saturating_duration_since(entry.last_seen) < WINDOW_TOKEN_TTL);
        self.rebuild_reverse();
        while self.by_key.len() >= WINDOW_TOKEN_LIMIT {
            let oldest = self
                .by_key
                .iter()
                .min_by_key(|(_, entry)| entry.last_seen)
                .map(|(key, _)| *key);
            match oldest {
                Some(key) => {
                    self.by_key.remove(&key);
                }
                None => break,
            }
        }
        self.rebuild_reverse();
    }

    fn token_for(&mut self, key: (usize, u32), now: Instant) -> String {
        if let Some(entry) = self.by_key.get_mut(&key) {
            entry.last_seen = now;
            return entry.token.clone();
        }
        let token = loop {
            let candidate = random_short_id("w");
            if !self.by_token.contains_key(&candidate) {
                break candidate;
            }
        };
        self.by_key.insert(
            key,
            WindowTokenEntry {
                token: token.clone(),
                last_seen: now,
            },
        );
        self.by_token.insert(token.clone(), key);
        token
    }

    fn resolve(&self, token: &str) -> Option<(usize, u32)> {
        self.by_token.get(token).copied()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FrameWindow {
    hwnd: usize,
    pid: u32,
    geometry: WindowGeometry,
}

#[derive(Debug, Clone)]
struct FrameEntry {
    window: Option<FrameWindow>,
    origin_x: i32,
    origin_y: i32,
    width: u32,
    height: u32,
    last_used: Instant,
}

#[derive(Debug, Default)]
struct FrameRegistry {
    frames: HashMap<String, FrameEntry>,
}

impl FrameRegistry {
    fn prune(&mut self, now: Instant) {
        self.frames
            .retain(|_, frame| now.saturating_duration_since(frame.last_used) < CONTROL_FRAME_TTL);
    }

    fn insert(&mut self, entry: FrameEntry, now: Instant) -> String {
        self.prune(now);
        while self.frames.len() >= MAX_CONTROL_FRAMES {
            let oldest = self
                .frames
                .iter()
                .min_by_key(|(_, frame)| frame.last_used)
                .map(|(token, _)| token.clone());
            match oldest {
                Some(token) => {
                    self.frames.remove(&token);
                }
                None => break,
            }
        }
        let token = loop {
            let candidate = random_short_id("v");
            if !self.frames.contains_key(&candidate) {
                break candidate;
            }
        };
        self.frames.insert(token.clone(), entry);
        token
    }
}

#[derive(Debug, Clone)]
struct UiaTarget {
    window_hwnd: usize,
    window_pid: u32,
    path: Vec<u32>,
    identity: uia::UiaIdentity,
}

#[derive(Debug, Clone)]
struct UiaEntry {
    target: UiaTarget,
    last_used: Instant,
}

#[derive(Debug, Default)]
struct UiaRegistry {
    nodes: HashMap<String, UiaEntry>,
}

impl UiaRegistry {
    fn prune(&mut self, now: Instant) {
        self.nodes
            .retain(|_, entry| now.saturating_duration_since(entry.last_used) < UIA_NODE_TTL);
        while self.nodes.len() > MAX_UIA_NODES_REGISTRY {
            let oldest = self
                .nodes
                .iter()
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(token, _)| token.clone());
            match oldest {
                Some(token) => {
                    self.nodes.remove(&token);
                }
                None => break,
            }
        }
    }
}

pub struct ControlEngine {
    enabled: bool,
    max_windows: usize,
    max_pixels: u64,
    max_bytes: u64,
    windows: Mutex<WindowRegistry>,
    frames: Mutex<FrameRegistry>,
    uia: Mutex<UiaRegistry>,
    /// 串行化全部控制观察、输入与启动动作，避免多个请求交错操作鼠标键盘。
    input_lock: Mutex<()>,
    /// 串行化命令执行，避免并发 shell 占用过多虚拟机资源。
    shell_lock: Mutex<()>,
}

impl ControlEngine {
    pub fn new(cfg: &GuestConfig) -> Self {
        Self {
            enabled: cfg.control.enabled,
            max_windows: cfg.max_windows,
            max_pixels: cfg.max_screenshot_pixels,
            max_bytes: cfg.max_screenshot_bytes,
            windows: Mutex::new(WindowRegistry::default()),
            frames: Mutex::new(FrameRegistry::default()),
            uia: Mutex::new(UiaRegistry::default()),
            input_lock: Mutex::new(()),
            shell_lock: Mutex::new(()),
        }
    }

    fn ensure_enabled(&self) -> Result<(), ErrorCode> {
        if self.enabled {
            Ok(())
        } else {
            Err(ErrorCode::ControlDisabled)
        }
    }

    pub fn info(&self) -> ControlInfo {
        let (screen_width, screen_height) = if self.enabled {
            desktop::primary_screen_size()
        } else {
            (0, 0)
        };
        let mut monitors: Vec<MonitorInfo> = Vec::new();
        let (mut virtual_x, mut virtual_y, mut virtual_width, mut virtual_height) =
            (0i32, 0i32, 0u32, 0u32);
        if self.enabled {
            let raw = desktop::enumerate_monitors();
            if raw.is_empty() && screen_width > 0 && screen_height > 0 {
                monitors.push(MonitorInfo {
                    x: 0,
                    y: 0,
                    width: screen_width,
                    height: screen_height,
                    primary: true,
                });
            } else {
                for monitor in raw {
                    monitors.push(MonitorInfo {
                        x: monitor.x,
                        y: monitor.y,
                        width: monitor.width,
                        height: monitor.height,
                        primary: monitor.primary,
                    });
                }
            }
            let bounds = desktop::virtual_screen_bounds();
            if bounds.2 > 0 && bounds.3 > 0 {
                virtual_x = bounds.0;
                virtual_y = bounds.1;
                virtual_width = bounds.2;
                virtual_height = bounds.3;
            } else if screen_width > 0 && screen_height > 0 {
                virtual_width = screen_width;
                virtual_height = screen_height;
            }
        }
        ControlInfo {
            enabled: self.enabled,
            screen_width,
            screen_height,
            max_steps: MAX_CONTROL_STEPS as u32,
            max_seconds: MAX_CONTROL_SECONDS,
            max_text_bytes: MAX_CONTROL_TEXT_BYTES as u32,
            monitors,
            virtual_screen_x: virtual_x,
            virtual_screen_y: virtual_y,
            virtual_screen_width: virtual_width,
            virtual_screen_height: virtual_height,
            frame_ttl_secs: crate::protocol::CONTROL_FRAME_TTL_SECS,
            max_frames: MAX_CONTROL_FRAMES as u32,
            max_uia_nodes: MAX_UIA_NODES as u32,
        }
    }

    pub fn windows(&self) -> Result<Vec<ControlWindowInfo>, ErrorCode> {
        let _guard = self.input_lock.lock().map_err(|_| ErrorCode::Internal)?;
        self.ensure_enabled()?;
        let raw = desktop::list_all_windows(self.max_windows, std::process::id());
        let now = Instant::now();
        let mut registry = self.windows.lock().map_err(|_| ErrorCode::Internal)?;
        registry.prune(now);
        let mut windows = Vec::with_capacity(raw.len());
        for window in raw {
            let token = registry.token_for((window.hwnd, window.pid), now);
            windows.push(ControlWindowInfo {
                window_id: token,
                x: window.x,
                y: window.y,
                width: window.width,
                height: window.height,
                pid: window.pid,
                minimized: window.minimized,
                foreground: window.foreground,
            });
        }
        Ok(windows)
    }

    pub fn observe(&self, window_id: Option<&str>) -> Result<ControlObservation, ErrorCode> {
        let _guard = self.input_lock.lock().map_err(|_| ErrorCode::Internal)?;
        self.ensure_enabled()?;
        let now = Instant::now();
        let (screen_width, screen_height) = desktop::primary_screen_size();
        if screen_width == 0 || screen_height == 0 {
            return Err(ErrorCode::DesktopUnavailable);
        }
        let (target_key, image, frame_window): (
            Option<(usize, u32)>,
            CaptureImage,
            Option<FrameWindow>,
        ) = match window_id {
            None => {
                let image =
                    desktop::capture_virtual_screen_png(true, self.max_pixels, self.max_bytes)?;
                (None, image, None)
            }
            Some(token) => {
                if !is_valid_short_id(token, "w") {
                    return Err(ErrorCode::BadRequest);
                }
                let key = {
                    let registry = self.windows.lock().map_err(|_| ErrorCode::Internal)?;
                    registry.resolve(token).ok_or(ErrorCode::WindowNotFound)?
                };
                let image = desktop::capture_window_png_raw(
                    key.0,
                    key.1,
                    true,
                    self.max_pixels,
                    self.max_bytes,
                )?;
                {
                    let mut registry = self.windows.lock().map_err(|_| ErrorCode::Internal)?;
                    let _ = registry.token_for(key, Instant::now());
                }
                let frame_window = FrameWindow {
                    hwnd: key.0,
                    pid: key.1,
                    geometry: WindowGeometry {
                        x: image.origin_x,
                        y: image.origin_y,
                        width: image.width,
                        height: image.height,
                        minimized: false,
                    },
                };
                (Some(key), image, Some(frame_window))
            }
        };
        let _ = target_key;
        let frame_id = {
            let mut frames = self.frames.lock().map_err(|_| ErrorCode::Internal)?;
            frames.insert(
                FrameEntry {
                    window: frame_window,
                    origin_x: image.origin_x,
                    origin_y: image.origin_y,
                    width: image.width,
                    height: image.height,
                    last_used: now,
                },
                now,
            )
        };
        let meta = ObserveMeta {
            frame_id,
            window_id: window_id.map(|s| s.to_string()),
            origin_x: image.origin_x,
            origin_y: image.origin_y,
            screen_width: if window_id.is_some() {
                screen_width
            } else {
                image.width
            },
            screen_height: if window_id.is_some() {
                screen_height
            } else {
                image.height
            },
            cursor_x: image.cursor_x,
            cursor_y: image.cursor_y,
            cursor_visible: image.cursor_visible,
        };
        Ok(ControlObservation {
            png: image.png,
            width: image.width,
            height: image.height,
            meta,
        })
    }

    fn verify_geometry(window: &FrameWindow) -> Result<(), ErrorCode> {
        let Some(current) = desktop::window_geometry(window.hwnd, window.pid) else {
            return Err(ErrorCode::FrameExpired);
        };
        if current.minimized || current != window.geometry {
            return Err(ErrorCode::FrameExpired);
        }
        Ok(())
    }

    fn ensure_window_for_input(window: &FrameWindow, focus: bool) -> Result<(), ErrorCode> {
        Self::verify_geometry(window)?;
        if focus && !desktop::is_foreground(window.hwnd) {
            if !desktop::focus_window(window.hwnd) {
                return Err(ErrorCode::FocusFailed);
            }
            // 置前后再次确认窗口未移动、未改变大小，且焦点确实在目标窗口。
            Self::verify_geometry(window)?;
            if !desktop::is_foreground(window.hwnd) {
                return Err(ErrorCode::FocusFailed);
            }
        }
        Ok(())
    }

    fn fail_outcome(applied_steps: u32, total_steps: u32, failed_step: u32, code: ErrorCode) -> ActOutcome {
        ActOutcome {
            completed: false,
            applied_steps,
            total_steps,
            failed_step: Some(failed_step),
            error_code: Some(code),
        }
    }

    pub fn act(&self, frame_id: &str, steps: &[ControlStep]) -> Result<ActOutcome, ErrorCode> {
        self.ensure_enabled()?;
        if !is_valid_short_id(frame_id, "v") {
            return Err(ErrorCode::BadRequest);
        }
        crate::protocol::validate_control_steps(steps).map_err(|_| ErrorCode::BadRequest)?;
        let _guard = self.input_lock.lock().map_err(|_| ErrorCode::Internal)?;
        let frame = {
            let mut frames = self.frames.lock().map_err(|_| ErrorCode::Internal)?;
            let now = Instant::now();
            frames.prune(now);
            let frame = frames
                .frames
                .get(frame_id)
                .cloned()
                .ok_or(ErrorCode::FrameExpired)?;
            if let Some(entry) = frames.frames.get_mut(frame_id) {
                entry.last_used = now;
            }
            frame
        };
        let total = steps.len() as u32;
        let has_input = steps.iter().any(|s| !matches!(s, ControlStep::Wait { .. }));
        // 带窗口的帧：若整批含输入/Focus，先把目标窗口切到前台一次。
        if has_input {
            if let Some(window) = &frame.window {
                if let Err(code) = Self::ensure_window_for_input(window, true) {
                    return Ok(Self::fail_outcome(0, total, 0, code));
                }
            }
        }
        let mut applied: u32 = 0;
        for (index, step) in steps.iter().enumerate() {
            let index_u32 = index as u32;
            let needs_target = !matches!(step, ControlStep::Wait { .. });
            if needs_target {
                if let Some(window) = &frame.window {
                    match step {
                        ControlStep::Focus => {
                            if let Err(code) = Self::ensure_window_for_input(window, true) {
                                return Ok(Self::fail_outcome(applied, total, index_u32, code));
                            }
                        }
                        _ => {
                            if let Err(code) = Self::verify_geometry(window) {
                                return Ok(Self::fail_outcome(applied, total, index_u32, code));
                            }
                            if !desktop::is_foreground(window.hwnd) {
                                return Ok(Self::fail_outcome(
                                    applied,
                                    total,
                                    index_u32,
                                    ErrorCode::ForegroundChanged,
                                ));
                            }
                        }
                    }
                }
            }
            match Self::execute_step(step, &frame) {
                Ok(()) => applied += 1,
                Err(code) => {
                    return Ok(Self::fail_outcome(applied, total, index_u32, code));
                }
            }
        }
        Ok(ActOutcome {
            completed: true,
            applied_steps: total,
            total_steps: total,
            failed_step: None,
            error_code: None,
        })
    }

    fn map_point(frame: &FrameEntry, x: i32, y: i32) -> Result<(i32, i32), ErrorCode> {
        if x < 0 || y < 0 || x >= frame.width as i32 || y >= frame.height as i32 {
            return Err(ErrorCode::OutOfBounds);
        }
        let abs_x = frame.origin_x.checked_add(x).ok_or(ErrorCode::OutOfBounds)?;
        let abs_y = frame.origin_y.checked_add(y).ok_or(ErrorCode::OutOfBounds)?;
        Ok((abs_x, abs_y))
    }

    fn execute_step(step: &ControlStep, frame: &FrameEntry) -> Result<(), ErrorCode> {
        match step {
            ControlStep::Click {
                x,
                y,
                button,
                count,
            } => {
                let (ax, ay) = Self::map_point(frame, *x, *y)?;
                input::send_click(ax, ay, *button, *count)
            }
            ControlStep::Move { x, y } => {
                let (ax, ay) = Self::map_point(frame, *x, *y)?;
                input::send_move(ax, ay)
            }
            ControlStep::Drag {
                from_x,
                from_y,
                to_x,
                to_y,
                button,
                duration_ms,
            } => {
                let (fx, fy) = Self::map_point(frame, *from_x, *from_y)?;
                let (tx, ty) = Self::map_point(frame, *to_x, *to_y)?;
                input::send_drag(fx, fy, tx, ty, *button, *duration_ms)
            }
            ControlStep::Scroll {
                delta,
                horizontal,
                x,
                y,
            } => {
                let point = match (x, y) {
                    (Some(x), Some(y)) => Some(Self::map_point(frame, *x, *y)?),
                    (None, None) => {
                        if frame.window.is_some() {
                            // 窗口帧省略坐标时只允许滚轮落在该窗口画面范围内，避免滚到别的窗口。
                            let (cx, cy) = desktop::cursor_screen_position()
                                .ok_or(ErrorCode::InputFailed)?;
                            let rx = cx.checked_sub(frame.origin_x).ok_or(ErrorCode::OutOfBounds)?;
                            let ry = cy.checked_sub(frame.origin_y).ok_or(ErrorCode::OutOfBounds)?;
                            if rx < 0
                                || ry < 0
                                || rx >= frame.width as i32
                                || ry >= frame.height as i32
                            {
                                return Err(ErrorCode::OutOfBounds);
                            }
                            Some((cx, cy))
                        } else {
                            None
                        }
                    }
                    _ => return Err(ErrorCode::BadRequest),
                };
                input::send_scroll(
                    point.map(|p| p.0),
                    point.map(|p| p.1),
                    *delta,
                    *horizontal,
                )
            }
            ControlStep::Type { text } => input::send_text(text),
            ControlStep::Key { key } => input::send_key_combo(&[key.clone()], false),
            ControlStep::Hotkey { keys } => input::send_key_combo(keys, true),
            ControlStep::Wait { ms } => {
                std::thread::sleep(Duration::from_millis(*ms));
                Ok(())
            }
            ControlStep::Focus => {
                let Some(window) = &frame.window else {
                    return Err(ErrorCode::BadRequest);
                };
                Self::ensure_window_for_input(window, true)
            }
        }
    }

    pub fn launch(
        &self,
        program: &str,
        args: &[String],
        working_dir: Option<&str>,
    ) -> Result<u32, ErrorCode> {
        self.ensure_enabled()?;
        crate::protocol::validate_launch_args(program, args, working_dir)
            .map_err(|_| ErrorCode::BadRequest)?;
        let _guard = self.input_lock.lock().map_err(|_| ErrorCode::Internal)?;
        let mut command = Command::new(program);
        command
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NEW_PROCESS_GROUP_FLAG);
        if let Some(dir) = working_dir {
            command.current_dir(Path::new(dir));
        } else if let Some(profile) = std::env::var_os("USERPROFILE") {
            let profile_path = Path::new(&profile);
            if profile_path.is_dir() {
                command.current_dir(profile_path);
            }
        }
        let child = command.spawn().map_err(|_| ErrorCode::LaunchFailed)?;
        Ok(child.id())
    }

    pub fn uia_tree(
        &self,
        window_id: &str,
        max_nodes: Option<u32>,
    ) -> Result<(Vec<UiaNodeInfo>, bool, [i32; 2]), ErrorCode> {
        self.ensure_enabled()?;
        if !is_valid_short_id(window_id, "w") {
            return Err(ErrorCode::BadRequest);
        }
        let max_nodes = match max_nodes {
            Some(n) if (1..=MAX_UIA_NODES as u32).contains(&n) => n as usize,
            Some(_) => return Err(ErrorCode::BadRequest),
            None => 80,
        };
        let _guard = self.input_lock.lock().map_err(|_| ErrorCode::Internal)?;
        let now = Instant::now();
        let key = {
            let registry = self.windows.lock().map_err(|_| ErrorCode::Internal)?;
            registry.resolve(window_id).ok_or(ErrorCode::WindowNotFound)?
        };
        let Some(geom) = desktop::window_geometry(key.0, key.1) else {
            return Err(ErrorCode::WindowNotFound);
        };
        let window_origin = [geom.x, geom.y];
        {
            let mut registry = self.windows.lock().map_err(|_| ErrorCode::Internal)?;
            let _ = registry.token_for(key, now);
        }
        let (raw_nodes, truncated) = uia_worker::tree(key.0, max_nodes)?;
        let mut registry = self.uia.lock().map_err(|_| ErrorCode::Internal)?;
        registry.prune(now);
        registry.nodes.clear();
        let mut nodes = Vec::with_capacity(raw_nodes.len());
        for mut raw in raw_nodes {
            let token = loop {
                let candidate = random_short_id("u");
                if !registry.nodes.contains_key(&candidate) {
                    break candidate;
                }
            };
            raw.info.node_id = token.clone();
            registry.nodes.insert(
                token,
                UiaEntry {
                        target: UiaTarget {
                            window_hwnd: key.0,
                            window_pid: key.1,
                            path: raw.path,
                            identity: raw.identity,
                        },
                    last_used: now,
                },
            );
            nodes.push(raw.info);
        }
        Ok((nodes, truncated, window_origin))
    }

    pub fn uia_act(
        &self,
        node_id: &str,
        operation: UiaAction,
        value: Option<&str>,
    ) -> Result<(), ErrorCode> {
        self.ensure_enabled()?;
        if !is_valid_short_id(node_id, "u") {
            return Err(ErrorCode::BadRequest);
        }
        validate_uia_act(operation, value).map_err(|_| ErrorCode::BadRequest)?;
        let _guard = self.input_lock.lock().map_err(|_| ErrorCode::Internal)?;
        let now = Instant::now();
        let target = {
            let mut registry = self.uia.lock().map_err(|_| ErrorCode::Internal)?;
            registry.prune(now);
            registry
                .nodes
                .get(node_id)
                .map(|entry| entry.target.clone())
                .ok_or(ErrorCode::UiaNodeNotFound)?
        };
        if desktop::window_geometry(target.window_hwnd, target.window_pid).is_none() {
            return Err(ErrorCode::UiaNodeNotFound);
        }
        uia_worker::perform_action(
            target.window_hwnd,
            &target.path,
            &target.identity,
            operation,
            value,
        )?;
        let mut registry = self.uia.lock().map_err(|_| ErrorCode::Internal)?;
        if let Some(entry) = registry.nodes.get_mut(node_id) {
            entry.last_used = now;
        }
        Ok(())
    }

    pub fn shell(
        &self,
        command: &str,
        working_dir: Option<&str>,
        timeout_ms: Option<u32>,
    ) -> Result<ShellOutput, ErrorCode> {
        self.ensure_enabled()?;
        validate_shell_args(command, working_dir, timeout_ms).map_err(|_| ErrorCode::BadRequest)?;
        let _guard = self.shell_lock.lock().map_err(|_| ErrorCode::Internal)?;
        let timeout = timeout_ms.unwrap_or(DEFAULT_SHELL_TIMEOUT_MS);
        crate::guest::shell::run_shell(command, working_dir, Some(timeout))
    }

    pub fn clipboard_get(&self) -> Result<(String, bool), ErrorCode> {
        self.ensure_enabled()?;
        let _guard = self.input_lock.lock().map_err(|_| ErrorCode::Internal)?;
        let text = clipboard::get_text()?;
        Ok((text.text, text.truncated))
    }

    pub fn clipboard_set(&self, text: &str) -> Result<u32, ErrorCode> {
        self.ensure_enabled()?;
        validate_clipboard_set(text).map_err(|_| ErrorCode::BadRequest)?;
        let _guard = self.input_lock.lock().map_err(|_| ErrorCode::Internal)?;
        clipboard::set_text(text)
    }
}
