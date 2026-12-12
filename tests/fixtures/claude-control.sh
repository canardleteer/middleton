#!/bin/sh
set -eu

IFS= read -r initialize
request_id=$(printf '%s\n' "$initialize" | sed -n 's/.*"request_id":"\([^"]*\)".*/\1/p')
test -n "$request_id"
printf '{"type":"control_response","response":{"subtype":"success","request_id":"%s"}}\n' "$request_id"
IFS= read -r prompt
case "$prompt" in *'"type":"user"'*) ;; *) exit 1 ;; esac

printf '%s\n' \
    '{"type":"control_request","request_id":"blocked","request":{"subtype":"can_use_tool","tool_name":"Read","input":{"file_path":"already-blocked.md"},"non_blocking":true}}' \
    '{"type":"control_cancel_request","request_id":"withdrawn"}' \
    '{"type":"control_request","request_id":"settings","request":{"subtype":"apply_flag_settings","settings":{"effortLevel":"xhigh"}}}'
IFS= read -r reply
case "$reply" in *'"subtype":"error","request_id":"settings"'*) ;; *) exit 1 ;; esac

printf '%s\n' '{"type":"control_request","request_id":"read","request":{"subtype":"can_use_tool","tool_name":"Read","input":{"file_path":"target.md"}}}'
IFS= read -r reply
case "$reply" in *'"request_id":"read"'*'"behavior":"allow"'*) ;; *) exit 1 ;; esac
printf '%s\n' '{"type":"result","subtype":"success","is_error":false,"duration_ms":1,"duration_api_ms":1,"num_turns":1,"session_id":"fb073375-9d58-4ffe-912f-6bc5933256f8","total_cost_usd":0}'
