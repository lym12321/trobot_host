#!/bin/sh
set -eu

if [ "$(id -u)" -ne 0 ]; then
    echo "请运行 sudo $0" >&2
    exit 1
fi

cd "$(dirname "$0")"
groupadd --system --force plugdev
install -Dm644 -C 99-trobot.rules /etc/udev/rules.d/99-trobot.rules
udevadm control --reload

trigger() {
    udevadm trigger --settle --subsystem-match=usb \
        --attr-match="idVendor=$1" --attr-match="idProduct=$2" --attr-match="manufacturer=$3"
}
trigger 0304 2333 "RoboMaster 304"
trigger 0483 5741 trobot
echo "已应用 TRobot USB 权限规则。"

if [ -n "${SUDO_USER:-}" ] && [ "$SUDO_USER" != root ]; then
    groups=$(id -nG "$SUDO_USER")
    case " $groups " in
        *" plugdev "*) exit 0 ;;
    esac
    usermod -aG plugdev "$SUDO_USER"
    echo "已将 $SUDO_USER 加入 plugdev 组，请重新登录后再访问设备。"
fi
