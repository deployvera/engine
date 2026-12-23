#!/usr/bin/env bash
# SPDX-License-Identifier: FSL-1.1-ALv2
# The log reader of engine-api. Needs the platform's log collector (app_logs.py) to be installed.
#
#   install.sh install     the reader and its two units; opens the socket
#   install.sh uninstall   removes exactly those three files (log data stays)
#   install.sh status
#
# For tests: ENGINE_APP_LOGS_INSTALL_ROOT=<prefix> (paths go under it, systemctl is skipped).
set -Eeuo pipefail

here=$(cd "$(dirname "$0")" && pwd)
root=${ENGINE_APP_LOGS_INSTALL_ROOT:-}
units=$root/etc/systemd/system
lib=$root/usr/local/lib/deployvera
names=(engine-app-logs.socket engine-app-logs.service)

ctl() {
  if [[ -n "$root" ]]; then echo "  (systemctl skipped: $*)"; else systemctl "$@"; fi
}

case "${1:-}" in
  install)
    [[ -f "$lib/app_logs.py" ]] || { echo "the log collector is not installed: $lib/app_logs.py" >&2; exit 1; }
    [[ -n "$root" ]] || getent group engine >/dev/null || { echo "no group 'engine'" >&2; exit 1; }
    install -d -m 0755 "$units"
    install -m 0644 "$here/engine_app_logs.py" "$lib/engine_app_logs.py"
    for name in "${names[@]}"; do install -m 0644 "$here/$name" "$units/$name"; done
    ctl daemon-reload
    ctl stop engine-app-logs.socket engine-app-logs.service
    ctl enable engine-app-logs.socket
    ctl restart engine-app-logs.socket
    echo "installed; set ENGINE_APP_LOGS_SOCKET=/run/engine-app-logs.sock for engine-api"
    ;;
  uninstall)
    [[ ! -f "$units/engine-app-logs.socket" ]] || ctl disable --now engine-app-logs.socket
    ctl stop engine-app-logs.service 2>/dev/null || true
    for name in "${names[@]}"; do rm -f "${units:?}/${name:?}"; done
    rm -f "${lib:?}/engine_app_logs.py"
    ctl daemon-reload
    echo "removed"
    ;;
  status)
    ctl --no-pager status engine-app-logs.socket || true
    ;;
  *) echo "usage: $0 install|uninstall|status" >&2; exit 2 ;;
esac
