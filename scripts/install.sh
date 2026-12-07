#!/bin/bash
# 从当前源码构建并安装与 App 相同的后台服务。
set -euo pipefail
cd "$(dirname "$0")/.."
uid="${SUDO_UID:-$(id -u)}"
[[ "$uid" =~ ^[1-9][0-9]*$ ]] || { echo "请从登录用户的终端运行此脚本。" >&2; exit 1; }
case "${1:-}" in
  "") action=install-helper.sh ;;
  --uninstall) action=uninstall-helper.sh ;;
  *) echo "用法：./scripts/install.sh [--uninstall]" >&2; exit 2 ;;
esac
# A previous ./bin can have the same public version and a different privileged
# helper. Only the current source build has known provenance in this checkout.
target_dir="${CARGO_TARGET_DIR:-$PWD/target}"
as_builder() {
  if [[ "$(id -u)" == 0 ]]; then sudo -H -u "#$uid" "$@"; else "$@"; fi
}
# Override any Cargo build.target so installation always reads the artifacts
# from this build, including in a checkout with old target/release binaries.
target=$(as_builder rustc -vV | /usr/bin/awk '$1 == "host:" {print $2}')
case "$target" in aarch64-apple-darwin|x86_64-apple-darwin) ;; *) echo "不支持的 macOS 构建目标：$target" >&2; exit 1 ;; esac
as_builder cargo build --locked --release --workspace --target-dir "$target_dir" --target "$target"
binaries="$target_dir/$target/release"

version=$(awk '/^\[workspace.package\]/{found=1; next} found && /^version = /{gsub(/"/,"",$3); print $3; exit}' Cargo.toml)
[[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]
build=$(cat crates/ember-proto/BACKEND_BUILD)
[[ "$build" =~ ^[1-9][0-9]*$ ]]
payload=("$PWD/shell/install-helper.sh" "$PWD/shell/uninstall-helper.sh" "$binaries/ember" "$binaries/emberd" "$binaries/ember-helper")
hashes=()
for file in "${payload[@]}"; do
  hash=$(shasum -a 256 "$file")
  hashes+=("${hash%% *}")
done
# Put verified copies in a root-controlled directory before executing the installer.
sudo /usr/bin/env -i PATH=/usr/bin:/bin:/usr/sbin:/sbin /bin/bash -s -- "$uid" "$action" "$version" "$build" "${payload[@]}" "${hashes[@]}" <<'INSTALL'
set -euo pipefail
umask 077
uid=$1
action=$2
version=$3
build=$4
shift 4
files=("$1" "$2" "$3" "$4" "$5")
shift 5
stage=$(/usr/bin/mktemp -d /private/tmp/com.usongon.ember.XXXXXXXX)
trap '/bin/rm -rf "$stage"' EXIT
for file in "${files[@]}"; do
  name="${file##*/}"
  /usr/bin/sudo -n -H -u "#$uid" /bin/cat "$file" > "$stage/$name"
  hash=$(/usr/bin/shasum -a 256 "$stage/$name")
  [[ "${hash%% *}" == "$1" ]] || { echo "文件校验失败：$name" >&2; exit 1; }
  shift
done
/bin/chmod 711 "$stage"
/bin/chmod 755 "$stage/ember" "$stage/emberd"
# Cargo's linker signature lacks the hardened runtime used for the packaged daemon.
if [[ "$action" == install-helper.sh ]]; then
  /usr/bin/codesign --force --sign - --options runtime "$stage/emberd"
fi
/bin/bash "$stage/$action" "$uid" "$version" "$build"
INSTALL

if [[ "$action" == uninstall-helper.sh ]]; then
  echo "后台服务已移除，用户设置已保留。"
else
  echo "后台服务已安装。运行 ember status --live 查看当前状态。"
fi
