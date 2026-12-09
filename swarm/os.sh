# Helpers that hide the differences between Git Bash on Windows and macOS (or Linux).
# env.sh and lander-lib.sh source this file; sourcing it twice is harmless.
#
#   SW_OS                windows (Git Bash, MSYS, Cygwin), macos or unix
#   sw_mtime FILE        modification time in seconds since 1970
#   sw_timeout SECS CMD  runs CMD and stops it after SECS seconds (exit 124), like GNU timeout
#   sw_proc_running NAME a process of that name runs (Windows: image name; elsewhere: a pattern
#                        matched against the whole command line, as pgrep -f does)
#   sw_proc_stop NAME    stops every such process
#   sw_proc_lower NAME   lowers the CPU priority of every such process
#   sw_build_tools       the build tools that run now, space separated

case $(uname -s 2>/dev/null) in
  MINGW*|MSYS*|CYGWIN*) SW_OS=windows ;;
  Darwin) SW_OS=macos ;;
  *) SW_OS=unix ;;
esac

sw_mtime() {
  stat -c %Y "$1" 2>/dev/null || stat -f %m "$1" 2>/dev/null
}

# GNU timeout where it exists (Git Bash, Linux, Homebrew coreutils), else a small perl stand-in
# (perl ships with macOS) that stops the command and everything it started.
sw_timeout() {
  if command -v timeout >/dev/null 2>&1; then
    timeout "$@"
  elif command -v gtimeout >/dev/null 2>&1; then
    gtimeout "$@"
  else
    perl -e '
      my $s = shift;
      my $pid = fork;
      defined $pid or exit 125;
      if (!$pid) { setpgrp(0, 0); exec @ARGV; exit 127; }
      $SIG{ALRM} = sub { kill "TERM", -$pid; sleep 2; kill "KILL", -$pid; waitpid $pid, 0; exit 124; };
      alarm $s;
      waitpid $pid, 0;
      exit(($? & 127) ? 128 + ($? & 127) : $? >> 8);
    ' "$@"
  fi
}

sw_proc_running() {
  [ -n "$1" ] || return 1
  if [ "$SW_OS" = windows ]; then
    tasklist //FI "IMAGENAME eq $1" 2>/dev/null | grep -qi -F "$1"
  else
    pgrep -f -- "$1" >/dev/null 2>&1
  fi
}

# Windows kills at once (taskkill /F). Elsewhere a process gets TERM and five seconds to end, then KILL.
sw_proc_stop() {
  [ -n "$1" ] || return 1
  if [ "$SW_OS" = windows ]; then
    taskkill //F //IM "$1" >/dev/null 2>&1
  else
    pkill -TERM -f -- "$1" >/dev/null 2>&1 || return 1
    for _sw_i in 1 2 3 4 5; do
      sw_proc_running "$1" || return 0
      sleep 1
    done
    pkill -KILL -f -- "$1" >/dev/null 2>&1
    return 0
  fi
}

sw_proc_lower() {
  [ -n "$1" ] || return 1
  if [ "$SW_OS" = windows ]; then
    powershell -NoProfile -Command "Get-Process '${1%.exe}' -ErrorAction SilentlyContinue | ForEach-Object { \$_.PriorityClass = 'BelowNormal' }" >/dev/null 2>&1
  else
    for _sw_p in $(pgrep -f -- "$1" 2>/dev/null); do renice -n 10 -p "$_sw_p" >/dev/null 2>&1; done
  fi
}

sw_build_tools() {
  if [ "$SW_OS" = windows ]; then
    tasklist 2>/dev/null | grep -a -i -o -E '^(cargo|rustc|link|dxc|clippy-driver|cargo-clippy)\.exe' | sort -u | tr '\n' ' '
  else
    ps -A -o comm= 2>/dev/null | sed 's|.*/||' | grep -a -x -E '(cargo|rustc|ld|clippy-driver|cargo-clippy)' | sort -u | tr '\n' ' '
  fi
}
