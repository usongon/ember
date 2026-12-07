#!/bin/bash
# Executed from the root-owned, hash-verified staging directory created by EmberService.
set -euo pipefail
export PATH=/usr/bin:/bin:/usr/sbin:/sbin
umask 022

# The GUI passes its selected bundle language through the verified bootstrap.
installer_message() {
    if [[ ${EMBER_UI_LANGUAGE:-zh-Hans} == en ]]; then
        printf '%s\n' "$1"
    else
        printf '%s\n' "$2"
    fi
}

as_user() { /usr/bin/sudo -n -H -u "#$uid" "$@"; }

configure() {
    stage="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)"
    uid="${1:?Missing login UID}"
    expected_version="${2:?Missing backend version}"
    expected_build="${3:?Missing backend build}"
    [[ "$expected_build" =~ ^[1-9][0-9]*$ ]] || {
        installer_message "Invalid background service build number." "无效的后台构建号" >&2
        exit 1
    }
    [[ "$uid" =~ ^[1-9][0-9]*$ ]] || {
        installer_message "Invalid login user." "无效的登录用户" >&2
        exit 1
    }
    user_home="$(as_user /bin/sh -c 'printf %s "$HOME"')"
    [[ "$user_home" == /* && "$user_home" != / ]] || {
        installer_message "Could not locate the login user’s home directory." "无法确定用户主目录" >&2
        exit 1
    }

    agent=com.usongon.ember
    helper=com.usongon.ember.helper
    domain="gui/$uid"
    runtime="$user_home/Library/Application Support/ember"
    agents="$user_home/Library/LaunchAgents"
    agent_plist="$agents/$agent.plist"
    helper_dir=/Library/PrivilegedHelperTools
    helper_plist="/Library/LaunchDaemons/$helper.plist"
    bin=/usr/local/bin

    user_bin=false
    for dir in "/usr/local" "$bin"; do
        if [[ -e "$dir" || -L "$dir" ]]; then
            if ! root_directory "$dir" || as_user /bin/test -w "$dir"; then user_bin=true; fi
        fi
    done
}

# Homebrew may give the login user ownership of /usr/local or its bin directory.
# Only use root for writes through a chain of root-controlled directories.
root_directory() {
    [[ -d "$1" && ! -L "$1" && "$(/usr/bin/stat -f %u "$1")" == 0 ]] &&
        (( (8#$(/usr/bin/stat -f %OLp "$1") & 022) == 0 ))
}
write_bin() {
    if "$user_bin"; then as_user "$@"; else "$@"; fi
}

make_plists() {
    local label file cdhash
    /usr/bin/codesign --verify --strict "$stage/emberd" || return 1
    cdhash=$(/usr/bin/codesign -d --verbose=4 "$stage/emberd" 2>&1 |
        /usr/bin/awk -F= '$1 == "CDHash" {print $2}') || return 1
    [[ "$cdhash" =~ ^[0-9a-f]{40}$ ]] || {
        installer_message "The app is missing a valid daemon CDHash." "安装包缺少有效的守护进程 CDHash" >&2
        return 1
    }
    for label in "$agent" "$helper"; do
        file="$stage/$label.plist"
        /usr/bin/plutil -create xml1 "$file"
        /usr/bin/plutil -insert Label -string "$label" "$file"
        /usr/bin/plutil -insert RunAtLoad -bool YES "$file"
        /usr/bin/plutil -insert KeepAlive -bool YES "$file"
        /usr/bin/plutil -insert ProgramArguments -array "$file"
    done
    /usr/bin/plutil -insert ProgramArguments.0 -string "$helper_dir/$helper" "$stage/$helper.plist"
    /usr/bin/plutil -insert ProgramArguments.1 -string "$runtime/ember.sock" "$stage/$helper.plist"
    /usr/bin/plutil -insert ProgramArguments.2 -string "$uid" "$stage/$helper.plist"
    /usr/bin/plutil -insert ProgramArguments.3 -string "$cdhash" "$stage/$helper.plist"
    /usr/bin/plutil -insert ProgramArguments.0 -string "$bin/emberd" "$stage/$agent.plist"
    /usr/bin/plutil -insert StandardErrorPath -string "$runtime/emberd.log" "$stage/$agent.plist"
    /bin/chmod 644 "$stage/$agent.plist"
}

stop_job() {
    if /bin/launchctl print "$1" >/dev/null 2>&1; then
        /bin/launchctl bootout "$1" || return 1
        # bootout can return while the old job is still being torn down.
        local i
        for ((i=0; i<50; i++)); do
            /bin/launchctl print "$1" >/dev/null 2>&1 || return 0
            /bin/sleep 0.1
        done
        installer_message "launchd could not stop $1." "launchd 未能停止 $1" >&2
        return 1
    fi
}

stop_services() {
    stop_job "$domain/$agent"
    stop_job "system/$helper"
}

bootstrap_helper() { /bin/launchctl bootstrap system "$helper_plist"; }
bootstrap_agent() {
    /bin/launchctl asuser "$uid" /usr/bin/sudo -n -H -u "#$uid" /bin/launchctl bootstrap "$domain" "$agent_plist"
}

restore_sleep() {
    /usr/bin/pmset -a disablesleep 0 || return 1
    local failure
    failure=$(installer_message 'Could not confirm that system sleep was restored.' '未能确认系统已恢复休眠')
    /usr/bin/pmset -g | /usr/bin/awk -v failure="$failure" '
        tolower($1) == "sleepdisabled" || tolower($1) == "disablesleep" { found=1; restored=($2=="0") }
        END { if (!found || !restored) { print failure > "/dev/stderr"; exit 1 } }
    '
}

# Hold an advisory lock on an inherited file description for the entire transaction.
# macOS 13 ships system Perl with flock(2), including on systems without lockf(1).
lock_installer() {
    exec 9>>/private/var/run/com.usongon.ember.install.lock
    /usr/bin/perl -MFcntl=:flock -e '
        open my $fd, ">&=9" or die $!;
        my $busy = shift;
        local $SIG{ALRM} = sub { die "$busy\n" };
        alarm 30; flock($fd, LOCK_EX) or die $!;
    ' -- "$(installer_message 'The Ember installer is busy. Please try again.' 'Ember 安装程序正忙，请重试。')"
}

# Route every access to the user plist and any user-managed bin directory through the login UID.
file_op() {
    local index=$1
    shift
    case "$index" in
        0|1) "$@" ;;
        2|3) write_bin "$@" ;;
        4) as_user "$@" ;;
    esac
}

job_loaded() { /bin/launchctl print "$1" >/dev/null 2>&1; }
job_running() {
    local output key equals value extra
    output=$(/bin/launchctl print "$1" 2>/dev/null) || return 1
    while read -r key equals value extra; do
        if [[ "$key" == state && "$equals" == = ]]; then [[ "$value" == running ]]; return; fi
    done <<< "$output"
    return 1
}
job_disabled() {
    /bin/launchctl print-disabled "$1" |
        /usr/bin/awk -v label="\"$2\"" '$1==label && ($3=="disabled" || $3=="true") {disabled=1} END{print disabled ? "true" : "false"}'
}
job_policy() { /bin/launchctl "$1" "$2"; }

ready() {
    job_running "system/$helper" && job_running "$domain/$agent" || return 1
    # Both the live socket client and the JSON reader run as the login user.
    as_user "$stage/ember" status --live --json | as_user /usr/bin/perl -MJSON::PP -e '
        local $/; my $s = decode_json(<STDIN>);
        my $h = $s->{helper};
        my ($v, $b) = @ARGV;
        exit 1 unless $s->{daemon_version} eq $v && $h->{version} eq $v && $h->{connected}
            && defined($s->{daemon_build}) && $s->{daemon_build} eq $b && defined($h->{build}) && $h->{build} eq $b
            && !defined($h->{last_error}) && JSON::PP::is_bool($h->{actual})
            && JSON::PP::is_bool($s->{desired_disablesleep}) && $h->{actual} == $s->{desired_disablesleep};
    ' -- "$expected_version" "$expected_build"
}
wait_for_services() {
    local until=$((SECONDS + 15))
    while ! ready >/dev/null 2>&1; do
        if (( SECONDS >= until )); then
            installer_message "The background service could not confirm the power state using the current version." \
                "后台服务未能通过当前版本的实时连接确认电源状态。" >&2
            return 1
        fi
        /bin/sleep 0.5
    done
}

# A same-directory hard link preserves the original inode while install -S replaces its name.
# Rename instead for uninstall, symlinks, or a user who may rename but not link a root-owned file.
stash_files() {
    local i path previous
    for i in "${!files[@]}"; do
        path=${files[$i]}
        if file_op "$i" /bin/test -L "$path" || file_op "$i" /bin/test -f "$path"; then
            previous=$(file_op "$i" /usr/bin/mktemp -d "${path%/*}/.ember-rollback.XXXXXXXX")
            backups[$i]=$previous
            if [[ "$action" == install ]] && ! file_op "$i" /bin/test -L "$path" &&
                file_op "$i" /bin/ln "$path" "$previous/original" 2>/dev/null; then
                linked[$i]=true
            else
                file_op "$i" /bin/mv -h "$path" "$previous/original"
            fi
        elif file_op "$i" /bin/test -e "$path"; then
            installer_message "Could not replace $path. Check the file type." "无法替换文件 $path，请检查文件类型。" >&2
            return 1
        fi
        touched[$i]=true
    done
}

place_files() {
    file_op 0 /usr/bin/install -S -o root -g wheel -m 755 "$stage/ember-helper" "${files[0]}"
    file_op 1 /usr/bin/install -S -o root -g wheel -m 644 "$stage/$helper.plist" "${files[1]}"
    file_op 2 /usr/bin/install -S -m 755 "$stage/ember" "${files[2]}"
    file_op 3 /usr/bin/install -S -m 755 "$stage/emberd" "${files[3]}"
    file_op 4 /usr/bin/install -S -m 644 "$stage/$agent.plist" "${files[4]}"
}

trusted_previous_helper() {
    local path
    for path in "$helper_plist" "$helper_dir/$helper"; do
        root_directory "${path%/*}" && [[ -f "$path" && ! -L "$path" ]] &&
            [[ "$(/usr/bin/stat -f %u "$path")" == 0 ]] &&
            (( (8#$(/usr/bin/stat -f %OLp "$path") & 022) == 0 )) || return 1
    done
    # Only restart the original Ember job using its fixed root-controlled program.
    /usr/bin/plutil -convert json -o - "$helper_plist" | /usr/bin/perl -MJSON::PP -e '
        local $/; my $p = decode_json(<STDIN>);
        my $program = shift @ARGV;
        my %allowed = map { $_ => 1 } qw(Label ProgramArguments KeepAlive RunAtLoad);
        exit 1 if grep { !$allowed{$_} } keys %$p;
        exit 1 unless $p->{ProgramArguments}[0] eq $program;
    ' -- "$helper_dir/$helper"
}

original_job_state() {
    local target=$1 loaded=$2 running=$3
    if "$running"; then job_running "$target"
    elif "$loaded"; then job_loaded "$target"
    else ! job_loaded "$target"; fi
}

finish_transaction() {
    local rc=$1 i dir until failed=false
    trap - EXIT
    trap '' INT HUP TERM
    set +e
    if (( rc != 0 )); then
        installer_message "The operation failed. Restoring the previous background service." "操作失败，正在恢复之前的后台服务。" >&2
        if "$jobs_changed"; then
            stop_job "$domain/$agent" || failed=true
            stop_job "system/$helper" || failed=true
            restore_sleep || failed=true
        fi
        for i in "${!files[@]}"; do
            "${touched[$i]}" || continue
            dir=${backups[$i]}
            if [[ -n "$dir" ]]; then
                if "${linked[$i]}" && file_op "$i" /bin/test "$dir/original" -ef "${files[$i]}"; then
                    file_op "$i" /bin/rm -f "$dir/original" || failed=true
                else
                    file_op "$i" /bin/mv -fh "$dir/original" "${files[$i]}" || failed=true
                fi
            else
                file_op "$i" /bin/rm -f "${files[$i]}" || failed=true
            fi
        done
        if "$jobs_changed"; then
            if "$had_helper"; then
                if "$helper_disabled"; then job_policy enable "system/$helper" || failed=true; fi
                if trusted_previous_helper; then bootstrap_helper || failed=true; else failed=true; fi
            fi
            if "$had_agent"; then
                if "$agent_disabled"; then job_policy enable "$domain/$agent" || failed=true; fi
                bootstrap_agent || failed=true
            fi
            if "$helper_disabled"; then job_policy disable "system/$helper" || failed=true; fi
            if "$agent_disabled"; then job_policy disable "$domain/$agent" || failed=true; fi
            until=$((SECONDS + 5))
            while ! original_job_state "system/$helper" "$had_helper" "$helper_running" ||
                  ! original_job_state "$domain/$agent" "$had_agent" "$agent_running"; do
                if (( SECONDS >= until )); then failed=true; break; fi
                /bin/sleep 0.2
            done
        fi
    fi
    for i in "${!files[@]}"; do
        dir=${backups[$i]}
        [[ -n "$dir" ]] || continue
        if (( rc == 0 )); then file_op "$i" /bin/rm -f "$dir/original" || failed=true; fi
        # An original left here after a failed rollback is retained for recovery.
        file_op "$i" /bin/rmdir "$dir" || failed=true
    done
    if "$failed"; then
        installer_message "Some background files could not be restored or removed. Click Repair in Ember." \
            "未能完整恢复或清理后台文件。请在 Ember 中点修复。" >&2
        exit 1
    fi
    exit "$rc"
}

transaction() (
    local action=$1 had_helper=false had_agent=false jobs_changed=false helper_disabled agent_disabled
    local helper_running=false agent_running=false
    local files=("$helper_dir/$helper" "$helper_plist" "$bin/ember" "$bin/emberd" "$agent_plist")
    local backups=("" "" "" "" "") touched=(false false false false false) linked=(false false false false false)
    lock_installer
    job_loaded "system/$helper" && had_helper=true
    job_loaded "$domain/$agent" && had_agent=true
    job_running "system/$helper" && helper_running=true
    job_running "$domain/$agent" && agent_running=true
    helper_disabled=$(job_disabled system "$helper")
    agent_disabled=$(job_disabled "$domain" "$agent")
    trap 'finish_transaction $?' EXIT
    trap 'exit 130' INT
    trap 'exit 143' HUP TERM
    if [[ "$action" == uninstall ]]; then
        jobs_changed=true
        stop_services
        restore_sleep
        stash_files
    else
        as_user /bin/mkdir -p "$agents" "$runtime/leases"
        as_user /bin/chmod 700 "$runtime"
        /bin/mkdir -p "$helper_dir"
        write_bin /bin/mkdir -p "$bin"
        make_plists
        stash_files
        place_files
        jobs_changed=true
        stop_services
        if "$helper_disabled"; then job_policy enable "system/$helper"; fi
        if "$agent_disabled"; then job_policy enable "$domain/$agent"; fi
        bootstrap_helper
        bootstrap_agent
        wait_for_services
    fi
)
if [[ "${BASH_SOURCE[0]}" == "$0" ]]; then
    configure "$@"
    transaction install
fi
