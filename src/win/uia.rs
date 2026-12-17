//! 虚拟机端 Windows UI Automation 控件树观察与语义动作（无坐标点击）。

use std::ffi::c_void;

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

use crate::protocol::{
    ErrorCode, UiaAction, UiaNodeInfo, UiaRect, MAX_UIA_NODES, MAX_UIA_VALUE_BYTES, UIA_MAX_DEPTH,
};
use crate::sanitize::sanitize_untrusted_text;

const MAX_NAME_CHARS: usize = 200;
const MAX_CONTROL_TYPE_CHARS: usize = 64;
const MAX_AUTOMATION_ID_CHARS: usize = 128;
const MAX_VALUE_CHARS: usize = 512;

pub struct RawUiaNode {
    pub path: Vec<u32>,
    pub info: UiaNodeInfo,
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

fn visit_children(
    walker: &IUIAutomationTreeWalker,
    parent: &IUIAutomationElement,
    depth: u32,
    path: &mut Vec<u32>,
    max_nodes: usize,
    out: &mut Vec<RawUiaNode>,
    truncated: &mut bool,
) {
    let mut child = match unsafe { walker.GetFirstChildElement(parent) } {
        Ok(child) => child,
        Err(_) => return,
    };
    let mut index: u32 = 0;
    loop {
        if out.len() >= max_nodes {
            *truncated = true;
            return;
        }
        path.push(index);
        out.push(describe(&child, depth, path.clone()));
        if (depth as usize) + 1 < UIA_MAX_DEPTH {
            visit_children(walker, &child, depth + 1, path, max_nodes, out, truncated);
            if out.len() >= max_nodes {
                path.pop();
                return;
            }
        } else if unsafe { walker.GetFirstChildElement(&child) }.is_ok() {
            *truncated = true;
        }
        path.pop();
        index = index.saturating_add(1);
        child = match unsafe { walker.GetNextSiblingElement(&child) } {
            Ok(next) => next,
            Err(_) => break,
        };
    }
}

fn with_automation<T>(
    body: impl FnOnce(&IUIAutomation) -> Result<T, ErrorCode>,
) -> Result<T, ErrorCode> {
    unsafe {
        let init = CoInitializeEx(None, COINIT_MULTITHREADED);
        let automation: IUIAutomation =
            CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)
                .map_err(|_| ErrorCode::UiaUnavailable)?;
        let outcome = body(&automation);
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
        let mut path = Vec::new();
        visit_children(
            &walker,
            &root,
            0,
            &mut path,
            max_nodes,
            &mut out,
            &mut truncated,
        );
        Ok((out, truncated))
    })
}

fn find_element(
    automation: &IUIAutomation,
    walker: &IUIAutomationTreeWalker,
    window_hwnd: usize,
    path: &[u32],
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
        Ok(element)
    }
}

pub fn perform_action(
    window_hwnd: usize,
    path: &[u32],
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
        let element = find_element(automation, &walker, window_hwnd, path)?;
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
