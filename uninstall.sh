#!/bin/sh
set -eu

cd "$(dirname "$0")"
prefix=${CARGO_INSTALL_ROOT:-"$HOME/.local"}
. ./systemd/user.sh

site=$(python3 -c 'import site, sys, sysconfig
print(site.getusersitepackages() if sys.prefix == sys.base_prefix else sysconfig.get_path("platlib"))')
pkg="$site/trobot"

if [ -f "$unit" ]; then
    systemctl --user disable --now trobotd.service
    rm "$unit"
    systemctl --user daemon-reload
fi

if [ -e "$prefix/bin/trobot" ] || [ -e "$prefix/bin/trobotd" ]; then
    cargo uninstall --root "$prefix" trobot-protocol
fi

if [ ! -L "$pkg" ] && [ -f "$pkg/libtrobot.so" ]; then
    if [ -d "$pkg/__pycache__" ] && [ ! -L "$pkg/__pycache__" ]; then
        rm -f "$pkg/__pycache__"/__init__.*.pyc
        rmdir --ignore-fail-on-non-empty "$pkg/__pycache__"
    fi
    rm -f "$pkg/__init__.py" "$pkg/libtrobot.so"
    rmdir --ignore-fail-on-non-empty "$pkg"
    echo "已卸载 Python SDK $pkg"
fi
