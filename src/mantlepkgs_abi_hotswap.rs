//! Zero Mass-Rebuild Security Patch Engine for `mantlepkgs`.
//!
//! Eliminates `staging-next`-style mass rebuilds when a foundational shared
//! library (such as OpenSSL, glibc, or zlib) receives a security patch that
//! preserves its exported binary ABI:
//! 1. Computes exact transitive reverse-dependencies (`rdeps`) in the closure graph.
//! 2. Compares old vs. new shared binaries across Linux ELF64, macOS Mach-O 64,
//!    and Windows PE32+ via [`crate::macho_pe_abi_cutoff::diff_native_abi`].
//! 3. When the ABI surface is identical (`can_skip_downstream_rebuild == true`),
//!    plans a hot-swap of only the patched package and skips all downstream rebuilds.
//! 4. When the ABI changes, refuses hot-swap and emits a topologically sorted
//!    downstream rebuild plan (`[patched_pkg] + rdeps`).

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use crate::errors::RunError;
use crate::macho_pe_abi_cutoff::{diff_native_abi, extract_native_abi_surface};

static HOTSWAP_TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// A single package node in a `mantlepkgs` runtime/build closure graph.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct MantlepkgsPackageNode {
    pub name: String,
    pub version: String,
    pub binary_path: PathBuf,
    pub deps: Vec<String>,
}

/// Directed acyclic closure graph of installed `mantlepkgs` packages.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct MantlepkgsClosureGraph {
    pub packages: BTreeMap<String, MantlepkgsPackageNode>,
}

/// Decision plan produced for a security patch against a closure graph.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AbiHotSwapPlan {
    pub patched_package: String,
    pub abi_identical: bool,
    pub rebuilt_packages: Vec<String>,
    pub hotswapped_downstream: Vec<String>,
    pub skipped_rebuild_count: usize,
    pub added_symbols: Vec<String>,
    pub removed_symbols: Vec<String>,
    pub changed_symbols: Vec<String>,
    pub old_abi_digest: String,
    pub new_abi_digest: String,
}

/// Receipt recorded after atomically applying an ABI-preserving hot-swap.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AbiHotSwapReceipt {
    pub plan: AbiHotSwapPlan,
    pub installed_path: PathBuf,
    pub backup_path: Option<PathBuf>,
    pub new_raw_blake3: String,
}

/// Compute an ABI hot-swap or topological rebuild plan for patching `patched_pkg`.
///
/// Uses [`crate::macho_pe_abi_cutoff::diff_native_abi`] so Linux ELF64 `.so`,
/// macOS Mach-O 64 `.dylib`, and Windows PE32+ `.dll` binaries are all supported.
pub fn plan_security_patch_hotswap(
    graph: &MantlepkgsClosureGraph,
    patched_pkg: &str,
    old_binary: &Path,
    new_binary: &Path,
) -> Result<AbiHotSwapPlan, RunError> {
    if !graph.packages.contains_key(patched_pkg) {
        return Err(RunError::Build(format!(
            "patched package `{patched_pkg}` not found in mantlepkgs closure graph"
        )));
    }

    let topo_affected = compute_topological_affected_packages(graph, patched_pkg)?;
    let rdeps: Vec<String> = topo_affected
        .iter()
        .filter(|pkg| pkg.as_str() != patched_pkg)
        .cloned()
        .collect();

    let old_surface = extract_native_abi_surface(old_binary)?;
    let new_surface = extract_native_abi_surface(new_binary)?;
    let diff = diff_native_abi(old_binary, new_binary)?;

    let (rebuilt_packages, hotswapped_downstream, skipped_rebuild_count) =
        if diff.can_skip_downstream_rebuild {
            let skipped = rdeps.len();
            (vec![patched_pkg.to_owned()], rdeps, skipped)
        } else {
            (topo_affected, Vec::new(), 0)
        };

    Ok(AbiHotSwapPlan {
        patched_package: patched_pkg.to_owned(),
        abi_identical: diff.abi_identical,
        rebuilt_packages,
        hotswapped_downstream,
        skipped_rebuild_count,
        added_symbols: diff.added_symbols,
        removed_symbols: diff.removed_symbols,
        changed_symbols: diff.changed_symbols,
        old_abi_digest: old_surface.abi_digest,
        new_abi_digest: new_surface.abi_digest,
    })
}

/// Atomically replace `target_path` with `new_binary` if and only if `plan.abi_identical`.
///
/// Writes to a sibling temporary file in the target directory, preserves file
/// permissions, creates a sibling backup when `target_path` already exists, and
/// atomically renames the staged binary into place.
pub fn apply_abi_hotswap(
    plan: &AbiHotSwapPlan,
    target_path: &Path,
    new_binary: &Path,
) -> Result<AbiHotSwapReceipt, RunError> {
    if !plan.abi_identical {
        return Err(RunError::Build(format!(
            "refusing ABI hot-swap for `{}`: binary ABI changed (added={}, removed={}, changed={}); downstream rebuild required for {} package(s)",
            plan.patched_package,
            plan.added_symbols.len(),
            plan.removed_symbols.len(),
            plan.changed_symbols.len(),
            plan.rebuilt_packages.len(),
        )));
    }

    let new_bytes = fs::read(new_binary).map_err(|err| {
        RunError::Internal(format!(
            "failed to read patched binary {}: {err}",
            new_binary.display()
        ))
    })?;
    let new_raw_blake3 = format!("blake3:{}", blake3::hash(&new_bytes).to_hex());

    let parent_dir = match target_path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir,
        _ => Path::new("."),
    };
    if !parent_dir.exists() {
        fs::create_dir_all(parent_dir).map_err(|err| {
            RunError::Internal(format!(
                "failed to create target directory {}: {err}",
                parent_dir.display()
            ))
        })?;
    }

    let file_name = target_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("binary");

    let (target_perms, backup_path) = if target_path.exists() {
        let perms = fs::metadata(target_path)
            .map_err(|err| {
                RunError::Internal(format!(
                    "failed to stat existing target {}: {err}",
                    target_path.display()
                ))
            })?
            .permissions();

        let backup = parent_dir.join(format!("{file_name}.hotswap.bak"));
        fs::copy(target_path, &backup).map_err(|err| {
            RunError::Internal(format!(
                "failed to write hot-swap backup {} -> {}: {err}",
                target_path.display(),
                backup.display()
            ))
        })?;
        (perms, Some(backup))
    } else {
        let perms = fs::metadata(new_binary)
            .map_err(|err| {
                RunError::Internal(format!(
                    "failed to stat patched binary {}: {err}",
                    new_binary.display()
                ))
            })?
            .permissions();
        (perms, None)
    };

    let seq = HOTSWAP_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent_dir.join(format!(
        ".{file_name}.hotswap.tmp.{}.{seq}",
        std::process::id()
    ));

    fs::write(&tmp_path, &new_bytes).map_err(|err| {
        RunError::Internal(format!(
            "failed to stage hot-swap binary at {}: {err}",
            tmp_path.display()
        ))
    })?;

    if let Err(err) = fs::set_permissions(&tmp_path, target_perms) {
        let _ = fs::remove_file(&tmp_path);
        return Err(RunError::Internal(format!(
            "failed to preserve permissions on {}: {err}",
            tmp_path.display()
        )));
    }

    if let Err(err) = fs::rename(&tmp_path, target_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(RunError::Internal(format!(
            "failed to atomically replace {} with {}: {err}",
            target_path.display(),
            tmp_path.display()
        )));
    }

    Ok(AbiHotSwapReceipt {
        plan: plan.clone(),
        installed_path: target_path.to_path_buf(),
        backup_path,
        new_raw_blake3,
    })
}

/// Compute `[patched_pkg] + rdeps` in deterministic topological rebuild order
/// (dependencies always precede dependents).
fn compute_topological_affected_packages(
    graph: &MantlepkgsClosureGraph,
    patched_pkg: &str,
) -> Result<Vec<String>, RunError> {
    let mut reverse_edges: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for (pkg_name, node) in &graph.packages {
        for dep in &node.deps {
            if dep.as_str() != pkg_name.as_str() {
                reverse_edges
                    .entry(dep.as_str())
                    .or_default()
                    .insert(pkg_name.as_str());
            }
        }
    }

    // BFS over reverse edges to find exact transitive reverse-dependencies.
    let mut affected: BTreeSet<&str> = BTreeSet::new();
    let mut queue: VecDeque<&str> = VecDeque::new();
    affected.insert(patched_pkg);
    queue.push_back(patched_pkg);

    while let Some(current) = queue.pop_front() {
        if let Some(dependents) = reverse_edges.get(current) {
            for &dep_of in dependents {
                if affected.insert(dep_of) {
                    queue.push_back(dep_of);
                }
            }
        }
    }

    // Kahn's algorithm over the induced subgraph `affected`, using a BTreeSet for
    // deterministic lexicographical tie-breaking.
    let mut in_degree: BTreeMap<&str, usize> = BTreeMap::new();
    for &pkg in &affected {
        let mut deg: usize = 0;
        if let Some(node) = graph.packages.get(pkg) {
            let unique_deps: BTreeSet<&str> = node
                .deps
                .iter()
                .map(String::as_str)
                .filter(|&d| d != pkg && affected.contains(d))
                .collect();
            deg = unique_deps.len();
        }
        in_degree.insert(pkg, deg);
    }

    let mut ready: BTreeSet<&str> = in_degree
        .iter()
        .filter_map(|(&pkg, &deg)| if deg == 0 { Some(pkg) } else { None })
        .collect();

    let mut ordered: Vec<String> = Vec::with_capacity(affected.len());
    while let Some(next) = ready.pop_first() {
        ordered.push(next.to_owned());
        if let Some(dependents) = reverse_edges.get(next) {
            for &dependent in dependents {
                if let Some(deg) = in_degree.get_mut(dependent) {
                    *deg = deg.saturating_sub(1);
                    if *deg == 0 {
                        ready.insert(dependent);
                    }
                }
            }
        }
    }

    if ordered.len() != affected.len() {
        return Err(RunError::Build(format!(
            "dependency cycle detected in closure graph while planning patch for `{patched_pkg}`"
        )));
    }

    Ok(ordered)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn run_gcc(args: &[String], workdir: &Path) {
        let output = Command::new("gcc")
            .args(args)
            .current_dir(workdir)
            .output()
            .expect("gcc must be available for live ABI hot-swap test");
        assert!(
            output.status.success(),
            "gcc failed with status {:?}:\nstdout: {}\nstderr: {}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
    }

    #[test]
    fn live_cve_patch_hotswaps_1_of_12_packages_and_breaks_on_abi_change() {
        let tmp = tempfile::tempdir().expect("create tempdir");
        let root = tmp.path();

        // 1. Compile vulnerable libssl_sim.so
        let ssl_vuln_c = root.join("ssl_sim_vuln.c");
        fs::write(
            &ssl_vuln_c,
            "const char* ssl_sim_status(void) { return \"CVE-2026-VULN\"; }\n",
        )
        .expect("write ssl_sim_vuln.c");

        let libssl_path = root.join("libssl_sim.so");
        run_gcc(
            &[
                "-shared".to_owned(),
                "-fPIC".to_owned(),
                "-Wl,-soname,libssl_sim.so".to_owned(),
                "-o".to_owned(),
                libssl_path.display().to_string(),
                ssl_vuln_c.display().to_string(),
            ],
            root,
        );

        let mut graph = MantlepkgsClosureGraph::default();
        graph.packages.insert(
            "libssl_sim".to_owned(),
            MantlepkgsPackageNode {
                name: "libssl_sim".to_owned(),
                version: "1.0.0".to_owned(),
                binary_path: libssl_path.clone(),
                deps: Vec::new(),
            },
        );

        // 2. Compile 10 downstream shared libraries forming a 10-deep dependency chain
        let mut prev_pkg = "libssl_sim".to_owned();
        let mut prev_link_name = "ssl_sim".to_owned();
        let mut prev_sym = "ssl_sim_status".to_owned();

        for idx in 1..=10 {
            let pkg_name = format!("libdownstream_{idx:02}");
            let link_name = format!("downstream_{idx:02}");
            let sym_name = format!("downstream_{idx:02}_status");
            let soname = format!("{pkg_name}.so");
            let src_path = root.join(format!("{pkg_name}.c"));
            let so_path = root.join(&soname);

            fs::write(
                &src_path,
                format!(
                    "extern const char* {prev_sym}(void);\n\
                     const char* {sym_name}(void) {{ return {prev_sym}(); }}\n"
                ),
            )
            .expect("write downstream lib source");

            run_gcc(
                &[
                    "-shared".to_owned(),
                    "-fPIC".to_owned(),
                    format!("-Wl,-soname,{soname}"),
                    format!("-L{}", root.display()),
                    format!("-Wl,-rpath,{}", root.display()),
                    "-o".to_owned(),
                    so_path.display().to_string(),
                    src_path.display().to_string(),
                    format!("-l{prev_link_name}"),
                ],
                root,
            );

            graph.packages.insert(
                pkg_name.clone(),
                MantlepkgsPackageNode {
                    name: pkg_name.clone(),
                    version: "1.0.0".to_owned(),
                    binary_path: so_path,
                    deps: vec![prev_pkg.clone()],
                },
            );

            prev_pkg = pkg_name;
            prev_link_name = link_name;
            prev_sym = sym_name;
        }

        // 3. Compile client_app linking libdownstream_10.so (12th package in closure)
        let client_c = root.join("client_app.c");
        fs::write(
            &client_c,
            format!(
                "#include <stdio.h>\n\
                 extern const char* {prev_sym}(void);\n\
                 int main(void) {{ printf(\"%s\\n\", {prev_sym}()); return 0; }}\n"
            ),
        )
        .expect("write client_app.c");

        let client_bin = root.join("client_app");
        run_gcc(
            &[
                format!("-L{}", root.display()),
                format!("-Wl,-rpath,{}", root.display()),
                "-o".to_owned(),
                client_bin.display().to_string(),
                client_c.display().to_string(),
                format!("-l{prev_link_name}"),
            ],
            root,
        );

        graph.packages.insert(
            "client_app".to_owned(),
            MantlepkgsPackageNode {
                name: "client_app".to_owned(),
                version: "1.0.0".to_owned(),
                binary_path: client_bin.clone(),
                deps: vec![prev_pkg],
            },
        );
        assert_eq!(graph.packages.len(), 12);

        // 4. Run client_app before patch: must report vulnerable status
        let before_out = Command::new(&client_bin)
            .output()
            .expect("run client_app before patch");
        assert!(before_out.status.success());
        assert_eq!(
            String::from_utf8_lossy(&before_out.stdout).trim(),
            "CVE-2026-VULN"
        );

        // 5. Compile ABI-preserving patched libssl_sim.so (different internal code, same ABI)
        let ssl_fixed_c = root.join("ssl_sim_fixed.c");
        fs::write(
            &ssl_fixed_c,
            "static int guard_check(int v) { return (v ^ 0x5a) + (v & 0x0f); }\n\
             const char* ssl_sim_status(void) {\n\
                 if (guard_check(0x5a) == 0x0a) {\n\
                     return \"CVE-2026-FIXED\";\n\
                 }\n\
                 return \"CVE-2026-VULN\";\n\
             }\n",
        )
        .expect("write ssl_sim_fixed.c");

        let libssl_patched_path = root.join("libssl_sim_patched.so");
        run_gcc(
            &[
                "-shared".to_owned(),
                "-fPIC".to_owned(),
                "-Wl,-soname,libssl_sim.so".to_owned(),
                "-o".to_owned(),
                libssl_patched_path.display().to_string(),
                ssl_fixed_c.display().to_string(),
            ],
            root,
        );

        // 6. Plan & apply hot-swap: only 1 of 12 packages rebuilt, 11 skipped!
        let plan = plan_security_patch_hotswap(
            &graph,
            "libssl_sim",
            &libssl_path,
            &libssl_patched_path,
        )
        .expect("plan ABI-preserving hot-swap");

        assert!(plan.abi_identical);
        assert_eq!(plan.rebuilt_packages, vec!["libssl_sim"]);
        assert_eq!(plan.skipped_rebuild_count, 11);
        assert_eq!(plan.hotswapped_downstream.len(), 11);
        assert_eq!(plan.old_abi_digest, plan.new_abi_digest);
        assert!(plan.added_symbols.is_empty());
        assert!(plan.removed_symbols.is_empty());
        assert!(plan.changed_symbols.is_empty());

        let receipt = apply_abi_hotswap(&plan, &libssl_path, &libssl_patched_path)
            .expect("apply ABI-preserving hot-swap");
        assert_eq!(receipt.installed_path, libssl_path);
        assert!(receipt.backup_path.as_ref().is_some_and(|p| p.exists()));
        assert!(receipt.new_raw_blake3.starts_with("blake3:"));

        // 7. Re-run client_app WITHOUT relinking or rebuilding any downstream package!
        let after_out = Command::new(&client_bin)
            .output()
            .expect("run client_app after hot-swap");
        assert!(after_out.status.success());
        assert_eq!(
            String::from_utf8_lossy(&after_out.stdout).trim(),
            "CVE-2026-FIXED"
        );

        // 8. Compile ABI-breaking libssl_sim.so (renames exported symbol)
        let ssl_break_c = root.join("ssl_sim_break.c");
        fs::write(
            &ssl_break_c,
            "const char* ssl_sim_status_v2(void) { return \"CVE-2026-BREAKING\"; }\n",
        )
        .expect("write ssl_sim_break.c");

        let libssl_breaking_path = root.join("libssl_sim_breaking.so");
        run_gcc(
            &[
                "-shared".to_owned(),
                "-fPIC".to_owned(),
                "-Wl,-soname,libssl_sim.so".to_owned(),
                "-o".to_owned(),
                libssl_breaking_path.display().to_string(),
                ssl_break_c.display().to_string(),
            ],
            root,
        );

        let breaking_plan = plan_security_patch_hotswap(
            &graph,
            "libssl_sim",
            &libssl_path,
            &libssl_breaking_path,
        )
        .expect("plan ABI-breaking rebuild");

        assert!(!breaking_plan.abi_identical);
        assert_eq!(breaking_plan.skipped_rebuild_count, 0);
        assert!(breaking_plan.hotswapped_downstream.is_empty());
        assert_eq!(breaking_plan.rebuilt_packages.len(), 12);
        assert_eq!(breaking_plan.rebuilt_packages[0], "libssl_sim");
        assert_eq!(breaking_plan.rebuilt_packages[1], "libdownstream_01");
        assert_eq!(breaking_plan.rebuilt_packages[10], "libdownstream_10");
        assert_eq!(breaking_plan.rebuilt_packages[11], "client_app");
        assert_ne!(breaking_plan.old_abi_digest, breaking_plan.new_abi_digest);
        assert!(
            breaking_plan
                .removed_symbols
                .contains(&"ssl_sim_status".to_owned())
        );
        assert!(
            breaking_plan
                .added_symbols
                .contains(&"ssl_sim_status_v2".to_owned())
        );

        let refused = apply_abi_hotswap(&breaking_plan, &libssl_path, &libssl_breaking_path);
        assert!(
            matches!(refused, Err(RunError::Build(ref msg)) if msg.contains("refusing ABI hot-swap")),
            "expected RunError::Build refusing hot-swap, got {refused:?}"
        );
    }
}
