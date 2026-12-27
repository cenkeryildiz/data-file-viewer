#!/bin/zsh
. "$(dirname "$0")/code-home.sh"
# VS Code for tests without a visible window; vscodeExecutable() in helpers.mjs starts it. The test keeps the real process id.
[[ -n $ELECTRON_RUN_AS_NODE ]] && exec "/Applications/Visual Studio Code.app/Contents/MacOS/Code" "$@"  # command line only, no window
H=${0:a:h}; P=$(/usr/bin/python3 -c 'import socket;s=socket.socket();s.bind(("127.0.0.1",0));print(s.getsockname()[1])')
${commands[node]:-/opt/homebrew/bin/node} $H/hidden-code.mjs $P $$ >> ${DFV_HIDDEN_LOG:-/dev/null} 2>&1 &!
exec "/Applications/Visual Studio Code.app/Contents/MacOS/Code" --inspect-brk=127.0.0.1:$P "$@"
