//! 虚拟机桌面输入注入：SendInput 鼠标、滚轮、拖拽、Unicode 文本与快捷键。
//! 所有坐标均为屏幕物理像素，调用方已完成帧范围/目标窗口校验。

use std::thread::sleep;
use std::time::Duration;

use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
    KEYEVENTF_KEYUP, KEYEVENTF_UNICODE, KEYBD_EVENT_FLAGS, MOUSEINPUT, MOUSEEVENTF_ABSOLUTE,
    MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN,
    MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP,
    MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL, MOUSE_EVENT_FLAGS, VIRTUAL_KEY,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, SetCursorPos, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
    SM_YVIRTUALSCREEN,
};

use crate::protocol::{ErrorCode, MouseButton};

fn sleep_ms(ms: u64) {
    if ms > 0 {
        sleep(Duration::from_millis(ms));
    }
}

fn send_inputs(inputs: &[INPUT]) -> Result<(), ErrorCode> {
    if inputs.is_empty() {
        return Ok(());
    }
    let sent = unsafe {
        SendInput(
            inputs.len() as u32,
            inputs.as_ptr(),
            std::mem::size_of::<INPUT>() as i32,
        )
    };
    if sent as usize == inputs.len() {
        Ok(())
    } else {
        Err(ErrorCode::InputFailed)
    }
}

fn mouse_input(dx: i32, dy: i32, mouse_data: u32, flags: MOUSE_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: mouse_data,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

fn key_input(vk: VIRTUAL_KEY, scan: u16, flags: KEYBD_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: scan,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

fn virtual_screen_bounds() -> (i32, i32, i32, i32) {
    unsafe {
        let x = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let y = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let width = GetSystemMetrics(SM_CXVIRTUALSCREEN);
        let height = GetSystemMetrics(SM_CYVIRTUALSCREEN);
        if width > 0 && height > 0 {
            (x, y, width, height)
        } else {
            (0, 0, 1, 1)
        }
    }
}

/// 把屏幕绝对像素坐标转换为 SendInput 的虚拟桌面归一化坐标（0..=65535）。
fn normalised_absolute(x: i32, y: i32) -> (i32, i32) {
    let (vx, vy, vw, vh) = virtual_screen_bounds();
    let nx = ((i64::from(x) - i64::from(vx)) * 65_535)
        / i64::from((vw - 1).max(1));
    let ny = ((i64::from(y) - i64::from(vy)) * 65_535)
        / i64::from((vh - 1).max(1));
    (nx.clamp(0, 65_535) as i32, ny.clamp(0, 65_535) as i32)
}

fn inject_move_abs(x: i32, y: i32) -> Result<(), ErrorCode> {
    let (nx, ny) = normalised_absolute(x, y);
    send_inputs(&[mouse_input(
        nx,
        ny,
        0,
        MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
    )])
}

fn move_cursor_abs(x: i32, y: i32) -> Result<(), ErrorCode> {
    inject_move_abs(x, y)?;
    // SendInput 绝对坐标是 0..65535 归一化值，回算可能有 1 像素取整误差；
    // 事件已注入后再用精确物理坐标校正，保证点击/拖拽落点与观察帧一致。
    if unsafe { SetCursorPos(x, y) } == 0 {
        return Err(ErrorCode::InputFailed);
    }
    Ok(())
}

fn button_flags(button: MouseButton) -> (MOUSE_EVENT_FLAGS, MOUSE_EVENT_FLAGS) {
    match button {
        MouseButton::Left => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP),
        MouseButton::Right => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP),
        MouseButton::Middle => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP),
    }
}

fn button_down(button: MouseButton) -> Result<(), ErrorCode> {
    let (down, _) = button_flags(button);
    send_inputs(&[mouse_input(0, 0, 0, down)])
}

fn button_up(button: MouseButton) -> Result<(), ErrorCode> {
    let (_, up) = button_flags(button);
    send_inputs(&[mouse_input(0, 0, 0, up)])
}

pub fn send_move(x: i32, y: i32) -> Result<(), ErrorCode> {
    move_cursor_abs(x, y)
}

pub fn send_click(x: i32, y: i32, button: MouseButton, count: u8) -> Result<(), ErrorCode> {
    move_cursor_abs(x, y)?;
    sleep_ms(18);
    for i in 0..count {
        button_down(button)?;
        sleep_ms(18);
        button_up(button)?;
        if i + 1 < count {
            sleep_ms(55);
        }
    }
    Ok(())
}

pub fn send_scroll(
    x: Option<i32>,
    y: Option<i32>,
    delta: i32,
    horizontal: bool,
) -> Result<(), ErrorCode> {
    if let (Some(x), Some(y)) = (x, y) {
        move_cursor_abs(x, y)?;
        sleep_ms(18);
    }
    // 协议约定：正数向上/向左，负数向下/向右。
    // Windows MOUSEEVENTF_HWHEEL 正值向右、负值向左，因此横向滚动需取反。
    let effective_delta = if horizontal {
        delta.saturating_neg()
    } else {
        delta
    };
    let data = (effective_delta.saturating_mul(120)) as u32;
    let flag = if horizontal {
        MOUSEEVENTF_HWHEEL
    } else {
        MOUSEEVENTF_WHEEL
    };
    send_inputs(&[mouse_input(0, 0, data, flag)])
}

pub fn send_drag(
    from_x: i32,
    from_y: i32,
    to_x: i32,
    to_y: i32,
    button: MouseButton,
    duration_ms: u64,
) -> Result<(), ErrorCode> {
    let duration_ms = duration_ms.min(crate::protocol::MAX_CONTROL_DRAG_MS);
    let steps = ((duration_ms / 15).max(4)).min(120) as i64;
    let step_sleep = duration_ms / steps as u64;
    move_cursor_abs(from_x, from_y)?;
    sleep_ms(20);
    button_down(button)?;
    let mut move_error: Option<ErrorCode> = None;
    for i in 1..=steps {
        let x = i64::from(from_x)
            + (i64::from(to_x) - i64::from(from_x)) * i / steps;
        let y = i64::from(from_y)
            + (i64::from(to_y) - i64::from(from_y)) * i / steps;
        // 按住鼠标键期间只发送真实鼠标移动事件，避免程序化 SetCursorPos 干扰目标窗口的按下/捕获状态。
        if let Err(code) = inject_move_abs(x as i32, y as i32) {
            move_error = Some(code);
            break;
        }
        sleep_ms(step_sleep);
    }
    // 无论移动是否失败都先尝试抬起按键，避免卡住鼠标。
    let up_result = button_up(button);
    if let Some(code) = move_error {
        return Err(code);
    }
    up_result?;
    let _ = unsafe { SetCursorPos(to_x, to_y) };
    Ok(())
}

fn key_press_pair(vk: u16, scan: u16, extended: bool) -> [INPUT; 2] {
    let mut down_flags: KEYBD_EVENT_FLAGS = 0;
    let mut up_flags: KEYBD_EVENT_FLAGS = KEYEVENTF_KEYUP;
    if extended {
        down_flags |= KEYEVENTF_EXTENDEDKEY;
        up_flags |= KEYEVENTF_EXTENDEDKEY;
    }
    [
        key_input(vk, scan, down_flags),
        key_input(vk, scan, up_flags),
    ]
}

fn flush_text_events(events: &mut Vec<INPUT>) -> Result<(), ErrorCode> {
    if events.is_empty() {
        return Ok(());
    }
    let result = send_inputs(events);
    events.clear();
    if result.is_ok() {
        sleep_ms(2);
    }
    result
}

/// 直接注入 Unicode 文本；换行映射为 Enter，制表符映射为 Tab。
pub fn send_text(text: &str) -> Result<(), ErrorCode> {
    let mut events: Vec<INPUT> = Vec::with_capacity(128);
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        let ch = chars[i];
        i += 1;
        if ch == '\r' {
            if chars.get(i) == Some(&'\n') {
                i += 1;
            }
            let pair = key_press_pair(0x0D, 0, false);
            events.extend(pair);
        } else if ch == '\n' {
            let pair = key_press_pair(0x0D, 0, false);
            events.extend(pair);
        } else if ch == '\t' {
            let pair = key_press_pair(0x09, 0, false);
            events.extend(pair);
        } else {
            let mut units = [0u16; 2];
            for unit in ch.encode_utf16(&mut units) {
                events.push(key_input(
                    0,
                    *unit,
                    KEYEVENTF_UNICODE,
                ));
                events.push(key_input(
                    0,
                    *unit,
                    KEYEVENTF_UNICODE | KEYEVENTF_KEYUP,
                ));
            }
        }
        if events.len() >= 64 {
            flush_text_events(&mut events)?;
        }
    }
    flush_text_events(&mut events)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct KeySpec {
    vk: u16,
    extended: bool,
    modifier: bool,
}

fn modifier_key(name: &str) -> Option<KeySpec> {
    Some(match name {
        "ctrl" | "control" => KeySpec {
            vk: 0x11,
            extended: false,
            modifier: true,
        },
        "shift" => KeySpec {
            vk: 0x10,
            extended: false,
            modifier: true,
        },
        "alt" | "menu" => KeySpec {
            vk: 0x12,
            extended: false,
            modifier: true,
        },
        "win" | "windows" | "meta" | "cmd" | "super" => KeySpec {
            vk: 0x5B,
            extended: true,
            modifier: true,
        },
        _ => return None,
    })
}

fn parse_key(name: &str) -> Option<KeySpec> {
    let lower = name.trim().to_ascii_lowercase();
    if let Some(spec) = modifier_key(&lower) {
        return Some(spec);
    }
    let spec = match lower.as_str() {
        "enter" | "return" => KeySpec {
            vk: 0x0D,
            extended: false,
            modifier: false,
        },
        "tab" => KeySpec {
            vk: 0x09,
            extended: false,
            modifier: false,
        },
        "esc" | "escape" => KeySpec {
            vk: 0x1B,
            extended: false,
            modifier: false,
        },
        "space" | "spacebar" => KeySpec {
            vk: 0x20,
            extended: false,
            modifier: false,
        },
        "backspace" | "back" => KeySpec {
            vk: 0x08,
            extended: false,
            modifier: false,
        },
        "delete" | "del" => KeySpec {
            vk: 0x2E,
            extended: true,
            modifier: false,
        },
        "insert" | "ins" => KeySpec {
            vk: 0x2D,
            extended: true,
            modifier: false,
        },
        "home" => KeySpec {
            vk: 0x24,
            extended: true,
            modifier: false,
        },
        "end" => KeySpec {
            vk: 0x23,
            extended: true,
            modifier: false,
        },
        "pageup" | "pgup" => KeySpec {
            vk: 0x21,
            extended: true,
            modifier: false,
        },
        "pagedown" | "pgdn" => KeySpec {
            vk: 0x22,
            extended: true,
            modifier: false,
        },
        "up" | "arrowup" => KeySpec {
            vk: 0x26,
            extended: true,
            modifier: false,
        },
        "down" | "arrowdown" => KeySpec {
            vk: 0x28,
            extended: true,
            modifier: false,
        },
        "left" | "arrowleft" => KeySpec {
            vk: 0x25,
            extended: true,
            modifier: false,
        },
        "right" | "arrowright" => KeySpec {
            vk: 0x27,
            extended: true,
            modifier: false,
        },
        "plus" | "equals" | "+" | "=" => KeySpec {
            vk: 0xBB,
            extended: false,
            modifier: false,
        },
        "minus" | "-" => KeySpec {
            vk: 0xBD,
            extended: false,
            modifier: false,
        },
        "comma" | "," => KeySpec {
            vk: 0xBC,
            extended: false,
            modifier: false,
        },
        "period" | "." => KeySpec {
            vk: 0xBE,
            extended: false,
            modifier: false,
        },
        "slash" | "/" => KeySpec {
            vk: 0xBF,
            extended: false,
            modifier: false,
        },
        "backslash" | "\\" => KeySpec {
            vk: 0xDC,
            extended: false,
            modifier: false,
        },
        "semicolon" | ";" => KeySpec {
            vk: 0xBA,
            extended: false,
            modifier: false,
        },
        "quote" | "'" => KeySpec {
            vk: 0xDE,
            extended: false,
            modifier: false,
        },
        "leftbracket" | "[" => KeySpec {
            vk: 0xDB,
            extended: false,
            modifier: false,
        },
        "rightbracket" | "]" => KeySpec {
            vk: 0xDD,
            extended: false,
            modifier: false,
        },
        "backtick" | "`" => KeySpec {
            vk: 0xC0,
            extended: false,
            modifier: false,
        },
        other => {
            let bytes = other.as_bytes();
            if bytes.len() == 1 {
                let b = bytes[0];
                if b.is_ascii_lowercase() {
                    KeySpec {
                        vk: (b.to_ascii_uppercase()) as u16,
                        extended: false,
                        modifier: false,
                    }
                } else if b.is_ascii_digit() {
                    KeySpec {
                        vk: b as u16,
                        extended: false,
                        modifier: false,
                    }
                } else {
                    return None;
                }
            } else if other.len() >= 2 && other.starts_with('f') {
                let n: u32 = other[1..].parse().ok()?;
                if !(1..=12).contains(&n) {
                    return None;
                }
                KeySpec {
                    vk: 0x70 + (n as u16 - 1),
                    extended: false,
                    modifier: false,
                }
            } else {
                return None;
            }
        }
    };
    Some(spec)
}

fn key_event(spec: KeySpec, up: bool) -> INPUT {
    let mut flags: KEYBD_EVENT_FLAGS = 0;
    if spec.extended {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    if up {
        flags |= KEYEVENTF_KEYUP;
    }
    key_input(spec.vk, 0, flags)
}

/// 单键（key）或快捷键（hotkey）。快捷键要求前面各项为修饰键、最后一项为主键。
pub fn send_key_combo(keys: &[String], require_modifier_combo: bool) -> Result<(), ErrorCode> {
    if keys.is_empty() || keys.len() > 4 {
        return Err(ErrorCode::InvalidKey);
    }
    let specs: Vec<KeySpec> = keys
        .iter()
        .map(|k| parse_key(k).ok_or(ErrorCode::InvalidKey))
        .collect::<Result<_, _>>()?;
    let last = *specs.last().ok_or(ErrorCode::InvalidKey)?;
    if last.modifier {
        return Err(ErrorCode::InvalidKey);
    }
    if require_modifier_combo {
        if specs.len() < 2 || !specs[..specs.len() - 1].iter().all(|s| s.modifier) {
            return Err(ErrorCode::InvalidKey);
        }
    } else if specs.len() != 1 {
        return Err(ErrorCode::InvalidKey);
    }
    let mut pressed: Vec<KeySpec> = Vec::new();
    let mut result = Ok(());
    for spec in &specs[..specs.len() - 1] {
        if let Err(e) = send_inputs(&[key_event(*spec, false)]) {
            result = Err(e);
            break;
        }
        pressed.push(*spec);
        sleep_ms(8);
    }
    if result.is_ok() {
        sleep_ms(12);
        if let Err(e) = send_inputs(&[key_event(last, false)]) {
            result = Err(e);
        } else {
            sleep_ms(22);
            pressed.push(last);
        }
    }
    for spec in pressed.iter().rev() {
        if send_inputs(&[key_event(*spec, true)]).is_err() {
            result = Err(ErrorCode::InputFailed);
        }
        sleep_ms(6);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_names_parse_with_expected_extended_flags() {
        assert_eq!(parse_key("a").unwrap().vk, 0x41);
        assert_eq!(parse_key("0").unwrap().vk, 0x30);
        let enter = parse_key("enter").unwrap();
        assert!(!enter.extended && !enter.modifier && enter.vk == 0x0D);
        let left = parse_key("left").unwrap();
        assert!(left.extended && left.vk == 0x25);
        let f12 = parse_key("f12").unwrap();
        assert_eq!(f12.vk, 0x7B);
        assert!(parse_key("ctrl").unwrap().modifier);
        assert!(parse_key("not-a-key").is_none());
        assert!(parse_key("f13").is_none());
        assert!(parse_key("").is_none());
    }

    #[test]
    fn normalised_absolute_coordinates_stay_in_range() {
        let (nx, ny) = normalised_absolute(0, 0);
        assert!((0..=65_535).contains(&nx) && (0..=65_535).contains(&ny));
        let (nx, ny) = normalised_absolute(-100_000, 100_000);
        assert!((0..=65_535).contains(&nx) && (0..=65_535).contains(&ny));
    }
}
