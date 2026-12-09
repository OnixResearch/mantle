# Node 4 & Node 10 of workflows/mantle-factory-loop.ncl:
# Clean idle handler when Kiln has no actionable work for OnixResearch/mantle.
# Pure Nushell (zero Python, zero POSIX).

def main [--terminal] {
    let stdin_text = ($in | default "")
    let matches = (
        $stdin_text
        | parse -r 'FACTORY_RUN_DIR=(?P<dir>[^\s"\\]+)'
        | get dir
        | uniq
    )
    let run_dir = if ($matches | length) == 1 { ($matches | first) } else { "" }

    if $terminal {
        if not ($run_dir | is-empty) {
            {
                schema: "mantle.factory-loop.verdict.v1"
                verdict: "IDLE"
                reason: "no_actionable_work_in_kiln"
            } | to json | save --force ($run_dir | path join "factory-verdict.json")
        }
        if not ($run_dir | is-empty) {
            print $"FACTORY_RUN_DIR=($run_dir)"
        }
        print "FACTORY_VERDICT=IDLE"
    } else {
        if not ($run_dir | is-empty) {
            print $"FACTORY_RUN_DIR=($run_dir)"
        }
        print "FACTORY_EXEC_OUTCOME=IDLE"
    }
}
