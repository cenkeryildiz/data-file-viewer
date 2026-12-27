# Sourced by the test launchers: macOS settings and crash history of the test copies live apart from the user's VS Code,
# and the "reopen windows after a crash?" alert, which nobody could answer, is off there. (Tests kill VS Code on purpose.)
if [ "$(uname)" = Darwin ]; then
  export CFFIXED_USER_HOME="${TMPDIR:-/tmp}/dfv-smoke-home.noindex"
  plist="$CFFIXED_USER_HOME/Library/Preferences/com.microsoft.VSCode.plist"
  if [ ! -f "$plist" ]; then
    mkdir -p "${plist%/*}"; t=$(mktemp "$plist.XXXXXX")
    printf '%s' '<?xml version="1.0" encoding="UTF-8"?><plist version="1.0"><dict><key>ApplePersistenceIgnoreState</key><true/><key>NSQuitAlwaysKeepsWindows</key><false/></dict></plist>' > "$t"; mv -f "$t" "$plist"
  fi
fi
