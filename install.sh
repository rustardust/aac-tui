#!/usr/bin/env bash
# 构建项目并把可执行文件安装到 ~/.local/bin（项目目录只放源码和构建产物）。
set -euo pipefail
cd "$(dirname "$0")"

DATA="${XDG_DATA_HOME:-$HOME/.local/share}/aac-tui"
STATE="${XDG_STATE_HOME:-$HOME/.local/state}/aac-tui"

cargo build --release
install -Dm755 target/release/aac-tui "$HOME/.local/bin/aac-tui"

APPS="$HOME/.local/share/applications"
install -Dm644 packaging/aac-tui.desktop "$APPS/aac-tui.desktop"
command -v update-desktop-database >/dev/null && update-desktop-database "$APPS" >/dev/null 2>&1

echo "已安装：$HOME/.local/bin/aac-tui"
echo "菜单项：$APPS/aac-tui.desktop"
echo "项目目录：$(pwd)"
echo "数据目录：$DATA"
echo "记录目录：$STATE"
if [ ! -x "$DATA/venv/bin/python" ]; then
    echo "首次使用请跑一次：aac-tui --setup（安装 uiautomator2）"
fi
