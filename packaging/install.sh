#!/bin/sh
# Installs Dumpsure as a service. Run it from the folder that holds the dumpsure program:
#   sudo sh install.sh            install or update
#   sudo sh install.sh --remove   remove the program, keep your backups and settings
set -eu

here=$(cd "$(dirname "$0")" && pwd)
bin=/usr/local/bin/dumpsure
unit=/etc/systemd/system/dumpsure.service

stop() { echo "$1" >&2; exit 1; }

[ "$(id -u)" = 0 ] || stop "Run this with sudo."
command -v systemctl >/dev/null || stop "This computer has no systemd. Run \"dumpsure serve\" yourself instead."

if [ "${1:-}" = "--remove" ]; then
    systemctl disable --now dumpsure 2>/dev/null || true
    rm -f "$bin" "$unit"
    systemctl daemon-reload
    echo "Dumpsure is removed. Your backups are still there, and so are its settings in /var/lib/dumpsure."
    exit 0
fi

[ -f "$here/dumpsure" ] || stop "The dumpsure program is not in $here. Put it next to this script."
for tool in docker curl timeout; do
    command -v "$tool" >/dev/null || stop "Dumpsure needs \"$tool\". Install it, then run this again."
done
docker version >/dev/null 2>&1 || stop "Docker is not running. Start it, then run this again."
"$here/dumpsure" version >/dev/null || stop "This program does not run on this computer."

# Under another name first, so that a running Dumpsure can be updated.
install -m 0755 "$here/dumpsure" "$bin.new"
mv -f "$bin.new" "$bin"
install -m 0644 "$here/dumpsure.service" "$unit"
systemctl daemon-reload
systemctl enable dumpsure >/dev/null 2>&1
systemctl restart dumpsure

# Wait until the page answers. Before a password is chosen, it also needs its setup code shown.
state=
for _ in 1 2 3 4 5 6 7 8 9 10; do
    sleep 1
    state=$(curl -fsS --noproxy '*' http://127.0.0.1:7432/api/me 2>/dev/null) && break
done
[ -n "$state" ] && systemctl is-active --quiet dumpsure || stop "Dumpsure did not start. To see why: journalctl -u dumpsure -n 20"
echo "Dumpsure is running. Open http://127.0.0.1:7432"

case "$state" in *'"setup":true'*)
    # The log can be a moment late. Only this start counts: an older code no longer works.
    run=$(systemctl show -p InvocationID --value dumpsure)
    for _ in 1 2 3 4 5 6 7 8 9 10; do
        code=$(journalctl "_SYSTEMD_INVOCATION_ID=$run" -o cat 2>/dev/null | grep "setup code" | tail -n 1) && [ -n "$code" ] && break
        sleep 1
    done
    echo "${code:-To see the setup code: sudo journalctl -u dumpsure -n 20}"
    ;;
esac
