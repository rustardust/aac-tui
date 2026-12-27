use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

/// 单次 adb 调用的上限：手机睡死、adb server 卡住时不让界面无限等下去。
const ADB_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Clone, Debug)]
pub struct Device {
    pub serial: String,
    pub state: String,
    pub model: String,
}

impl Device {
    pub fn label(&self) -> String {
        let state = match self.state.as_str() {
            "device" => "在线",
            "unauthorized" => "未授权（看手机弹窗）",
            "offline" => "离线",
            other => other,
        };
        if self.model.is_empty() {
            format!("{} · {}", self.serial, state)
        } else {
            format!("{} · {} · {}", self.serial, self.model, state)
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct PkgState {
    pub installed: bool,
    pub enabled: Option<i32>,
    pub suspended: bool,
    pub stopped: bool,
}

impl PkgState {
    pub fn describe(&self) -> String {
        if !self.installed {
            return "未安装".to_string();
        }
        let head = match self.enabled {
            Some(1) => "启用中",
            Some(2) | Some(3) => "已停用",
            Some(4) => "停用到首次使用",
            Some(0) => "默认（启用）",
            Some(_) => "状态未知",
            None => "状态未知",
        };
        let mut s = head.to_string();
        if self.suspended {
            s.push_str(" · 已挂起");
        }
        if self.stopped && matches!(self.enabled, Some(2) | Some(3)) {
            s.push_str(" · 已停止");
        }
        s
    }

    pub fn is_active(&self) -> bool {
        self.installed && !self.suspended && !matches!(self.enabled, Some(2) | Some(3) | Some(4))
    }

    pub fn is_disabled(&self) -> bool {
        self.installed && (self.suspended || matches!(self.enabled, Some(2) | Some(3) | Some(4)))
    }
}

pub fn list_devices(adb: &str) -> Result<Vec<Device>, String> {
    let text = run(adb, &["devices", "-l"])?;
    let mut devices = Vec::new();
    for line in text.lines().skip(1) {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let mut parts = line.split_whitespace();
        let serial = parts.next().unwrap_or("").to_string();
        let state = parts.next().unwrap_or("").to_string();
        if serial.is_empty() {
            continue;
        }
        let model = line
            .split_whitespace()
            .find_map(|t| t.strip_prefix("model:"))
            .unwrap_or("")
            .replace('_', " ");
        devices.push(Device { serial, state, model });
    }
    Ok(devices)
}

/// 从 `adb mdns services` 里挑出无线调试端点，返回 (类型, 地址)：
/// 类型 `connect` 是「无线调试」显示的连接端口，`pair` 是「使用配对码配对设备」显示的配对端口。
pub fn mdns_services(adb: &str) -> Vec<(&'static str, String)> {
    let mut out = Vec::new();
    let Ok(text) = run(adb, &["mdns", "services"]) else {
        return out;
    };
    for line in text.lines() {
        let kind = if line.contains("_adb-tls-connect._tcp") {
            "connect"
        } else if line.contains("_adb-tls-pairing._tcp") {
            "pair"
        } else {
            continue;
        };
        if let Some(addr) = line.split_whitespace().last() {
            if addr.contains(':') {
                out.push((kind, addr.to_string()));
            }
        }
    }
    out
}

/// 整理用户输入的地址：`192.168.1.5:37000` 这种必填端口；
/// 连接时允许省略端口，按旧式 `adb tcpip 5555` 补 5555（无线调试的端口是随机五位，需要从手机上抄）。
pub fn normalize_wireless_addr(input: &str, default_port: Option<&str>) -> Result<String, String> {
    let mut s = input.trim().to_string();
    for prefix in ["adb connect ", "adb pair ", "adb "] {
        if s.len() >= prefix.len() && s[..prefix.len()].eq_ignore_ascii_case(prefix) {
            s = s[prefix.len()..].trim().to_string();
            break;
        }
    }
    let s = s
        .replace('：', ":")
        .replace([' ', '\t'], "")
        .trim_end_matches('/')
        .to_string();
    if s.is_empty() {
        return Err("地址为空".to_string());
    }
    if s.contains(':') {
        Ok(s)
    } else if let Some(port) = default_port {
        Ok(format!("{s}:{port}"))
    } else {
        Err("要写 IP:端口（手机上「无线调试」或配对弹窗里显示的端口）".to_string())
    }
}

fn wireless_failed(text: &str) -> bool {
    let low = text.to_lowercase();
    low.contains("failed")
        || low.contains("unable")
        || low.contains("cannot")
        || low.contains("refused")
        || low.contains("timed out")
        || low.contains("error")
        || low.contains("invalid")
        || low.contains("wrong")
        || low.contains("no route")
}

/// `adb connect` 失败时退出码常是 0，只能看输出里有没有 failed/unable。
pub fn connect_wireless(adb: &str, addr: &str) -> Result<String, String> {
    let text = run(adb, &["connect", addr])?.trim().to_string();
    if wireless_failed(&text) {
        return Err(if text.is_empty() { format!("连不上 {addr}") } else { text });
    }
    Ok(if text.is_empty() {
        format!("已连接 {addr}")
    } else {
        text
    })
}

pub fn pair_wireless(adb: &str, addr: &str, code: &str) -> Result<String, String> {
    let text = run(adb, &["pair", addr, code])?.trim().to_string();
    if wireless_failed(&text) {
        return Err(if text.is_empty() {
            format!("配对失败 {addr}")
        } else {
            text
        });
    }
    Ok(if text.is_empty() {
        format!("已配对 {addr}")
    } else {
        text
    })
}

pub fn disconnect_wireless(adb: &str, addr: &str) -> Result<String, String> {
    Ok(run(adb, &["disconnect", addr])?.trim().to_string())
}

fn run(adb: &str, args: &[&str]) -> Result<String, String> {
    let mut cmd = Command::new(adb);
    cmd.args(args);
    let (ok, stdout, stderr) = output_with_timeout(&mut cmd, "adb", ADB_TIMEOUT)?;
    let stdout = String::from_utf8_lossy(&stdout).into_owned();
    let stderr = String::from_utf8_lossy(&stderr).into_owned();
    if !ok {
        let err = stderr.trim().to_string();
        let msg = if err.is_empty() { stdout.trim().to_string() } else { err };
        return Err(if msg.is_empty() {
            format!("adb {} 失败", args.join(" "))
        } else {
            msg
        });
    }
    Ok(stdout)
}

/// 带超时的 `Command::output()`：stdout/stderr 各开一个线程读，
/// 免得手机吐大段输出时把管道写满、进程和我们互相等。
fn output_with_timeout(
    cmd: &mut Command,
    what: &str,
    timeout: Duration,
) -> Result<(bool, Vec<u8>, Vec<u8>), String> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // ETXTBSY（26）：可执行文件正被写（比如 dnf 正在换 adb 二进制），等一下重试。
    let mut child = {
        let mut attempt = 0;
        loop {
            match cmd.spawn() {
                Ok(child) => break child,
                Err(e) if e.raw_os_error() == Some(26) && attempt < 5 => {
                    attempt += 1;
                    thread::sleep(Duration::from_millis(50));
                }
                Err(e) => return Err(format!("无法运行 {what}：{e}")),
            }
        }
    };
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| format!("拿不到 {what} 的输出管道"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| format!("拿不到 {what} 的错误管道"))?;
    let out_thread = thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = std::io::BufReader::new(stdout).read_to_end(&mut buf);
        buf
    });
    let err_thread = thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = std::io::BufReader::new(stderr).read_to_end(&mut buf);
        buf
    });

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {}
            Err(e) => return Err(format!("等待 {what} 结束失败：{e}")),
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!(
                "{what} 超过 {} 秒没有响应，已终止（手机可能睡死或 adb server 卡住）",
                timeout.as_secs()
            ));
        }
        thread::sleep(Duration::from_millis(40));
    };

    let stdout = join_timeout(out_thread).unwrap_or_default();
    let stderr = join_timeout(err_thread).unwrap_or_default();
    Ok((status.success(), stdout, stderr))
}

/// 子进程退出后等读取线程收尾，但绝不无限等（adb server 可能把管道留给守护进程）。
fn join_timeout<T: Send + 'static>(handle: thread::JoinHandle<T>) -> Option<T> {
    let (tx, rx) = std::sync::mpsc::channel();
    thread::spawn(move || {
        let _ = tx.send(handle.join().ok());
    });
    rx.recv_timeout(Duration::from_secs(2)).ok().flatten()
}

fn shell(adb: &str, serial: &str, cmd: &str) -> Result<String, String> {
    run(adb, &["-s", serial, "shell", cmd])
}

pub fn list_packages(adb: &str, serial: &str, disabled_only: bool) -> Result<Vec<String>, String> {
    let cmd = if disabled_only {
        "pm list packages --user 0 -d"
    } else {
        "pm list packages --user 0"
    };
    let out = shell(adb, serial, cmd)?;
    Ok(out
        .lines()
        .filter_map(|l| l.trim().strip_prefix("package:"))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect())
}

#[derive(Clone, Debug)]
pub struct PackageEntry {
    pub pkg: String,
    pub system: bool,
    pub disabled: bool,
}

/// 厂商预装的「用户应用」：APK 在 `/product/preinstall/<产品名>/` 这类目录里，
/// 首次开机当普通应用装上（因此不在 `pm list packages -s` 里，但在 `-3` 里）。
pub fn list_preinstall(adb: &str, serial: &str) -> Result<Vec<String>, String> {
    let out = shell(adb, serial, "pm list packages -f --user 0")?;
    Ok(out
        .lines()
        .filter_map(|l| {
            let rest = l.trim().strip_prefix("package:")?;
            let (path, pkg) = rest.rsplit_once('=')?;
            path.contains("/preinstall/").then(|| pkg.trim().to_string())
        })
        .filter(|s| !s.is_empty())
        .collect())
}

/// 全机包列表（带 APK 路径），用于「发现」页扫表外包。
/// 用户自己装的包（第三方）：`pm list packages -3`，不含系统应用和厂商预装。
/// 包名 → APK 路径（`pm list packages -f`），读应用名时要用。
pub fn list_packages_with_paths(
    adb: &str,
    serial: &str,
) -> Result<Vec<(String, String)>, String> {
    let out = shell(adb, serial, "pm list packages -f --user 0")?;
    Ok(out
        .lines()
        .filter_map(|l| {
            let rest = l.trim().strip_prefix("package:")?;
            let (path, pkg) = rest.rsplit_once('=')?;
            let (pkg, path) = (pkg.trim(), path.trim());
            (!pkg.is_empty() && !path.is_empty()).then(|| (pkg.to_string(), path.to_string()))
        })
        .collect())
}

/// 读设备上的原始字节（`exec-out`），用于抓 APK 的局部内容：字符串转换会毁掉二进制。
pub fn exec_out(adb: &str, serial: &str, cmdline: &str) -> Result<Vec<u8>, String> {
    let mut cmd = Command::new(adb);
    cmd.args(["-s", serial, "exec-out", cmdline]);
    let (ok, stdout, stderr) = output_with_timeout(&mut cmd, "adb exec-out", ADB_TIMEOUT)?;
    if !ok {
        let err = String::from_utf8_lossy(&stderr).trim().to_string();
        return Err(if err.is_empty() {
            format!("adb exec-out {cmdline} 失败")
        } else {
            err
        });
    }
    Ok(stdout)
}

pub fn list_third_party(adb: &str, serial: &str) -> Result<Vec<String>, String> {
    let out = shell(adb, serial, "pm list packages -3 --user 0")?;
    Ok(out
        .lines()
        .filter_map(|l| l.trim().strip_prefix("package:"))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect())
}

pub fn list_packages_full(
    adb: &str,
    serial: &str,
) -> Result<Vec<PackageEntry>, String> {
    let out = shell(adb, serial, "pm list packages -f --user 0")?;
    let disabled: HashSet<String> = list_packages(adb, serial, true)?.into_iter().collect();
    let mut entries = Vec::new();
    for line in out.lines() {
        let Some(rest) = line.trim().strip_prefix("package:") else {
            continue;
        };
        let Some((path, pkg)) = rest.rsplit_once('=') else {
            continue;
        };
        let pkg = pkg.trim();
        if pkg.is_empty() {
            continue;
        }
        entries.push(PackageEntry {
            pkg: pkg.to_string(),
            system: is_system_path(path.trim()),
            disabled: disabled.contains(pkg),
        });
    }
    Ok(entries)
}

fn is_system_path(path: &str) -> bool {
    ["/system", "/system_ext", "/product", "/vendor", "/odm", "/apex"]
        .iter()
        .any(|p| path.starts_with(p))
}

#[derive(Clone, Debug, Default)]
pub struct PkgDetail {
    pub pkg: String,
    pub version: String,
    pub code_path: String,
    pub flags: String,
    pub uid: String,
    pub installer: String,
    pub permissions: Vec<String>,
}

pub fn package_detail(adb: &str, serial: &str, pkg: &str) -> Result<PkgDetail, String> {
    let out = shell(adb, serial, &format!("dumpsys package {pkg}"))?;
    if out.contains("Unable to find package") {
        return Err(format!("{pkg} 没有安装"));
    }
    let mut d = PkgDetail { pkg: pkg.to_string(), ..Default::default() };
    let mut in_perms = false;
    for line in out.lines() {
        let t = line.trim();
        if d.version.is_empty() {
            if let Some(v) = t.strip_prefix("versionName=") {
                d.version = v.trim().to_string();
            }
        }
        if d.code_path.is_empty() {
            if let Some(v) = t.strip_prefix("codePath=") {
                d.code_path = v.trim().to_string();
            }
        }
        if d.uid.is_empty() {
            if let Some(v) = t.strip_prefix("userId=") {
                d.uid = v.trim().to_string();
            }
        }
        if d.flags.is_empty() {
            if let Some(v) = t.strip_prefix("pkgFlags=[") {
                d.flags = v.split(']').next().unwrap_or("").trim().to_string();
            }
        }
        if d.installer.is_empty() {
            if let Some(v) = t.strip_prefix("installerPackageName=") {
                d.installer = v.trim().to_string();
            }
        }
        if t == "requested permissions:" {
            in_perms = true;
            continue;
        }
        if in_perms {
            if t.is_empty() {
                continue;
            }
            if t.ends_with(':') && !t.starts_with("android.permission.") {
                in_perms = false;
                continue;
            }
            if (t.starts_with("android.permission.") || t.starts_with("com."))
                && is_sensitive_perm(t)
                && !d.permissions.iter().any(|p| p == t)
            {
                d.permissions.push(t.to_string());
            }
        }
    }
    Ok(d)
}

fn is_sensitive_perm(perm: &str) -> bool {
    const KEYS: &[&str] = &[
        "SMS",
        "PHONE",
        "LOCATION",
        "CALL",
        "CONTACTS",
        "BOOT_COMPLETED",
        "RECORD_AUDIO",
        "CAMERA",
        "READ_DEVICE",
        "WRITE_SETTINGS",
        "PACKAGE_USAGE",
    ];
    KEYS.iter().any(|k| perm.contains(k))
}

pub fn pkg_state(adb: &str, serial: &str, pkg: &str) -> Result<PkgState, String> {
    let out = shell(adb, serial, &format!("dumpsys package {pkg}"))?;
    if out.contains("Unable to find package") {
        return Ok(PkgState::default());
    }
    let mut state = PkgState { installed: true, ..Default::default() };
    for line in out.lines() {
        if line.trim_start().starts_with("User 0:") {
            state.enabled = extract_i32(line, "enabled=");
            state.stopped = line.contains("stopped=true");
            state.suspended = line.contains("suspended=true");
            break;
        }
    }
    if state.enabled.is_none() {
        state.enabled = extract_i32(&out, "enabled=");
    }
    if !state.suspended {
        state.suspended = out.contains("suspended=true");
    }
    Ok(state)
}

/// 出厂就停用的包（厂商预装但默认关着）。
///
/// Android 的启用状态：0 默认、1 启用、2 停用、3 被用户停用、4 用到时才启用。
/// `pm disable-user`（本程序的停用）写的是 3，厂商预置的停用是 2 或 4，
/// 所以能把「它本来就是这样」和「我们动过」分开。
/// 把「已经停用」的包分成两堆：出厂就停用的（2 / 4）和被用户/本程序停用的（3）。
pub fn disabled_split(
    adb: &str,
    serial: &str,
) -> Result<(Vec<String>, Vec<String>), String> {
    let out = run(adb, &["-s", serial, "shell", "pm list packages --user 0 -d"])?;
    let mut factory: Vec<String> = Vec::new();
    let mut by_user: Vec<String> = Vec::new();
    for line in out.lines() {
        let Some(pkg) = line.trim().strip_prefix("package:") else {
            continue;
        };
        if let Ok(state) = pkg_state(adb, serial, pkg) {
            match state.enabled {
                Some(2) | Some(4) => factory.push(pkg.to_string()),
                Some(3) => by_user.push(pkg.to_string()),
                _ => {}
            }
        }
    }
    factory.sort();
    by_user.sort();
    Ok((factory, by_user))
}

fn extract_i32(text: &str, key: &str) -> Option<i32> {
    let idx = text.find(key)? + key.len();
    let digits: String = text[idx..].chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse().ok()
}

pub fn disable_pkg(adb: &str, serial: &str, pkg: &str) -> Result<String, String> {
    shell(adb, serial, &format!("pm disable-user --user 0 {pkg}"))
}

pub fn enable_pkg(adb: &str, serial: &str, pkg: &str) -> Result<String, String> {
    shell(adb, serial, &format!("pm enable {pkg}"))
}

pub fn valid_pkg(pkg: &str) -> bool {
    !pkg.is_empty()
        && pkg.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-')
}

pub fn launch_pkg(adb: &str, serial: &str, pkg: &str) -> Result<String, String> {
    if !valid_pkg(pkg) {
        return Err("包名不合法".to_string());
    }
    shell(
        adb,
        serial,
        &format!("monkey -p {pkg} -c android.intent.category.LAUNCHER 1"),
    )
}

pub fn force_stop(adb: &str, serial: &str, pkg: &str) -> Result<String, String> {
    if !valid_pkg(pkg) {
        return Err("包名不合法".to_string());
    }
    shell(adb, serial, &format!("am force-stop {pkg}"))
}

pub fn clear_data(adb: &str, serial: &str, pkg: &str) -> Result<String, String> {
    if !valid_pkg(pkg) {
        return Err("包名不合法".to_string());
    }
    shell(adb, serial, &format!("pm clear --user 0 {pkg}"))
}

pub fn uninstall_pkg(
    adb: &str,
    serial: &str,
    pkg: &str,
    keep_data: bool,
) -> Result<String, String> {
    if !valid_pkg(pkg) {
        return Err("包名不合法".to_string());
    }
    let keep = if keep_data { "-k " } else { "" };
    shell(adb, serial, &format!("pm uninstall {keep}--user 0 {pkg}"))
}

pub fn restore_pkg(adb: &str, serial: &str, pkg: &str) -> Result<String, String> {
    if !valid_pkg(pkg) {
        return Err("包名不合法".to_string());
    }
    let out = shell(adb, serial, &format!("cmd package install-existing --user 0 {pkg}"));
    let Err(err) = out else {
        return out;
    };
    // 预装包（/product/preinstall/<产品名>/<产品名>.apk）在这一代系统上不进 PackageManager，
    // `pm uninstall --user 0` 卸载后 install-existing 找不到它，只能拿原 APK 重装一次；
    // 不兜这一步，用户卸载预装 App 后就「恢复失败」，日志里只有 NameNotFoundException。
    if !package_missing(&err) {
        return Err(err);
    }
    // 卸载前程序会把安装包拷到 ~/.local/state/aac-tui/apks/<序列号>/<包名>.apk，
    // 有它就先用它装回去：版本和当时一模一样，比翻预装目录靠谱。
    if let Some(apk) = local_backup(serial, pkg) {
        let out = install_apk_file(adb, serial, &apk)?;
        return Ok(format!("{out}；已从本地备份 {} 重新安装", apk.display()));
    }
    let Some(apk) = preinstall_apk(adb, serial, pkg)? else {
        // 自己装的应用（应用商店/手装 APK）卸载时安装包就被删了，机器上没有副本，
        // 这里只能把话说清楚，别让人以为程序坏了。
        return Err(format!(
            "{err}；机器上也没有 {pkg} 的安装包了（自己装的应用卸载时安装包会被删掉）；需要重新下载 APK 再装一次，或恢复出厂/刷官方固件"
        ));
    };
    let out = shell(adb, serial, &format!("pm install -r --user 0 {apk}"))?;
    Ok(format!("{out}；已从预装目录 {apk} 重新安装"))
}

/// 本地备份的 APK 路径（存在才算数）。
pub fn local_backup(serial: &str, pkg: &str) -> Option<std::path::PathBuf> {
    let path = crate::bundle::apks_dir()
        .ok()?
        .join(crate::labels::file_safe(serial))
        .join(format!("{pkg}.apk"));
    path.is_file().then_some(path)
}

/// 取设备上这个包的 APK 路径（`pm path`）。
pub fn apk_path(adb: &str, serial: &str, pkg: &str) -> Result<Option<String>, String> {
    if !valid_pkg(pkg) {
        return Err("包名不合法".to_string());
    }
    let out = shell(adb, serial, &format!("pm path {pkg}"))?;
    Ok(out
        .lines()
        .filter_map(|l| l.trim().strip_prefix("package:"))
        .map(|l| l.to_string())
        .next())
}

/// 把设备上的 APK 拷到本地（`adb pull`，大包给足时间）。
pub fn pull_apk(
    adb: &str,
    serial: &str,
    remote: &str,
    local: &std::path::Path,
) -> Result<u64, String> {
    if let Some(dir) = local.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}：{e}", dir.display()))?;
    }
    let mut cmd = Command::new(adb);
    cmd.args(["-s", serial, "pull", remote])
        .arg(local)
        .stdin(Stdio::null());
    let (ok, _out, err) = output_with_timeout(&mut cmd, "adb pull", Duration::from_secs(900))?;
    if !ok {
        return Err(String::from_utf8_lossy(&err).trim().to_string());
    }
    Ok(std::fs::metadata(local).map(|m| m.len()).unwrap_or(0))
}

/// 卸载前把安装包备份到本地：误卸载还能装回来，也顺便当版本存档。
pub fn backup_apk(
    adb: &str,
    serial: &str,
    pkg: &str,
) -> Result<std::path::PathBuf, String> {
    let dir = crate::bundle::apks_dir()?.join(crate::labels::file_safe(serial));
    let local = dir.join(format!("{pkg}.apk"));
    let Some(remote) = apk_path(adb, serial, pkg)? else {
        return Err(format!("{pkg} 现在没装，没有安装包可备份"));
    };
    if local.is_file() {
        // 已经备份过同一个包就不用再拉一次（大多数情况是同一版本）。
        return Ok(local);
    }
    pull_apk(adb, serial, &remote, &local)?;
    Ok(local)
}

/// 卸载 + 先备份。备份失败就不卸载——宁可不动，也别再出现「删了就回不来」。
pub fn uninstall_with_backup(adb: &str, serial: &str, pkg: &str) -> Result<String, String> {
    let backup = backup_apk(adb, serial, pkg)
        .map_err(|e| format!("先把安装包备份到本地失败，没有卸载：{e}"))?;
    let out = uninstall_pkg(adb, serial, pkg, true)?;
    Ok(format!("{out}（安装包已存到 {}）", backup.display()))
}

/// 安装本地 APK 文件（`adb install -r`）。
/// 装任何本地文件：`.apk` 直接装，`.apks`（zip 分包）先解出来再 `install-multiple`。
pub fn install_any(adb: &str, serial: &str, path: &std::path::Path) -> Result<String, String> {
    let is_bundle = path
        .extension()
        .map(|x| x.eq_ignore_ascii_case("apks") || x.eq_ignore_ascii_case("xapk") || x.eq_ignore_ascii_case("apkm"))
        == Some(true);
    if !is_bundle {
        return install_apk_file(adb, serial, path);
    }
    let tmp = std::env::temp_dir().join(format!(
        "aac-apks-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0)
    ));
    let files = crate::labels::extract_apks(path, &tmp)?;
    let mut cmd = Command::new(adb);
    cmd.args(["-s", serial, "install-multiple", "-r", "--user", "0"]);
    for f in &files {
        cmd.arg(f);
    }
    let (ok, stdout, stderr) = output_with_timeout(&mut cmd, "adb install-multiple", ADB_TIMEOUT * 5)?;
    let _ = std::fs::remove_dir_all(&tmp);
    let out = String::from_utf8_lossy(&stdout).into_owned();
    let err = String::from_utf8_lossy(&stderr).into_owned();
    if ok && out.contains("Success") {
        return Ok(format!("分包 {} 个，Success", files.len()));
    }
    let msg = if err.trim().is_empty() { out.trim().to_string() } else { err.trim().to_string() };
    Err(if msg.is_empty() { "adb install-multiple 失败".to_string() } else { msg })
}

pub fn install_apk_file(
    adb: &str,
    serial: &str,
    local: &std::path::Path,
) -> Result<String, String> {
    let mut cmd = Command::new(adb);
    cmd.args(["-s", serial, "install", "-r", "--user", "0"])
        .arg(local)
        .stdin(Stdio::null());
    let (ok, out, err) =
        output_with_timeout(&mut cmd, "adb install", Duration::from_secs(900))?;
    let stdout = String::from_utf8_lossy(&out).trim().to_string();
    let stderr = String::from_utf8_lossy(&err).trim().to_string();
    if !ok || !stdout.contains("Success") {
        let msg = if !stderr.is_empty() { stderr } else { stdout };
        return Err(if msg.is_empty() {
            "adb install 失败".to_string()
        } else {
            msg
        });
    }
    Ok(stdout)
}

/// install-existing 报「这个包不存在」的几种写法。
fn package_missing(err: &str) -> bool {
    err.contains("NameNotFoundException")
        || err.contains("doesn't exist")
        || err.contains("Unknown package")
        || err.contains("not installed for")
}

/// 在预装目录里找这个包的 apk。目录名常是产品名（PrcCompass）而不是包名，
/// 所以按包名最后一段做宽松匹配，命中多个取第一个。
fn preinstall_apk(adb: &str, serial: &str, pkg: &str) -> Result<Option<String>, String> {
    let Some(seg) = pkg.rsplit('.').next() else {
        return Ok(None);
    };
    // 先按文件名猜（iBiliPlayer、PrcCompass 这类命中了就省事）。
    if seg.len() >= 3 {
        let out = shell(
            adb,
            serial,
            &format!(
                "find /product/preinstall /oem/preinstall /data/preinstall -maxdepth 2 -iname '*{seg}*.apk' 2>/dev/null || true"
            ),
        )?;
        if let Some(hit) = out.lines().map(|l| l.trim()).find(|l| l.ends_with(".apk")) {
            return Ok(Some(hit.to_string()));
        }
    }
    // 名字对不上（比如 com.motorola.cn.deskclock 的 apk 叫 PrcAlarm.apk）：
    // 把预装目录里的 apk 逐个读 manifest 里的 package 名比对。
    let out = shell(
        adb,
        serial,
        "find /product/preinstall /oem/preinstall /data/preinstall -maxdepth 2 -iname '*.apk' 2>/dev/null || true",
    )?;
    let cands: Vec<String> = out
        .lines()
        .map(|l| l.trim())
        .filter(|l| l.ends_with(".apk"))
        .take(40)
        .map(|l| l.to_string())
        .collect();
    if cands.is_empty() {
        return Ok(None);
    }
    // 读一个 APK 的 manifest 要来回几次 adb，几十个串着读能卡上半分钟；
    // 4 个线程抢同一队列，谁先认出来就先收工。
    use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
    use std::sync::{Arc, Mutex};
    let queue = Arc::new(Mutex::new(cands.into_iter()));
    let found = Arc::new(AtomicBool::new(false));
    let (tx, rx) = std::sync::mpsc::channel::<String>();
    let mut workers = Vec::new();
    for _ in 0..4 {
        let (adb, serial, pkg) = (adb.to_string(), serial.to_string(), pkg.to_string());
        let queue = Arc::clone(&queue);
        let found = Arc::clone(&found);
        let tx = tx.clone();
        workers.push(std::thread::spawn(move || loop {
            if found.load(AtomicOrdering::Relaxed) {
                return;
            }
            let next = queue.lock().ok().and_then(|mut q| q.next());
            let Some(apk) = next else { return };
            if let Ok(Some(name)) = crate::labels::read_package_name(&adb, &serial, &apk) {
                if name == pkg {
                    found.store(true, AtomicOrdering::Relaxed);
                    let _ = tx.send(apk);
                    return;
                }
            }
        }));
    }
    drop(tx);
    let hit = rx.recv_timeout(std::time::Duration::from_secs(120)).ok();
    for w in workers {
        let _ = w.join();
    }
    Ok(hit)
}

pub fn is_system_package(adb: &str, serial: &str, pkg: &str) -> Result<bool, String> {
    let out = shell(adb, serial, "pm list packages -s --user 0")?;
    Ok(out
        .lines()
        .any(|l| l.trim().strip_prefix("package:") == Some(pkg)))
}

/// 读当前前台 Activity：先看 window，失败再看 activity。
pub fn foreground_activity(adb: &str, serial: &str) -> Option<(String, String)> {
    if let Ok(out) = shell(adb, serial, "dumpsys window windows") {
        if let Some(v) = parse_focus(&out) {
            return Some(v);
        }
    }
    let out = shell(adb, serial, "dumpsys activity activities").ok()?;
    parse_focus(&out)
}

fn parse_focus(text: &str) -> Option<(String, String)> {
    for line in text.lines() {
        if !(line.contains("mCurrentFocus")
            || line.contains("mFocusedApp")
            || line.contains("mResumedActivity")
            || line.contains("topResumedActivity"))
        {
            continue;
        }
        for token in line.split_whitespace() {
            let token = token.trim_matches(|c| c == '{' || c == '}' || c == ',');
            let Some((pkg, activity)) = token.split_once('/') else {
                continue;
            };
            if !valid_pkg(pkg) {
                continue;
            }
            let activity = if let Some(rest) = activity.strip_prefix('.') {
                format!("{pkg}.{rest}")
            } else {
                activity.to_string()
            };
            return Some((pkg.to_string(), activity));
        }
    }
    None
}

/// Android 版本 → `service call package` 的卸载限制 opcode（参考 gjgjxweb）。
fn uninstall_lock_op(sdk: u32) -> Option<u32> {
    match sdk {
        25 => Some(145),
        26 | 27 => Some(151),
        28 => Some(152),
        29 => Some(151),
        30 => Some(156),
        31 | 32 => Some(136),
        33 => Some(133),
        34 => Some(134),
        35 => Some(138),
        36 => Some(139),
        _ => None,
    }
}

fn parse_service_words(text: &str) -> Vec<u32> {
    let mut words = Vec::new();
    for token in text.split(|c: char| c.is_whitespace() || c == ':') {
        let token = token.trim();
        if token.len() == 8 && token.chars().all(|c| c.is_ascii_hexdigit()) {
            if let Ok(v) = u32::from_str_radix(token, 16) {
                words.push(v);
            }
        }
    }
    words
}

/// 读/改第三方应用的「卸载锁定」。`set=None` 只读。
pub fn uninstall_lock(
    adb: &str,
    serial: &str,
    pkg: &str,
    set: Option<bool>,
) -> Result<bool, String> {
    if !valid_pkg(pkg) {
        return Err("包名不合法".to_string());
    }
    if is_system_package(adb, serial, pkg)? {
        return Err("卸载锁定只适用于第三方应用".to_string());
    }
    let sdk_out = shell(adb, serial, "getprop ro.build.version.sdk")?;
    let sdk: u32 = sdk_out.trim().parse().map_err(|_| "读不到 Android SDK 版本".to_string())?;
    let op = uninstall_lock_op(sdk)
        .ok_or_else(|| format!("Android {sdk} 没有已验证的卸载限制接口，已停止操作"))?;
    let query = || -> Result<bool, String> {
        let out = shell(
            adb,
            serial,
            &format!("service call package {} s16 {pkg} i32 0", op + 1),
        )?;
        let words = parse_service_words(&out);
        if words.first() != Some(&0) || !matches!(words.get(1), Some(0) | Some(1)) {
            return Err("系统返回的卸载限制状态无法识别".to_string());
        }
        Ok(words[1] == 1)
    };
    let Some(value) = set else {
        return query();
    };
    shell(
        adb,
        serial,
        &format!(
            "service call package {op} s16 {pkg} i32 {} i32 0",
            if value { 1 } else { 0 }
        ),
    )?;
    let actual = query()?;
    if actual != value {
        return Err("系统未接受卸载限制修改".to_string());
    }
    Ok(actual)
}

/// 参考 gjgjxweb 的 Google 套件清单。
pub const GOOGLE_PACKAGES: &[(&str, &str)] = &[
    ("商店", "com.android.vending"),
    ("键盘", "com.google.android.inputmethod.latin"),
    ("播客", "com.google.android.apps.podcasts"),
    ("邮箱", "com.google.android.gm"),
    ("服务", "com.google.android.gms"),
    ("备份", "com.google.android.backuptransport"),
    ("云盘", "com.google.android.apps.docs"),
    ("搜索", "com.google.android.googlequicksearchbox"),
    ("框架", "com.google.android.gsf"),
    ("电影", "com.google.android.videos"),
    ("相册", "com.google.android.apps.photos"),
    ("地图", "com.google.android.apps.maps"),
    ("音乐", "com.google.android.music"),
    ("Pay", "com.google.android.apps.walletnfcrel"),
    ("One", "com.google.android.apps.subscriptions.red"),
    ("Duo", "com.google.android.apps.tachyon"),
    ("Chrome", "com.android.chrome"),
    ("YouTube", "com.google.android.youtube"),
    ("YT Music", "com.google.android.apps.youtube.music"),
];


/// 会坏了功能的包，和 AAC 引擎里的 NEVER 保持一致。
pub const NEVER: &[&str] = &[
    "com.heytap.quicksearchbox",
    "com.coloros.assistantscreen",
    "com.android.systemui",
    "com.vivo.systemuiplugin",
    "com.heytap.market",
    "com.xiaomi.market",
    "com.hihonor.appmarket",
    "com.oplus.appdetail",
];

/// 机型名字与 Android 版本：`(品牌 型号, 版本)`。读不到就返回空串。
pub fn device_info(adb: &str, serial: &str) -> (String, String) {
    let get = |prop: &str| {
        shell(adb, serial, &format!("getprop {prop}"))
            .map(|s| s.trim().to_string())
            .unwrap_or_default()
    };
    let brand = get("ro.product.brand");
    let model = get("ro.product.model");
    let android = get("ro.build.version.release");
    let name = match (brand.is_empty(), model.is_empty()) {
        (false, false) => format!("{brand} {model}"),
        (true, false) => model,
        (false, true) => brand,
        _ => String::new(),
    };
    (name, android)
}

/// 清理页的候选项类型。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CleanKind {
    /// Android/data 下按规则命中的日志/临时/缓存（含应用缓存规则）。
    Redundant,
    /// Android/obj 下的广告 SDK 目录。
    Ad,
    OrphanData,
    OrphanObb,
    OrphanMedia,
    Thumbnails,
    /// 全盘安装包（含 Android/data/*/files/Download）。
    Apk,
    /// Android/data 下的空目录、空文件。
    Empty,
    /// /sdcard 顶层隐藏项。
    HiddenRoot,
}

impl CleanKind {
    pub fn label(self) -> &'static str {
        match self {
            CleanKind::Redundant => "冗余文件",
            CleanKind::Ad => "广告垃圾",
            CleanKind::OrphanData => "残留数据",
            CleanKind::OrphanObb => "残留 OBB",
            CleanKind::OrphanMedia => "残留媒体",
            CleanKind::Thumbnails => "缩略图缓存",
            CleanKind::Apk => "安装包",
            CleanKind::Empty => "空文件/夹",
            CleanKind::HiddenRoot => "隐藏项",
        }
    }

    /// 默认勾选相对安全的项目（日志/缓存/广告/缩略图），个人文件类保持未勾选。
    pub fn default_checked(self) -> bool {
        matches!(
            self,
            CleanKind::Redundant | CleanKind::Ad | CleanKind::Thumbnails
        )
    }
}

#[derive(Clone, Debug)]
pub struct CleanCandidate {
    pub kind: CleanKind,
    pub path: String,
    pub size_kb: Option<u64>,
    pub note: String,
}

fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// 只允许删除扫描器会产出的那几类路径，绝不把用户随手传进来的路径交给 rm。
pub fn valid_clean_path(path: &str) -> bool {
    if path.is_empty() || path.len() > 1024 || path.chars().any(|c| c.is_control()) {
        return false;
    }
    let Some(rest) = path.strip_prefix("/sdcard/") else {
        return false;
    };
    if rest
        .split('/')
        .any(|c| c.is_empty() || c == "." || c == ".." || c.contains('\\'))
    {
        return false;
    }
    let low = path.to_ascii_lowercase();
    if [".apk", ".apks", ".xapk", ".apkm"]
        .iter()
        .any(|ext| low.ends_with(ext))
    {
        return true;
    }
    let comps: Vec<&str> = rest.split('/').collect();
    match comps[0] {
        "DCIM" => comps.len() == 2 && comps[1] == ".thumbnails",
        "Download" => comps.len() == 2,
        "Android" => match comps.get(1).copied() {
            // 包目录本身（残留数据）或包内任意文件/目录。
            Some("data") => comps.len() >= 3,
            Some("obb") | Some("media") => comps.len() == 3,
            Some("obj") => comps.len() == 3 && ad_dir_name(comps[2]).is_some(),
            _ => false,
        },
        // /sdcard 顶层的单个隐藏项。
        first => comps.len() == 1 && first.starts_with('.') && first.len() > 1,
    }
}

fn ad_dir_name(name: &str) -> Option<&'static str> {
    match name {
        ".um" | ".umeng" => Some("友盟广告缓存"),
        ".mobads" | ".bytedance" => Some("广告 SDK 缓存"),
        ".pangle" | ".csj" => Some("穿山甲广告缓存"),
        ".gdt" => Some("广点通广告缓存"),
        ".sigmob" => Some("Sigmob 广告缓存"),
        ".ksad" | ".kuaishou" => Some("快手广告缓存"),
        _ => None,
    }
}

fn parse_df_kb(out: &str) -> Option<(u64, u64)> {
    for line in out.lines().rev() {
        let t: Vec<&str> = line.split_whitespace().collect();
        if t.len() >= 5 {
            if let (Ok(total), Ok(used)) = (t[1].parse::<u64>(), t[2].parse::<u64>()) {
                if total > 0 {
                    return Some((used, total));
                }
            }
        }
    }
    None
}

/// 内部共享存储的（已用, 总量），单位 KB。读不到返回 None。
pub fn storage_space(adb: &str, serial: &str) -> Option<(u64, u64)> {
    for target in ["/storage/emulated/0", "/sdcard", "/data"] {
        let Ok(out) = shell(adb, serial, &format!("df -k {target}")) else {
            continue;
        };
        if let Some(space) = parse_df_kb(&out) {
            return Some(space);
        }
    }
    None
}

fn pkg_set_shell(adb: &str, serial: &str, cmd: &str) -> HashSet<String> {
    let mut set = HashSet::new();
    if let Ok(text) = shell(adb, serial, cmd) {
        for line in text.lines() {
            if let Some(p) = line.trim().strip_prefix("package:") {
                if valid_pkg(p) {
                    set.insert(p.to_string());
                }
            }
        }
    }
    set
}

fn clean_kind_rank(kind: CleanKind) -> u8 {
    match kind {
        CleanKind::Redundant => 0,
        CleanKind::Ad => 1,
        CleanKind::OrphanData => 2,
        CleanKind::OrphanObb => 3,
        CleanKind::OrphanMedia => 4,
        CleanKind::Thumbnails => 5,
        CleanKind::Apk => 6,
        CleanKind::Empty => 7,
        CleanKind::HiddenRoot => 8,
    }
}

/// 包内相对路径：`/sdcard/Android/data/<pkg>/<inner>`。
fn data_pkg_and_inner(path: &str) -> Option<(&str, &str)> {
    let rest = path.strip_prefix("/sdcard/Android/data/")?;
    let (pkg, inner) = rest.split_once('/')?;
    if pkg.is_empty() || inner.is_empty() {
        None
    } else {
        Some((pkg, inner))
    }
}

fn dir_rule(name: &str) -> Option<&'static str> {
    let n = name.to_ascii_lowercase();
    match n.as_str() {
        "log" | "logs" | "xlog" | "ulog" | "tbslog" | "tbs_live_log" | "klog" | "diagnostics"
        | "crash" | "crashes" | "crashsdk" | "xcrash" => Some("日志文件"),
        "temp" | "tmp" | ".tmp" => Some("临时文件"),
        "glasses3ddir" => Some("缓存"),
        _ if n == "cache" || n == ".cache" || n.ends_with("cache") => Some("缓存"),
        _ if n.ends_with("_temp") || n.ends_with("-temp") => Some("临时文件"),
        _ => None,
    }
}

fn file_rule(name: &str) -> Option<&'static str> {
    let n = name.to_ascii_lowercase();
    if [".log", ".xlog", ".ulog", ".livelog", ".xcrash"]
        .iter()
        .any(|ext| n.ends_with(ext))
    {
        Some("日志文件")
    } else if n.ends_with(".temp") || n.ends_with(".tmp") {
        Some("临时文件")
    } else {
        None
    }
}

fn short_label(s: &str, max_chars: usize) -> String {
    let mut out: String = s.chars().take(max_chars).collect();
    if s.chars().count() > max_chars {
        out.push('…');
    }
    out
}

fn app_display(labels: &crate::labels::Labels, pkg: &str) -> String {
    if let Some((_, label)) = labels.get(pkg) {
        if !label.is_empty() {
            return short_label(label, 14);
        }
    }
    short_label(pkg, 14)
}

fn clean_path_inside(path: &str, kept: &[String]) -> bool {
    kept.iter().any(|p| {
        path == p
            || path
                .strip_prefix(p.as_str())
                .is_some_and(|r| r.starts_with('/'))
    })
}

fn push_clean(
    items: &mut Vec<CleanCandidate>,
    kept: &mut Vec<String>,
    kind: CleanKind,
    path: String,
    note: String,
) {
    if !valid_clean_path(&path) || clean_path_inside(&path, kept) {
        return;
    }
    kept.push(path.clone());
    items.push(CleanCandidate {
        kind,
        path,
        size_kb: if kind == CleanKind::Empty {
            Some(0)
        } else {
            None
        },
        note,
    });
}

/// 批量 `du -sk`（每 80 个路径一次 adb 调用），返回 路径→KB。
fn du_many(adb: &str, serial: &str, paths: &[String]) -> HashMap<String, u64> {
    let mut sizes = HashMap::new();
    for chunk in paths.chunks(80) {
        let quoted: Vec<String> = chunk.iter().map(|p| shell_quote(p)).collect();
        let cmd = format!("du -sk {} 2>/dev/null || true", quoted.join(" "));
        let Ok(out) = shell(adb, serial, &cmd) else {
            continue;
        };
        for raw in out.lines() {
            let line = raw.trim_end_matches('\r');
            let Some(pos) = line.find(|c: char| c == '\t' || c == ' ') else {
                continue;
            };
            let (num, rest) = line.split_at(pos);
            let Ok(kb) = num.trim().parse::<u64>() else {
                continue;
            };
            let path = rest.trim_start_matches(['\t', ' ']);
            if !path.is_empty() {
                sizes.insert(path.to_string(), kb);
            }
        }
    }
    sizes
}

/// 扫描可清理项目（对齐雪豹速清的常用清理范围，但不碰个人数据）：
/// - 已卸载应用残留的 Android/data、obb、media 目录
/// - Android/data 下按规则命中的日志/临时/缓存（冗余文件）
/// - 广告 SDK 目录（Android/obj 下的 .um 等）
/// - 空目录、空文件（排除 .nomedia / 锁文件 / 隐藏文件）
/// - 存储根目录顶层隐藏项
/// - 全盘安装包（含 Android/data 下 files/Download）
/// - 相册缩略图缓存
pub fn scan_clean(adb: &str, serial: &str) -> Vec<CleanCandidate> {
    let mut installed = pkg_set_shell(adb, serial, "pm list packages -u");
    installed.extend(pkg_set_shell(adb, serial, "pm list packages --user 0"));
    let labels = crate::labels::load_cache(serial);

    let mut items: Vec<CleanCandidate> = Vec::new();
    let mut kept: Vec<String> = Vec::new();

    // 1. 已卸载应用残留目录
    for (base, kind) in [
        ("/sdcard/Android/data", CleanKind::OrphanData),
        ("/sdcard/Android/obb", CleanKind::OrphanObb),
        ("/sdcard/Android/media", CleanKind::OrphanMedia),
    ] {
        let cmd = format!("ls -1 -d {}/*/ 2>/dev/null || true", shell_quote(base));
        let Ok(out) = shell(adb, serial, &cmd) else {
            continue;
        };
        for line in out.lines() {
            let dir = line.trim().trim_end_matches('/');
            let Some(name) = dir.strip_prefix(&format!("{base}/")) else {
                continue;
            };
            if name.is_empty() || name.contains('/') || installed.contains(name) {
                continue;
            }
            let path = format!("{base}/{name}");
            push_clean(
                &mut items,
                &mut kept,
                kind,
                path,
                "应用已卸载，目录仍在；删除不影响已安装应用".to_string(),
            );
        }
    }

    // 2. Android/data 全量目录/文件（一次 find 后在 Rust 里按规则匹配）
    let data_dirs: Vec<String> = shell(
        adb,
        serial,
        "find /sdcard/Android/data -type d 2>/dev/null || true",
    )
    .map(|out| {
        out.lines()
            .map(|l| l.trim_end_matches('\r').to_string())
            .filter(|l| !l.is_empty())
            .collect()
    })
    .unwrap_or_default();
    let data_files: Vec<String> = shell(
        adb,
        serial,
        "find /sdcard/Android/data -type f 2>/dev/null || true",
    )
    .map(|out| {
        out.lines()
            .map(|l| l.trim_end_matches('\r').to_string())
            .filter(|l| !l.is_empty())
            .collect()
    })
    .unwrap_or_default();

    // 父目录先加入，之后再加入的子路径会被 kept 覆盖去重。
    let mut redundant_dirs: Vec<(String, &'static str)> = Vec::new();
    for d in &data_dirs {
        if data_pkg_and_inner(d).is_none() {
            continue;
        }
        let name = d.rsplit('/').next().unwrap_or("");
        if let Some(rule) = dir_rule(name) {
            redundant_dirs.push((d.clone(), rule));
        }
    }
    redundant_dirs.sort_by_key(|(p, _)| p.len());
    for (path, rule) in redundant_dirs {
        let pkg = data_pkg_and_inner(&path).map(|(p, _)| p).unwrap_or("");
        let note = format!("{}「{}」", app_display(&labels, pkg), rule);
        push_clean(
            &mut items,
            &mut kept,
            CleanKind::Redundant,
            path,
            note,
        );
    }

    for f in &data_files {
        if data_pkg_and_inner(f).is_none() {
            continue;
        }
        let name = f.rsplit('/').next().unwrap_or("");
        if let Some(rule) = file_rule(name) {
            let pkg = data_pkg_and_inner(f).map(|(p, _)| p).unwrap_or("");
            let note = format!("{}「{}」", app_display(&labels, pkg), rule);
            push_clean(
                &mut items,
                &mut kept,
                CleanKind::Redundant,
                f.clone(),
                note,
            );
        }
    }

    // 3. 广告 SDK 目录
    if let Ok(out) = shell(
        adb,
        serial,
        "find /sdcard/Android/obj -mindepth 1 -maxdepth 1 -type d 2>/dev/null || true",
    ) {
        for line in out.lines() {
            let path = line.trim_end_matches('\r').trim_end_matches('/').to_string();
            let name = path.rsplit('/').next().unwrap_or("");
            if let Some(what) = ad_dir_name(name) {
                push_clean(
                    &mut items,
                    &mut kept,
                    CleanKind::Ad,
                    path,
                    format!("广告 SDK 缓存（{what}），不含其他应用数据"),
                );
            }
        }
    }

    // 4. 空目录 / 空文件（空目录由全量目录-文件列表推导，不用再跑一次 find）
    let mut nonempty: HashSet<String> = HashSet::new();
    for p in data_dirs.iter().chain(data_files.iter()) {
        if let Some(idx) = p.rfind('/') {
            nonempty.insert(p[..idx].to_string());
        }
    }
    let mut empty_dirs: Vec<&String> = data_dirs
        .iter()
        .filter(|d| data_pkg_and_inner(d).is_some() && !nonempty.contains(d.as_str()))
        .collect();
    empty_dirs.sort();
    for d in empty_dirs {
        let pkg = data_pkg_and_inner(d).map(|(p, _)| p).unwrap_or("");
        let note = format!("{}「空目录」", app_display(&labels, pkg));
        push_clean(
            &mut items,
            &mut kept,
            CleanKind::Empty,
            d.to_string(),
            note,
        );
    }
    if let Ok(out) = shell(
        adb,
        serial,
        "find /sdcard/Android/data -type f -empty 2>/dev/null || true",
    ) {
        for line in out.lines() {
            let path = line.trim_end_matches('\r').to_string();
            if data_pkg_and_inner(&path).is_none() {
                continue;
            }
            let name = path.rsplit('/').next().unwrap_or("");
            let low = name.to_ascii_lowercase();
            if name.starts_with('.') || low == ".nomedia" || low.contains("lock") {
                continue;
            }
            let pkg = data_pkg_and_inner(&path).map(|(p, _)| p).unwrap_or("");
            let note = format!("{}「空文件」", app_display(&labels, pkg));
            push_clean(&mut items, &mut kept, CleanKind::Empty, path, note);
        }
    }

    // 5. /sdcard 顶层隐藏项
    if let Ok(out) = shell(
        adb,
        serial,
        "find -H /sdcard -mindepth 1 -maxdepth 1 -name '.*' 2>/dev/null || true",
    ) {
        for line in out.lines() {
            let path = line.trim_end_matches('\r').trim_end_matches('/').to_string();
            let name = path.rsplit('/').next().unwrap_or("");
            if matches!(name, ".android_secure" | ".nomedia") {
                continue;
            }
            push_clean(
                &mut items,
                &mut kept,
                CleanKind::HiddenRoot,
                path,
                "根目录隐藏项，确认后再删".to_string(),
            );
        }
    }

    // 6. 缩略图缓存（存在才列）
    let thumb = "/sdcard/DCIM/.thumbnails";
    let thumb_exists = shell(
        adb,
        serial,
        "test -e /sdcard/DCIM/.thumbnails 2>/dev/null && echo yes || true",
    )
    .map(|o| o.trim().contains("yes"))
    .unwrap_or(false);
    if thumb_exists {
        push_clean(
            &mut items,
            &mut kept,
            CleanKind::Thumbnails,
            thumb.to_string(),
            "相册缩略图缓存，系统会自动重建".to_string(),
        );
    }

    // 7. 全盘安装包（含 Android/data/*/files/Download）
    if let Ok(out) = shell(
        adb,
        serial,
        "find -H /sdcard -type f \\( -iname '*.apk' -o -iname '*.apks' -o -iname '*.xapk' -o -iname '*.apkm' \\) 2>/dev/null || true",
    ) {
        let mut apks: Vec<String> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        for line in out.lines() {
            let path = line.trim_end_matches('\r').to_string();
            if valid_clean_path(&path) && seen.insert(path.clone()) {
                apks.push(path);
            }
        }
        apks.sort();
        for path in apks.into_iter().take(60) {
            if clean_path_inside(&path, &kept) {
                continue;
            }
            let note = match crate::labels::read_package_name(adb, serial, &path) {
                Ok(Some(pkg)) => {
                    let label = labels
                        .get(&pkg)
                        .map(|(_, l)| l.clone())
                        .unwrap_or_else(|| pkg.clone());
                    let state = if installed.contains(&pkg) {
                        "已安装"
                    } else {
                        "未安装"
                    };
                    format!("{state} · {}", short_label(&label, 20))
                }
                _ => "安装包，确认不用后再删".to_string(),
            };
            push_clean(&mut items, &mut kept, CleanKind::Apk, path, note);
        }
    }

    // 8. 统一批量算大小（空文件/空目录固定 0）
    let pending: Vec<String> = items
        .iter()
        .filter(|i| i.size_kb.is_none())
        .map(|i| i.path.clone())
        .collect();
    let sizes = du_many(adb, serial, &pending);
    for item in &mut items {
        if item.size_kb.is_none() {
            item.size_kb = Some(sizes.get(&item.path).copied().unwrap_or(0));
        }
    }

    items.sort_by(|a, b| {
        clean_kind_rank(a.kind)
            .cmp(&clean_kind_rank(b.kind))
            .then_with(|| b.size_kb.unwrap_or(0).cmp(&a.size_kb.unwrap_or(0)))
            .then_with(|| a.path.cmp(&b.path))
    });
    items
}

/// 全局清理应用缓存（Android 8+）。只能清缓存，不碰应用数据；结果不可回滚。
pub fn trim_caches(adb: &str, serial: &str) -> Result<String, String> {
    let out = shell(adb, serial, "pm trim-caches 1099511627776")?;
    let low = out.to_lowercase();
    if low.contains("error")
        || low.contains("exception")
        || low.contains("usage:")
        || low.contains("unknown command")
    {
        let msg = out.trim();
        return Err(if msg.is_empty() {
            "pm trim-caches 执行失败".to_string()
        } else {
            msg.to_string()
        });
    }
    Ok(out.trim().to_string())
}

/// 批量删除清理项：每 20 个路径拼成一段 shell 脚本，逐项回传结果。
pub fn remove_clean_paths(
    adb: &str,
    serial: &str,
    paths: &[String],
) -> Vec<(String, Result<String, String>)> {
    let mut statuses: Vec<Option<Result<String, String>>> = Vec::with_capacity(paths.len());
    let mut valid_positions: Vec<usize> = Vec::new();
    let mut valid_paths: Vec<&String> = Vec::new();
    for (i, p) in paths.iter().enumerate() {
        if valid_clean_path(p) {
            statuses.push(None);
            valid_positions.push(i);
            valid_paths.push(p);
        } else {
            statuses.push(Some(Err(format!(
                "拒绝删除不在清理范围内的路径：{p}"
            ))));
        }
    }
    let mut idx = 0;
    while idx < valid_paths.len() {
        let end = (idx + 20).min(valid_paths.len());
        let chunk = &valid_paths[idx..end];
        let mut script = String::new();
        for (i, p) in chunk.iter().enumerate() {
            script.push_str(&format!(
                "rm -rf {} 2>/dev/null && echo '{i}|OK' || echo '{i}|FAIL'\n",
                shell_quote(p)
            ));
        }
        match shell(adb, serial, script.trim_end()) {
            Ok(text) => {
                for i in 0..chunk.len() {
                    statuses[valid_positions[idx + i]] =
                        Some(Err("删除命令没有返回结果".to_string()));
                }
                for line in text.lines() {
                    let line = line.trim();
                    let Some((num, mark)) = line.split_once('|') else {
                        continue;
                    };
                    let Ok(i) = num.parse::<usize>() else {
                        continue;
                    };
                    if i < chunk.len() && idx + i < valid_positions.len() {
                        let pos = idx + i;
                        statuses[valid_positions[pos]] = Some(if mark.trim() == "OK" {
                            Ok(String::new())
                        } else {
                            Err(format!("删除失败：{}", chunk[i]))
                        });
                    }
                }
            }
            Err(e) => {
                for i in 0..chunk.len() {
                    statuses[valid_positions[idx + i]] = Some(Err(e.clone()));
                }
            }
        }
        idx = end;
    }
    paths
        .iter()
        .enumerate()
        .map(|(i, p)| {
            let res = statuses[i]
                .take()
                .unwrap_or_else(|| Err("删除命令没有返回结果".to_string()));
            (p.clone(), res)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 假 adb：`pm list packages -d` 列三个包，dumpsys 分别给 2 / 3 / 4 三个状态。
    fn fake_adb() -> String {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!("aac-fake-adb-{nanos}"));
        let script = r#"#!/bin/sh
case "$*" in
  *"list packages --user 0 -d"*)
    echo "package:com.a" ; echo "package:com.b" ; echo "package:com.c" ;;
  *"dumpsys package com.a"*)
    echo "    User 0: ceDataInode=1 installed=true stopped=false enabled=2" ;;
  *"dumpsys package com.b"*)
    echo "    User 0: ceDataInode=1 installed=true stopped=false enabled=3" ;;
  *"dumpsys package com.c"*)
    echo "    User 0: ceDataInode=1 installed=true stopped=false enabled=4" ;;
  *) exit 1 ;;
esac
"#;
        std::fs::write(&path, script).unwrap();
        let mut perm = std::fs::metadata(&path).unwrap().permissions();
        use std::os::unix::fs::PermissionsExt;
        perm.set_mode(0o755);
        std::fs::set_permissions(&path, perm).unwrap();
        path.to_string_lossy().to_string()
    }

    #[test]
    fn disabled_split_separates_factory_and_user() {
        let adb = fake_adb();
        let (factory, by_user) = disabled_split(&adb, "S1").unwrap();
        // 2 = 停用（厂商预置）、4 = 用到时才启用，都算出厂停用；3 是我们自己关的。
        assert_eq!(factory, vec!["com.a".to_string(), "com.c".to_string()]);
        assert_eq!(by_user, vec!["com.b".to_string()]);
        let _ = std::fs::remove_file(&adb);
    }

    #[test]
    fn restore_falls_back_to_preinstall_apk() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!("aac-fake-adb-preinst-{nanos}"));
        let script = r#"#!/bin/sh
case "$*" in
  *"install-existing"*)
    echo "android.content.pm.PackageManager\$NameNotFoundException: Package doesn't exist" >&2
    exit 1 ;;
  *"find /product/preinstall"*)
    case "$*" in
      *compass*) echo "/product/preinstall/PrcCompass/PrcCompass.apk" ;;
    esac ;;
  *"pm install -r --user 0 /product/preinstall/PrcCompass/PrcCompass.apk"*)
    echo "Success" ;;
  *) exit 1 ;;
esac
"#;
        std::fs::write(&path, script).unwrap();
        use std::os::unix::fs::PermissionsExt;
        let mut perm = std::fs::metadata(&path).unwrap().permissions();
        perm.set_mode(0o755);
        std::fs::set_permissions(&path, perm).unwrap();
        let adb = path.to_string_lossy().to_string();

        let out = restore_pkg(&adb, "S1", "com.motorola.cn.compass").unwrap();
        assert!(out.contains("Success"), "{out}");
        assert!(out.contains("PrcCompass.apk"), "{out}");

        // 找不到 apk 时给出可操作的提示，而不是只丢一句 NameNotFoundException。
        let err = restore_pkg(&adb, "S1", "com.unknown.pkg").unwrap_err();
        assert!(err.contains("机器上也没有 com.unknown.pkg 的安装包"), "{err}");
        let _ = std::fs::remove_file(&adb);
    }

    #[test]
    fn kills_child_that_never_exits() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "sleep 30"]);
        let started = Instant::now();
        let err = output_with_timeout(&mut cmd, "假 adb", Duration::from_millis(300))
            .expect_err("应该超时");
        assert!(err.contains("没有响应"), "{err}");
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn reads_large_stdout_without_deadlock() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "yes abcdefgh | head -n 20000"]);
        let (ok, stdout, _) = output_with_timeout(&mut cmd, "假 adb", Duration::from_secs(10))
            .expect("应该跑完");
        assert!(ok);
        let text = String::from_utf8_lossy(&stdout);
        assert_eq!(text.lines().count(), 20000);
    }

    #[test]
    fn reports_nonzero_exit() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "echo 出错了 >&2; exit 3"]);
        let (ok, _, stderr) = output_with_timeout(&mut cmd, "假 adb", Duration::from_secs(10))
            .expect("进程本身能跑完");
        assert!(!ok);
        let err = String::from_utf8_lossy(&stderr);
        assert!(err.contains("出错了"), "{err}");
    }

    #[test]
    fn normalizes_wireless_addr_inputs() {
        assert_eq!(
            normalize_wireless_addr("  192.168.1.5:37000 ", None).unwrap(),
            "192.168.1.5:37000"
        );
        assert_eq!(
            normalize_wireless_addr("adb connect 192.168.1.5：37000/", None).unwrap(),
            "192.168.1.5:37000"
        );
        assert_eq!(
            normalize_wireless_addr("192.168.1.5", Some("5555")).unwrap(),
            "192.168.1.5:5555"
        );
        assert!(normalize_wireless_addr("192.168.1.5", None).is_err());
        assert!(normalize_wireless_addr("   ", Some("5555")).is_err());
    }

    #[test]
    fn wireless_failure_text_is_detected() {
        assert!(wireless_failed("failed to connect to '192.168.1.5:37000'"));
        assert!(wireless_failed("Failed: Unable to start pairing client."));
        assert!(!wireless_failed("connected to 192.168.1.5:37000"));
        assert!(!wireless_failed("Successfully paired to 192.168.1.5:37000 [guid=adb-x]"));
    }

    #[test]
    fn clean_path_whitelist_rejects_escapes() {
        assert!(valid_clean_path("/sdcard/Android/data/com.gone.app"));
        assert!(valid_clean_path("/sdcard/Android/data/com.gone.app/files/log"));
        assert!(valid_clean_path("/sdcard/Download/a.apk"));
        assert!(valid_clean_path("/sdcard/DCIM/.thumbnails"));
        assert!(valid_clean_path("/sdcard/Android/obb/com.gone"));
        assert!(valid_clean_path("/sdcard/Android/obj/.um"));
        assert!(valid_clean_path("/sdcard/.xfiles-trash"));
        assert!(!valid_clean_path("/sdcard/Android/data/../shared"));
        assert!(!valid_clean_path("/sdcard/Download/a/b"));
        assert!(!valid_clean_path("/sdcard/Android/data/"));
        assert!(!valid_clean_path("/sdcard/DCIM/"));
        assert!(!valid_clean_path("/sdcard/Android/data/a\nb"));
        assert!(!valid_clean_path("/sdcard/Android/obj/not-ad"));
        assert!(!valid_clean_path("/sdcard/.hidden/sub"));
        assert!(!valid_clean_path("/data/system"));
        assert!(!valid_clean_path(""));
    }

    #[test]
    fn clean_rules_and_defaults() {
        assert_eq!(dir_rule("LOG"), Some("日志文件"));
        assert_eq!(dir_rule("dir_pic_camera_temp"), Some("临时文件"));
        assert_eq!(dir_rule("glasses3DDir"), Some("缓存"));
        assert_eq!(dir_rule("cache"), Some("缓存"));
        assert_eq!(dir_rule("normal"), None);
        assert_eq!(file_rule("a.XLOG"), Some("日志文件"));
        assert_eq!(file_rule("a.tmp"), Some("临时文件"));
        assert_eq!(file_rule("a.txt"), None);
        assert!(CleanKind::Redundant.default_checked());
        assert!(CleanKind::Ad.default_checked());
        assert!(CleanKind::Thumbnails.default_checked());
        assert!(!CleanKind::Apk.default_checked());
        assert!(!CleanKind::Empty.default_checked());
        assert!(!CleanKind::HiddenRoot.default_checked());
        assert!(!CleanKind::OrphanData.default_checked());
    }

    #[test]
    fn parses_df_space() {
        let out = "Filesystem     1K-blocks     Used Available Use% Mounted on\n/dev/block/dm-55 44882688 12345678 32537010  28% /storage/emulated/0\n";
        assert_eq!(parse_df_kb(out), Some((12345678, 44882688)));
        assert_eq!(parse_df_kb("garbage\n"), None);
    }

    fn fake_adb_script(script: &str, tag: &str) -> String {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!("aac-fake-adb-{tag}-{nanos}"));
        std::fs::write(&path, script).unwrap();
        use std::os::unix::fs::PermissionsExt;
        let mut perm = std::fs::metadata(&path).unwrap().permissions();
        perm.set_mode(0o755);
        std::fs::set_permissions(&path, perm).unwrap();
        path.to_string_lossy().to_string()
    }

    #[test]
    fn scan_clean_lists_rules_orphans_and_others() {
        let script = r#"#!/bin/sh
case "$*" in
  *"pm list packages -u"*)
    echo "package:com.keep" ;;
  *"pm list packages --user 0"*)
    echo "package:com.keep" ;;
  *"ls -1 -d '/sdcard/Android/data'/*/"*)
    echo "/sdcard/Android/data/com.keep/" ; echo "/sdcard/Android/data/com.gone/" ;;
  *"ls -1 -d '/sdcard/Android/obb'/*/"*)
    exit 1 ;;
  *"ls -1 -d '/sdcard/Android/media'/*/"*)
    echo "/sdcard/Android/media/com.old/" ;;
  *"find /sdcard/Android/data -type d"*)
    echo "/sdcard/Android/data"
    echo "/sdcard/Android/data/com.keep"
    echo "/sdcard/Android/data/com.keep/cache"
    echo "/sdcard/Android/data/com.keep/cache/sub"
    echo "/sdcard/Android/data/com.keep/files"
    echo "/sdcard/Android/data/com.keep/files/empty"
    echo "/sdcard/Android/data/com.keep/files/log"
    echo "/sdcard/Android/data/com.keep/files/xlog"
    echo "/sdcard/Android/data/com.gone"
    echo "/sdcard/Android/data/com.gone/cache" ;;
  *"find /sdcard/Android/data -type f -empty"*)
    echo "/sdcard/Android/data/com.keep/files/zero.dat"
    echo "/sdcard/Android/data/com.keep/files/.nomedia"
    echo "/sdcard/Android/data/com.keep/files/LOCK" ;;
  *"find /sdcard/Android/data -type f"*)
    echo "/sdcard/Android/data/com.keep/files/app.log"
    echo "/sdcard/Android/data/com.keep/files/keep.dat"
    echo "/sdcard/Android/data/com.keep/files/zero.dat"
    echo "/sdcard/Android/data/com.keep/cache/a.bin"
    echo "/sdcard/Android/data/com.gone/cache/x.log" ;;
  *"find /sdcard/Android/obj"*)
    echo "/sdcard/Android/obj/.um" ; echo "/sdcard/Android/obj/other" ;;
  *"find -H /sdcard -mindepth 1 -maxdepth 1"*)
    echo "/sdcard/.xfiles-trash" ; echo "/sdcard/.android_secure" ;;
  *"test -e /sdcard/DCIM/.thumbnails"*)
    echo yes ;;
  *"find -H /sdcard -type f"*)
    echo "/sdcard/Download/old.apk" ;;
  *"du -sk"*)
    printf '2048\t/sdcard/Android/data/com.gone\n'
    printf '256\t/sdcard/Android/media/com.old\n'
    printf '4\t/sdcard/Android/data/com.keep/cache\n'
    printf '1024\t/sdcard/Android/data/com.keep/files/log\n'
    printf '512\t/sdcard/Android/data/com.keep/files/xlog\n'
    printf '3\t/sdcard/Android/data/com.keep/files/app.log\n'
    printf '100\t/sdcard/Android/obj/.um\n'
    printf '8\t/sdcard/DCIM/.thumbnails\n'
    printf '4096\t/sdcard/Download/old.apk\n'
    printf '2\t/sdcard/.xfiles-trash\n' ;;
  *) exit 1 ;;
esac
"#;
        let adb = fake_adb_script(script, "clean");

        let items = scan_clean(&adb, "S1");
        let paths: Vec<&str> = items.iter().map(|i| i.path.as_str()).collect();
        assert_eq!(
            paths,
            vec![
                "/sdcard/Android/data/com.keep/files/log",
                "/sdcard/Android/data/com.keep/files/xlog",
                "/sdcard/Android/data/com.keep/cache",
                "/sdcard/Android/data/com.keep/files/app.log",
                "/sdcard/Android/obj/.um",
                "/sdcard/Android/data/com.gone",
                "/sdcard/Android/media/com.old",
                "/sdcard/DCIM/.thumbnails",
                "/sdcard/Download/old.apk",
                "/sdcard/Android/data/com.keep/files/empty",
                "/sdcard/Android/data/com.keep/files/zero.dat",
                "/sdcard/.xfiles-trash",
            ]
        );
        assert_eq!(items[0].kind, CleanKind::Redundant);
        assert_eq!(items[0].size_kb, Some(1024));
        assert_eq!(items[0].note, "com.keep「日志文件」");
        assert_eq!(items[1].note, "com.keep「日志文件」");
        assert_eq!(items[2].size_kb, Some(4));
        assert_eq!(items[4].kind, CleanKind::Ad);
        assert_eq!(items[5].kind, CleanKind::OrphanData);
        assert_eq!(items[5].size_kb, Some(2048));
        assert_eq!(items[6].kind, CleanKind::OrphanMedia);
        assert_eq!(items[9].kind, CleanKind::Empty);
        assert_eq!(items[9].size_kb, Some(0));
        assert_eq!(items[10].note, "com.keep「空文件」");
        assert_eq!(items[11].kind, CleanKind::HiddenRoot);
        assert_eq!(items[11].size_kb, Some(2));
        let _ = std::fs::remove_file(&adb);
    }

    #[test]
    fn remove_clean_paths_batches_and_validates() {
        let script = r#"#!/bin/sh
case "$*" in
  *"rm -rf"*)
    echo "0|OK" ; echo "1|FAIL" ;;
  *) exit 1 ;;
esac
"#;
        let adb = fake_adb_script(script, "rm");
        let paths = vec![
            "/sdcard/Download/a.apk".to_string(),
            "/sdcard/Download/b.apk".to_string(),
            "/data/system".to_string(),
        ];
        let out = remove_clean_paths(&adb, "S1", &paths);
        assert_eq!(out.len(), 3);
        assert!(out[0].1.is_ok());
        assert!(out[1].1.as_ref().unwrap_err().contains("删除失败"));
        assert!(out[2].1.as_ref().unwrap_err().contains("拒绝删除"));
        let _ = std::fs::remove_file(&adb);
    }
}



