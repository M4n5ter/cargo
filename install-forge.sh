#!/bin/sh
# Install the tested Cargo + Forge pair. The existing cargo stays live until
# both downloads have been verified and the wrapper has run a Rust program.
set -eu

die() { printf 'cargo-forge: %s\n' "$*" >&2; exit 1; }

main() {
  case "$*" in
    -h|--help) echo 'Usage: sh install-forge.sh [--uninstall]'; exit 0 ;;
    ''|--uninstall) ;;
    *) die 'Usage: sh install-forge.sh [--uninstall]' ;;
  esac
  bin=$(CDPATH= cd -P "${CARGO_HOME:-$HOME/.cargo}/bin" && pwd) || die 'Install rustup first.'
  target="$bin/cargo"
  root="$bin/.cargo-forge"

  if [ "${1-}" = --uninstall ]; then
    [ -x "$root/uninstall" ] || die "No installation found at $root."
    exec "$root/uninstall"
  fi

  if [ -e "$root" ] || [ -L "$root" ]; then
    if [ -f "$root/wrapper" ] && [ ! -L "$target" ] && cmp -s "$root/wrapper" "$target"; then
      echo "Already installed. Run cargo forge-uninstall to restore the original Cargo."
      exit 0
    fi
    die "Existing installation or conflicting files at $root. Leaving $target untouched."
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
  for tool in curl tar rustup; do command -v "$tool" >/dev/null || die "Missing $tool."; done
  case "$(uname -s)-$(uname -m)" in
    Darwin-arm64|Darwin-aarch64)
      host=aarch64-apple-darwin
      cargo_sha=dc5249d4bb0e5b57df9d769e7f51016645e5862d1f5cab395a37babdaf5b2998
      forge_sha=fbf9df2e8b109f3241b2130adabb8c2313338194b38fccd4c4a3cb4fab2fefa0 ;;
    Linux-x86_64|Linux-amd64)
      host=x86_64-unknown-linux-gnu
      cargo_sha=6ebe5fbe3b53a10812f4337eb5f7ea46b96b2c96fc54c3434a78779fb05615f4
      forge_sha=d7393143ce863f1f8987c6c6735146918d42846a2f5b22df7fa3643b02dabcd1 ;;
    Linux-aarch64|Linux-arm64)
      host=aarch64-unknown-linux-gnu
      cargo_sha=472cee89265fee5f31ea61026fdf8b007aaed4a95ea72d5da7dbf565777d879b
      forge_sha=f70bd7211f37cbd4bb38960b0fa789ee45fe9c6cf03247ea7138eb18e6de3fee ;;
    *) die 'Requires Apple Silicon or glibc Linux (x86_64 or arm64).' ;;
  esac

  mkdir -m 700 "$root"
  trap 'rm -rf "$root"' EXIT
  trap 'exit 1' HUP INT TERM
  mkdir "$root/bin" "$root/forge" "$root/stage"
  fetch "M4n5ter/cargo/releases/download/v0.103.0-3/cargo-0.103.0-3-$host.tar.gz" "$cargo_sha" "$root/bin"
  fetch "0xtlt/forge/releases/download/v0.2.0/forge-v0.2.0-$host.tar.gz" "$forge_sha" "$root/forge"

  rustup toolchain install 1.100.1 --profile minimal --no-self-update --no-update </dev/null
  rustc=$(rustup which --toolchain 1.100.1 rustc)
  # Forge prepends rustc's directory to PATH. Keep nested Cargo calls on
  # the fork, without sending build scripts back into the outer wrapper.
  ln -s "$rustc" "$root/bin/rustc"
  ln -s "${rustc%/*}/rustdoc" "$root/bin/rustdoc"
  ln -s "${rustc%/*}/../lib" "$root/lib"

  cat > "$root/wrapper" <<'WRAPPER'
#!/bin/sh
set -eu
root=$(CDPATH= cd -P "$(dirname "$0")/.cargo-forge" && pwd)
case "${1-}" in
  forge-uninstall)
    [ "$#" -eq 1 ] || { echo 'Usage: cargo forge-uninstall' >&2; exit 2; }
    exec "$root/uninstall" ;;
  build|b|check|c|run|r|test|t|bench|rustc) ;;
  *) exec "$root/bin/cargo" "$@" ;;
esac
export RUSTUP_TOOLCHAIN=1.100.1
export FORGE_HOME="$root/forge" FORGE_CARGO="$root/bin/cargo" FORGE_RUSTC="$root/bin/rustc"
export CARGO_BUILD_CACHE_KEY_ENV="${CARGO_BUILD_CACHE_KEY_ENV:+$CARGO_BUILD_CACHE_KEY_ENV }__FORGE_CONFIG_ID"
exec "$FORGE_HOME/bin/forge" --no-store "$@"
WRAPPER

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
  chmod 755 "$root/uninstall" "$root/wrapper"
  cp "$root/wrapper" "$root/stage/cargo"
  ln -s .. "$root/stage/.cargo-forge"
  (
    cd "$root/stage"
    export CARGO_HOME="$PWD/home" FORGE_OFFLINE=1
    mkdir src
    printf '[package]\nname="cargo-forge-probe"\nversion="0.1.0"\nedition="2024"\n[workspace]\n' > Cargo.toml
    echo 'fn main() { println!("ok"); }' > src/main.rs
    ./cargo -V
    output=$(./cargo run --offline --quiet)
    [ "$output" = ok ] || die 'Cargo + Forge smoke check failed.'
  )

  # Preserve the actual directory entry, including a relative rustup symlink.
  ln -P "$target" "$root/original"
  # After the rename, the backup is the only copy. Never clear it on a signal.
  trap 'if [ -e "$root/stage/cargo" ]; then rm -rf "$root"; fi' EXIT
  mv -f "$root/stage/cargo" "$target"
  trap - EXIT HUP INT TERM
  rm -rf "$root/stage"
  echo "Installed Cargo + Forge at $target. Restore the previous Cargo with cargo forge-uninstall."
}

fetch() {
  echo "Downloading ${1##*/}..."
  archive="$root/stage/download.tar.gz"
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
