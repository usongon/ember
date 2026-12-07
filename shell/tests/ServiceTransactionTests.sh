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
uid=501
paths=("$helper_dir/$helper" "$helper_plist" "$bin/ember" "$bin/emberd" "$agent_plist")
mkdir -p "$stage" "$fixture/jobs"

# Live snapshots with the same public version must identify both backend builds.
(
    expected_version=0.0.2
    expected_build=$(cat "$(dirname "$0")/../../crates/ember-proto/BACKEND_BUILD")
    previous_build=$((expected_build - 1))
    job_running() { return 0; }
    as_user() {
        if [[ "$1" == "$stage/ember" ]]; then printf '%s\n' "$snapshot"; else "$@"; fi
    }
    for builds in "$expected_build $expected_build" "$previous_build $expected_build" "$expected_build $previous_build" \
                  "null $expected_build" "$expected_build null" 'null null'; do
        read -r db hb <<<"$builds"
        snapshot='{"daemon_version":"0.0.2","desired_disablesleep":false,"helper":{"version":"0.0.2","connected":true,"actual":false}}'
        snapshot=$(/usr/bin/perl -MJSON::PP -e '
            my ($s, $db, $hb) = @ARGV; my $data = decode_json($s);
            $data->{daemon_build} = 0 + $db unless $db eq "null";
            $data->{helper}{build} = 0 + $hb unless $hb eq "null";
            print encode_json($data)' "$snapshot" "$db" "$hb")
        if [[ "$db" == "$expected_build" && "$hb" == "$expected_build" ]]; then
            ready || { echo 'matching builds rejected' >&2; exit 1; }
        elif ready; then
            echo "stale build accepted: $builds" >&2; exit 1
        fi
    done
)

# A leftovers-only ./bin directory must never select an old privileged payload.
(
    src="$fixture/checkout"
    mkdir -p "$src/scripts" "$src/shell" "$src/bin" "$src/tools" "$src/crates/ember-proto"
    cp "$(dirname "$0")/../../scripts/install.sh" "$src/scripts/"
    cp "$(dirname "$0")/../../Cargo.toml" "$src/"
    cp "$(dirname "$0")/../../crates/ember-proto/BACKEND_BUILD" "$src/crates/ember-proto/"
    touch "$src/shell/install-helper.sh" "$src/shell/uninstall-helper.sh"
    for name in ember emberd ember-helper; do
        printf '#!/bin/sh\nexit 97\n' > "$src/bin/$name"
        chmod +x "$src/bin/$name"
    done
    printf '#!/bin/sh\necho 501\n' > "$src/tools/id"
    printf '#!/bin/sh\necho "host: aarch64-apple-darwin"\n' > "$src/tools/rustc"
    cat > "$src/tools/cargo" <<'MOCK_CARGO'
#!/bin/bash
set -eu
target=$CARGO_BUILD_TARGET
while (( $# > 0 )); do
    case "$1" in --target) target=$2; shift ;; --target-dir) output=$2; shift ;; esac
    shift
done
mkdir -p "$output/$target/release"
for name in ember emberd ember-helper; do echo "new $name" > "$output/$target/release/$name"; done
MOCK_CARGO
    printf '#!/bin/sh\nprintf "%%s\\n" "$@" > "$PWD/authorization-args"\nexit 98\n' > "$src/tools/sudo"
    chmod +x "$src/tools/"*
    rc=0
    SUDO_UID=501 PATH="$src/tools:$PATH" CARGO_TARGET_DIR="$src/build output" CARGO_BUILD_TARGET=other \
        /bin/bash "$src/scripts/install.sh" || rc=$?
    [[ "$rc" == 98 ]] || { echo "source build failed before the simulated authorization (exit $rc)" >&2; exit 1; }
    for name in ember emberd ember-helper; do
        /usr/bin/grep -Fxq "$src/build output/aarch64-apple-darwin/release/$name" "$src/authorization-args" ||
            { echo "installer skipped newly built $name" >&2; exit 1; }
    done
)

# Derive the LaunchDaemon's identity from the staged binary before any install.
printf 'int main(void) { return 0; }\n' | xcrun clang -x c - -o "$stage/emberd"
/usr/bin/codesign --force --sign - --options runtime "$stage/emberd" 2>/dev/null
cdhash=$(/usr/bin/codesign -d --verbose=4 "$stage/emberd" 2>&1 | /usr/bin/awk -F= '$1 == "CDHash" {print $2}')
[[ "$cdhash" =~ ^[0-9a-f]{40}$ ]]
make_plists
[[ "$(/usr/bin/plutil -extract ProgramArguments.2 raw "$stage/$helper.plist")" == "$uid" ]]
[[ "$(/usr/bin/plutil -extract ProgramArguments.3 raw "$stage/$helper.plist")" == "$cdhash" ]]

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
# The previous public release used only the socket path in the helper arguments.
/usr/bin/plutil -remove ProgramArguments.3 "$stage/$helper.plist"
/usr/bin/plutil -remove ProgramArguments.2 "$stage/$helper.plist"
/bin/cp "$stage/$helper.plist" "$helper_plist"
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
