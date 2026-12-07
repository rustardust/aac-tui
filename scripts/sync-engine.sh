#!/usr/bin/env bash
# 从上游 android-ad-cleaner 克隆同步内嵌引擎（只在开发机上用，运行时不依赖它）。
# 用法：scripts/sync-engine.sh [上游目录]
# 默认上游：$AAC_UPSTREAM 或 ~/.local/share/android-ad-cleaner
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
UP="${1:-${AAC_UPSTREAM:-$HOME/.local/share/android-ad-cleaner}}"

if [ ! -f "$UP/tool/run.py" ]; then
    echo "找不到上游引擎：$UP/tool/run.py" >&2
    exit 1
fi

rsync -a --delete \
    --exclude '__pycache__' --exclude '*.pyc' \
    "$UP/tool/" "$ROOT/engine/tool/"
rsync -a --delete \
    --exclude '__pycache__' --exclude '*.pyc' \
    "$UP/recipe_lib/" "$ROOT/engine/recipe_lib/"
rsync -a --delete \
    --exclude '__pycache__' --exclude '*.pyc' \
    "$UP/recipes/" "$ROOT/engine/recipes/"
cp "$UP/LICENSE" "$ROOT/engine/LICENSE"
cp "$UP/requirements.txt" "$ROOT/engine/requirements.txt"

echo "已同步 $UP -> $ROOT/engine"
echo "上游提交：$(git -C "$UP" rev-parse --short HEAD 2>/dev/null || echo '未知')"
