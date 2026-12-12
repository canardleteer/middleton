#!/bin/sh
# Local JSON-RPC fixture: plan, build without a report, then a successful nudge.
# Requests are sequential; IDs start at 1 and initialized is a notification.
set -eu
request_id=1
turn_count=0
initialized=false
while IFS= read -r request; do
    is_turn=false
    case "$request" in
        *'"method":"initialize"'*)
            case "$request" in *'"name":"codex-codes"'*) ;; *) exit 1 ;; esac
            result='{"userAgent":"codex-fixture"}'
            ;;
        *'"method":"initialized"'*)
            initialized=true
            continue
            ;;
        *'"method":"thread/start"'*)
            test "$initialized" = true
            result='{"approvalPolicy":"on-request","cwd":"/","reasoningEffort":"max","thread":{"id":"test-thread"}}'
            ;;
        *'"method":"turn/start"'*)
            is_turn=true
            turn_count=$((turn_count + 1))
            printf '%s\n' "$request" >> turn-requests.jsonl
            result='{"turn":{"id":"test-turn","status":"inProgress"}}'
            if [ "$turn_count" -eq 3 ]; then
                printf '# Depth\n' > DEPTH.md
            fi
            printf '%s\n' "$turn_count" > turn-count
            ;;
        *) continue ;;
    esac
    printf '{"id":%s,"result":%s}\n' "$request_id" "$result"
    request_id=$((request_id + 1))
    if [ "$is_turn" = true ]; then
        if [ "$turn_count" -le 2 ]; then
            printf '{"id":"write","method":"item/fileChange/requestApproval","params":{"threadId":"test-thread","turnId":"test-turn","itemId":"report","grantRoot":"%s","startedAtMs":1}}\n' "$PWD"
            IFS= read -r reply
            printf '%s\n' "$reply" >> approval-responses.jsonl
        fi
        if [ "$turn_count" -eq 2 ]; then
            printf '%s\n' '{"id":"outside","method":"item/fileChange/requestApproval","params":{"threadId":"test-thread","turnId":"test-turn","itemId":"outside","grantRoot":"/outside","startedAtMs":2}}'
            IFS= read -r reply
            printf '%s\n' "$reply" >> approval-responses.jsonl
        fi
        printf '%s\n' '{"method":"turn/completed","params":{"threadId":"test-thread","turn":{"id":"test-turn","status":"completed"}}}'
    fi
done
