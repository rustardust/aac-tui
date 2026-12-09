// 内嵌的 AAC 引擎（engine/，来自 android-ad-cleaner）：
// 编译期把所有 Python 文件打进二进制，运行时释放到用户数据目录再执行。
// 这样 aac-tui 不再依赖 ~/.local/share/android-ad-cleaner 这份本地克隆。
use include_dir::{include_dir, Dir};
use std::fs;
use std::path::{Path, PathBuf};
use std::process;
use std::time::{Duration, SystemTime};

static ENGINE: Dir<'_> = include_dir!("$CARGO_MANIFEST_DIR/engine");

/// 引擎内容摘要，由 build.rs 计算（engine/ 一变就变）。
pub const ENGINE_HASH: &str = env!("AAC_ENGINE_HASH");

/// 旧引擎目录保留多久再清理：给还在跑流程的旧实例留出时间。
const PRUNE_AGE: Duration = Duration::from_secs(24 * 3600);

/// 解包完成的标记文件；只认它，避免把半损坏的目录当成可用引擎。
const DONE_MARKER: &str = ".complete";

pub fn home() -> Result<PathBuf, String> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| "找不到 HOME，无法确定数据目录".to_string())
}

fn xdg_dir(env: &str, fallback: &str) -> Result<PathBuf, String> {
    if let Some(dir) = std::env::var_os(env) {
        // XDG 规范要求忽略空值和相对路径。
        let path = PathBuf::from(&dir);
        if !dir.is_empty() && path.is_absolute() {
            return Ok(path);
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

/// 应用名缓存（每台设备一个 tsv）：解析 APK 里的 label 很慢，缓存起来。
pub fn labels_dir() -> Result<PathBuf, String> {
    Ok(state_dir()?.join("labels"))
}

/// 卸载前备份下来的安装包：每台设备一个目录，文件名就是包名。
pub fn apks_dir() -> Result<PathBuf, String> {
    Ok(state_dir()?.join("apks"))
}

/// 批量安装目录：自己往里丢 apk / apks 就行，「装 APK」页会列出来。
/// 想换地方就设 AAC_BATCH_DIR。
pub fn batch_dir() -> Result<PathBuf, String> {
    if let Some(dir) = std::env::var_os("AAC_BATCH_DIR") {
        let dir = PathBuf::from(dir);
        if !dir.as_os_str().is_empty() {
            return Ok(dir);
        }
    }
    Ok(home()?.join("Downloads").join("aac-tui-apks"))
}

/// 解包后的引擎目录；内容没变就复用已有目录。
pub fn ensure_engine() -> Result<PathBuf, String> {
    ensure_engine_in(&ENGINE, ENGINE_HASH, &data_dir()?, PRUNE_AGE)
}

fn ensure_engine_in(
    dir: &Dir<'_>,
    hash: &str,
    base: &Path,
    prune_age: Duration,
) -> Result<PathBuf, String> {
    let target = base.join(format!("engine-{hash}"));
    if target.join(DONE_MARKER).is_file() && target.join("tool/run.py").is_file() {
        return Ok(target);
    }

    fs::create_dir_all(base).map_err(|e| format!("无法创建 {}：{e}", base.display()))?;
    let tmp = base.join(format!("engine-{hash}.tmp-{}", process::id()));
    let _ = fs::remove_dir_all(&tmp);
    if let Err(e) = extract(dir, &tmp) {
        let _ = fs::remove_dir_all(&tmp);
        return Err(format!("解包引擎失败：{e}"));
    }
    if let Err(e) = fs::write(tmp.join(DONE_MARKER), hash) {
        let _ = fs::remove_dir_all(&tmp);
        return Err(format!("无法写入解包标记：{e}"));
    }

    // 先直接改名；目标已存在（并发启动时另一个实例先装好，或上次中途失败）再清掉重试。
    if let Err(first) = fs::rename(&tmp, &target) {
        if target.join(DONE_MARKER).is_file() && target.join("tool/run.py").is_file() {
            let _ = fs::remove_dir_all(&tmp);
            return Ok(target);
        }
        fs::remove_dir_all(&target)
            .map_err(|e| format!("清不掉旧引擎目录 {}：{e}", target.display()))?;
        fs::rename(&tmp, &target)
            .map_err(|e| format!("安装引擎失败：{e}（上次尝试：{first}）"))?;
    }

    prune(base, hash, prune_age);
    Ok(target)
}

/// 清掉过期的引擎目录，避免每次改内容都多留一份。
/// 只认 `engine-<16 位十六进制>` 与它的 `.tmp-<pid>`，且只动超过 prune_age 的：
/// 另一个实例可能正跑在旧引擎上，或正在解包自己的 tmp。
fn prune(base: &Path, hash: &str, prune_age: Duration) {
    let Ok(rd) = fs::read_dir(base) else {
        return;
    };
    let now = SystemTime::now();
    for entry in rd.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let Some(suffix) = name.strip_prefix("engine-") else {
            continue;
        };
        let (name_hash, is_tmp) = match suffix.split_once(".tmp-") {
            Some((h, _)) => (h, true),
            None => (suffix, false),
        };
        if name_hash.len() != 16 || !name_hash.chars().all(|c| c.is_ascii_hexdigit()) {
            continue;
        }
        if name_hash == hash && !is_tmp {
            continue;
        }
        let age = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| now.duration_since(t).ok())
            .unwrap_or_default();
        if age > prune_age {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

fn extract(dir: &Dir<'_>, root: &Path) -> std::io::Result<()> {
    fs::create_dir_all(root)?;
    for sub in dir.dirs() {
        // Dir::path() 是相对 include_dir! 根目录的路径，空目录也能建出来。
        fs::create_dir_all(root.join(sub.path()))?;
        extract(sub, root)?;
    }
    for file in dir.files() {
        let path = root.join(file.path());
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&path, file.contents())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let executable = matches!(
                path.extension().and_then(|e| e.to_str()),
                Some("py") | Some("sh")
            );
            let mode = if executable { 0o755 } else { 0o644 };
            fs::set_permissions(&path, fs::Permissions::from_mode(mode))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use include_dir::{DirEntry, File};

    fn temp_base(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("aac-bundle-test-{tag}-{}", process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn sample_engine() -> Dir<'static> {
        static FILES: &[DirEntry<'static>] = &[
            DirEntry::File(File::new("tool/run.py", b"print(1)\n")),
            DirEntry::File(File::new("README.md", b"hi")),
            DirEntry::Dir(Dir::new("empty", &[])),
        ];
        Dir::new("", FILES)
    }

    fn age(path: &Path, age: Duration) {
        let file = fs::File::open(path).unwrap();
        file.set_modified(SystemTime::now() - age).unwrap();
    }

    #[test]
    fn extracts_files_and_empty_dirs() {
        let base = temp_base("extract");
        let dir = base.join("out");
        extract(&sample_engine(), &dir).unwrap();
        assert_eq!(
            fs::read_to_string(dir.join("tool/run.py")).unwrap(),
            "print(1)\n"
        );
        assert!(dir.join("tool").is_dir());
        assert!(dir.join("empty").is_dir());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn installs_once_and_reuses() {
        let base = temp_base("install");
        let first = ensure_engine_in(&sample_engine(), "abcdef0123456789", &base, PRUNE_AGE).unwrap();
        assert!(first.join("tool/run.py").is_file());
        assert!(first.join(DONE_MARKER).is_file());
        let second =
            ensure_engine_in(&sample_engine(), "abcdef0123456789", &base, PRUNE_AGE).unwrap();
        assert_eq!(first, second);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn prunes_only_expired_old_engines() {
        let base = temp_base("prune");
        let old = base.join("engine-0000000000000000");
        fs::create_dir_all(old.join("tool")).unwrap();
        fs::write(old.join("tool/run.py"), b"old").unwrap();
        age(&old, Duration::from_secs(48 * 3600));

        let running_old = base.join("engine-2222222222222222.tmp-4242");
        fs::create_dir_all(&running_old).unwrap();
        age(&running_old, Duration::from_secs(48 * 3600));

        let fresh_tmp = base.join("engine-3333333333333333.tmp-4343");
        fs::create_dir_all(&fresh_tmp).unwrap();

        let current = ensure_engine_in(&sample_engine(), "abcdef0123456789", &base, PRUNE_AGE);
        assert!(current.is_ok());
        assert!(!old.exists(), "过期的旧引擎应被清理");
        assert!(!running_old.exists(), "过期的 tmp 目录应被清理");
        assert!(fresh_tmp.is_dir(), "别的实例刚建的 tmp 不能删");
        let _ = fs::remove_dir_all(&base);
    }
}
