#!/usr/bin/env bash
set -euo pipefail

# Nub installer — downloads the latest release binary from GitHub.
# Usage: curl -fsSL https://raw.githubusercontent.com/nubjs/nub/main/install.sh | bash
#
# Customization (env vars):
#   NUB_INSTALL_DIR      install location, absolute path (default: ~/.nub)
#   NUB_NO_MODIFY_PATH   truthy (1/yes/true/on) to skip editing your shell profile

Color_Off=''
Red=''
Green=''
Dim=''
Bold=''

if [[ -t 1 ]]; then
    Color_Off='\033[0m'
    Red='\033[0;31m'
    Green='\033[0;32m'
    Dim='\033[0;2m'
    Bold='\033[1m'
fi

error() { echo -e "${Red}error${Color_Off}: $*" >&2; exit 1; }
info() { echo -e "${Dim}$*${Color_Off}"; }
success() { echo -e "${Green}$*${Color_Off}"; }

parse_sha256_sidecar() {
    local sidecar=$1
    local archive_name=$2
    local expected_size actual_size

    expected_size=$((67 + ${#archive_name}))
    actual_size=$(wc -c < "$sidecar" | tr -d '[:space:]') || return 1
    [[ "$actual_size" == "$expected_size" ]] || return 1

    LC_ALL=C awk -v name="$archive_name" '
        NR != 1 { exit 1 }
        {
            digest = substr($0, 1, 64)
            if (length(digest) != 64 || digest ~ /[^0-9A-Fa-f]/ ||
                substr($0, 65, 2) != "  " || substr($0, 67) != name) {
                exit 1
            }
            print tolower(digest)
        }
        END { if (NR != 1) exit 1 }
    ' "$sidecar"
}

sha256_file() {
    local file=$1
    local output digest

    if command -v sha256sum >/dev/null 2>&1 && output=$(sha256sum "$file" 2>/dev/null); then
        digest=$(printf '%s\n' "$output" | LC_ALL=C awk 'NR == 1 && length($1) == 64 && $1 !~ /[^0-9A-Fa-f]/ { print tolower($1); exit }')
        if [[ -n "$digest" ]]; then
            printf '%s\n' "$digest"
            return 0
        fi
    fi
    if command -v shasum >/dev/null 2>&1 && output=$(shasum -a 256 "$file" 2>/dev/null); then
        digest=$(printf '%s\n' "$output" | LC_ALL=C awk 'NR == 1 && length($1) == 64 && $1 !~ /[^0-9A-Fa-f]/ { print tolower($1); exit }')
        if [[ -n "$digest" ]]; then
            printf '%s\n' "$digest"
            return 0
        fi
    fi
    return 1
}

# --- Downloads ---

tmp_dir=$(mktemp -d) || error "Failed to create a temp directory"
trap 'rm -rf "$tmp_dir"' EXIT

# Save a URL to a file. A connection that sends nothing for this long is dead: it
# is dropped and tried again, twice. The limit is on silence and never on total
# time, so a slow download that keeps moving runs to the end. Without it curl
# waits on a stalled transfer forever, and a caller with a fallback (the
# setup-node action) never reaches it.
#
# curl's own --retry would wait as long as a busy server's Retry-After says to.
# --retry-max-time refuses that wait, but curl 8.14 to 8.23 then exit 0 with
# nothing downloaded.
stall_seconds=60
download() {
    local attempt status
    for attempt in 1 2 3; do
        status=$(curl --fail --location --connect-timeout 30 \
            --speed-limit 1 --speed-time "$stall_seconds" --write-out '%{http_code}' "$@") && return
        case $status in
            408 | 429) ;;
            4??) return 1 ;;  # Refused, such as a version that doesn't exist.
        esac
        if [[ $attempt != 3 ]]; then
            echo "Download failed. Retrying..." >&2
            sleep "$attempt"
        fi
    done
    return 1
}

npm_hint="try installing via npm: npm install -g @nubjs/nub"

# Git Bash on Windows: fetch the whole script before starting PowerShell.
# Invoke-RestMethod's timeout on 5.1 only covers the wait for headers.
if [[ ${OS:-} = Windows_NT ]]; then
    url=https://raw.githubusercontent.com/nubjs/nub/main/install.ps1
    download --silent --show-error --output "$tmp_dir/install.ps1" "$url" ||
        error "Failed to download Nub from $url - $npm_hint"
    powershell -c 'iex ([IO.StreamReader]::new([Console]::OpenStandardInput()).ReadToEnd())' < "$tmp_dir/install.ps1"
    exit $?
fi

# --- Platform detection ---

platform=$(uname -ms)

case "$platform" in
    'Darwin arm64')   target=darwin-arm64 ;;
    'Darwin x86_64')  target=darwin-x64 ;;
    'Linux aarch64' | 'Linux arm64') target=linux-arm64 ;;
    'Linux x86_64')   target=linux-x64 ;;
    *)                error "Unsupported platform: $platform" ;;
esac

# Detect musl (Alpine, and any other musl distro through ldd). musl's
# `ldd --version` exits 1 even as it prints its banner, so the probe runs with
# pipefail off: grep's verdict alone decides.
if [[ "$target" == linux-* ]]; then
    if [ -f /etc/alpine-release ] || (set +o pipefail; ldd --version 2>&1 | grep -qi musl); then
        target="${target}-musl"
    fi
fi

# Detect Rosetta
if [[ "$target" == darwin-x64 ]]; then
    if [[ $(sysctl -n sysctl.proc_translated 2>/dev/null) == 1 ]]; then
        target=darwin-arm64
        info "Your shell is running in Rosetta 2. Installing native ARM64 binary."
    fi
fi

# --- Version ---

version=${1:-latest}
if [[ "$version" == latest ]]; then
    # This page redirects to the newest release's. GitHub's API knows the version too,
    # but refuses an address after 60 anonymous calls in an hour, and an office, a CI
    # provider or a Docker host is one address.
    download --silent --show-error --head --output "$tmp_dir/latest" \
        "https://github.com/nubjs/nub/releases/latest" ||
        error "Failed to look up the latest Nub release - $npm_hint"
    version=$(sed -nE 's#^[Ll]ocation: .*/releases/tag/v([^[:space:]]+).*#\1#p' "$tmp_dir/latest" | tail -n 1)
    if [[ -z "$version" ]]; then
        error "Failed to determine latest version"
    fi
fi
release_tag="v${version}"
display_version="v${version}"

# --- Install ---

# The install location is overridable via NUB_INSTALL_DIR (default ~/.nub). A
# custom dir is normalized to an absolute path so the PATH line, the receipt, and
# the "is this the default location?" test below are all exact. The default keeps
# the literal "$HOME/.nub" spelling so the emitted PATH line stays $HOME-portable.
default_install_dir="$HOME/.nub"
if [[ -n "${NUB_INSTALL_DIR:-}" ]]; then
    install_dir="$NUB_INSTALL_DIR"
    mkdir -p "$install_dir" || error "Failed to create install directory: $install_dir"
    install_dir=$(cd "$install_dir" && pwd) || error "Invalid NUB_INSTALL_DIR: $NUB_INSTALL_DIR"
else
    install_dir="$default_install_dir"
fi
bin_dir="$install_dir/bin"
exe="$bin_dir/nub"

info "Installing nub ${display_version} for ${target}..."

mkdir -p "$bin_dir" || error "Failed to create install directory: $bin_dir"

# Download the per-platform archive and install what is in it. nub is a
# single self-contained binary that embeds its runtime (preload + vendored
# node_modules + native addon) and JIT-extracts it to ~/.cache/nub on first run.
# The archive ships bin/, the license files in share/licenses/nub/, and a vestigial
# empty runtime/ (kept only to satisfy the sidecar-era `nub upgrade`; the binary
# ignores ~/.nub/runtime — see release.yml).
# (Windows is handled by install.ps1 above, so $target is always darwin/linux.)
archive_name="nub-${target}.tar.gz"
url="https://github.com/nubjs/nub/releases/download/${release_tag}/${archive_name}"
checksum_url="${url}.sha256"

tmp_archive="$tmp_dir/$archive_name"
tmp_checksum="$tmp_archive.sha256"

download --progress-bar --output "$tmp_archive" "$url" ||
    error "Failed to download Nub from $url - $npm_hint"
download --progress-bar --output "$tmp_checksum" "$checksum_url" ||
    error "Failed to download checksum from $checksum_url - $npm_hint"

# The sidecar detects corrupt, truncated, stale-cache, or mismatched assets. It
# is not an independent authenticity check because both files share an origin.
if ! expected_sha256=$(parse_sha256_sidecar "$tmp_checksum" "$archive_name"); then
    error "Malformed checksum from: $checksum_url"
fi
if ! actual_sha256=$(sha256_file "$tmp_archive"); then
    error "No usable SHA-256 tool found (install sha256sum or shasum)"
fi
if [[ "$actual_sha256" != "$expected_sha256" ]]; then
    error "Checksum mismatch for $url (expected $expected_sha256, got $actual_sha256). Refusing to install a corrupt or mismatched archive."
fi

# Unpack to the side and copy the files from there. NUB_INSTALL_DIR can be a shared
# directory such as ~/.local, and tar straight into it would reset the mode of its
# bin/ and share/, and replace one that is a symlink with a directory.
unpacked="$tmp_dir/unpacked"
mkdir "$unpacked" && tar -xzf "$tmp_archive" -C "$unpacked" ||
    error "Failed to extract nub archive from: $url"
[[ -f "$unpacked/bin/nub" ]] || error "Archive did not contain bin/nub"

# Replace any prior nub artifacts for a clean upgrade. In the default ~/.nub —
# which nub owns outright — drop the whole bin/ and a stale runtime/ from a
# pre-single-binary install. A user-supplied NUB_INSTALL_DIR may hold unrelated
# files, so there remove only the executables we wrote.
if [[ "$install_dir" == "$default_install_dir" ]]; then
    rm -rf "${install_dir:?}/bin" "${install_dir:?}/runtime"
else
    rm -f "${bin_dir:?}/nub" "${bin_dir:?}/nubx" "${bin_dir:?}/nubr"
fi
for dir in bin share/licenses/nub runtime; do
    [[ -n $(ls -A "$unpacked/$dir" 2>/dev/null) ]] || continue
    mkdir -p "$install_dir/$dir" && cp -R "$unpacked/$dir/." "$install_dir/$dir/" ||
        error "Failed to install $dir/ to $install_dir"
done
chmod +x "$exe" || error "Failed to set permissions on $exe"

# `nubx` and `nubr` are the same binary as `nub`, dispatched on argv[0] (cli.rs
# reads args_os()[0].file_stem(): "nubx" -> exec, "nubr" -> the unified runner).
# The release archive carries each alias as a relative symlink beside bin/nub,
# which cp -R kept as one. Recreate them anyway: an archive from before they
# shipped has none, and `-f` makes this idempotent across reinstall/upgrade.
# Relative target keeps it valid if ~/.nub moves.
for alias in nubx nubr; do
    ln -sf nub "$bin_dir/$alias" || error "Failed to create $alias symlink in $bin_dir"
done

# `nub pm shim` HARDLINKS ~/.nub/shims/{npm,npx,…} at the nub binary, so replacing
# bin/nub above left every one of them pinned to the previous version's inode. That
# fails silently — `npm --version` keeps reporting the old nub, with no error and no
# warning — which is worse than any loud breakage. `nub upgrade` re-links after its
# swap and so does the npm postinstall; this installer did not, so the curl channel
# was the one upgrade path that stranded them.
#
# Mirrors refreshShims in npm/nub/postinstall.js: refresh-only (never CREATE a shim
# the user did not opt into via `nub pm shim`), best-effort, and yields to a live
# `nub pm shim` rather than interleaving with it. Independent of NUB_INSTALL_DIR.
#
# The shim dir is ${XDG_DATA_HOME:-$HOME/.local/share}/nub/shims — one rule, the
# unix half of resolve_shim_dir() in crates/nub-core/src/pm/shim.rs.
#
# `~/.nub/shims` is the PRE-MOVE location, refreshed only so an install that
# predates the move keeps working until the user's next `nub pm shim` migrates
# it. Missing a live dir is SILENT staleness — the shims keep executing the
# pre-upgrade inode with no error at all — so the transitional entry stays until
# the move is old news. Refreshing is never CREATING: a dir that is not there is
# skipped, so this can add nothing the user did not opt into.
refresh_pm_shims() {
    local d
    for d in "${XDG_DATA_HOME:-$HOME/.local/share}/nub/shims" "$HOME/.nub/shims"; do
        refresh_pm_shims_in "$d"
    done
}

refresh_pm_shims_in() {
    local shim_dir="$1"
    # Sibling lockfile, matching ShimLock::acquire's <parent>/<name>.lock — which
    # for a dir path is exactly "<dir>.lock". It must sit beside THIS dir or the
    # protocol stops serializing against a concurrent `nub pm shim`.
    local lock="${shim_dir}.lock"
    local locked=0 refreshed=0 name target

    [[ -d "$shim_dir" ]] || return 0

    # shim.rs's lock protocol: create O_EXCL, steal one whose holder died. `find
    # -mmin` is the portable mtime test (GNU `stat -c` and BSD `stat -f` take
    # different flags), so the steal window here is 60s where the Rust and JS
    # writers use 30. Longer is the safe direction — it only ever waits longer for
    # a live holder, and never races one.
    if (set -o noclobber; : > "$lock") 2>/dev/null; then
        locked=1
    elif [[ -n "$(find "$lock" -mmin +1 2>/dev/null)" ]] &&
        rm -f "$lock" && (set -o noclobber; : > "$lock") 2>/dev/null; then
        locked=1
    else
        return 0
    fi

    for name in npm npx pnpm pnpx yarn yarnpkg; do
        target="$shim_dir/$name"
        [[ -e "$target" ]] || continue
        # A hardlink costs no disk and carries +x with the inode; a shim dir on
        # another filesystem cannot be linked, so fall back to a copy.
        if ln -f "$exe" "$target" 2>/dev/null ||
            { cp -f "$exe" "$target" 2>/dev/null && chmod +x "$target" 2>/dev/null; }; then
            refreshed=$((refreshed + 1))
        fi
    done

    if [[ "$locked" -eq 1 ]]; then
        rm -f "$lock"
    fi
    if [[ "$refreshed" -gt 0 ]]; then
        info "Refreshed $refreshed nub shim(s) in $shim_dir"
    fi
    return 0
}
refresh_pm_shims

# Install receipt: marks this dir as a nub self-managed install so `nub upgrade`
# recognizes it as in-place-upgradeable even when NUB_INSTALL_DIR relocated it out
# of the default ~/.nub (cli.rs detect_channel checks for this file). Survives an
# upgrade — the self-owned swap only touches bin/.
cat > "$install_dir/.nub-receipt" <<'RECEIPT' || error "Failed to write install receipt to $install_dir"
# This file marks a nub self-managed install so `nub upgrade` can update it in
# place. Created by the nub installer; safe to delete (deleting it disables
# in-place self-update for a non-default install location).
RECEIPT

success "Installed nub ${display_version} (with nubx and nubr) to $exe"

# --- PATH setup ---

tildify() {
    if [[ $1 == "$HOME"/* ]]; then
        echo "~${1#"$HOME"}"
    else
        echo "$1"
    fi
}

tilde_bin_dir=$(tildify "$bin_dir")

# PATH export lines reference $HOME (kept $HOME-relative when bin_dir is under home)
# so they stay portable across machines; an out-of-home custom dir uses its absolute
# path.
# Both lines quote the directory so a custom NUB_INSTALL_DIR containing spaces
# survives (fish word-splits an unquoted path). The default ~/.nub/bin has no
# spaces, so its emitted lines are unchanged in effect.
if [[ "$bin_dir" == "$HOME"/* ]]; then
    posix_path_line="export PATH=\"\$HOME/${bin_dir#"$HOME"/}:\$PATH\""
    fish_path_line="set -gx PATH \"\$HOME/${bin_dir#"$HOME"/}\" \$PATH"
else
    posix_path_line="export PATH=\"$bin_dir:\$PATH\""
    fish_path_line="set -gx PATH \"$bin_dir\" \$PATH"
fi

# Honor NUB_NO_MODIFY_PATH: skip all shell-profile edits and just print the line
# the user should add themselves (rustup/uv convention). Runs before the
# already-in-PATH check so the opt-out is unconditional.
case "$(printf '%s' "${NUB_NO_MODIFY_PATH:-}" | tr '[:upper:]' '[:lower:]')" in
    ''|0|no|false|off) ;;
    1|yes|true|on)
        echo "Add the nub bin path to your shell profile:"
        echo -e "  ${Bold}${posix_path_line}${Color_Off}"
        exit 0
        ;;
    *) error "Invalid NUB_NO_MODIFY_PATH: ${NUB_NO_MODIFY_PATH} (expected 1/yes/true/on or 0/no/false/off)" ;;
esac

# Check if already in PATH
if echo "$PATH" | tr ':' '\n' | grep -qx "$bin_dir"; then
    success "Already in PATH. Run: nub --version"
    exit 0
fi

# Being absent from $PATH does NOT mean the profile lacks our line: a profile
# edited by an earlier run is not reflected in the current shell until it is
# sourced. Re-running the installer from that same shell would then append the
# block again, once per run, forever. Match the line we are about to write, so
# a profile that already carries it is left alone.
profile_has_line() {
    local file=$1 line=$2
    [[ -f "$file" ]] && grep -qxF "$line" "$file"
}

already_wired() {
    local file=$1 line=$2
    if profile_has_line "$file" "$line"; then
        success "Already configured in $(tildify "$file"). Restart your shell, or run: nub --version"
        return 0
    fi
    return 1
}

refresh_command=""

case $(basename "${SHELL:-bash}") in
zsh)
    config="$HOME/.zshrc"
    if already_wired "$config" "$posix_path_line"; then
        exit 0
    fi
    if [[ -w "$config" ]] || [[ ! -f "$config" ]]; then
        {
            echo ''
            echo '# nub'
            echo "$posix_path_line"
        } >> "$config"
        info "Added ${tilde_bin_dir} to \$PATH in ~/.zshrc"
        refresh_command="exec \$SHELL"
    fi
    ;;
bash)
    config=""
    for f in "$HOME/.bashrc" "$HOME/.bash_profile"; do
        if [[ -w "$f" ]]; then config="$f"; break; fi
    done
    if [[ -n "$config" ]]; then
        if already_wired "$config" "$posix_path_line"; then
            exit 0
        fi
        {
            echo ''
            echo '# nub'
            echo "$posix_path_line"
        } >> "$config"
        info "Added ${tilde_bin_dir} to \$PATH in $(tildify "$config")"
        refresh_command="source $(tildify "$config")"
    fi
    ;;
fish)
    config="${XDG_CONFIG_HOME:-$HOME/.config}/fish/config.fish"
    if already_wired "$config" "$fish_path_line"; then
        exit 0
    fi
    if [[ -w "$config" ]] || [[ ! -f "$config" ]]; then
        mkdir -p "$(dirname "$config")"
        {
            echo ''
            echo '# nub'
            echo "$fish_path_line"
        } >> "$config"
        info "Added ${tilde_bin_dir} to \$PATH in $(tildify "$config")"
        refresh_command="source $(tildify "$config")"
    fi
    ;;
esac

# No profile was written: an unrecognized shell, or none of its profiles is
# writable (a bash user with neither ~/.bashrc nor ~/.bash_profile).
if [[ -z "$refresh_command" ]]; then
    echo "Manually add to your shell config:"
    echo -e "  ${Bold}${posix_path_line}${Color_Off}"
fi

echo ""
info "To get started, run:"
echo ""
if [[ -n "$refresh_command" ]]; then
    echo -e "  ${Bold}${refresh_command}${Color_Off}"
fi
echo -e "  ${Bold}nub --version${Color_Off}"
echo ""
