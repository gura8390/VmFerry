//! 虚拟机端 Windows UI Automation 控件树观察与语义动作（无坐标点击）。

use std::ffi::c_void;

use serde::{Deserialize, Serialize};
use windows::core::BSTR;
use windows::Win32::Foundation::HWND;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
};
use windows::Win32::UI::Accessibility::{
    CUIAutomation, IUIAutomation, IUIAutomationElement, IUIAutomationExpandCollapsePattern,
    IUIAutomationInvokePattern, IUIAutomationRangeValuePattern, IUIAutomationScrollItemPattern,
    IUIAutomationSelectionItemPattern, IUIAutomationTogglePattern, IUIAutomationTreeWalker,
    IUIAutomationValuePattern, UIA_ExpandCollapsePatternId, UIA_InvokePatternId,
    UIA_RangeValuePatternId, UIA_ScrollItemPatternId, UIA_SelectionItemPatternId,
    UIA_TogglePatternId, UIA_ValuePatternId,
};
use windows_sys::Win32::System::Com::SAFEARRAY;
use windows_sys::Win32::System::Ole::{
    SafeArrayDestroy, SafeArrayGetDim, SafeArrayGetElement, SafeArrayGetLBound, SafeArrayGetUBound,
    SafeArrayGetVartype,
};
use windows_sys::Win32::System::Variant::VT_I4;

use crate::protocol::{
    ErrorCode, UiaAction, UiaNodeInfo, UiaRect, MAX_UIA_NODES, MAX_UIA_VALUE_BYTES, UIA_MAX_DEPTH,
};
use crate::sanitize::sanitize_untrusted_text;

const MAX_NAME_CHARS: usize = 200;
const MAX_CONTROL_TYPE_CHARS: usize = 64;
const MAX_AUTOMATION_ID_CHARS: usize = 128;
const MAX_VALUE_CHARS: usize = 512;

#[derive(Debug, Serialize, Deserialize)]
pub struct RawUiaNode {
    pub path: Vec<u32>,
    pub identity: UiaIdentity,
    pub info: UiaNodeInfo,
}

/// 控件在某一时刻的身份快照。路径只表示树中的位置；动作前必须核对身份，
/// 防止控件树插入/删除/重排后把动作施加到另一个控件上。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiaIdentity {
    pub control_type: String,
    pub name: String,
    pub automation_id: String,
    pub runtime_id: Option<Vec<i32>>,
}

fn element_runtime_id(element: &IUIAutomationElement) -> Option<Vec<i32>> {
    unsafe {
        let psa = element.GetRuntimeId().ok()?;
        if psa.is_null() {
            return None;
        }
        let psa = psa as *const SAFEARRAY;
        if SafeArrayGetDim(psa) != 1 {
            SafeArrayDestroy(psa);
            return None;
        }
        let mut variant_type = 0u16;
        if SafeArrayGetVartype(psa, &mut variant_type) < 0 || variant_type != VT_I4 {
            // 不按 i32 缓冲区读取未知类型的 SAFEARRAY，避免栈破坏/访问冲突。
            SafeArrayDestroy(psa);
            return None;
        }
        let mut lower: i32 = 0;
        let mut upper: i32 = 0;
        let bounds_ok = SafeArrayGetLBound(psa, 1, &mut lower) >= 0
            && SafeArrayGetUBound(psa, 1, &mut upper) >= 0;
        let mut ids = Vec::new();
        if bounds_ok && upper >= lower && (upper - lower) < 64 {
            for index in lower..=upper {
                let mut value: i32 = 0;
                let hr = SafeArrayGetElement(
                    psa,
                    &index,
                    &mut value as *mut i32 as *mut c_void,
                );
                if hr < 0 {
                    ids.clear();
                    break;
                }
                ids.push(value);
            }
        }
        SafeArrayDestroy(psa);
        if ids.is_empty() {
            None
        } else {
            Some(ids)
        }
    }
}

fn read_identity(element: &IUIAutomationElement) -> UiaIdentity {
    unsafe {
        UiaIdentity {
            control_type: sanitize_untrusted_text(
                &bstr_text(element.CurrentLocalizedControlType()),
                MAX_CONTROL_TYPE_CHARS,
            ),
            name: sanitize_untrusted_text(&bstr_text(element.CurrentName()), MAX_NAME_CHARS),
            automation_id: sanitize_untrusted_text(
                &bstr_text(element.CurrentAutomationId()),
                MAX_AUTOMATION_ID_CHARS,
            ),
            runtime_id: element_runtime_id(element),
        }
    }
}

fn identity_matches(expected: &UiaIdentity, actual: &UiaIdentity) -> bool {
    if let (Some(expected_id), Some(actual_id)) = (&expected.runtime_id, &actual.runtime_id) {
        return expected_id == actual_id;
    }
    expected.control_type == actual.control_type
        && expected.name == actual.name
        && expected.automation_id == actual.automation_id
}

fn clamp_rect(rect: windows::Win32::Foundation::RECT) -> UiaRect {
    let x = rect.left.clamp(-1_000_000, 1_000_000);
    let y = rect.top.clamp(-1_000_000, 1_000_000);
    let width = (i64::from(rect.right) - i64::from(rect.left)).clamp(0, 16_384) as u32;
    let height = (i64::from(rect.bottom) - i64::from(rect.top)).clamp(0, 16_384) as u32;
    UiaRect {
        x,
        y,
        width,
        height,
    }
}

fn bstr_text(value: Result<BSTR, windows::core::Error>) -> String {
    value.map(|s| s.to_string()).unwrap_or_default()
}

fn describe(element: &IUIAutomationElement, depth: u32, path: Vec<u32>) -> RawUiaNode {
    let (control_type, name, automation_id, value, enabled, offscreen, focused, focusable, bounds, actions) =
        unsafe {
            let control_type = sanitize_untrusted_text(
                &bstr_text(element.CurrentLocalizedControlType()),
                MAX_CONTROL_TYPE_CHARS,
            );
            let name = sanitize_untrusted_text(&bstr_text(element.CurrentName()), MAX_NAME_CHARS);
            let automation_id = sanitize_untrusted_text(
                &bstr_text(element.CurrentAutomationId()),
                MAX_AUTOMATION_ID_CHARS,
            );
            let enabled = element.CurrentIsEnabled().map(|b| b.as_bool()).unwrap_or(false);
            let offscreen = element.CurrentIsOffscreen().map(|b| b.as_bool()).unwrap_or(true);
            let focused = element
                .CurrentHasKeyboardFocus()
                .map(|b| b.as_bool())
                .unwrap_or(false);
            let focusable = element
                .CurrentIsKeyboardFocusable()
                .map(|b| b.as_bool())
                .unwrap_or(false);
            let bounds = element
                .CurrentBoundingRectangle()
                .map(clamp_rect)
                .unwrap_or(UiaRect {
                    x: 0,
                    y: 0,
                    width: 0,
                    height: 0,
                });
            let mut actions: Vec<String> = Vec::new();
            let mut value: Option<String> = None;
            if element
                .GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId)
                .is_ok()
            {
                actions.push("invoke".into());
            }
            let mut value_pattern_used = false;
            if let Ok(pattern) =
                element.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
            {
                value_pattern_used = true;
                let raw_value = bstr_text(pattern.CurrentValue());
                if !raw_value.is_empty() {
                    value = Some(sanitize_untrusted_text(&raw_value, MAX_VALUE_CHARS));
                }
                let read_only = pattern
                    .CurrentIsReadOnly()
                    .map(|b| b.as_bool())
                    .unwrap_or(true);
                if !read_only {
                    actions.push("set_value".into());
                }
            }
            if !value_pattern_used {
                if let Ok(pattern) = element
                    .GetCurrentPatternAs::<IUIAutomationRangeValuePattern>(UIA_RangeValuePatternId)
                {
                    if let Ok(v) = pattern.CurrentValue() {
                        if v.is_finite() {
                            value = Some(format!("{v}"));
                        }
                    }
                    let read_only = pattern
                        .CurrentIsReadOnly()
                        .map(|b| b.as_bool())
                        .unwrap_or(true);
                    if !read_only {
                        actions.push("set_value".into());
                    }
                }
            }
            if element
                .GetCurrentPatternAs::<IUIAutomationTogglePattern>(UIA_TogglePatternId)
                .is_ok()
            {
                actions.push("toggle".into());
            }
            if element
                .GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(
                    UIA_SelectionItemPatternId,
                )
                .is_ok()
            {
                actions.push("select".into());
            }
            if element
                .GetCurrentPatternAs::<IUIAutomationExpandCollapsePattern>(
                    UIA_ExpandCollapsePatternId,
                )
                .is_ok()
            {
                actions.push("expand".into());
                actions.push("collapse".into());
            }
            if element
                .GetCurrentPatternAs::<IUIAutomationScrollItemPattern>(UIA_ScrollItemPatternId)
                .is_ok()
            {
                actions.push("scroll_into_view".into());
            }
            if focusable {
                actions.push("focus".into());
            }
            (
                control_type,
                name,
                automation_id,
                value,
                enabled,
                offscreen,
                focused,
                focusable,
                bounds,
                actions,
            )
        };
    RawUiaNode {
        path,
        identity: UiaIdentity {
            control_type: control_type.clone(),
            name: name.clone(),
            automation_id: automation_id.clone(),
            runtime_id: element_runtime_id(element),
        },
        info: UiaNodeInfo {
            node_id: String::new(),
            depth,
            control_type,
            name,
            automation_id,
            value,
            enabled,
            offscreen,
            focused,
            focusable,
            bounds,
            actions,
        },
    }
}

fn visit_bfs(
    walker: &IUIAutomationTreeWalker,
    root: &IUIAutomationElement,
    max_nodes: usize,
    out: &mut Vec<RawUiaNode>,
    truncated: &mut bool,
) {
    let mut queue: std::collections::VecDeque<(IUIAutomationElement, u32, Vec<u32>)> =
        std::collections::VecDeque::new();
    queue.push_back((root.clone(), 0, Vec::new()));
    while let Some((parent, depth, parent_path)) = queue.pop_front() {
        let mut child = match unsafe { walker.GetFirstChildElement(&parent) } {
            Ok(child) => child,
            Err(_) => continue,
        };
        let mut index: u32 = 0;
        loop {
            if out.len() >= max_nodes {
                *truncated = true;
                return;
            }
            let mut path = parent_path.clone();
            path.push(index);
            out.push(describe(&child, depth, path.clone()));
            if (depth as usize) + 1 < UIA_MAX_DEPTH {
                queue.push_back((child.clone(), depth + 1, path));
            } else if unsafe { walker.GetFirstChildElement(&child) }.is_ok() {
                *truncated = true;
            }
            index = index.saturating_add(1);
            child = match unsafe { walker.GetNextSiblingElement(&child) } {
                Ok(next) => next,
                Err(_) => break,
            };
        }
    }
}

fn with_automation<T>(
    body: impl FnOnce(&IUIAutomation) -> Result<T, ErrorCode>,
) -> Result<T, ErrorCode> {
    unsafe {
        let init = CoInitializeEx(None, COINIT_MULTITHREADED);
        let automation: IUIAutomation = match CoCreateInstance(
            &CUIAutomation,
            None,
            CLSCTX_INPROC_SERVER,
        ) {
            Ok(automation) => automation,
            Err(_) => return Err(ErrorCode::UiaUnavailable),
        };
        let outcome = body(&automation);
        // COM 规则：必须在 CoUninitialize 之前释放所有接口引用，否则 Windows 10 UIA 会访问已卸载的 DLL。
        drop(automation);
        if init.is_ok() {
            CoUninitialize();
        }
        outcome
    }
}

pub fn tree(
    window_hwnd: usize,
    max_nodes: usize,
) -> Result<(Vec<RawUiaNode>, bool), ErrorCode> {
    if window_hwnd == 0 {
        return Err(ErrorCode::UiaUnavailable);
    }
    let max_nodes = max_nodes.clamp(1, MAX_UIA_NODES);
    with_automation(|automation| unsafe {
        let root = automation
            .ElementFromHandle(HWND(window_hwnd as *mut c_void))
            .map_err(|_| ErrorCode::UiaUnavailable)?;
        let walker = automation
            .ControlViewWalker()
            .map_err(|_| ErrorCode::UiaUnavailable)?;
        let mut out = Vec::new();
        let mut truncated = false;
        visit_bfs(&walker, &root, max_nodes, &mut out, &mut truncated);
        Ok((out, truncated))
    })
}

fn find_element(
    automation: &IUIAutomation,
    walker: &IUIAutomationTreeWalker,
    window_hwnd: usize,
    path: &[u32],
    expected: &UiaIdentity,
) -> Result<IUIAutomationElement, ErrorCode> {
    if path.is_empty() || path.len() > UIA_MAX_DEPTH {
        return Err(ErrorCode::UiaNodeNotFound);
    }
    unsafe {
        let mut element = automation
            .ElementFromHandle(HWND(window_hwnd as *mut c_void))
            .map_err(|_| ErrorCode::UiaNodeNotFound)?;
        for &index in path {
            let mut child = walker
                .GetFirstChildElement(&element)
                .map_err(|_| ErrorCode::UiaNodeNotFound)?;
            for _ in 0..index {
                child = walker
                    .GetNextSiblingElement(&child)
                    .map_err(|_| ErrorCode::UiaNodeNotFound)?;
            }
            element = child;
        }
        if !identity_matches(expected, &read_identity(&element)) {
            return Err(ErrorCode::UiaNodeNotFound);
        }
        Ok(element)
    }
}

pub fn perform_action(
    window_hwnd: usize,
    path: &[u32],
    identity: &UiaIdentity,
    action: UiaAction,
    value: Option<&str>,
) -> Result<(), ErrorCode> {
    if window_hwnd == 0 {
        return Err(ErrorCode::UiaNodeNotFound);
    }
    if action == UiaAction::SetValue
        && value.map(|v| v.len() > MAX_UIA_VALUE_BYTES).unwrap_or(true)
    {
        return Err(ErrorCode::BadRequest);
    }
    with_automation(|automation| unsafe {
        let walker = automation
            .ControlViewWalker()
            .map_err(|_| ErrorCode::UiaUnavailable)?;
        let element = find_element(automation, &walker, window_hwnd, path, identity)?;
        match action {
            UiaAction::Invoke => {
                let pattern = element
                    .GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId)
                    .map_err(|_| ErrorCode::UiaUnsupported)?;
                pattern.Invoke().map_err(|_| ErrorCode::UiaActionFailed)
            }
            UiaAction::SetValue => {
                let value = value.unwrap_or("");
                if let Ok(pattern) =
                    element.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
                {
                    let bstr = BSTR::from(value);
                    pattern
                        .SetValue(&bstr)
                        .map_err(|_| ErrorCode::UiaActionFailed)
                } else if let Ok(pattern) = element
                    .GetCurrentPatternAs::<IUIAutomationRangeValuePattern>(UIA_RangeValuePatternId)
                {
                    let number: f64 = value
                        .trim()
                        .parse()
                        .map_err(|_| ErrorCode::UiaActionFailed)?;
                    if !number.is_finite() {
                        return Err(ErrorCode::BadRequest);
                    }
                    pattern
                        .SetValue(number)
                        .map_err(|_| ErrorCode::UiaActionFailed)
                } else {
                    Err(ErrorCode::UiaUnsupported)
                }
            }
            UiaAction::Toggle => {
                let pattern = element
                    .GetCurrentPatternAs::<IUIAutomationTogglePattern>(UIA_TogglePatternId)
                    .map_err(|_| ErrorCode::UiaUnsupported)?;
                pattern.Toggle().map_err(|_| ErrorCode::UiaActionFailed)
            }
            UiaAction::Select => {
                let pattern = element
                    .GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(
                        UIA_SelectionItemPatternId,
                    )
                    .map_err(|_| ErrorCode::UiaUnsupported)?;
                pattern.Select().map_err(|_| ErrorCode::UiaActionFailed)
            }
            UiaAction::Expand => {
                let pattern = element
                    .GetCurrentPatternAs::<IUIAutomationExpandCollapsePattern>(
                        UIA_ExpandCollapsePatternId,
                    )
                    .map_err(|_| ErrorCode::UiaUnsupported)?;
                pattern.Expand().map_err(|_| ErrorCode::UiaActionFailed)
            }
            UiaAction::Collapse => {
                let pattern = element
                    .GetCurrentPatternAs::<IUIAutomationExpandCollapsePattern>(
                        UIA_ExpandCollapsePatternId,
                    )
                    .map_err(|_| ErrorCode::UiaUnsupported)?;
                pattern.Collapse().map_err(|_| ErrorCode::UiaActionFailed)
            }
            UiaAction::Focus => element.SetFocus().map_err(|_| ErrorCode::UiaActionFailed),
            UiaAction::ScrollIntoView => {
                let pattern = element
                    .GetCurrentPatternAs::<IUIAutomationScrollItemPattern>(
                        UIA_ScrollItemPatternId,
                    )
                    .map_err(|_| ErrorCode::UiaUnsupported)?;
                pattern
                    .ScrollIntoView()
                    .map_err(|_| ErrorCode::UiaActionFailed)
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity(name: &str, runtime: Option<Vec<i32>>) -> UiaIdentity {
        UiaIdentity {
            control_type: "button".into(),
            name: name.into(),
            automation_id: String::new(),
            runtime_id: runtime,
        }
    }

    #[test]
    fn identity_requires_runtime_id_when_both_sides_have_it() {
        assert!(identity_matches(
            &identity("A", Some(vec![1, 2])),
            &identity("B", Some(vec![1, 2]))
        ));
        assert!(!identity_matches(
            &identity("A", Some(vec![1, 2])),
            &identity("A", Some(vec![1, 3]))
        ));
        assert!(!identity_matches(
            &identity("A", None),
            &identity("B", None)
        ));
        assert!(identity_matches(&identity("A", None), &identity("A", None)));
        assert!(!identity_matches(
            &identity("A", Some(vec![1, 2])),
            &identity("B", None)
        ));
    }
}
