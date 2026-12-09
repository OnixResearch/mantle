# Node 0 of workflows/mantle-factory-loop.ncl:
# Consumes actionable work from Kiln (`GET /v1/work?repo=OnixResearch/mantle&actionable_only=true&compact=true`),
# classifies architectural vs perf Cairn changes, and emits FACTORY_ROUTE=ARENA|HILLCLIMB|IDLE.
# Pure Nushell (zero Python, zero POSIX).

const ARCHITECTURAL_CAIRN_CHANGES = [
    "distribute-rust-compilation-units"
    "pipeline-rust-interface-readiness"
    "reuse-warm-rust-workspaces"
    "run-cargo-build-scripts-as-plan-units"
    "adopt-casita-store-backend"
]

def resolve_candidate_commit [] {
    let jj_res = (^jj log -r "@" -n 1 --no-graph -T "commit_id" | complete)
    if ($jj_res.exit_code == 0) and (not ($jj_res.stdout | str trim | is-empty)) {
        return ($jj_res.stdout | str trim)
    }
    let git_res = (^git rev-parse HEAD | complete)
    if ($git_res.exit_code == 0) and (not ($git_res.stdout | str trim | is-empty)) {
        return ($git_res.stdout | str trim)
    }
    error make { msg: "fail-closed: unable to resolve candidate commit via jj or git" }
}

def query_kiln_actionable_work [] {
    let server = ($env.KILN_FLEET_SERVER? | default "" | str trim | str trim --right --char '/')
    let token = ($env.KILN_FLEET_TOKEN? | default "" | str trim)
    if not ($server | is-empty) {
        let url = $"($server)/v1/work?repo=OnixResearch/mantle&actionable_only=true&compact=true"
        let headers = if not ($token | is-empty) { { Authorization: $"Bearer ($token)" } } else { {} }
        let resp = (try { http get --headers $headers $url } catch {|e| { _error: ($e.msg? | default "http_get_failed") } })
        if ($resp | get -o _error) == null {
            let items = ($resp | get -o items | default ($resp | get -o work | default []))
            return { source: "kiln_http_v1_work", url: $url, ok: true, items: $items, error: "" }
        }
        return { source: "kiln_http_v1_work", url: $url, ok: false, items: [], error: ($resp._error | into string) }
    }

    let kf = (which kiln-fleet | get -o 0.path | default "")
    if not ($kf | is-empty) {
        let r = (^$kf work | complete)
        if $r.exit_code == 0 {
            let parsed = (try { $r.stdout | from json } catch { {} })
            let all_items = ($parsed | get -o items | default ($parsed | get -o work | default []))
            let filtered = ($all_items | where {|it|
                let repo = ($it | get -o repository | default ($it | get -o repo | default "") | str downcase)
                $repo == "onixresearch/mantle"
            })
            return { source: "kiln_fleet_cli", url: "", ok: true, items: $filtered, error: "" }
        }
        return { source: "kiln_fleet_cli", url: "", ok: false, items: [], error: ($r.stderr | str trim) }
    }

    { source: "unavailable_kiln_endpoint", url: "", ok: false, items: [], error: "neither KILN_FLEET_SERVER nor kiln-fleet binary available" }
}

def extract_cairn_change [item: record] {
    let explicit = ($item | get -o cairn_change | default ($item | get -o change | default "") | str trim)
    if not ($explicit | is-empty) {
        return $explicit
    }
    let title = ($item | get -o title | default ($item | get -o summary | default "") | into string)
    for target in $ARCHITECTURAL_CAIRN_CHANGES {
        if ($title | str contains $target) {
            return $target
        }
    }
    ""
}

def main [] {
    let _stdin = ($in | default "")
    let repo_root = ($env.MANTLE_REPO_ROOT? | default (pwd) | str trim)
    cd $repo_root

    let commit = (resolve_candidate_commit)
    let run_id = $"mantle-factory-(date now | format date '%Y%m%dT%H%M%S%f')-($nu.pid)"
    let base_dir = ($env.MANTLE_FACTORY_RUN_BASE? | default ($repo_root | path join "target" "mantle-factory-loop") | str trim)
    let run_dir = ($env.MANTLE_FACTORY_RUN_DIR? | default ($base_dir | path join $run_id) | str trim)
    mkdir $run_dir

    let intake = (query_kiln_actionable_work)
    let forced_change = ($env.FACTORY_CAIRN_CHANGE? | default "" | str trim)

    let selected = if not ($forced_change | is-empty) {
        let is_arch = ($ARCHITECTURAL_CAIRN_CHANGES | any {|c| $c == $forced_change })
        {
            route: (if $is_arch { "ARENA" } else { "HILLCLIMB" })
            work_id: $"manual:($forced_change)"
            cairn_change: $forced_change
            scope: ($env.FACTORY_SCOPE? | default "" | str trim)
            reason: "explicit_factory_cairn_change_override"
        }
    } else if not ($intake.items | is-empty) {
        let first_item = ($intake.items | first)
        let change = (extract_cairn_change $first_item)
        let work_id = ($first_item | get -o id | default ($first_item | get -o work_id | default "unknown") | into string)
        let scope = ($first_item | get -o scope | default ($first_item | get -o unit | default "") | into string)
        let is_arch = (not ($change | is-empty)) and ($ARCHITECTURAL_CAIRN_CHANGES | any {|c| $c == $change })
        {
            route: (if $is_arch { "ARENA" } else { "HILLCLIMB" })
            work_id: $work_id
            cairn_change: $change
            scope: $scope
            reason: (if $is_arch { "architectural_cairn_breakthrough" } else { "actionable_perf_or_quality_work" })
        }
    } else {
        {
            route: "IDLE"
            work_id: ""
            cairn_change: ""
            scope: ""
            reason: (if $intake.ok { "no_actionable_work_in_kiln" } else { $"kiln_intake_unavailable:($intake.error)" })
        }
    }

    let started_ms = ((date now | into int) // 1000000)
    {
        schema: "mantle.factory-loop.run-meta.v1"
        run_id: $run_id
        repo_root: $repo_root
        candidate_commit: $commit
        run_dir: $run_dir
        intake_source: $intake.source
        intake_ok: $intake.ok
        actionable_count: ($intake.items | length)
        route: $selected.route
        work_id: $selected.work_id
        cairn_change: $selected.cairn_change
        scope: $selected.scope
        reason: $selected.reason
        started_epoch_ms: $started_ms
    } | to json | save --force ($run_dir | path join "run-meta.json")

    $intake | to json | save --force ($run_dir | path join "work-intake.json")

    print $"FACTORY_RUN_DIR=($run_dir)"
    print $"FACTORY_RUN_ID=($run_id)"
    print $"FACTORY_ROUTE=($selected.route)"
    if not ($selected.cairn_change | is-empty) {
        print $"FACTORY_CAIRN_CHANGE=($selected.cairn_change)"
    }
    if not ($selected.scope | is-empty) {
        print $"FACTORY_SCOPE=($selected.scope)"
    }
    if not ($selected.work_id | is-empty) {
        print $"FACTORY_WORK_ID=($selected.work_id)"
    }
}
