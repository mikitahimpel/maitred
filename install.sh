#!/bin/sh
# Installs maitred in one command:
#   curl -fsSL https://raw.githubusercontent.com/mikitahimpel/maitred/main/install.sh | sh
# It puts the binary in ~/.local/bin and runs `maitred install`; arguments go to that command
# (`sh -s -- --no-hook`). `maitred uninstall` removes everything again, the binary included.
set -eu

repo="mikitahimpel/maitred"
bin_dir="$HOME/.local/bin"
asset="maitred-macos-universal.tar.gz"
url="https://github.com/$repo/releases/latest/download/$asset"

if [ "$(uname -s)" != "Darwin" ]; then
  echo "maitred runs on macOS only." >&2
  exit 1
fi

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
mkdir -p "$bin_dir"

if curl -fsSL "$url" -o "$work/$asset"; then
  tar -xzf "$work/$asset" -C "$work"
elif command -v cargo >/dev/null 2>&1; then
  echo "No release to download; building from source with cargo." >&2
  cargo install --quiet --git "https://github.com/$repo" --root "$work/cargo" maitred
  mv "$work/cargo/bin/maitred" "$work/maitred"
else
  echo "No release to download, and no cargo to build one: see https://github.com/$repo" >&2
  exit 1
fi

install -m 755 "$work/maitred" "$bin_dir/maitred"
echo "installed $bin_dir/maitred"
"$bin_dir/maitred" install "$@"
