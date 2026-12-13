#!/usr/bin/bash
# This fixed entry has no authority until the entire bounded command arrives.
# The command shell cannot inherit the keeper's input endpoint.
IFS= read -r -d '' cmd && [ -n "$cmd" ] &&
    exec /usr/bin/bash --noprofile --norc -c "$cmd" workspace_exec < /dev/null
