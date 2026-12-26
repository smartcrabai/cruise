#!/bin/sh
set -eu
cd /fixture
mkdir home workspace
mkfifo requests replies
export HOME=/fixture/home JCODE_HOME=/fixture/home
"./$1" --version >&2
"./$1" --no-update --no-selfdev server exec-worker <requests >replies &
worker=$!
observer=
trap 'if [ -n "$observer" ]; then kill "$observer" 2>/dev/null || :; wait "$observer" 2>/dev/null || :; fi; kill "$worker" 2>/dev/null || :; wait "$worker" 2>/dev/null || :' EXIT

pid_state() {
    pid=$(cat "workspace/$1" 2>/dev/null) || { echo missing; return; }
    case "$pid" in ''|0*|1|*[!0-9]*) echo invalid; return ;; esac
    if kill -0 "$pid" 2>/dev/null; then
        if [ -r "/proc/$pid/stat" ] && IFS= read -r stat < "/proc/$pid/stat" 2>/dev/null; then
            case "${stat##*) }" in Z\ *|X\ *) echo exited; return ;; esac
        fi
        echo alive
    else
        echo exited
    fi
}

# Snapshot the test PIDs as each complete frame arrives. The host parses JSON.
(
    while IFS= read -r frame; do
        printf 'FRAME %s %s %s\n' "$(pid_state parent)" "$(pid_state child)" "$frame"
    done <replies
) >observations &
observer=$!
exec 3>requests
printf '%s\n' '{"type":"call","id":1,"name":"bash","input":{"command":"sleep 2 & child=$!; printf %s \"$$\" > parent; printf %s \"$child\" > child; wait \"$child\" && printf late > finished","timeout":500,"run_in_background":false},"session_id":"timeout-fixture","message_id":"timeout-message","tool_call_id":"timeout-tool","working_dir":"/fixture/workspace"}' >&3

# Take only frames received by this cutoff, then wait a full canary window.
# Keep stdin and the worker alive throughout both observations.
sleep 12
cat observations
sleep 3
kill -0 "$worker" || { echo 'BLOCKED: worker exited during quiescence observation' >&2; exit 2; }
if [ -e workspace/finished ]; then
    test "$(cat workspace/finished)" = late || { echo 'BLOCKED: malformed late canary' >&2; exit 2; }
    echo 'CANARY late'
else
    echo 'CANARY absent'
fi
