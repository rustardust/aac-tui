# aac-tui

肉呆去广告的终端界面：跑 AAC 流程、按表单筛选/停用包、记录可回滚。

## 构建与安装

```bash
./install.sh          # cargo build --release + 装到 ~/.local/bin/aac-tui
```

## 首次使用

引擎（android-ad-cleaner 的 Python 代码）已内嵌进二进制，不再需要单独克隆仓库。
只有界面自动化用的 `uiautomator2` 还需要装一次：

```bash
aac-tui --setup
```

该命令在 `~/.local/share/aac-tui/venv` 建虚拟环境并安装依赖；网络不通时先开代理。
venv 损坏（例如系统升级后解释器失效）时它会自动重建；`--setup` 也会顺带解包引擎。

> 从旧版升级：旧克隆里的 `~/.local/share/android-ad-cleaner/backups` **不会**自动搬过来，
> 历史渠道清单与回滚基线请自己拷到 `~/.local/state/aac-tui/backups`。

## 运行

```bash
aac-tui [--engine <引擎目录>] [--form <表单文件>] \
        [--python <解释器>] [--adb <adb 路径>] [--journal <记录文件>]
```

- 默认引擎：编译期内嵌，首次运行解包到 `$XDG_DATA_HOME/aac-tui/engine-<内容摘要>/`
  （默认 `~/.local/share`），旧的解包目录满 24 小时才会被清理，免得打断还在跑的实例
- 默认表单：内置清单 + `~/.config/aac-tui/forms/*.txt`
- 备份 / 失败现场：`$XDG_STATE_HOME/aac-tui/{backups,captures}`（默认 `~/.local/state`）
- 记录：`$XDG_STATE_HOME/aac-tui/journal.jsonl`
- 卸载前的安装包备份：`$XDG_STATE_HOME/aac-tui/apks/<序列号>/<包名>.apk`

环境变量：`AAC_ENGINE`（引擎目录）、`AAC_PYTHON`、`AAC_ADB`、`AAC_JOURNAL`；
`--repo` 是 `--engine` 的别名。`AAC_STEP_TIMEOUT` 是单步硬上限（秒，默认 2700 = 45 分钟，
0 关闭）；单次 adb 调用超过 120 秒会被终止。

界面：`1` 流程 · `2` 前台 · `3` 包筛选 · `4` 发现 · `5` 用户包 · `6` 装 APK · `7` 清理 · `8` 记录，`Tab` 切换，`?` 看快捷键，
记录页 `Enter` 直接回滚光标那一条、`Space` 勾选多条再按 `r`，
`F5` 重启 adb，`Esc` 中止当前步骤 / 停止批量，`D` 设备列表（`w` 无线连接 · `p` 无线配对 ·
`d` 断开 `r` 重扫），记录页 `M` 导出纯文本回执
（`receipts/<机型> <序列号>.txt`，含机型、每一步做了什么、停用/启用/卸载清单），
不开界面时用 `aac-tui --receipt` 直接重写回执；`aac-tui --labels` 打印当前设备的
「应用名 ↔ 包名」对照（顺带刷新缓存）。

**一台设备只有一份回执**：每次导出都按 `journal.jsonl` 全量重写同一个文件，
所以旧的操作不会被覆盖，而是叠加在里面（想看某次导出那一刻的快照，就自己复制一份）。
回执开头就是「操作回执」四个字，每一步都带完整日期时间（一份可能跨好几天）；
「流程」页每跑完一步也会写进 journal（`stage=流程`），所以回执里单列一节
「一、流程步」/「二、操作步」，能看出这次到底跑了哪些步骤、成功还是失败；最后是免责声明。

清理页（`7`）：显示存储占用，扫描范围对齐雪豹速清常用项（不含屏幕截图）：

- **冗余文件**：`Android/data` 下按规则命中的日志/临时/缓存（`log`/`logs`/`xlog`/`ulog`/`*cache`、`*_temp`、`glasses3DDir` 等目录，`*.log`/`*.xlog`/`*.ulog`/`*.temp`/`*.tmp` 等文件），默认勾选
- **广告垃圾**：`Android/obj` 下的 `.um` 等广告 SDK 目录，默认勾选
- **缩略图缓存**：`/sdcard/DCIM/.thumbnails`，默认勾选
- **卸载残留**：`Android/data|obb|media` 下找不到安装包的目录，默认不勾选
- **安装包**：全盘（含 `Android/data/*/files/Download`）的 apk/apks/xapk/apkm，标已安装/未安装，默认不勾选
- **空文件**：`Android/data` 下的空文件（不扫空目录，排除 `.nomedia`、锁文件、隐藏文件），默认不勾选
- **隐藏项**：`/sdcard` 顶层隐藏项，默认不勾选

操作：`Space` 勾选、`a` 全选/清空、`d` 删除勾选（会先确认，删除后不可恢复，路径经白名单校验，不写入 journal）、
`c` 执行 `pm trim-caches` 清理应用缓存、`r` 重新扫描、`Esc` 停止清理。

无线调试（Android 11+）：手机开「开发者选项 → 无线调试」并连同一 Wi-Fi。设备列表按 `p`
分两步配对（先填「使用配对码配对设备」里的 `IP:端口`，再填 6 位配对码），配对成功后按 `w`
填「无线调试」主页显示的 `IP:端口` 连接（配对端口和连接端口不同，`adb mdns services`
能发现时会自动预填）；`w` 省略端口时按 5555 处理（旧式 `adb tcpip 5555`），`d` 断开。

发现页的 `d`/`e` 默认只做这一次停用/启用，**不会**把包写进表单；确认框里按 `a`
才会顺带加入表单，想加进表单又不动手机就直接按 `i`。

「状态」列的「出厂停用」= 厂商预装就关着的包（Android 的 `enabled=2` / `4`），
和本程序用 `pm disable-user` 关掉的（`enabled=3`）分开显示，免得回滚时搞混。
用户/本程序停用的（`enabled=3`）在发现页显示为「用户停用」。

**停用被系统拒绝时**：部分 ROM（小米 HyperOS、vivo、部分 OPPO）会拦截 `pm disable-user`
（报 `SecurityException: Cannot disable system packages`，或命令返回成功但状态没变）。
程序会自动先备份 APK，再改用无 root 的 `pm uninstall -k --user 0` 把包卸载到当前用户
（保留数据）；这次操作在 journal 里记作「卸载保留数据」/回执里的「卸载」，之后照常用
「恢复」装回。备份或卸载也失败时，两条原因都会显示出来，不会再把没生效当成成功。

「用户包」页只列用户应用（不含系统应用），按 `y` 在两组之间切换：
**厂商预装**（APK 在 `/product/preinstall/<产品名>/` 这类目录里，首次开机装成普通用户应用，
所以 `pm list packages -s` 里没有它、`-3` 里反而有）和 **手动安装**（`-3` 里
但不在 preinstall 目录，也就是自己从商店/APK 装的）。以正经码为例：预装 12 个（抖音、
小红书、微博、快手、B站…），自己装的 68 个。
`d`/`e` 直接停用/启用，`o` 或 `Enter` 打开完整菜单，`/` 搜包名。这一页只是把
全机的包摊开看，不会改动「包筛选」的表单。

**应用名**：最左一列是应用自己声明的名字（「抖音」「高德地图」），不是包名。这条列是
后台从 APK 的 `AndroidManifest.xml` / `resources.arsc` 里读出来的——adb 没有现成命令，
只能自己解析；所以只给「用户包」页这几十个包解析（系统应用几千个、没人看），结果按设备
缓存在 `~/.local/state/aac-tui/labels/<序列号>.tsv`，之后启动就是现成的。
包更新过（APK 路径变了）会自动重读。想连系统应用一起解析，跑 `aac-tui --labels`
（打印「应用名<TAB>包名」，同时写进缓存）。

「恢复」的顺序：先 `cmd package install-existing`；失败就找**本地备份**
（`~/.local/state/aac-tui/apks/<序列号>/<包名>.apk`，卸载前自动 pull 下来的），
有就直接 `adb install -r` 装回原版本；再不行才回预装目录
（`/product/preinstall/<产品名>/*.apk`，很多国内预装 App 都是这种，卸载后
`install-existing` 会报 `NameNotFoundException`）用原 APK `pm install -r` 重装。

卸载前一定会先把安装包 `adb pull` 到上面那个目录；备份失败就不卸载（宁可不动，
也别再出现「删了就回不来」）。自己装的应用（商店/APK 安装、`pm list packages -3`
里的非 preinstall 项）卸载后机器上没有副本，本地这份备份就是唯一退路。

「装 APK」页（`6`）列四类文件：**批量目录** `~/Downloads/aac-tui-apks`（可用
`AAC_BATCH_DIR` 改）、本机备份目录、`~/Downloads`、`~/桌面`。`Enter` 装当前这个，
`a` 把列出来的全部装一遍（一个接一个，失败不影响后面），`/` 搜索，`r` 重扫。
`.apk` 走 `adb install -r`，`.apks` / `.xapk` / `.apkm` 是分包 zip，程序自动解出
里面的 apk 再 `adb install-multiple`。装成功后会把安装包收进备份目录
（保留原扩展名，`.apks` 不会被改名成 `.apk`），以后卸载/回滚直接用。
选设备 / 刷新包列表时自动检测一次；包筛选页或发现页按 `t` 可重测，
检测完会自动跳到「发现」页、只列出这些包；发现页按 `y` 在
「全部 → 出厂停用 → 用户停用」之间循环。

流程页固定 7 步（check / backup / recipe / chan-scan / chan-off / quickapp /
quickapp off）。`F` 连跑时，用不上的步骤会标 `⊘` 并自动跳过：机型没有脚本就跳过
`recipe`，还没生成 `channels.tsv` 就跳过 `chan-off`；其它步骤失败才停。
想强跑被跳过的步骤用 `Shift+Enter`。

原来的第 8 步「收尾 finish」做三件事：把「插电常亮」改回原值、按 HOME 键、提醒关开发者模式。
现在不再单独跑这一步——「插电常亮」由 `recipe` 自己在结束时还原（引擎的 finally），
HOME 与提醒省掉。第 9 步「关闭开发者模式 dev-off」移到「记录」页按 `v` 执行
（关完 adb 会断开，需要重新打开 USB 调试）。

引擎子进程只拿到本程序显式设置的环境变量（`AAC_BACKUPS`、`AAC_CAPTURES` 等），
shell 里残留的 `AAC_*`（例如开发用的 `AAC_HOST`）不会透传进去。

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
  TUI 拉起的子进程设了 `PYTHONDONTWRITEBYTECODE=1`，不会在源码树里留 `__pycache__`；
  如果你手工 `python3 engine/tool/run.py`，清一下再编译：
  `find engine -name __pycache__ -prune -exec rm -rf {} +`（混进字节码时 `build.rs` 会直接报错）。
- 同步上游引擎（可选）：`scripts/sync-engine.sh` 会从本地的 android-ad-cleaner 克隆重新拷贝。
