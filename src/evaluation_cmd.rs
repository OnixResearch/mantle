#![forbid(unsafe_code)]

//! Evaluation application: execute, verify output/report evidence, then render.
use std::path::Path;
use std::path::PathBuf;

use crunch_eval::EvalCacheStatus;
use crunch_eval::IncrementalEvalCache;
use serde::Deserialize;
use serde::Serialize;

use crate::RunError;
use crate::evaluator_budget;

/// Stable machine-readable incremental evaluation cache status.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum EvalCacheDiagnosticStatus {
    Miss,
    HitMemory,
    HitDisk,
}

impl EvalCacheDiagnosticStatus {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Miss => "miss",
            Self::HitMemory => "hit_memory",
            Self::HitDisk => "hit_disk",
        }
    }
}

impl From<EvalCacheStatus> for EvalCacheDiagnosticStatus {
    fn from(status: EvalCacheStatus) -> Self {
        match status {
            EvalCacheStatus::Miss => Self::Miss,
            EvalCacheStatus::HitMemory => Self::HitMemory,
            EvalCacheStatus::HitDisk => Self::HitDisk,
        }
    }
}

/// Diagnostic payload emitted when `--eval-cache-dir` is enabled on `mantle eval`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct EvalCacheDiagnostic {
    pub(crate) cache_status: EvalCacheDiagnosticStatus,
    pub(crate) cache_key: String,
    pub(crate) tracked_files: usize,
}

/// Structured evaluation output and optional incremental cache telemetry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct EvalExecutionReport {
    pub(crate) output_json: String,
    pub(crate) cache_diagnostic: Option<EvalCacheDiagnostic>,
}

/// Borrowed inputs for `mantle eval`.
pub(crate) struct EvalRunRequest<'a> {
    pub(crate) file: &'a Path,
    pub(crate) import_paths: &'a [PathBuf],
    pub(crate) budget_policy: Option<&'a Path>,
    pub(crate) budget_report: Option<&'a Path>,
    pub(crate) roots: &'a [String],
    pub(crate) is_all_roots: bool,
    pub(crate) eval_cache_dir: Option<&'a Path>,
}

pub(crate) fn stream_plan() -> Result<mantle_application_contract::EffectPlan, RunError> {
    mantle_application_contract::evaluation::evaluation_effect_plan(
        mantle_application_contract::evaluation::EvaluationEffect::Output,
    )
    .map_err(|error| RunError::Internal(format!("planning evaluation stream: {}", error.code())))
}

/// The native ledger's terminal state is evaluation/conversion evidence, not a build outcome.
pub(crate) fn classify_stream_record(
    plan: &mantle_application_contract::EffectPlan,
    record: &crunch_evaluation_stream_core::StreamRecordValue,
) -> Result<(), RunError> {
    use crunch_evaluation_stream_core::RunDisposition;
    use crunch_evaluation_stream_core::StreamRecordValue;
    use crunch_evaluation_stream_core::TerminalState;
    let is_succeeded = match record {
        StreamRecordValue::RootTerminal(root) => root.terminal_state() == TerminalState::Succeeded,
        StreamRecordValue::RunSummary(summary) => summary.disposition() == RunDisposition::Success,
        StreamRecordValue::RunStart(_) | StreamRecordValue::RootDiscovered(_) => return Ok(()),
    };
    let effect = mantle_application_contract::evaluation::EvaluationEffect::Output;
    crate::build_observation::classify(plan, effect.identity(), effect.kind(), is_succeeded)
}

pub(crate) fn run(request: &EvalRunRequest<'_>) -> Result<(), RunError> {
    let report = execute(request)?;
    if let Some(diagnostic) = &report.cache_diagnostic {
        tracing::info!(
            cache_status = diagnostic.cache_status.as_str(),
            cache_key = %diagnostic.cache_key,
            tracked_files = diagnostic.tracked_files,
            "mantle eval incremental cache status"
        );
        if let Ok(encoded) = serde_json::to_string(diagnostic) {
            eprintln!("{encoded}");
        }
    }
    println!("{}", report.output_json);
    Ok(())
}

pub(crate) fn execute(request: &EvalRunRequest<'_>) -> Result<EvalExecutionReport, RunError> {
    if request.budget_policy.is_some() != request.budget_report.is_some() {
        return Err(RunError::Eval("evaluation budget policy and report path must be provided together".to_string()));
    }
    if request.budget_policy.is_some() && request.eval_cache_dir.is_some() {
        return Err(RunError::Eval("--eval-cache-dir cannot be combined with --budget-policy".to_string()));
    }
    let Some((policy, report)) = request.budget_policy.zip(request.budget_report) else {
        return evaluate_unbudgeted(request);
    };
    let selection = if request.is_all_roots {
        evaluator_budget::EvaluationSelection::AllRoots
    } else if request.roots.is_empty() {
        evaluator_budget::EvaluationSelection::WholeValue
    } else {
        evaluator_budget::EvaluationSelection::SelectedRoots(request.roots.to_vec())
    };
    let evaluated = evaluator_budget::run_budgeted_file(request.file, request.import_paths, policy, report, selection)?;
    if let Some(error) = evaluator_budget::terminal_failure(&evaluated) {
        return Err(error);
    }
    let output_json = evaluated
        .output_json
        .ok_or_else(|| RunError::Internal("evaluation worker succeeded without output".to_string()))?;
    Ok(EvalExecutionReport {
        output_json,
        cache_diagnostic: None,
    })
}

pub(crate) fn verify_json(json: &str) -> Result<(), RunError> {
    serde_json::from_str::<serde::de::IgnoredAny>(json)
        .map(|_| ())
        .map_err(|error| RunError::Eval(format!("evaluation returned invalid JSON: {error}")))
}

fn evaluate_unbudgeted(request: &EvalRunRequest<'_>) -> Result<EvalExecutionReport, RunError> {
    let effect = mantle_application_contract::evaluation::EvaluationEffect::Output;
    let plan = mantle_application_contract::evaluation::evaluation_effect_plan(effect)
        .map_err(|error| RunError::Internal(format!("planning evaluation: {}", error.code())))?;
    let outcome = (|| {
        let search_dirs = crate::build_cmd::build_import_paths(request.import_paths)?;
        if let Some(cache_dir) = request.eval_cache_dir {
            let mut cache = IncrementalEvalCache::with_disk_dir(cache_dir);
            let cached = if request.roots.is_empty() {
                cache.eval_file_to_json(request.file, &search_dirs)
            } else {
                cache.eval_file_selected_roots(request.file, &search_dirs, request.roots)
            }
            .map_err(|error| RunError::Eval(error.to_string()))?;
            verify_json(&cached.json)?;
            debug_assert!(!cached.cache_key.is_empty());
            let diagnostic = EvalCacheDiagnostic {
                cache_status: cached.status.into(),
                cache_key: cached.cache_key,
                tracked_files: cached.tracked_files.len(),
            };
            return Ok(EvalExecutionReport {
                output_json: cached.json,
                cache_diagnostic: Some(diagnostic),
            });
        }
        let json = crunch_eval::evaluate_to_json(request.file, &search_dirs)
            .map_err(|error| RunError::Eval(error.to_string()))?;
        verify_json(&json)?;
        Ok(EvalExecutionReport {
            output_json: json,
            cache_diagnostic: None,
        })
    })();
    crate::build_observation::classify(&plan, effect.identity(), effect.kind(), outcome.is_ok())?;
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_scalar_null_and_empty_collections_are_valid_outputs() {
        for json in ["null", "false", "0", "\"\"", "[]", "{}"] {
            assert!(verify_json(json).is_ok(), "valid evaluator value {json}");
        }
    }

    #[test]
    fn truncated_and_multiple_values_are_not_successful_evaluations() {
        for json in ["", "{", "null null", "[1,]"] {
            assert!(verify_json(json).is_err(), "invalid evaluator value {json}");
        }
    }

    #[test]
    fn eval_cache_dir_records_miss_then_hit_disk_and_invalidates_on_imported_file_edit() {
        let temp = tempfile::tempdir().expect("create tempdir for eval cache test");
        let helper_path = temp.path().join("helper.ncl");
        let entry_path = temp.path().join("entry.ncl");
        let cache_dir = temp.path().join("eval-cache");

        std::fs::write(&helper_path, "{ value = 41 }\n").expect("write helper.ncl");
        std::fs::write(&entry_path, "let h = import \"helper.ncl\" in { answer = h.value + 1 }\n")
            .expect("write entry.ncl");

        let request = EvalRunRequest {
            file: &entry_path,
            import_paths: &[],
            budget_policy: None,
            budget_report: None,
            roots: &[],
            is_all_roots: false,
            eval_cache_dir: Some(&cache_dir),
        };

        // 1. Cold invocation -> Miss.
        let first = execute(&request).expect("first cached eval must succeed");
        let first_diag = first
            .cache_diagnostic
            .as_ref()
            .expect("cache diagnostic must be present when eval_cache_dir is set");
        assert_eq!(first_diag.cache_status, EvalCacheDiagnosticStatus::Miss);
        assert_eq!(first_diag.cache_key.len(), 64);
        assert!(first_diag.tracked_files >= 2);
        let first_value: serde_json::Value =
            serde_json::from_str(&first.output_json).expect("first output must be valid JSON");
        assert_eq!(first_value, serde_json::json!({ "answer": 42 }));

        // Verify diagnostic JSON encodes `cache_status` and `cache_key`.
        let encoded_diag: serde_json::Value =
            serde_json::to_value(first_diag).expect("diagnostic must serialize to JSON");
        assert_eq!(encoded_diag["cache_status"], serde_json::json!("miss"));
        assert_eq!(encoded_diag["cache_key"], serde_json::json!(first_diag.cache_key));

        // 2. Second invocation (fresh process/cache reading same disk dir) -> HitDisk + byte-identical
        //    output.
        let second = execute(&request).expect("second cached eval must succeed");
        let second_diag = second.cache_diagnostic.as_ref().expect("second invocation must emit cache diagnostic");
        assert_eq!(second_diag.cache_status, EvalCacheDiagnosticStatus::HitDisk);
        assert_eq!(second_diag.cache_key, first_diag.cache_key);
        assert_eq!(second.output_json, first.output_json);

        let encoded_hit: serde_json::Value =
            serde_json::to_value(second_diag).expect("hit diagnostic must serialize to JSON");
        assert_eq!(encoded_hit["cache_status"], serde_json::json!("hit_disk"));

        // 3. Edit imported helper.ncl by 1 byte ('1' -> '2') -> clean invalidation (Miss).
        std::fs::write(&helper_path, "{ value = 42 }\n").expect("mutate helper.ncl by 1 byte");
        let third = execute(&request).expect("third cached eval after import edit must succeed");
        let third_diag = third.cache_diagnostic.as_ref().expect("third invocation must emit cache diagnostic");
        assert_eq!(third_diag.cache_status, EvalCacheDiagnosticStatus::Miss);
        assert_ne!(third_diag.cache_key, first_diag.cache_key);
        let third_value: serde_json::Value =
            serde_json::from_str(&third.output_json).expect("third output must be valid JSON");
        assert_eq!(third_value, serde_json::json!({ "answer": 43 }));

        // 4. Fourth invocation on edited state -> HitDisk + byte-identical to third.
        let fourth = execute(&request).expect("fourth cached eval must hit disk");
        let fourth_diag = fourth.cache_diagnostic.as_ref().expect("fourth invocation must emit cache diagnostic");
        assert_eq!(fourth_diag.cache_status, EvalCacheDiagnosticStatus::HitDisk);
        assert_eq!(fourth_diag.cache_key, third_diag.cache_key);
        assert_eq!(fourth.output_json, third.output_json);
    }

    #[test]
    fn eval_without_cache_dir_remains_backwards_compatible() {
        let temp = tempfile::tempdir().expect("create tempdir");
        let entry_path = temp.path().join("simple.ncl");
        let cache_dir = temp.path().join("cache");
        std::fs::write(&entry_path, "{ ok = true, count = 7 }\n").expect("write simple.ncl");

        let uncached = execute(&EvalRunRequest {
            file: &entry_path,
            import_paths: &[],
            budget_policy: None,
            budget_report: None,
            roots: &[],
            is_all_roots: false,
            eval_cache_dir: None,
        })
        .expect("uncached eval must succeed");
        assert!(uncached.cache_diagnostic.is_none());

        let cached = execute(&EvalRunRequest {
            file: &entry_path,
            import_paths: &[],
            budget_policy: None,
            budget_report: None,
            roots: &[],
            is_all_roots: false,
            eval_cache_dir: Some(&cache_dir),
        })
        .expect("cached eval must succeed");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&uncached.output_json).expect("valid uncached json"),
            serde_json::from_str::<serde_json::Value>(&cached.output_json).expect("valid cached json"),
        );
    }

    #[test]
    fn eval_cache_dir_and_budget_policy_conflict_fails_closed() {
        let temp = tempfile::tempdir().expect("create tempdir");
        let entry_path = temp.path().join("simple.ncl");
        let policy_path = temp.path().join("policy.json");
        let report_path = temp.path().join("report.json");
        let cache_dir = temp.path().join("cache");
        std::fs::write(&entry_path, "{ ok = true }\n").expect("write simple.ncl");

        let err = execute(&EvalRunRequest {
            file: &entry_path,
            import_paths: &[],
            budget_policy: Some(&policy_path),
            budget_report: Some(&report_path),
            roots: &[],
            is_all_roots: false,
            eval_cache_dir: Some(&cache_dir),
        })
        .expect_err("combining --eval-cache-dir and --budget-policy must fail closed");
        assert!(matches!(err, RunError::Eval(_)));
        assert!(err.to_string().contains("--eval-cache-dir"));
    }
}
