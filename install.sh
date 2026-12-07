#!/usr/bin/env bash
# 构建项目并把可执行文件安装到 ~/.local/bin（项目目录只放源码和构建产物）。
set -euo pipefail
cd "$(dirname "$0")"

cargo build --release
rm -f "$HOME/.local/bin/aac-tui"
install -Dm755 target/release/aac-tui "$HOME/.local/bin/aac-tui"

echo "已安装：$HOME/.local/bin/aac-tui"
echo "项目目录：$(pwd)"
echo "记录目录：$HOME/.local/state/aac-tui"
if [ ! -x "$HOME/.local/share/aac-tui/venv/bin/python" ]; then
    echo "首次使用请跑一次：aac-tui --setup（安装 uiautomator2）"
fi
