#!/bin/sh
# Is something running that a person watches, hears or plays without touching
# the keyboard or mouse? An in-use command for [agent_slices.away]; see
# docs/design.md, "Away from the desktop".
#
# Usage: desktop-in-use.sh [--ignore-sound PATTERN]... [--ignore-awake PATTERN]...
#
#   --ignore-sound PATTERN  a program (application or node name, * and ? as in
#                           the shell) whose open sound stream means nothing
#   --ignore-awake PATTERN  a program whose request to keep the screen on
#                           means nothing, for example a video wallpaper
#
# Exit status: 0 yes (and says what), 1 no, 2 cannot tell.
# Needs pactl, jq and busctl.
export LC_ALL=C
sounds='' awake=''
newline='
'
while [ $# -gt 0 ]; do
  case $1 in
    --ignore-sound) sounds="$sounds${2:?}$newline"; shift 2 ;;
    --ignore-awake) awake="$awake${2:?}$newline"; shift 2 ;;
    *) echo "unknown option $1" >&2; exit 2 ;;
  esac
done

# ignored NAME PATTERNS: whether NAME matches one of the lines of PATTERNS.
ignored() {
  while IFS= read -r pattern; do
    # shellcheck disable=SC2254 # the pattern is meant to be one
    [ -n "$pattern" ] && case $1 in $pattern) return 0 ;; esac
  done <<LIST
$2
LIST
  return 1
}

# first NAMES PATTERNS: print the first line of NAMES that is not ignored.
first() {
  while IFS= read -r name; do
    [ -n "$name" ] || continue
    ignored "$name" "$2" || { printf '%s\n' "$name"; return 0; }
  done <<LIST
$1
LIST
  return 1
}

label='.properties | ."application.name" // ."node.name" // "a program"'

# A call: something records from a microphone.
recording=$(pactl -f json list source-outputs) || exit 2
recording=$(printf '%s' "$recording" | jq -r ".[] | $label") || exit 2
if name=$(first "$recording" "$sounds"); then echo "$name records sound"; exit 0; fi

# A film, music or a game: something plays, not paused.
playing=$(pactl -f json list sink-inputs) || exit 2
playing=$(printf '%s' "$playing" | jq -r ".[] | select(.corked | not) | $label") || exit 2
if name=$(first "$playing" "$sounds"); then echo "$name plays sound"; exit 0; fi

# A game started by Steam, also one without sound or played with a gamepad.
if pgrep -f '[r]eaper SteamLaunch' >/dev/null; then echo "a Steam game runs"; exit 0; fi

# A program that asked for the screen to stay on (flag 8: no idle).
manager=org.gnome.SessionManager
if list=$(busctl --user --json=short call $manager /org/gnome/SessionManager $manager GetInhibitors 2>/dev/null); then
  for path in $(printf '%s' "$list" | jq -r '.data[0][]'); do
    flags=$(busctl --user --json=short call $manager "$path" $manager.Inhibitor GetFlags | jq -r '.data[0]') || continue
    [ $((${flags:-0} & 8)) -ne 0 ] || continue
    name=$(busctl --user --json=short call $manager "$path" $manager.Inhibitor GetAppId | jq -r '.data[0]') || continue
    ignored "$name" "$awake" || { echo "$name keeps the screen on"; exit 0; }
  done
fi
exit 1
