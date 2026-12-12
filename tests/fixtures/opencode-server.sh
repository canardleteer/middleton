#!/bin/sh
set -eu

if [ "$1" = --version ]; then
    printf '%s\n' 'opencode v2.5.1'
    exit 0
fi
if [ "$2" != --stdio ]; then
    printf '%s\n' 'opencode server listening on'
    exec sleep 60
fi

test "$*" = "serve --stdio --port 0 --hostname 127.0.0.1"
test "${#OPENCODE_PASSWORD}" -eq 32
printf '%s' "$OPENCODE_PASSWORD" > lease-password
IFS= read -r address < fixture-address
printf '{"url":"http://%s"}\n' "$address"
cat >/dev/null
printf 'closed\n' > lease-closed
