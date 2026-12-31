use std::path::PathBuf;

use crunch_rust_cache_core::slots::SlotFairness;
use crunch_rustc_wrapper::DaemonOptions;
use crunch_rustc_wrapper::DaemonRuntimeConfig;

const EXIT_USAGE: i32 = 64;

fn main() {
    let arguments = std::env::args().skip(1).collect::<Vec<_>>();
    let (options, cli_runtime) = match parse_cli_options(&arguments) {
        Ok(parsed) => parsed,
        Err(error) => {
            eprintln!("mantle-rust-cache-daemon:{error}");
            std::process::exit(EXIT_USAGE);
        }
    };
    let mut runtime = match DaemonRuntimeConfig::from_env() {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("mantle-rust-cache-daemon:{error}");
            std::process::exit(EXIT_USAGE);
        }
    };
    if cli_runtime.async_shared_publication {
        runtime.async_shared_publication = true;
    }
    if let Some(fairness) = cli_runtime.slot_fairness_override {
        runtime.slot_fairness_override = Some(fairness);
    }
    if let Err(error) = crunch_rustc_wrapper::run_daemon_with_config(options, runtime) {
        eprintln!("mantle-rust-cache-daemon:{error}");
        std::process::exit(1);
    }
}

#[cfg(test)]
fn parse_options(arguments: &[String]) -> Result<DaemonOptions, String> {
    parse_cli_options(arguments).map(|(options, _runtime)| options)
}

fn parse_cli_options(arguments: &[String]) -> Result<(DaemonOptions, DaemonRuntimeConfig), String> {
    let mut run_once = false;
    let mut async_shared_publication = false;
    let mut slot_fairness_override: Option<SlotFairness> = None;
    let mut policy_path: Option<PathBuf> = None;
    let mut state_dir: Option<PathBuf> = None;
    let mut backend_raw: Option<&str> = None;
    let mut store_output_dir: Option<PathBuf> = None;
    let mut receipt_dir: Option<PathBuf> = None;

    let mut index = 0usize;
    while index < arguments.len() {
        let arg = arguments[index].as_str();
        match arg {
            "--once" => {
                run_once = true;
                index += 1;
            }
            "--async-shared-publish" => {
                async_shared_publication = true;
                index += 1;
            }
            "--policy" | "--state-dir" | "--store-backend" | "--store-output-dir" | "--receipt-dir"
            | "--slot-fairness" => {
                let Some(value) = arguments.get(index + 1) else {
                    return Err(usage());
                };
                match arg {
                    "--policy" => policy_path = Some(PathBuf::from(value)),
                    "--state-dir" => state_dir = Some(PathBuf::from(value)),
                    "--store-backend" => backend_raw = Some(value.as_str()),
                    "--store-output-dir" => store_output_dir = Some(PathBuf::from(value)),
                    "--receipt-dir" => receipt_dir = Some(PathBuf::from(value)),
                    "--slot-fairness" => {
                        let fairness = crunch_rustc_wrapper::parse_slot_fairness(value)
                            .map_err(|error| format!("invalid-slot-fairness:{error}"))?;
                        slot_fairness_override = Some(fairness);
                    }
                    _ => return Err(usage()),
                }
                index += 2;
            }
            _ => return Err(usage()),
        }
    }

    let (Some(policy_path), Some(state_dir), Some(backend_raw), Some(store_output_dir), Some(receipt_dir)) =
        (policy_path, state_dir, backend_raw, store_output_dir, receipt_dir)
    else {
        return Err(usage());
    };
    let backend = backend_raw
        .parse::<crunch_store::StoreBackend>()
        .map_err(|error| format!("invalid-store-backend:{error}"))?;

    let options = DaemonOptions {
        policy_path,
        backend,
        state_dir,
        store_output_dir,
        receipt_dir,
        run_once,
    };
    let runtime = DaemonRuntimeConfig {
        async_shared_publication,
        slot_fairness_override,
    };
    Ok((options, runtime))
}

fn usage() -> String {
    "usage: mantle-rust-cache-daemon --policy PATH --state-dir PATH --store-backend snix|casita --store-output-dir PATH --receipt-dir PATH [--once] [--slot-fairness fewest-held|round-robin] [--async-shared-publish]"
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options_parse_with_once() {
        let arguments = [
            "--policy",
            "/policy.json",
            "--state-dir",
            "/state",
            "--store-backend",
            "snix",
            "--store-output-dir",
            "/store",
            "--receipt-dir",
            "/receipts",
            "--once",
        ]
        .map(str::to_string);
        let options = parse_options(&arguments).unwrap();
        assert!(options.run_once);
        assert_eq!(options.backend, crunch_store::StoreBackend::Snix);
        assert_eq!(options.policy_path, PathBuf::from("/policy.json"));
    }

    #[test]
    fn options_reject_unknown_backend() {
        let arguments = [
            "--policy",
            "/policy.json",
            "--state-dir",
            "/state",
            "--store-backend",
            "tape",
            "--store-output-dir",
            "/store",
            "--receipt-dir",
            "/receipts",
        ]
        .map(str::to_string);
        let error = parse_options(&arguments).unwrap_err();
        assert!(error.contains("store-backend-unknown"));
    }

    #[test]
    fn options_reject_missing_value() {
        let arguments = ["--policy", "/policy.json"].map(str::to_string);
        let error = parse_options(&arguments).unwrap_err();
        assert!(error.starts_with("usage:"));
        assert!(error.contains("--receipt-dir"));
    }

    #[test]
    fn options_parse_slot_fairness_and_async_shared_publish() {
        let base = [
            "--policy",
            "/policy.json",
            "--state-dir",
            "/state",
            "--store-backend",
            "snix",
            "--store-output-dir",
            "/store",
            "--receipt-dir",
            "/receipts",
        ];

        let mut fewest = base.to_vec();
        fewest.extend(["--slot-fairness", "fewest-held", "--async-shared-publish"]);
        let fewest_args = fewest.into_iter().map(str::to_string).collect::<Vec<_>>();
        let (_opts, runtime) = parse_cli_options(&fewest_args).unwrap();
        assert_eq!(runtime.slot_fairness_override, Some(SlotFairness::FewestHeldFirst));
        assert!(runtime.async_shared_publication);

        let mut rr = base.to_vec();
        rr.extend(["--slot-fairness", "round-robin"]);
        let rr_args = rr.into_iter().map(str::to_string).collect::<Vec<_>>();
        let (_opts, runtime_rr) = parse_cli_options(&rr_args).unwrap();
        assert_eq!(runtime_rr.slot_fairness_override, Some(SlotFairness::RoundRobin));
        assert!(!runtime_rr.async_shared_publication);

        let mut bad = base.to_vec();
        bad.extend(["--slot-fairness", "fifo"]);
        let bad_args = bad.into_iter().map(str::to_string).collect::<Vec<_>>();
        let err = parse_cli_options(&bad_args).unwrap_err();
        assert!(err.contains("invalid-slot-fairness"));
    }
}
