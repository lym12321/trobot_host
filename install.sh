#!/bin/sh
set -eu

prefix=${CARGO_INSTALL_ROOT:-"$HOME/.local"}
site=$(python3 -c 'import site, sys, sysconfig
if sys.prefix == sys.base_prefix and not site.ENABLE_USER_SITE:
    sys.exit("Python 用户安装目录已禁用")
print(site.getusersitepackages() if sys.prefix == sys.base_prefix else sysconfig.get_path("platlib"))')
pkg="$site/trobot"
if [ -L "$pkg" ] || [ -e "$site/trobot.py" ] || { [ -e "$pkg" ] && [ ! -f "$pkg/libtrobot.so" ]; }; then
    echo "已存在同名 Python 模块，请检查 $site 下的 trobot。" >&2
    exit 1
fi

cd "$(dirname "$0")"
cargo build --release --locked --manifest-path bindings/Cargo.toml --target-dir target

# 先在同一文件系统暂存，再替换正在被 Python 进程映射的动态库。
mkdir -p "$site"
stage=$(mktemp -d "$site/.trobot.XXXXXXXX")
trap 'rm -f "$stage/libtrobot.so" "$stage/__init__.py"; rmdir "$stage"' EXIT
install -m644 target/release/libtrobot.so "$stage/libtrobot.so"
install -m644 bindings/trobot.py "$stage/__init__.py"

cargo install --locked --path . --root "$prefix"
mkdir -p "$pkg"
mv -f "$stage/libtrobot.so" "$stage/__init__.py" "$pkg/"
echo "已安装 Python SDK 到 $pkg"
