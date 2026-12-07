# aac-tui

肉呆去广告的终端界面：跑 AAC 流程、按表单筛选/停用包、记录可回滚。

## 构建与安装

```bash
cargo build --release
./install.sh          # 装到 ~/.local/bin/aac-tui
```

## 首次使用

引擎（android-ad-cleaner 的 Python 代码）已内嵌进二进制，不再需要单独克隆仓库。
只有界面自动化用的 `uiautomator2` 还需要装一次：

```bash
aac-tui --setup
```

该命令在 `~/.local/share/aac-tui/venv` 建虚拟环境并安装依赖；网络不通时先开代理。

## 运行

```bash
aac-tui [--engine <引擎目录>] [--form <表单文件>] \
        [--python <解释器>] [--adb <adb 路径>] [--journal <记录文件>]
```

- 默认引擎：编译期内嵌，首次运行解包到 `~/.local/share/aac-tui/engine-<内容摘要>/`
- 默认表单：内置清单 + `~/.config/aac-tui/forms/*.txt`
- 备份 / 失败现场：`~/.local/state/aac-tui/{backups,captures}`
- 记录：`~/.local/state/aac-tui/journal.jsonl`

界面：`1` 流程 · `2` 前台 · `3` 包筛选 · `4` 发现 · `5` 记录，`Tab` 切换，`?` 看快捷键，
`F5` 重启 adb，记录页 `M` 导出 Markdown 回执。

## 目录

```
build.rs          计算 engine/ 的内容摘要，作为解包目录名
engine/           内嵌的 android-ad-cleaner 引擎（MIT，见 engine/LICENSE）
  tool/           命令行入口 tool/run.py 与各命令实现
  recipe_lib/     跨品牌共享的机型脚本库
  recipes/        各品牌机型脚本
src/adb.rs        adb 封装
src/app.rs        页签、按键、模态框、任务调度
src/bundle.rs     引擎解包与数据/状态目录
src/engine.rs     子进程与流式输出
src/form.rs       表单解析
src/journal.rs    记录与回执导出
src/ui.rs         ratatui 渲染
```

## 开发

- 改 `engine/` 下的 Python 后重新 `cargo build --release`：内容摘要变化会让新二进制解包到新目录，
  不会读到旧副本。
- 只想调 Python 时可用 `--engine ./engine` 直接跑源码树，省掉重编译。
- 同步上游引擎（可选）：`scripts/sync-engine.sh` 会从本地的 android-ad-cleaner 克隆重新拷贝。
