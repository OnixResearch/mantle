fn main() -> std::process::ExitCode {
    if std::env::var_os("MANTLE_RUSTC_WRAP_ACTIVE").as_deref() == Some(std::ffi::OsStr::new("1"))
        && std::env::args_os().len() >= 2
    {
        return mantle::cli_main();
    }
    mantle::cli_main()
}
