use std::path::PathBuf;

use vmferry::config::{load_guest_config, prepare_guest_root};
use vmferry::guest::GuestServer;
use vmferry::VERSION;

const GUEST_USAGE: &str = r#"VmFerry 虚拟机端（vmferry-guest）— 只被动接受宿主机连接的下载监控、文件服务与可选桌面控制执行器

用法：
  vmferry-guest --config <guest.toml>
      启动服务。只监听 guest.toml 的 listen_addr，由宿主机主动连接；不会主动外连宿主机。
  vmferry-guest --config <guest.toml> --check
      校验配置、密钥、下载目录和下载器程序路径，不绑定端口、不启动监听。
  vmferry-guest --help
  vmferry-guest --version

安全边界：
  - 所有文件操作只针对 download_dir 内经目录扫描索引的不透明短 ID；
  - 协议不接受任意路径，不跟随符号链接、目录联接或其他重解析点；
   - 仅抓取 process_names 与已配置下载器程序名对应进程的可见窗口；
   - 下载器只以“允许列表程序 + 固定参数 + 单独一个链接参数”启动，不经过 shell。
   - 虚拟机控制默认关闭；guest.toml 的 [control] enabled=true 后被动执行宿主机发来的完整控制请求：
     多显示器桌面/任意窗口观察、鼠标键盘/拖拽/滚轮/Unicode/快捷键、窗口前台切换、
     按绝对路径启动程序、UIA 控件树与语义动作、PowerShell 命令执行（Job Object 超时强杀）、
     当前虚拟机会话剪贴板读写。不设应用/输入白名单，虚拟机内动作不需要确认；不提供文件上传。
"#;

fn fail(message: impl AsRef<str>) -> ! {
    eprintln!("{}", message.as_ref());
    std::process::exit(1);
}

fn main() {
    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    // 内部 UIA 工作子进程模式：不读取配置、不监听端口，只执行一次 UIA 请求。
    if args.iter().any(|arg| arg == "--uia-worker") {
        std::process::exit(vmferry::guest::uia_worker::run_worker());
    }
    let mut config_path: Option<PathBuf> = None;
    let mut check = false;
    let mut i = 0usize;
    while i < args.len() {
        let token = args[i].to_string_lossy().into_owned();
        match token.as_str() {
            "--help" | "-h" => {
                println!("{GUEST_USAGE}");
                return;
            }
            "--version" | "-V" => {
                println!("vmferry-guest {VERSION}");
                return;
            }
            "--check" => {
                check = true;
            }
            "--config" => {
                i += 1;
                if i >= args.len() {
                    fail("参数错误：--config 缺少配置文件路径");
                }
                config_path = Some(PathBuf::from(&args[i]));
            }
            other => {
                if let Some(value) = other.strip_prefix("--config=") {
                    if value.is_empty() {
                        fail("参数错误：--config 取值不能为空");
                    }
                    config_path = Some(PathBuf::from(value));
                } else {
                    fail(format!(
                        "参数错误：未知参数 {other}\n使用 vmferry-guest --help 查看用法。"
                    ));
                }
            }
        }
        i += 1;
    }
    let Some(config_path) = config_path else {
        fail("参数错误：必须指定 --config <guest.toml>\n使用 vmferry-guest --help 查看用法。");
    };
    let cfg = match load_guest_config(&config_path, true) {
        Ok(c) => c,
        Err(e) => fail(e.display_zh()),
    };
    if check {
        match prepare_guest_root(&cfg) {
            Ok(root) => {
                println!("虚拟机端配置校验通过：{}", config_path.display());
                println!("监听地址：{}", cfg.listen_addr);
                println!("下载根目录：{}", root.display());
                println!("允许抓取窗口的进程名：{}", cfg.allowed_process_names().join(", "));
                println!("已配置下载器数量：{}", cfg.downloaders.len());
                return;
            }
            Err(e) => fail(e.display_zh()),
        }
    }
    match GuestServer::bind(cfg) {
        Ok(server) => server.serve(None),
        Err(e) => fail(e.display_zh()),
    }
}
