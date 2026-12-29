fn main() -> std::process::ExitCode {
    let args: Vec<std::ffi::OsString> = std::env::args_os().collect();
    if args.get(1).map(std::ffi::OsString::as_os_str) == Some(std::ffi::OsStr::new("wrap-exec")) {
        return mantle::wrap_cmd::exec_sealed_wrapper_from_os_args(&args[2..]);
    }
    if std::env::var_os("MANTLE_RUSTC_WRAP_ACTIVE").as_deref() == Some(std::ffi::OsStr::new("1")) && args.len() >= 2 {
        return mantle::cli_main();
    }
    mantle::cli_main()
}
