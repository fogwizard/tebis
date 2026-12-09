#!/usr/bin/env bash
#
# Cursor Agent (`agent` / `cursor-agent`) hook for tebis.
#
# `stop` carries conversation id and status, but no assistant text — there
# is no Claude-style `last_assistant_message` or transcript to read.
# `afterAgentResponse` is the text-update event and includes the reply, and
# it is fired (without awaiting) immediately before `stop`. This script
# caches that text and forwards it when `stop` runs.
#
# Exits 0 on every path. Never prints the reply.

set -u
set -o pipefail

# Fits one DingTalk/Telegram reply after HTML wrap (~4000).
MAX_CHARS=3500

resolve_socket() {
    if [[ -n "${NOTIFY_SOCKET_PATH:-}" ]]; then
        printf '%s' "$NOTIFY_SOCKET_PATH"
        return
    fi
    if [[ -n "${XDG_RUNTIME_DIR:-}" ]]; then
        printf '%s/tebis.sock' "$XDG_RUNTIME_DIR"
        return
    fi
    printf '/tmp/tebis-%s.sock' "${USER:-unknown}"
}

SOCKET="$(resolve_socket)"

text_dir() {
    if [[ -n "${TEBIS_AGENT_TEXT_DIR:-}" ]]; then
        printf '%s' "$TEBIS_AGENT_TEXT_DIR"
        return
    fi
    if [[ -n "${XDG_RUNTIME_DIR:-}" ]]; then
        printf '%s/tebis/agent-text' "$XDG_RUNTIME_DIR"
        return
    fi
    printf '/tmp/tebis-%s-agent-text' "${USER:-unknown}"
}

# Conversation and generation ids are path components. Keep the cache
# file inside our directory.
safe_component() {
    local s="${1:-}"
    if [[ -z "$s" ]]; then
        printf 'unknown'
        return
    fi
    printf '%s' "$s" | tr -c 'A-Za-z0-9._-' '_'
}

cache_path() {
    local conv gen
    conv="$(safe_component "$1")"
    gen="$(safe_component "$2")"
    printf '%s/%s--%s' "$(text_dir)" "$conv" "$gen"
}

store_text() {
    local file="$1"
    local text="$2"
    local dir tmp
    dir="$(dirname "$file")"
    mkdir -p "$dir" 2>/dev/null || return 0
    chmod 700 "$dir" 2>/dev/null || true
    tmp="$(mktemp "${dir}/.write.XXXXXX" 2>/dev/null)" || return 0
    printf '%s' "$text" >"$tmp" || {
        rm -f "$tmp"
        return 0
    }
    chmod 600 "$tmp" 2>/dev/null || true
    mv -f "$tmp" "$file" 2>/dev/null || rm -f "$tmp"
}

# `afterAgentResponse` is not awaited before `stop`, so the cache file
# can land a moment later. Bail quickly when it never shows up.
load_text() {
    local file="$1"
    local i
    for i in 1 2 3 4 5 6 7 8 9 10; do
        if [[ -f "$file" ]]; then
            cat "$file"
            return 0
        fi
        sleep 0.05
    done
}

tail_trim() {
    local s="$1"
    jq -rn --arg s "$s" --argjson max "$MAX_CHARS" '
        if ($s | length) == 0 then empty
        elif ($s | length) > $max then ("…" + $s[-$max:])
        else $s end
    '
}

forward() {
    local text="$1"
    local kind="$2"
    local cwd="$3"
    local session="$4"

    if [[ ! -S "$SOCKET" ]]; then
        return
    fi

    local payload
    payload="$(jq -nc \
        --arg text "$text" \
        --arg kind "$kind" \
        --arg cwd "$cwd" \
        --arg session "$session" \
        '{text: $text, kind: $kind, cwd: $cwd, session: $session}')"

    printf '%s\n' "$payload" | nc -U -w 2 "$SOCKET" >/dev/null 2>&1 || true
}

INPUT="$(cat)"
EVENT="$(jq -r '.hook_event_name // ""' <<<"$INPUT")"
CONV="$(jq -r '.conversation_id // .session_id // ""' <<<"$INPUT")"
GEN="$(jq -r '.generation_id // ""' <<<"$INPUT")"
CWD="$(jq -r '.workspace_roots[0] // .cwd // ""' <<<"$INPUT")"
SESSION="$(jq -r '.session_id // .conversation_id // ""' <<<"$INPUT")"
FILE="$(cache_path "$CONV" "$GEN")"

case "$EVENT" in
    beforeSubmitPrompt)
        # Turn start, before the model call. Print nothing: a JSON reply
        # can set continue=false and block the prompt.
        forward "模型正在思考中" "start" "$CWD" "$SESSION"
        ;;

    beforeShellExecution)
        # Fires before the CLI's own approval UI. Tell the phone what is
        # about to run; do not allow or deny, so `y` / `n` still work.
        CMD="$(jq -r '.command // ""' <<<"$INPUT")"
        if [[ -n "$CMD" ]]; then
            NOTICE="$(printf 'Run this command?\n\n%s\n\n回复 y 执行一次，n 跳过。' "$CMD")"
            TRIMMED="$(tail_trim "$NOTICE")"
            if [[ -n "$TRIMMED" ]]; then
                forward "$TRIMMED" "permission_prompt" "$CWD" "$SESSION"
            fi
        fi
        ;;

    afterAgentResponse)
        TEXT="$(jq -r '.text // ""' <<<"$INPUT")"
        if [[ -n "$TEXT" ]]; then
            store_text "$FILE" "$TEXT"
        fi
        ;;

    stop)
        RAW="$(load_text "$FILE")"
        if [[ -z "$RAW" ]]; then
            exit 0
        fi
        rm -f "$FILE"
        SUMMARY="$(tail_trim "$RAW")"
        if [[ -n "$SUMMARY" ]]; then
            forward "$SUMMARY" "stop" "$CWD" "$SESSION"
        fi
        ;;

    *)
        exit 0
        ;;
esac

exit 0
