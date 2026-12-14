#!/bin/bash
set -euo pipefail
source_dir=$(cd "$(dirname "$0")/../Helpers" && pwd)
dest="$HOME/.local/bin"
mkdir -p "$dest"
for tool in fbuild fbuild-daemon; do
  if [[ -L "$dest/$tool" || -d "$dest/$tool" ]]; then
    echo "Move $dest/$tool before installing." >&2
    exit 1
  fi
done
stage=$(mktemp -d "$dest/.fbuild.XXXXXXXX")
trap 'rm -rf "$stage"' EXIT
cp "$source_dir"/{fbuild,fbuild-daemon} "$stage/"
"$stage/fbuild" --version
if [[ -f "$dest/fbuild-daemon" ]]; then
  cp -p "$dest/fbuild-daemon" "$stage/fbuild-daemon.old"
fi
mv -f "$stage/fbuild-daemon" "$dest/fbuild-daemon"
if ! mv -f "$stage/fbuild" "$dest/fbuild"; then
  if [[ -f "$stage/fbuild-daemon.old" ]]; then
    mv -f "$stage/fbuild-daemon.old" "$dest/fbuild-daemon"
  else
    rm "$dest/fbuild-daemon"
  fi
  exit 1
fi
if [[ $1 == path ]]; then
  profile="$HOME/.zprofile"
  if [[ ${SHELL:-} == */bash ]]; then profile="$HOME/.bash_profile"; fi
  # Keep the variables literal until the next login shell reads the profile.
  # shellcheck disable=SC2016
  line='export PATH="$HOME/.local/bin:$PATH"'
  if ! grep -Fqx "$line" "$profile" 2>/dev/null; then
    printf '\n%s\n' "$line" >> "$profile"
  fi
  echo 'Open a new Terminal window and run fbuild --help.'
else
  echo 'Run ~/.local/bin/fbuild --help in Terminal.'
fi
