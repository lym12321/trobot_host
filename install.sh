#!/bin/sh
set -eu

cd "$(dirname "$0")"
if [ "$#" -eq 1 ] && [ "$1" = --update ]; then
    git pull --ff-only
    exec ./install.sh
fi
if [ "$#" -ne 0 ]; then
    echo "用法：./install.sh [--update]" >&2
    exit 1
fi

prefix=${CARGO_INSTALL_ROOT:-"$HOME/.local"}
. ./systemd/user.sh

site=$(python3 -c 'import site, sys, sysconfig
if sys.prefix == sys.base_prefix and not site.ENABLE_USER_SITE:
    sys.exit("Python 用户安装目录已禁用")
print(site.getusersitepackages() if sys.prefix == sys.base_prefix else sysconfig.get_path("platlib"))')
pkg="$site/trobot"
if [ -L "$pkg" ] || [ -e "$site/trobot.py" ] || { [ -e "$pkg" ] && [ ! -f "$pkg/libtrobot.so" ]; }; then
    echo "已存在同名 Python 模块，请检查 $site 下的 trobot。" >&2
    exit 1
fi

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

if [ -S /run/udev/control ] && {
    ! cmp -s udev/99-trobot.rules /etc/udev/rules.d/99-trobot.rules ||
    ! id -nG "$(id -un)" | grep -qw plugdev
}; then
    echo "配置 TRobot USB 访问权限需要管理员权限。"
    if ! sudo ./udev/install.sh; then
        echo "USB 权限配置失败，可稍后运行 sudo ./udev/install.sh。" >&2
    fi
fi

if systemctl --user show -p Version >/dev/null 2>&1; then
    if [ ! -f "$unit" ]; then
        printf '%s\n' "$service" | install -Dm644 /dev/stdin "$unit"
    fi
    systemctl --user enable trobotd.service
    systemctl --user restart trobotd.service
    echo "trobotd 已启动。"
else
    echo "当前会话无法连接 systemd 用户服务，请手动运行 $prefix/bin/trobotd。" >&2
fi
