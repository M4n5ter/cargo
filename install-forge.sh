#!/bin/sh
# Install the tested Cargo + Forge pair. The existing cargo stays live until
# both downloads have been verified and the wrapper has run a Rust program.
set -eu

die() { printf 'cargo-forge: %s\n' "$*" >&2; exit 1; }

write_wrapper() {
  cat > "$1" <<'WRAPPER'
#!/bin/sh
set -eu
root=$(CDPATH= cd -P "$(dirname "$0")/.cargo-forge" && pwd)
toolchain=1.101.0
case "${1-}" in
  forge-update)
    shift
    export FORGE_HOME="$root/forge" RUSTUP_TOOLCHAIN="$toolchain"
    # Forge invokes rustup to install its backend's toolchain. Keep rustup's
    # proxy refresh out of the real Cargo home, even if the update fails.
    real_rustup=$(command -v rustup)
    export real_rustup
    update=$(mktemp -d "$root/update.XXXXXX")
    trap 'rm -rf "$update"' EXIT
    trap 'exit 1' HUP INT TERM
    mkdir "$update/bin"
    cat > "$update/bin/rustup" <<'RUSTUP'
#!/bin/sh
set -eu
if [ "${1-} ${2-}" = 'toolchain install' ]; then
  if [ "${3-}" != "$RUSTUP_TOOLCHAIN" ]; then
    echo "cargo-forge: Forge requests ${3-}, but the wrapper pins $RUSTUP_TOOLCHAIN. Keeping the current Forge." >&2
    exit 1
  fi
  set -- "$@" --no-self-update
fi
exec "$real_rustup" "$@"
RUSTUP
    chmod 755 "$update/bin/rustup"
    CARGO_HOME="$update" PATH="$update/bin:$PATH" "$FORGE_HOME/bin/forge" self-update "$@"
    exit 0 ;;
  forge-uninstall)
    [ "$#" -eq 1 ] || { echo 'Usage: cargo forge-uninstall' >&2; exit 2; }
    exec "$root/uninstall" ;;
  build|b|check|c|run|r|test|t|bench|rustc) ;;
  *) exec "$root/bin/cargo" "$@" ;;
esac
export RUSTUP_TOOLCHAIN="$toolchain"
export FORGE_HOME="$root/forge" FORGE_CARGO="$root/bin/cargo" FORGE_RUSTC="$root/bin/rustc"
export CARGO_BUILD_CACHE_KEY_ENV="${CARGO_BUILD_CACHE_KEY_ENV:+$CARGO_BUILD_CACHE_KEY_ENV }__FORGE_CONFIG_ID"
exec "$FORGE_HOME/bin/forge" --no-store "$@"
WRAPPER
  chmod 755 "$1"
}

main() {
  case "$*" in
    -h|--help) echo 'Usage: sh install-forge.sh [--uninstall]'; exit 0 ;;
    ''|--uninstall) ;;
    *) die 'Usage: sh install-forge.sh [--uninstall]' ;;
  esac
  bin=$(CDPATH= cd -P "${CARGO_HOME:-$HOME/.cargo}/bin" && pwd) || die 'Install rustup first.'
  target="$bin/cargo"
  installed="$bin/.cargo-forge"

  if [ "${1-}" = --uninstall ]; then
    [ -x "$installed/uninstall" ] || die "No installation found at $installed."
    exec "$installed/uninstall"
  fi

  if [ -e "$installed" ] || [ -L "$installed" ]; then
    [ ! -L "$installed" ] && [ ! -L "$target" ] && cmp -s "$installed/wrapper" "$target" ||
      die "Conflicting installation at $installed. Leaving $target untouched."
  fi
  [ -f "$target" ] && [ -x "$target" ] || die "Expected an existing executable at $target."
  # A shim may forward cargo to the rustup bin directory.
  resolved=$(command -v cargo || :)
  if ! [ "${resolved%/*}" -ef "$bin" ]; then
    case ":$PATH:" in
      *":${CARGO_HOME:-$HOME/.cargo}/bin:"*)
        echo "cargo resolves to $resolved. After installation, check that cargo -V reports M4n5ter/cargo." >&2 ;;
      *) die 'Run export PATH="${CARGO_HOME:-$HOME/.cargo}/bin:$PATH" in this shell, then rerun the installer.' ;;
    esac
  fi
  if [ -f "$bin/.cargo-fork/guard.sh" ] && { [ -f "$HOME/Library/LaunchAgents/com.github.huacnlee.cargo-guard.plist" ] ||
      [ -f "${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user/cargo-fork-guard.path" ]; }; then
    die 'The huacnlee/cargo guard would replace the wrapper. Disable that guard before installing.'
  fi
  for tool in curl tar rustup sort; do command -v "$tool" >/dev/null || die "Missing $tool."; done
  cargo_version=0.103.0-5
  case "$(uname -s)-$(uname -m)" in
    Darwin-arm64|Darwin-aarch64)
      host=aarch64-apple-darwin
      cargo_sha=b52a3e11334f77b38941cb47fdae408aff0fd6d75b18d1ac613ee39f9de542ed
      forge_sha=8f32aa328b6c496d6c080b7b45c9a782bbd586f90020d67dc1e9c9fb363618e9 ;;
    Linux-x86_64|Linux-amd64)
      host=x86_64-unknown-linux-gnu
      cargo_sha=7ba14a9d57120b5f7ac3017ed1f3ab81f6d93af001dcd821d34b7acfb885e059
      forge_sha=6b0e6654b2be9ce35cd112b078bda54972a7f4a0f5c24d34181b5aef10d503fd ;;
    Linux-aarch64|Linux-arm64)
      host=aarch64-unknown-linux-gnu
      cargo_sha=61aa74372ef1da19d3c802571752e47bec1c86dde79fed217879e1e60211974e
      forge_sha=55b3be1b73b2505137e073317b2675deb224361936a485c5cb184f4ba46645da ;;
    *) die 'Requires Apple Silicon or glibc Linux (x86_64 or arm64).' ;;
  esac

  stage=$(mktemp -d "$bin/.cargo-install.XXXXXXXX")
  root="$stage/.cargo-forge"
  trap 'rm -rf "$stage"' EXIT
  trap 'exit 1' HUP INT TERM
  mkdir -m 700 "$root" "$root/bin"
  fetch "M4n5ter/cargo/releases/download/v$cargo_version/cargo-$cargo_version-$host.tar.gz" "$cargo_sha" "$root/bin"

  # Keep a newer Forge installed via cargo forge-update, including its store.
  forge_version=0.2.4
  current=
  if [ -x "$installed/forge/bin/forge" ]; then
    current=$("$installed/forge/bin/forge" --forge-version | awk 'NR==1 {sub(/^v/, "", $2); print $2}')
  fi
  if [ -n "$current" ] && [ "$(printf '%s\n' "$current" "$forge_version" | sort -V | tail -1)" = "$current" ]; then
    ln -s "$installed/forge" "$root/forge"
  else
    mkdir "$root/forge"
    fetch "0xtlt/forge/releases/download/v$forge_version/forge-v$forge_version-$host.tar.gz" "$forge_sha" "$root/forge"
  fi

  rustup toolchain install 1.101.0 --profile minimal --no-self-update --no-update </dev/null
  rustc=$(rustup which --toolchain 1.101.0 rustc)
  # Forge prepends rustc's directory to PATH. Keep nested Cargo calls on
  # the fork, without sending build scripts back into the outer wrapper.
  ln -s "$rustc" "$root/bin/rustc"
  ln -s "${rustc%/*}/rustdoc" "$root/bin/rustdoc"
  ln -s "${rustc%/*}/../lib" "$root/lib"

  write_wrapper "$root/wrapper"
  cat > "$root/uninstall" <<'UNINSTALL'
#!/bin/sh
set -eu
root=$(CDPATH= cd -P "$(dirname "$0")" && pwd)
target="${root%/*}/cargo"
if [ -L "$target" ] || ! cmp -s "$root/wrapper" "$target"; then
  echo "Cargo changed after installation. Keeping $target and $root/original untouched." >&2
  exit 1
fi
mv -f "$root/original" "$target"
rm -rf "$root"
echo "Restored $target"
UNINSTALL
  chmod 755 "$root/uninstall"
  cp "$root/wrapper" "$stage/cargo"
  (
    cd "$stage"
    export CARGO_HOME="$PWD/home" FORGE_OFFLINE=1
    mkdir src
    printf '[package]\nname="cargo-forge-probe"\nversion="0.1.0"\nedition="2024"\n[workspace]\n' > Cargo.toml
    echo 'fn main() { println!("ok"); }' > src/main.rs
    ./cargo -V
    output=$(./cargo run --offline --quiet)
    [ "$output" = ok ] || die 'Cargo + Forge smoke check failed.'
  )

  if [ -d "$installed" ]; then
    # The private directory stays put so original (possibly a relative link)
    # and the independent Forge caches survive a Cargo upgrade.
    if [ ! -L "$root/forge" ]; then
      mv "$installed/forge" "$stage/previous-forge"
      mv "$root/forge" "$installed/forge" || {
        mv "$stage/previous-forge" "$installed/forge"
        die "Could not install Forge."
      }
    fi
    for file in bin/cargo bin/rustc bin/rustdoc lib uninstall wrapper; do
      case "$host" in
        *-apple-darwin) mv -fh "$root/$file" "$installed/$file" ;;
        *) mv -fT "$root/$file" "$installed/$file" ;;
      esac
    done
  else
    ln -P "$target" "$root/original"
    mv "$root" "$installed"
  fi
  mv -f "$stage/cargo" "$target"
  echo "Installed Cargo + Forge at $target. Rerun this installer to update both, or use cargo forge-update for Forge alone."
}

fetch() {
  echo "Downloading ${1##*/}..."
  archive="$stage/download.tar.gz"
  curl --proto '=https' --tlsv1.2 -fsSL "https://github.com/$1" -o "$archive"
  if command -v sha256sum >/dev/null; then
    sum=$(sha256sum < "$archive")
  else
    sum=$(shasum -a 256 < "$archive")
  fi
  [ "${sum%% *}" = "$2" ] || die "SHA-256 mismatch for ${1##*/}."
  tar -xzf "$archive" -C "$3"
}

main "$@"
