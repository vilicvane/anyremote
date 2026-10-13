#!/bin/bash
set -euo pipefail

if [[ $# != 4 ]]; then
    echo 'usage: run-matrix.sh BUILD_DIRECTORY NEW_RESULTS_DIRECTORY FIXTURE_PID CANVAS_WINDOW_ID' >&2
    exit 2
fi
build_dir=$1
results_dir=$2
fixture_pid=$3
canvas_id=$4
probe_bundle="$build_dir/AnyRemote Mac Probe.app"
canvas_title='AnyRemote Fixture — Canvas'
if [[ -e "$results_dir" ]]; then
    echo 'Use a new results directory to preserve previous evidence.' >&2
    exit 2
fi
mkdir -p "$results_dir"

run_probe() {
    local name=$1
    shift
    local case_dir="$results_dir/$name"
    local log="$case_dir/probe.jsonl" launch_log="$case_dir/launch.log"
    local launch_code=0 event code
    mkdir -p "$case_dir"

    # Headless probes must not steal focus from the fixture's input target.
    if /usr/bin/open -g -n -W "$probe_bundle" --args --output-dir "$case_dir" --target-pid "$fixture_pid" "$@" 2> "$launch_log"; then
        launch_code=0
    else
        launch_code=$?
    fi

    # A fast-exiting app can make open -W fail while registering its wait.
    # Require the probe's completed exit record regardless of Launch Services status.
    if [[ ! -f "$log" ]] ||
       ! event=$(/usr/bin/tail -n 1 "$log" | /usr/bin/plutil -extract event raw -o - - 2>> "$launch_log") ||
       [[ "$event" != exit ]] ||
       ! code=$(/usr/bin/tail -n 1 "$log" | /usr/bin/plutil -extract code raw -o - - 2>> "$launch_log"); then
        echo "$name: no valid final probe exit record (open status $launch_code)." >&2
        cat "$launch_log" >&2
        return 1
    fi
    if [[ "$code" != 0 ]]; then
        echo "$name: probe exited with code $code (open status $launch_code)." >&2
        cat "$log" "$launch_log" >&2
        return 1
    fi
    if [[ "$launch_code" != 0 ]]; then
        printf 'open exit status %s; final probe exit code is 0.\n' "$launch_code" >> "$launch_log"
    fi
}

fixture_action() {
    run_probe "$1" --mode fixture-command --action "$2"
}

log_value() {
    local file=$1 event=$2 key=$3
    /usr/bin/awk -v event="$event" 'index($0, "\"event\":\"" event "\"") { print; exit }' "$file" |
        /usr/bin/plutil -extract "$key" raw -o - -
}

wait_for_first_frame() {
    local name=$1 job=$2
    local log="$results_dir/$name/probe.jsonl"
    local deadline=$((SECONDS + 20))

    while (( SECONDS < deadline )); do
        if [[ -f "$log" ]] && /usr/bin/grep -q '"event":"frame"' "$log"; then
            if kill -0 "$job" 2>/dev/null; then
                return 0
            fi
            echo "$name: capture finished before its first frame could start the state phases." >&2
            return 1
        fi
        if ! kill -0 "$job" 2>/dev/null; then
            echo "$name: capture exited before producing a complete frame." >&2
            return 1
        fi
        # This bounded readiness check is part of the experiment, not frame pacing.
        sleep 0.1
    done

    echo "$name: no complete frame within the 20-second startup limit." >&2
    return 1
}

check_phase_timing() {
    local name=$1 changed=$2 restored=$3
    local log="$results_dir/$name/probe.jsonl"
    local first changed_at restored_at last
    first=$(log_value "$log" capture_summary firstTime)
    last=$(log_value "$log" capture_summary lastTime)
    changed_at=$(log_value "$results_dir/$changed/probe.jsonl" fixture_command uptime)
    restored_at=$(log_value "$results_dir/$restored/probe.jsonl" fixture_command uptime)

    # The probe's 11 seconds start after startCapture returns, not at our first-frame barrier.
    # Check the observed recovery interval instead of assuming startup and launches were free.
    if ! /usr/bin/awk -v first="$first" -v changed="$changed_at" -v restored="$restored_at" -v last="$last" '
        BEGIN {
            printf "{\"firstFrame\":%.6f,\"changeCommand\":%.6f,\"restoreCommand\":%.6f,\"lastFrame\":%.6f,\"recoverySeconds\":%.6f}\n",
                first, changed, restored, last, last - restored
            exit !(first < changed && changed < restored && last - restored >= 1)
        }' > "$results_dir/$name/phase-timing.json"; then
        echo "$name: insufficient capture time around the state phases; this run is inconclusive." >&2
        return 1
    fi
}

restore_fixture() {
    # These commands affect only the already-validated fixture PID.
    trap - EXIT
    fixture_action cleanup-show show || true
    fixture_action cleanup-restore restore || true
    fixture_action cleanup-uncover uncover || true
    fixture_action cleanup-animation stop-animation || true
}
trap restore_fixture EXIT

run_probe permissions --mode status
fixture_action animate-start animate
run_probe visible --mode capture --window-id "$canvas_id" --duration 4
fixture_action cover cover
run_probe covered --mode capture --window-id "$canvas_id" --duration 4
fixture_action uncover uncover

fixture_action focus-text focus-text
run_probe unicode-input --mode input --text MAC-REMOTE-FG-01 --input-exit-delay-ms 250

fixture_action animate-minimize animate
run_probe minimize-stream --mode capture --window-id "$canvas_id" --duration 11 &
capture_job=$!
wait_for_first_frame minimize-stream "$capture_job"
# Fixed phases are experimental stimuli, not product polling or frame pacing.
sleep 3
fixture_action minimize minimize
sleep 3
fixture_action restore restore
wait "$capture_job"
check_phase_timing minimize-stream minimize restore

fixture_action animate-hide animate
run_probe hide-stream --mode capture --window-id "$canvas_id" --duration 11 &
capture_job=$!
wait_for_first_frame hide-stream "$capture_job"
sleep 3
fixture_action hide hide
sleep 3
fixture_action show show
wait "$capture_job"
check_phase_timing hide-stream hide show

# AX returns before minimize/restore animations finish; keep them after captures.
run_probe ax-inspect --mode ax --window-title "$canvas_title" --action inspect
run_probe ax-minimize --mode ax --window-title "$canvas_title" --action minimize
run_probe ax-restore --mode ax --window-title "$canvas_title" --action restore

run_probe inventory-after --mode inventory
printf 'Matrix completed; compare probe JSONL with the fixture event log: %s\n' "$results_dir"
