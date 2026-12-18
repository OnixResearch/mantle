#![forbid(unsafe_code)]

//! Thin standalone CLI binary for capability-rooted DR-VCS workspace hashing,
//! derivation chain replay, and pairwise commutativity proofs for Kiln.

use std::path::Path;
use std::path::PathBuf;
use std::process::ExitCode;

use cap_std::ambient_authority;
use cap_std::fs::Dir;
use clap::Parser;
use clap::Subcommand;
use mantle_drvcs::DrvcsShellError;
use mantle_drvcs::LoadOptions;
use mantle_drvcs::MAX_INPUT_JSON_BYTES;
use mantle_drvcs::load_tree_from_dir;
use mantle_drvcs::materialize_tree_to_dir;
use mantle_drvcs::prove_workspace_commutativity;
use mantle_drvcs::read_bounded_file;
use mantle_drvcs::replay_workspace;
use mantle_drvcs::to_kiln_attach_derivation;
use mantle_drvcs::to_kiln_record_proof;
use mantle_drvcs_core::TransformDerivation;
use serde::Serialize;

#[derive(Debug, Parser)]
#[command(
    name = "mantle-drvcs",
    about = "Capability-rooted DR-VCS workspace tree hashing, replay, and Kiln commutativity proofs"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Compute the deterministic BLAKE3 digest and file count of a workspace directory.
    TreeHash {
        /// Path to the workspace directory.
        dir: PathBuf,
    },
    /// Replay a JSON derivation chain against a workspace directory.
    Replay {
        /// Path to the input workspace directory.
        dir: PathBuf,
        /// Path to a JSON file containing a derivation chain (`[TransformDerivation]` or single
        /// object).
        chain_json: PathBuf,
        /// Optional output directory where the resulting tree snapshot is materialized.
        #[arg(long = "write-to")]
        write_to: Option<PathBuf>,
        /// Actor identity for Kiln `attach_derivation` JSON output (requires `--pr-number`).
        #[arg(long = "kiln-actor")]
        kiln_actor: Option<String>,
        /// Pull request number for Kiln `attach_derivation` JSON output.
        #[arg(long = "pr-number")]
        pr_number: Option<u64>,
    },
    /// Prove pairwise commutativity between two derivations on a workspace directory.
    Prove {
        /// Path to the base workspace directory.
        dir: PathBuf,
        /// Path to JSON file for derivation A.
        drv_a_json: PathBuf,
        /// Path to JSON file for derivation B.
        drv_b_json: PathBuf,
        /// Emit a wire-exact Kiln `POST /v1/merge-train/proof` request payload.
        #[arg(long = "kiln-json")]
        kiln_json: bool,
        /// Actor identity for Kiln proof payload (required with `--kiln-json`).
        #[arg(long)]
        actor: Option<String>,
        /// Base commit SHA for Kiln proof payload (required with `--kiln-json`).
        #[arg(long = "base-sha")]
        base_sha: Option<String>,
        /// Pull request number for derivation A (required with `--kiln-json`).
        #[arg(long = "pr-a")]
        pr_a: Option<u64>,
        /// Pull request number for derivation B (required with `--kiln-json`).
        #[arg(long = "pr-b")]
        pr_b: Option<u64>,
    },
}

#[derive(Serialize)]
struct TreeHashOutput {
    tree_blake3: String,
    file_count: usize,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli) {
        Ok(json) => {
            println!("{json}");
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::FAILURE
        }
    }
}

struct ReplayArgs<'a> {
    dir: &'a Path,
    chain_json: &'a Path,
    write_to: Option<&'a Path>,
    kiln_actor: Option<&'a str>,
    pr_number: Option<u64>,
}

struct ProveArgs<'a> {
    dir: &'a Path,
    drv_a_json: &'a Path,
    drv_b_json: &'a Path,
    kiln_json: bool,
    actor: Option<&'a str>,
    base_sha: Option<&'a str>,
    pr_a: Option<u64>,
    pr_b: Option<u64>,
}

fn run(cli: Cli) -> Result<String, DrvcsShellError> {
    match cli.command {
        Command::TreeHash { dir } => run_tree_hash(&dir),
        Command::Replay {
            dir,
            chain_json,
            write_to,
            kiln_actor,
            pr_number,
        } => run_replay(&ReplayArgs {
            dir: &dir,
            chain_json: &chain_json,
            write_to: write_to.as_deref(),
            kiln_actor: kiln_actor.as_deref(),
            pr_number,
        }),
        Command::Prove {
            dir,
            drv_a_json,
            drv_b_json,
            kiln_json,
            actor,
            base_sha,
            pr_a,
            pr_b,
        } => run_prove(&ProveArgs {
            dir: &dir,
            drv_a_json: &drv_a_json,
            drv_b_json: &drv_b_json,
            kiln_json,
            actor: actor.as_deref(),
            base_sha: base_sha.as_deref(),
            pr_a,
            pr_b,
        }),
    }
}

fn run_tree_hash(dir: &Path) -> Result<String, DrvcsShellError> {
    let root = open_workspace_dir(dir)?;
    let tree = load_tree_from_dir(&root, &LoadOptions::default())?;
    let output = TreeHashOutput {
        tree_blake3: tree.tree_blake3(),
        file_count: tree.len(),
    };
    serialize_pretty_json("tree-hash output", &output)
}

fn run_replay(args: &ReplayArgs<'_>) -> Result<String, DrvcsShellError> {
    if args.pr_number.is_none() && args.kiln_actor.is_some() {
        return Err(DrvcsShellError::invalid_argument("pr_number", "`--kiln-actor` requires `--pr-number`"));
    }
    let attach_target = match args.pr_number {
        Some(pr) => {
            if pr == 0 {
                return Err(DrvcsShellError::invalid_argument("pr_number", "pr_number must be greater than zero"));
            }
            let actor = args.kiln_actor.ok_or_else(|| {
                DrvcsShellError::invalid_argument("kiln_actor", "`--pr-number` requires `--kiln-actor`")
            })?;
            Some((actor, pr))
        }
        None => None,
    };

    let root = open_workspace_dir(args.dir)?;
    let chain = load_derivation_chain(args.chain_json)?;
    if attach_target.is_some() && chain.len() != 1 {
        return Err(DrvcsShellError::invalid_argument(
            "chain_json",
            "`--pr-number` requires a single-derivation chain",
        ));
    }

    let (output_tree, receipts) = replay_workspace(&root, &LoadOptions::default(), &chain)?;

    // Build and validate any Kiln attach payload BEFORE writing to `--write-to`.
    let output_json = match attach_target {
        Some((actor, pr)) => {
            let (Some(drv), Some(receipt)) = (chain.first(), receipts.first()) else {
                return Err(DrvcsShellError::invalid_argument(
                    "chain_json",
                    "`--pr-number` requires a single-derivation chain",
                ));
            };
            let payload = to_kiln_attach_derivation(actor, pr, drv, receipt)?;
            serialize_pretty_json("kiln attach_derivation payload", &payload)?
        }
        None => serialize_pretty_json("replay receipts", &receipts)?,
    };

    if let Some(out_dir) = args.write_to {
        ensure_output_dir_not_symlink(out_dir)?;
        let out_root = open_workspace_dir(out_dir)?;
        materialize_tree_to_dir(&out_root, &output_tree)?;
    }

    Ok(output_json)
}

fn ensure_output_dir_not_symlink(out_dir: &Path) -> Result<(), DrvcsShellError> {
    match std::fs::symlink_metadata(out_dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(DrvcsShellError::SymlinkRejected {
                    path: out_dir.display().to_string(),
                });
            }
            if !meta.file_type().is_dir() {
                return Err(DrvcsShellError::UnsupportedEntryType {
                    path: out_dir.display().to_string(),
                });
            }
            Ok(())
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => std::fs::create_dir_all(out_dir)
            .map_err(|source| DrvcsShellError::io(out_dir.display().to_string(), source)),
        Err(err) => Err(DrvcsShellError::io(out_dir.display().to_string(), err)),
    }
}

fn run_prove(args: &ProveArgs<'_>) -> Result<String, DrvcsShellError> {
    let root = open_workspace_dir(args.dir)?;
    let drv_a: TransformDerivation = load_json_file(args.drv_a_json)?;
    let drv_b: TransformDerivation = load_json_file(args.drv_b_json)?;
    let proof = prove_workspace_commutativity(&root, &LoadOptions::default(), &drv_a, &drv_b)?;

    if args.kiln_json {
        let actor_str = args
            .actor
            .ok_or_else(|| DrvcsShellError::invalid_argument("actor", "`--kiln-json` requires `--actor`"))?;
        let sha_str = args
            .base_sha
            .ok_or_else(|| DrvcsShellError::invalid_argument("base_sha", "`--kiln-json` requires `--base-sha`"))?;
        let pr_a_val = args
            .pr_a
            .ok_or_else(|| DrvcsShellError::invalid_argument("pr_a", "`--kiln-json` requires `--pr-a`"))?;
        let pr_b_val = args
            .pr_b
            .ok_or_else(|| DrvcsShellError::invalid_argument("pr_b", "`--kiln-json` requires `--pr-b`"))?;
        let payload = to_kiln_record_proof(actor_str, pr_a_val, pr_b_val, sha_str, &proof)?;
        return serialize_pretty_json("kiln record_proof payload", &payload);
    }

    serialize_pretty_json("commutativity proof", &proof)
}

fn open_workspace_dir(dir: &Path) -> Result<Dir, DrvcsShellError> {
    Dir::open_ambient_dir(dir, ambient_authority())
        .map_err(|source| DrvcsShellError::io(dir.display().to_string(), source))
}

fn read_input_json_bytes(path: &Path) -> Result<Vec<u8>, DrvcsShellError> {
    let parent_dir = path.parent().filter(|parent| !parent.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    let file_name = path.file_name().and_then(|name| name.to_str()).ok_or_else(|| {
        DrvcsShellError::invalid_argument(
            "json_path",
            format!("input path `{}` must end with a valid UTF-8 file name", path.display()),
        )
    })?;
    let dir = open_workspace_dir(parent_dir)?;
    read_bounded_file(&dir, file_name, MAX_INPUT_JSON_BYTES)
}

fn load_json_file<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T, DrvcsShellError> {
    let bytes = read_input_json_bytes(path)?;
    serde_json::from_slice(&bytes)
        .map_err(|err| DrvcsShellError::invalid_json(path.display().to_string(), err.to_string()))
}

fn load_derivation_chain(path: &Path) -> Result<Vec<TransformDerivation>, DrvcsShellError> {
    let bytes = read_input_json_bytes(path)?;
    match serde_json::from_slice::<Vec<TransformDerivation>>(&bytes) {
        Ok(chain) => Ok(chain),
        Err(array_err) => {
            if let Ok(single) = serde_json::from_slice::<TransformDerivation>(&bytes) {
                Ok(vec![single])
            } else {
                Err(DrvcsShellError::invalid_json(path.display().to_string(), array_err.to_string()))
            }
        }
    }
}

fn serialize_pretty_json<T: Serialize>(context: &str, value: &T) -> Result<String, DrvcsShellError> {
    serde_json::to_string_pretty(value).map_err(|err| DrvcsShellError::invalid_json(context, err.to_string()))
}
