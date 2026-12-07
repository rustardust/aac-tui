// 内嵌的 AAC 引擎（engine/，来自 android-ad-cleaner）：
// 编译期把所有 Python 文件打进二进制，运行时释放到用户数据目录再执行。
// 这样 aac-tui 不再依赖 ~/.local/share/android-ad-cleaner 这份本地克隆。
use include_dir::{include_dir, Dir};
use std::fs;
use std::path::{Path, PathBuf};
use std::process;

static ENGINE: Dir<'_> = include_dir!("$CARGO_MANIFEST_DIR/engine");

/// 引擎内容摘要，由 build.rs 计算（engine/ 一变就变）。
pub const ENGINE_HASH: &str = env!("AAC_ENGINE_HASH");

pub fn home() -> Result<PathBuf, String> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| "找不到 HOME，无法确定数据目录".to_string())
}

fn xdg_dir(env: &str, fallback: &str) -> Result<PathBuf, String> {
    if let Some(dir) = std::env::var_os(env) {
        if !dir.is_empty() {
            return Ok(PathBuf::from(dir));
        }
    }
    Ok(home()?.join(fallback))
}

/// 数据目录（放解包后的引擎）：$XDG_DATA_HOME 或 ~/.local/share
pub fn data_dir() -> Result<PathBuf, String> {
    Ok(xdg_dir("XDG_DATA_HOME", ".local/share")?.join("aac-tui"))
}

/// 状态目录（备份、现场、日志）：$XDG_STATE_HOME 或 ~/.local/state
pub fn state_dir() -> Result<PathBuf, String> {
    Ok(xdg_dir("XDG_STATE_HOME", ".local/state")?.join("aac-tui"))
}

pub fn backups_dir() -> Result<PathBuf, String> {
    Ok(state_dir()?.join("backups"))
}

pub fn captures_dir() -> Result<PathBuf, String> {
    Ok(state_dir()?.join("captures"))
}

/// 解包后的引擎目录；内容没变就复用已有目录。
pub fn ensure_engine() -> Result<PathBuf, String> {
    let base = data_dir()?;
    let target = base.join(format!("engine-{ENGINE_HASH}"));
    if target.join("tool/run.py").is_file() {
        return Ok(target);
    }

    fs::create_dir_all(&base).map_err(|e| format!("无法创建 {}：{e}", base.display()))?;
    let tmp = base.join(format!("engine-{ENGINE_HASH}.tmp-{}", process::id()));
    let _ = fs::remove_dir_all(&tmp);
    extract(&ENGINE, &tmp).map_err(|e| format!("解包引擎失败：{e}"))?;

    let _ = fs::remove_dir_all(&target);
    fs::rename(&tmp, &target).map_err(|e| format!("安装引擎失败：{e}"))?;

    // 清掉旧版本留下的目录，避免每次改内容都多留一份。
    if let Ok(rd) = fs::read_dir(&base) {
        let keep = target.file_name().map(|n| n.to_os_string());
        for entry in rd.flatten() {
            let name = entry.file_name();
            if name == keep.clone().unwrap_or_default() {
                continue;
            }
            if name.to_string_lossy().starts_with("engine-") {
                let path = entry.path();
                if path.is_dir() {
                    let _ = fs::remove_dir_all(path);
                }
            }
        }
    }

    Ok(target)
}

fn extract(dir: &Dir<'_>, root: &Path) -> std::io::Result<()> {
    fs::create_dir_all(root)?;
    for sub in dir.dirs() {
        extract(sub, root)?;
    }
    for file in dir.files() {
        let path = root.join(file.path());
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&path, file.contents())?;
    }
    Ok(())
}
