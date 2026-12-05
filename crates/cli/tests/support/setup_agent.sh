# Body of a fake agent for the host setup scenario.
#
# The test writes this file after a shebang line that names a copy of the
# shell called `fake-<agent>-sh`, and after a `--version` answer that the
# installed package's probe accepts. The copy's name is what qualifies the
# process for the worker, which designates an agent by its executable name.
#
# On launch the agent fires the SessionStart hook, reporting
# FAKE_AGENT_NATIVE_ID as the native id, and appends one line to
# FAKE_AGENT_LOG. It runs the hook the launch registered, the way the real
# agents read it:
#
#   - the state script the launch placed beside the hook document it passed
#     with `--settings` (`launch-input.claude-state.sh`);
#   - the `session` command of the registration it passed with
#     `-c hooks=<inline table>`, run through `sh -c` as Codex runs a command
#     hook (`sh '<launch dir>/launch-input.codex-state.sh' session`);
#   - else the script the installed integration wrote (`pohunek-agent-state.sh`
#     in the agent's config home, named by FAKE_AGENT_HOOK_DIR).
#
# A launch that registers no hook and finds none installed fails the agent, so
# a setup that writes nothing is observed to work only when the launch delivers
# the hooks. The agent then waits for `quit` on the terminal.

set -u

: "${FAKE_AGENT_LOG:?}" "${FAKE_AGENT_HOOK_DIR:?}" "${FAKE_AGENT_NATIVE_ID:?}"

umask 077

hook_input=$(mktemp) || exit 1
trap 'rm -f "$hook_input"' EXIT HUP INT TERM

# Hooks read their JSON payload from a file, not a pipe.
printf '{"session_id":"%s"}\n' "$FAKE_AGENT_NATIVE_ID" >"$hook_input"
printf 'launch native=%s\n' "$FAKE_AGENT_NATIVE_ID" >>"$FAKE_AGENT_LOG"
state_hook="$FAKE_AGENT_HOOK_DIR/pohunek-agent-state.sh"
registered_command=''
previous=''
for argument do
    if [ "$previous" = --settings ]; then
        state_hook="${argument%/*}/launch-input.claude-state.sh"
    fi
    if [ "$previous" = -c ]; then
        case "$argument" in
            hooks=*)
                registered_command=$(printf '%s' "$argument" | grep -o "sh '[^']*' session" | head -n 1)
                ;;
        esac
    fi
    previous=$argument
done
if [ -n "$registered_command" ]; then
    sh -c "$registered_command" <"$hook_input" || exit 1
else
    "$state_hook" session <"$hook_input" || exit 1
fi
printf 'fake-agent ready native=%s\n' "$FAKE_AGENT_NATIVE_ID"

while IFS= read -r line; do
    case "$line" in
        quit)
            exit 0
            ;;
    esac
done
