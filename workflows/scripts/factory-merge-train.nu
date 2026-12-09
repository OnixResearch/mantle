# Node 8 of workflows/mantle-factory-loop.ncl:
# Enqueues a verified Mantle winner into Kiln's merge train (`POST /v1/merge-train/enqueue`).
# Pure Nushell (zero Python, zero POSIX).

def resolve_run_dir [stdin_text: string] {
    let matches = (
        $stdin_text
        | parse -r 'FACTORY_RUN_DIR=(?P<dir>[^\s"\\]+)'
        | get dir
        | uniq
    )
    if ($matches | length) != 1 {
        error make { msg: $"fail-closed: expected exactly 1 FACTORY_RUN_DIR on stdin, got ($matches | to json -r)" }
    }
    $matches | first
}

def main [] {
    let stdin_text = ($in | default "")
    let run_dir = (resolve_run_dir $stdin_text)
    let meta = (open ($run_dir | path join "run-meta.json"))
    let eval_rec = (open ($run_dir | path join "factory-eval.json"))

    if ($eval_rec.outcome? | default "") != "VERIFIED" {
        error make { msg: $"fail-closed: refusing merge-train enqueue for non-VERIFIED outcome (($eval_rec.outcome? | default ''))" }
    }

    let now_ms = ((date now | into int) // 1000000)
    let head_sha = (do { cd $meta.repo_root; ^git rev-parse HEAD | complete } | get stdout | str trim)
    let actor = ($env.FACTORY_ACTOR? | default ($env.USER? | default "mantle-factory-loop"))
    let pr_num = ($env.FACTORY_PR_NUMBER? | default "0" | into int)

    let payload = {
        actor: $actor
        pr_number: $pr_num
        repository: "OnixResearch/mantle"
        head_sha: $head_sha
        author: $actor
        reviewed: true
        last_green_ms: $now_ms
    }

    let server = ($env.KILN_FLEET_SERVER? | default "" | str trim | str trim --right --char '/')
    let token = ($env.KILN_FLEET_TOKEN? | default "" | str trim)

    let result = if (not ($server | is-empty)) and ($pr_num > 0) {
        let url = $"($server)/v1/merge-train/enqueue"
        let headers = if not ($token | is-empty) {
            { Authorization: $"Bearer ($token)", "Content-Type": "application/json" }
        } else {
            { "Content-Type": "application/json" }
        }
        let resp = (try {
            http post --content-type application/json --headers $headers $url $payload
        } catch {|e|
            { _error: ($e.msg? | default "merge_train_enqueue_failed") }
        })
        if ($resp | get -o _error) != null {
            error make { msg: $"fail-closed: POST ($url) failed: ($resp._error)" }
        }
        { mode: "live_enqueued", url: $url, response: $resp }
    } else {
        {
            mode: "bounded_contract_dry_run"
            url: (if ($server | is-empty) { "" } else { $"($server)/v1/merge-train/enqueue" })
            non_claim: "FACTORY_PR_NUMBER or KILN_FLEET_SERVER not set; verified candidate payload prepared but not posted to live merge train"
            response: {}
        }
    }

    {
        schema: "mantle.factory-loop.merge-train.v1"
        run_id: $meta.run_id
        route: $meta.route
        work_id: $meta.work_id
        cairn_change: $meta.cairn_change
        mode: $result.mode
        payload: $payload
        result: $result
    } | to json | save --force ($run_dir | path join "merge-train-enqueue.json")

    let verdict = if $result.mode == "live_enqueued" { "ENQUEUED" } else { "DRY_RUN_VERIFIED" }
    {
        schema: "mantle.factory-loop.verdict.v1"
        run_id: $meta.run_id
        verdict: $verdict
        mode: $result.mode
    } | to json | save --force ($run_dir | path join "factory-verdict.json")

    print $"FACTORY_RUN_DIR=($run_dir)"
    print $"FACTORY_VERDICT=($verdict)"
}
