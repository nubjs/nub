# shellcheck shell=bash
# Host-safety helpers for test harnesses. Source this file; do not execute it.
# tests/lib/host-guard.mjs carries the same contract for Node harnesses, and
# scripts/host-guard-harnesses.test.mts fails when a harness that fetches or
# runs third-party code does not call one of their gates.
#
#   require_disposable_host "<what this harness does>"
#     Call before the first download, clone, install or container run. Returns
#     only on a disposable host: GitHub Actions, or the cloud builder
#     (`scripts/remote-build.ts` exports __NUB_DISPOSABLE_HOST=1), which is never
#     honored on macOS. There is deliberately no variable that skips it.
#
#   sandbox_user_env <root>
#     Points HOME, the XDG dirs, ZDOTDIR and the Windows profile dirs at
#     subdirectories of <root>, which must be an absolute path inside the temp
#     dir, so shell profiles, global bins, user config and credentials written
#     by anything under test land in the sandbox. Exports __NUB_HOST_GUARD=1, so
#     even a release nub refuses a persistent write outside the temp dir. Off a
#     disposable host it also drops nub's shim dirs from PATH: `node` or `npm`
#     looked up by name there is the installed nub, which downloads a runtime into
#     the empty HOME, so a temp HOME alone is not network isolation.

nub_host_is_disposable() {
  [ "${GITHUB_ACTIONS:-}" = "true" ] && return 0
  [ "${__NUB_DISPOSABLE_HOST:-}" = "1" ] && [ "$(uname -s 2>/dev/null)" != "Darwin" ] && return 0
  return 1
}

# The returning form, for files that are themselves `source`d and so must not
# exit their caller's shell: `disposable_host_or_explain "<what>" || return 1`.
disposable_host_or_explain() {
  nub_host_is_disposable && return 0
  {
    printf 'host-guard: refusing to run: %s\n' "${1:-this harness fetches or runs third-party code}"
    printf 'host-guard: this harness runs only on CI or the disposable builder, never on a developer machine.\n'
    printf 'host-guard: run it on the disposable builder:\n'
    printf '  nub scripts/remote-build.ts --job adhoc --script <file> --detach\n'
    printf 'host-guard: or in a branch-scoped CI probe (the ci-adhoc-test skill).\n'
  } >&2
  return 1
}

require_disposable_host() { disposable_host_or_explain "${1:-}" || exit 2; }

# Prints the physical path of an existing directory, or nothing. Always
# succeeds, so a `x="$(...)"` caller survives `set -e`.
nub_host_physical_dir() {
  if [ -n "${1:-}" ] && [ -d "$1" ]; then (cd "$1" 2>/dev/null && pwd -P) || true; fi
}

# Prints the physical path an absolute path names, which need not exist yet: its
# longest existing ancestor with symlinks resolved, then the rest.
nub_host_resolved_path() {
  local p="${1%/}" rest="" real
  while [ -n "$p" ] && [ ! -d "$p" ]; do
    rest="/${p##*/}$rest"
    p="${p%/*}"
  done
  real="$(nub_host_physical_dir "${p:-/}")"
  [ "$real" != / ] || real=""
  printf '%s%s\n' "$real" "$rest"
}

sandbox_user_env() {
  local root="${1:-}" real t tr inside=0
  case "$root" in
    /*) ;;
    *) echo "host-guard: sandbox_user_env needs an absolute path, got '$root'" >&2; exit 2 ;;
  esac
  case "/$root/" in
    */../* | */./*) echo "host-guard: sandbox_user_env needs a path without . or .. segments, got '$root'" >&2; exit 2 ;;
  esac
  # Decided on where the root resolves, before anything is created: a root that
  # only reads as temp (a symlink out of it) is refused.
  real="$(nub_host_resolved_path "$root")"
  # /tmp is listed literally because Git Bash mounts it over %TEMP%, so its
  # physical path never matches the Windows-style TEMP value.
  for t in "${TMPDIR:-}" /tmp "${RUNNER_TEMP:-}" "${TEMP:-}" "${TMP:-}"; do
    [ -n "$t" ] || continue
    tr="$(nub_host_physical_dir "$t")"
    tr="${tr%/}"
    # A temp dir of `/` would admit every path, so a root strips to nothing and is skipped.
    if [ -n "$tr" ]; then case "$real/" in "$tr"/?*) inside=1 ;; esac; fi
  done
  if [ "$inside" != 1 ]; then
    echo "host-guard: sandbox root must be inside the temp dir, got '$root'" >&2
    exit 2
  fi
  mkdir -p "$root/home" || exit 2
  # The env names the physical root: tools compare paths after resolving symlinks
  # (Node realpaths a script before Yarn PnP looks up its owner), and macOS's temp
  # dir sits behind /var -> /private/var.
  root="$(nub_host_physical_dir "$root")"
  [ -n "$root" ] || exit 2
  export __NUB_SANDBOX_ROOT="$root"

  # cargo and rustup locate themselves from HOME; pin them before it moves.
  if [ -z "${RUSTUP_HOME:-}" ] && [ -d "${HOME:-}/.rustup" ]; then export RUSTUP_HOME="$HOME/.rustup"; fi
  if [ -z "${CARGO_HOME:-}" ] && [ -d "${HOME:-}/.cargo" ]; then export CARGO_HOME="$HOME/.cargo"; fi

  export HOME="$root/home"
  export ZDOTDIR="$HOME"
  export XDG_CONFIG_HOME="$HOME/.config"
  export XDG_DATA_HOME="$HOME/.local/share"
  export XDG_CACHE_HOME="$HOME/.cache"
  export XDG_STATE_HOME="$HOME/.local/state"
  export XDG_BIN_HOME="$HOME/.local/bin"
  mkdir -p "$XDG_CONFIG_HOME" "$XDG_DATA_HOME" "$XDG_CACHE_HOME" "$XDG_STATE_HOME" "$XDG_BIN_HOME"
  export npm_config_userconfig="$HOME/.npmrc"
  case "$(uname -s 2>/dev/null)" in
    MINGW*|MSYS*|CYGWIN*)
      # Native Windows programs read these, not HOME.
      mkdir -p "$HOME/AppData/Roaming" "$HOME/AppData/Local"
      USERPROFILE="$(cygpath -w "$HOME")"
      APPDATA="$(cygpath -w "$HOME/AppData/Roaming")"
      LOCALAPPDATA="$(cygpath -w "$HOME/AppData/Local")"
      export USERPROFILE APPDATA LOCALAPPDATA
      ;;
    *) export USERPROFILE="$HOME" ;;
  esac
  unset PNPM_HOME NUB_INSTALL_DIR \
    npm_config_prefix NPM_CONFIG_PREFIX \
    npm_config_global_bin_dir NPM_CONFIG_GLOBAL_BIN_DIR \
    npm_config_globalconfig NPM_CONFIG_GLOBALCONFIG \
    npm_config_global_dir NPM_CONFIG_GLOBAL_DIR \
    NPM_CONFIG_USERCONFIG
  export __NUB_HOST_GUARD=1
  if ! nub_host_is_disposable; then
    local entry kept="" old_ifs="$IFS"
    IFS=:
    for entry in $PATH; do
      case "${entry%/}" in */nub/shims | */nub/node-shim | */.nub/shims | */.nub/node-shim) continue ;; esac
      kept="${kept:+$kept:}$entry"
    done
    IFS="$old_ifs"
    export PATH="$kept"
  fi
}

# sandbox_user_env, unless the caller already sandboxed this process: a harness
# another harness drives keeps the scratch dirs it was handed (a matrix's shared
# store, say), and still sandboxes itself when run directly. $1 names the mktemp
# directory it creates otherwise.
sandbox_user_env_unless_set() {
  case "${HOME:-}/" in "${__NUB_SANDBOX_ROOT:-/nonexistent}"/home/*) return 0 ;; esac
  sandbox_user_env "$(mktemp -d "${TMPDIR:-/tmp}/${1:-nub-sandbox}.XXXXXX")"
}
