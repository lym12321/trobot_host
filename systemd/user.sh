unit=${XDG_CONFIG_HOME:-"$HOME/.config"}/systemd/user/trobotd.service
if [ "$prefix" = "$HOME/.local" ]; then
    service=$(cat systemd/trobotd.service)
else
    service=$(python3 - "$prefix" <<'PY'
import json, os, sys

exe = os.path.abspath(os.path.join(sys.argv[1], "bin/trobotd")).replace("%", "%%")
with open("systemd/trobotd.service") as template:
    print(template.read().replace("%h/.local/bin/trobotd", json.dumps(exe, ensure_ascii=False)))
PY
)
fi

if [ -L "$unit" ] || { [ -e "$unit" ] && ! printf '%s\n' "$service" | cmp -s - "$unit"; }; then
    echo "已有自定义服务 $unit，请核对安装目录和服务配置。" >&2
    exit 1
fi
