//! 开机自启动管理：严格通过 Windows 启动文件夹（%APPDATA%\Microsoft\Windows\Start Menu\Programs\Startup）
//! 添加或移除 `.lnk` 快捷方式实现，绝不写入注册表 Run 键。

use std::fs;
use std::path::{Path, PathBuf};

use windows::core::{Interface, HSTRING};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, IPersistFile, CLSCTX_INPROC_SERVER,
    COINIT_APARTMENTTHREADED,
};
use windows::Win32::UI::Shell::{IShellLinkW, ShellLink};

use super::APP_NAME_ZH;

pub fn startup_folder() -> Result<PathBuf, String> {
    let appdata = std::env::var_os("APPDATA")
        .ok_or_else(|| "无法读取 APPDATA 环境变量".to_string())?;
    Ok(PathBuf::from(appdata)
        .join("Microsoft")
        .join("Windows")
        .join("Start Menu")
        .join("Programs")
        .join("Startup"))
}

pub fn shortcut_path_in(dir: &Path) -> PathBuf {
    dir.join(format!("{APP_NAME_ZH}.lnk"))
}

pub fn shortcut_path() -> Result<PathBuf, String> {
    Ok(shortcut_path_in(&startup_folder()?))
}

pub fn is_enabled() -> bool {
    shortcut_path().map(|p| p.is_file()).unwrap_or(false)
}

pub fn is_enabled_in(dir: &Path) -> bool {
    shortcut_path_in(dir).is_file()
}

pub fn set_enabled(enabled: bool, start_minimized: bool) -> Result<(), String> {
    let dir = startup_folder()?;
    let exe = std::env::current_exe().map_err(|e| format!("无法获取当前程序路径：{e}"))?;
    set_enabled_in(&dir, &exe, enabled, start_minimized)
}

pub fn set_enabled_in(
    dir: &Path,
    exe_path: &Path,
    enabled: bool,
    start_minimized: bool,
) -> Result<(), String> {
    let lnk = shortcut_path_in(dir);
    if !enabled {
        match fs::remove_file(&lnk) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(format!("移除开机自启动快捷方式失败：{e}")),
        }
    }
    fs::create_dir_all(dir).map_err(|e| format!("无法访问启动文件夹：{e}"))?;
    let args = if start_minimized { "--hide" } else { "" };
    create_shortcut(&lnk, exe_path, args, APP_NAME_ZH)
}

pub fn create_shortcut(
    lnk_path: &Path,
    target_exe: &Path,
    arguments: &str,
    description: &str,
) -> Result<(), String> {
    unsafe {
        let init = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let result = (|| -> Result<(), String> {
            let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)
                .map_err(|e| format!("无法创建 ShellLink COM 对象：{e}"))?;
            let target_h = HSTRING::from(target_exe.as_os_str());
            link.SetPath(&target_h)
                .map_err(|e| format!("设置快捷方式目标路径失败：{e}"))?;
            if let Some(parent) = target_exe.parent() {
                let dir_h = HSTRING::from(parent.as_os_str());
                let _ = link.SetWorkingDirectory(&dir_h);
            }
            let args_h = HSTRING::from(arguments);
            link.SetArguments(&args_h)
                .map_err(|e| format!("设置快捷方式参数失败：{e}"))?;
            let desc_h = HSTRING::from(description);
            let _ = link.SetDescription(&desc_h);
            let icon_h = HSTRING::from(target_exe.as_os_str());
            let _ = link.SetIconLocation(&icon_h, 0);

            let persist: IPersistFile = link
                .cast()
                .map_err(|e| format!("无法获取 IPersistFile 接口：{e}"))?;
            let lnk_h = HSTRING::from(lnk_path.as_os_str());
            persist
                .Save(&lnk_h, true)
                .map_err(|e| format!("保存开机自启动快捷方式失败：{e}"))?;
            Ok(())
        })();
        if init.is_ok() {
            CoUninitialize();
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_shortcut_creates_is_idempotent_and_removes() {
        let tmp = std::env::temp_dir().join(format!(
            "vmferry-startup-test-{}",
            crate::sanitize::random_hex(8)
        ));
        fs::create_dir_all(&tmp).unwrap();
        let fake_exe = std::env::current_exe().unwrap();
        assert!(!is_enabled_in(&tmp));
        set_enabled_in(&tmp, &fake_exe, true, true).unwrap();
        assert!(is_enabled_in(&tmp));
        // 重复启用不产生重复文件
        set_enabled_in(&tmp, &fake_exe, true, false).unwrap();
        let count = fs::read_dir(&tmp).unwrap().count();
        assert_eq!(count, 1);
        set_enabled_in(&tmp, &fake_exe, false, false).unwrap();
        assert!(!is_enabled_in(&tmp));
        // 重复停用不报错
        set_enabled_in(&tmp, &fake_exe, false, false).unwrap();
        let _ = fs::remove_dir_all(&tmp);
    }
}
