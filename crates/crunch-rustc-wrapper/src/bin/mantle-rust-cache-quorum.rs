fn main() {
    let arguments = std::env::args().skip(1).collect::<Vec<_>>();
    let execution = crunch_rustc_wrapper::quorum_cli::execute_cli(&arguments);
    if !execution.stdout.is_empty() {
        println!("{}", execution.stdout);
    }
    if let Some(stderr) = execution.stderr {
        eprintln!("mantle-rust-cache-quorum:{stderr}");
    }
    if execution.exit_code != 0 {
        std::process::exit(execution.exit_code);
    }
}
