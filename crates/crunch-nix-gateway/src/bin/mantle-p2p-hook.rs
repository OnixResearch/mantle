#![forbid(unsafe_code)]

//! Runnable zero-trust P2P Nix/Mantle builder-pool daemon & `build-hook` binary.
//!
//! Consumed by `onix-core/modules/p2p-builder-pool/default.nix`.

use std::io;
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut stdin = io::stdin().lock();
    let mut stdout = io::stdout().lock();
    let mut stderr = io::stderr().lock();

    match crunch_nix_gateway::p2p_hook::run_cli(args, &mut stdin, &mut stdout, &mut stderr) {
        Ok(0) => ExitCode::SUCCESS,
        Ok(code) => ExitCode::from((code & 0xff) as u8),
        Err(err) => {
            let _ = writeln!(stderr, "mantle-p2p-hook: {err}");
            ExitCode::FAILURE
        }
    }
}

use std::io::Write as _;
