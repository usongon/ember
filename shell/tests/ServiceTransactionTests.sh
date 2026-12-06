#!/bin/bash
# Exercise the real file snapshot/rollback and job orchestration with local fixtures.
set -euo pipefail
source "$(dirname "$0")/../install-helper.sh"
fixture=$(/usr/bin/mktemp -d)
trap '/bin/rm -rf "$fixture"' EXIT
stage="$fixture/stage"
bin="$fixture/bin"
helper_dir="$fixture/tools"
helper_plist="$fixture/daemon.plist"
runtime="$fixture/home/runtime"
agents="$fixture/home/LaunchAgents"
agent_plist="$agents/agent.plist"
agent=agent
helper=helper
domain=gui/501
paths=("$helper_dir/$helper" "$helper_plist" "$bin/ember" "$bin/emberd" "$agent_plist")
mkdir -p "$stage" "$fixture/jobs"

as_user() { "$@"; }
write_bin() { "$@"; }
make_plists() { :; }
lock_installer() { :; }
trusted_previous_helper() { :; }
job_disabled() { echo false; }
job_policy() { :; }
job_loaded() { [[ -f "$fixture/jobs/${1##*/}" ]]; }
job_running() { job_loaded "$1"; }
stop_job() { rm -f "$fixture/jobs/${1##*/}"; }
bootstrap_helper() { touch "$fixture/jobs/$helper"; }
bootstrap_agent() {
    if [[ -e "$fixture/bootstrap" ]]; then rm "$fixture/bootstrap"; return 1; fi
    touch "$fixture/jobs/$agent"
}
wait_for_services() { [[ ! -e "$fixture/handshake" ]]; }
restore_sleep() { echo restored >> "$fixture/power"; [[ ! -e "$fixture/power-error" ]]; }
place_files() {
    local i
    for i in "${!files[@]}"; do
        printf 'release %s\n' "$i" > "$stage/new"
        /usr/bin/install -S -m 755 "$stage/new" "${files[$i]}"
        if [[ "$i" == 2 && -f "$fixture/copy" ]]; then return 1; fi
    done
}
attempt() {
    local expected=$1 operation=$2 result
    set +e
    (set -e; transaction "$operation") 2>"$fixture/error"
    result=$?
    set -e
    if [[ "$expected" == success && "$result" != 0 || "$expected" == failure && "$result" == 0 ]]; then
        cat "$fixture/error" >&2
        echo "Unexpected exit $result from $operation" >&2
        exit 1
    fi
}
snapshot() {
    local f
    for f in "${paths[@]}"; do
        if [[ -f "$f" ]]; then /usr/bin/stat -f '%u:%g:%OLp' "$f"; /usr/bin/cksum "$f"; else echo missing; fi
    done
    ls "$fixture/jobs"
}

before=$(snapshot)
touch "$fixture/copy"
attempt failure install
[[ "$(snapshot)" == "$before" ]]
rm "$fixture/copy"
attempt success install
echo 'user setting' > "$runtime/config.toml"
for f in "${paths[@]}"; do echo 'older build' > "$f"; chmod 751 "$f"; done
before=$(snapshot)
for fault in copy bootstrap handshake; do
    touch "$fixture/$fault"
    attempt failure install
    [[ "$(snapshot)" == "$before" ]]
    rm -f "$fixture/$fault"
done
rm "$fixture/jobs/$agent" "$agent_plist"
before=$(snapshot)
touch "$fixture/bootstrap"
attempt failure install
[[ "$(snapshot)" == "$before" ]]
attempt success install
before=$(snapshot)
touch "$fixture/power-error"
attempt failure uninstall
[[ "$(snapshot)" == "$before" ]]
rm "$fixture/power-error"
attempt success uninstall
[[ "$(cat "$runtime/config.toml")" == 'user setting' && -z "$(ls "$fixture/jobs")" ]]
for f in "${paths[@]}"; do [[ ! -e "$f" ]]; done
[[ -z "$(find "$fixture" -name '.ember-rollback.*' -print -quit)" ]]
echo 'Service transaction fixtures passed'
