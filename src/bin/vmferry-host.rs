fn main() {
    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    let code = vmferry::host::cli::run(args);
    std::process::exit(code);
}
