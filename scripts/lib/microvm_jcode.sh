#!/usr/bin/env bash
# Checksum-pinned jcode release for the MicroVM checks.
# Callers set root and a disposable stage directory.
# shellcheck disable=SC2154
version=v1.11.7
pins="$root/tests/fixtures/microvm_isolation/jcode.sha256"

require_commands() {
  local cmd
  for cmd in "$@"; do
    command -v "$cmd" >/dev/null || { echo "BLOCKED: missing $cmd" >&2; return 1; }
  done
}

verify() {
  local name=$1 dir=$2
  local pin list status=0
  pin=$(awk -v name="$name" '$2 == name { print }' "$pins")
  [[ -n "$pin" ]] || { echo "Missing SHA-256 pin for $name" >&2; return 1; }
  # A file, not a pipe: a checker that exits before reading would make the
  # writer fail with SIGPIPE, which pipefail reports as a failed check.
  list=$(mktemp "$dir/pin.XXXXXX") || return
  printf '%s\n' "$pin" > "$list"
  (cd "$dir" && shasum -a 256 -c "${list##*/}") || status=$?
  rm -f -- "$list"
  return "$status"
}

install_fixture() {
  local asset=$1
  local dir="$stage/$asset" archive="$asset.tar.gz"
  mkdir -p "$dir" || return
  if [[ -n "${MICROVM_JCODE_ARCHIVE_DIR:-}" ]]; then
    cp "$MICROVM_JCODE_ARCHIVE_DIR/$archive" "$dir/$archive" || return
  else
    curl -fsSL --retry 2 --connect-timeout 15 --max-time 180 \
      "https://github.com/1jehuang/jcode/releases/download/$version/$archive" -o "$dir/$archive" || return
  fi
  verify "$archive" "$dir" || return
  local files=("$asset")
  if [[ "$asset" == jcode-linux-x86_64 ]]; then files+=("$asset.bin"); fi
  tar -xzf "$dir/$archive" -C "$dir" "${files[@]}" || return
  local file
  for file in "${files[@]}"; do verify "$file" "$dir" || return; done
}

pinned_host_asset() {
  case "$(uname -s)-$(uname -m)" in
    Darwin-arm64) echo jcode-macos-aarch64 ;;
    Darwin-x86_64) echo jcode-macos-x86_64 ;;
    Linux-aarch64) echo jcode-linux-aarch64 ;;
    Linux-x86_64) echo jcode-linux-x86_64 ;;
    *) echo 'BLOCKED: no pinned jcode for this host' >&2; return 1 ;;
  esac
}
