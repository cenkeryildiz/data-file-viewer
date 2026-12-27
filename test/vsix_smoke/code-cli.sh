#!/bin/bash
# The `code` command for tests, with the test copies' own macOS settings (code-home.sh).
. "$(dirname "$0")/code-home.sh"
exec code "$@"
