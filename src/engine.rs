use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::adb;
use crate::journal::{self, Entry};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BulkAction {
    Disable,
    Enable,
    Restore,
}

impl BulkAction {
    pub fn verb(self) -> &'static str {
        match self {
            BulkAction::Disable => "disable",
            BulkAction::Enable => "enable",
            BulkAction::Restore => "restore",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            BulkAction::Disable => "停用",
            BulkAction::Enable => "启用",
            BulkAction::Restore => "恢复",
        }
    }

    pub fn past(self) -> &'static str {
        match self {
            BulkAction::Disable => "已停用",
            BulkAction::Enable => "已启用",
            BulkAction::Restore => "已恢复",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PkgAction {
    Launch,
    ForceStop,
    Enable,
    Disable,
    ClearData,
    Uninstall,
    Restore,
    ToggleLock,
    Info,
}

impl PkgAction {
    pub fn label(self) -> &'static str {
        match self {
            PkgAction::Launch => "运行",
            PkgAction::ForceStop => "强行停止",
            PkgAction::Enable => "启用",
            PkgAction::Disable => "停用",
            PkgAction::ClearData => "清除数据",
            PkgAction::Uninstall => "卸载（预装/用户应用保留数据）",
            PkgAction::Restore => "恢复系统软件",
            PkgAction::ToggleLock => "卸载锁定（切换）",
            PkgAction::Info => "软件信息",
        }
    }

    pub fn destructive(self) -> bool {
        matches!(
            self,
            PkgAction::ClearData | PkgAction::Uninstall
        )
    }
}

#[derive(Clone, Debug)]
pub enum JobKind {
    Flow(usize),
    Status,
    /// 记录页的「关闭开发者模式」：不属于流程步骤，跑完 adb 会断。
    DevOff,
}

pub enum Msg {
    Line(String),
    Done { kind: JobKind, code: i32, output: String },
    PkgData {
        installed: Vec<String>,
        disabled: Vec<String>,
        third_party: Vec<String>,
        preinstall: Vec<String>,
    },
    DiscoverData(Vec<adb::PackageEntry>),
    FactoryDisabled {
        serial: String,
        factory: Vec<String>,
        by_user: Vec<String>,
    },
    Bulk { pkg: String, ok: bool, msg: String },
    BulkDone { label: String },
    PkgAction { pkg: String, action: PkgAction, ok: bool, msg: String },
    Foreground(Option<(String, String)>),
    FgMeta { pkg: String, system: Option<bool>, state: Option<adb::PkgState> },
    AdbRestarted(Result<String, String>),
    /// 应用名解析进度：每解析出一批就送一次，界面先显示已解析的。
    Labels {
        serial: String,
        labels: HashMap<String, String>,
        done: bool,
    },
    /// 本地 APK 扫描：认出包名/应用名后逐条补上。
    ApkInfo {
        path: PathBuf,
        info: Option<(String, Option<String>)>,
    },
    ApkScanDone,
    /// 安装本地 APK 的结果。
    Installed {
        path: PathBuf,
        ok: bool,
        msg: String,
    },
    /// 清理页：扫描结果（seq 用来丢弃过期结果）。
    CleanData {
        serial: String,
        seq: u64,
        items: Vec<adb::CleanCandidate>,
        used_kb: Option<u64>,
        total_kb: Option<u64>,
    },
    CleanTrimmed {
        serial: String,
        ok: bool,
        msg: String,
        space: Option<(u64, u64)>,
    },
    CleanDeleted {
        serial: String,
        path: String,
        ok: bool,
        msg: String,
    },
    CleanDeleteDone {
        serial: String,
        ok: usize,
        failed: usize,
        cancelled: bool,
        space: Option<(u64, u64)>,
    },
    Error(String),
}

fn join_timeout(handle: thread::JoinHandle<()>, wait: Duration) {
    let (tx, rx) = std::sync::mpsc::channel();
    thread::spawn(move || {
        let _ = handle.join();
        let _ = tx.send(());
    });
    let _ = rx.recv_timeout(wait);
}

pub struct Running {
    pub label: String,
    child: Arc<Mutex<Child>>,
    pub started: Instant,
}

impl Running {
    pub fn elapsed(&self) -> u64 {
        self.started.elapsed().as_secs()
    }

    pub fn kill(&self) {
        if let Ok(mut c) = self.child.lock() {
            let _ = c.kill();
        }
    }
}

fn spawn_reader<R: std::io::Read + Send + 'static>(
    pipe: R,
    is_err: bool,
    tx: Sender<Msg>,
    shared: Arc<Mutex<String>>,
) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        // 不能按行读 String：adb/uiautomator 偶尔吐非 UTF-8 字节，lines() 一报错就
        // 停止消费管道，子进程写满 64KiB 后永远阻塞，界面就卡在「运行中」。
        let mut reader = BufReader::new(pipe);
        let mut buf = Vec::new();
        loop {
            buf.clear();
            match reader.read_until(b'\n', &mut buf) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
            let raw = String::from_utf8_lossy(&buf);
            let line = raw.trim_end_matches(['\n', '\r']);
            let text = if is_err { format!("[err] {line}") } else { line.to_string() };
            if let Ok(mut out) = shared.lock() {
                if out.len() < 4_000_000 {
                    out.push_str(&text);
                    out.push('\n');
                }
            }
            let _ = tx.send(Msg::Line(text));
        }
    })
}

pub fn spawn_stream(
    kind: JobKind,
    program: &str,
    args: Vec<String>,
    cwd: Option<PathBuf>,
    envs: Vec<(String, String)>,
    tx: Sender<Msg>,
) -> Result<Running, String> {
    let mut cmd = Command::new(program);
    cmd.args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // 清掉从 shell 继承的 AAC_*（例如测试用的 AAC_HOST），只认本进程显式传入的。
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("AAC_") {
            cmd.env_remove(key);
        }
    }
    for (key, value) in &envs {
        cmd.env(key, value);
    }
    if let Some(dir) = &cwd {
        cmd.current_dir(dir);
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("无法启动 {program}：{e}"))?;

    let stdout = child.stdout.take().ok_or("拿不到子进程 stdout")?;
    let stderr = child.stderr.take().ok_or("拿不到子进程 stderr")?;
    let shared = Arc::new(Mutex::new(String::new()));

    let read_out = spawn_reader(stdout, false, tx.clone(), shared.clone());
    let read_err = spawn_reader(stderr, true, tx.clone(), shared.clone());

    let child = Arc::new(Mutex::new(child));
    let monitor_child = child.clone();
    let monitor_tx = tx.clone();
    let label = match &kind {
        JobKind::Flow(_) => "AAC 流程".to_string(),
        JobKind::Status => "读取设备状态".to_string(),
        JobKind::DevOff => "关闭开发者模式".to_string(),
    };
    thread::spawn(move || loop {
        let status = match monitor_child.lock() {
            Ok(mut c) => c.try_wait().ok().flatten(),
            Err(_) => None,
        };
        if let Some(st) = status {
            // 管道可能被孙进程继承而迟迟不 EOF：最多等 3 秒，别把界面锁死。
            join_timeout(read_out, Duration::from_secs(3));
            join_timeout(read_err, Duration::from_secs(3));
            let output = shared.lock().map(|s| s.clone()).unwrap_or_default();
            let _ = monitor_tx.send(Msg::Done {
                kind: kind.clone(),
                code: st.code().unwrap_or(-1),
                output,
            });
            return;
        }
        thread::sleep(Duration::from_millis(150));
    });

    Ok(Running { label, child, started: Instant::now() })
}

/// 后台解析应用名（读 APK 很慢，按设备缓存）。
///
/// 只解析「用户包」页里那些包（厂商预装 + 自己手动装的，一般几十个）；
/// 系统应用几千个、名字也没人看，不在自动解析范围里。要全量就手动跑
/// `aac-tui --labels`，结果同样进缓存，其它页也会跟着有名字。
pub fn spawn_label_query(adb_bin: String, serial: String, tx: Sender<Msg>) {
    thread::spawn(move || {
        let cached = crate::labels::load_cache(&serial);
        let (third, pre) = (
            adb::list_third_party(&adb_bin, &serial).unwrap_or_default(),
            adb::list_preinstall(&adb_bin, &serial).unwrap_or_default(),
        );
        let user: std::collections::HashSet<String> =
            third.into_iter().chain(pre).collect();
        let list = match adb::list_packages_with_paths(&adb_bin, &serial) {
            Ok(list) => list,
            Err(e) => {
                let _ = tx.send(Msg::Error(format!("读取包路径失败：{e}")));
                return;
            }
        };
        let todo: Vec<(String, String)> = list
            .into_iter()
            .filter(|(pkg, apk)| {
                user.contains(pkg)
                    && !cached.get(pkg).map(|(p, _)| p == apk).unwrap_or(false)
            })
            .collect();

        let store = Arc::new(Mutex::new(cached));
        let queue = Arc::new(Mutex::new(todo));
        let fresh = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut workers = Vec::new();
        for _ in 0..4 {
            let (store, queue, fresh) =
                (store.clone(), queue.clone(), fresh.clone());
            let (adb_bin, serial, tx) =
                (adb_bin.clone(), serial.clone(), tx.clone());
            workers.push(thread::spawn(move || loop {
                let next = queue.lock().map(|mut q| q.pop()).unwrap_or(None);
                let Some((pkg, apk)) = next else { break };
                match crate::labels::read_label(&adb_bin, &serial, &apk) {
                    Ok(Some(label)) => {
                        if let Ok(mut store) = store.lock() {
                            store.insert(pkg, (apk, label));
                        }
                    }
                    Ok(None) => {
                        if let Ok(mut store) = store.lock() {
                            store.insert(pkg, (apk, String::new()));
                        }
                    }
                    Err(_) => continue,
                }
                let done = fresh.fetch_add(1, Ordering::Relaxed) + 1;
                if done % 20 == 0 {
                    let labels = snapshot(&store);
                    let _ = tx.send(Msg::Labels { serial: serial.clone(), labels, done: false });
                }
            }));
        }
        for worker in workers {
            let _ = worker.join();
        }
        if fresh.load(Ordering::Relaxed) > 0 {
            if let Ok(store) = store.lock() {
                crate::labels::save_cache(&serial, &store);
            }
        }
        let labels = snapshot(&store);
        let _ = tx.send(Msg::Labels { serial, labels, done: true });
    });
}

fn snapshot(store: &Mutex<crate::labels::Labels>) -> HashMap<String, String> {
    store
        .lock()
        .map(|store| {
            store
                .iter()
                .filter(|(_, (_, label))| !label.is_empty())
                .map(|(pkg, (_, label))| (pkg.clone(), label.clone()))
                .collect()
        })
        .unwrap_or_default()
}

pub fn spawn_pkg_query(adb_bin: String, serial: String, tx: Sender<Msg>) {
    thread::spawn(move || {
        let installed = adb::list_packages(&adb_bin, &serial, false);
        let disabled = adb::list_packages(&adb_bin, &serial, true);
        let third_party = adb::list_third_party(&adb_bin, &serial);
        let preinstall = adb::list_preinstall(&adb_bin, &serial);
        match (installed, disabled, third_party) {
            (Ok(installed), Ok(disabled), third) => {
                // 这两个列表读失败不影响主流程，只是「用户包」页分不出来源。
                let third_party = third.unwrap_or_default();
                let preinstall = preinstall.unwrap_or_default();
                let _ = tx.send(Msg::PkgData { installed, disabled, third_party, preinstall });
            }
            (Err(e), _, _) | (_, Err(e), _) => {
                let _ = tx.send(Msg::Error(format!("读取包列表失败：{e}")));
            }
        }
    });
}

/// 扫一遍「出厂就停用」的包（逐个 dumpsys，比较慢，所以放后台）。
pub fn spawn_factory_query(adb_bin: String, serial: String, tx: Sender<Msg>) {
    thread::spawn(move || match adb::disabled_split(&adb_bin, &serial) {
        Ok((factory, by_user)) => {
            let _ = tx.send(Msg::FactoryDisabled { serial, factory, by_user });
        }
        Err(e) => {
            let _ = tx.send(Msg::Error(format!("检测出厂停用的包失败：{e}")));
        }
    });
}

pub fn spawn_discover_query(adb_bin: String, serial: String, tx: Sender<Msg>) {
    thread::spawn(move || {
        match adb::list_packages_full(&adb_bin, &serial) {
            Ok(list) => {
                let _ = tx.send(Msg::DiscoverData(list));
            }
            Err(e) => {
                let _ = tx.send(Msg::Error(format!("扫描全机包失败：{e}")));
            }
        }
    });
}

pub fn spawn_foreground(adb_bin: String, serial: String, tx: Sender<Msg>) {
    thread::spawn(move || {
        let focus = adb::foreground_activity(&adb_bin, &serial);
        let _ = tx.send(Msg::Foreground(focus));
    });
}

/// 补一次前台包的元信息：系统/用户 + 当前启停状态。放到后台，避免卡界面。
pub fn spawn_fg_meta(adb_bin: String, serial: String, pkg: String, tx: Sender<Msg>) {
    thread::spawn(move || {
        let system = adb::is_system_package(&adb_bin, &serial, &pkg).ok();
        let state = adb::pkg_state(&adb_bin, &serial, &pkg).ok();
        let _ = tx.send(Msg::FgMeta { pkg, system, state });
    });
}

/// 刷新 USB/ADB：先杀 server 再启动，然后由 App 重新枚举设备。
pub fn spawn_adb_restart(adb_bin: String, tx: Sender<Msg>) {
    thread::spawn(move || {
        let run = |args: &[&str]| {
            Command::new(&adb_bin)
                .args(args)
                .stdin(Stdio::null())
                .output()
        };
        if let Err(e) = run(&["kill-server"]) {
            let _ = tx.send(Msg::AdbRestarted(Err(format!("adb kill-server 失败：{e}"))));
            return;
        }
        match run(&["start-server"]) {
            Ok(out) if out.status.success() => {
                let _ = tx.send(Msg::AdbRestarted(Ok("adb server 已重启".to_string())));
            }
            Ok(out) => {
                let detail = String::from_utf8_lossy(&out.stderr).trim().to_string();
                let _ = tx.send(Msg::AdbRestarted(Err(format!(
                    "adb start-server 退出码 {:?}：{detail}",
                    out.status.code()
                ))));
            }
            Err(e) => {
                let _ = tx.send(Msg::AdbRestarted(Err(format!("adb start-server 失败：{e}"))));
            }
        }
    });
}

fn now_ts() -> String {
    chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string()
}

pub fn spawn_bulk(
    adb_bin: String,
    serial: String,
    items: Vec<(String, BulkAction)>,
    label: String,
    stage: String,
    journal_path: PathBuf,
    cancel: Arc<AtomicBool>,
    tx: Sender<Msg>,
) {
    thread::spawn(move || {
        for (pkg, action) in items {
            if cancel.load(Ordering::Relaxed) {
                let _ = tx.send(Msg::BulkDone { label });
                return;
            }
            let prev = adb::pkg_state(&adb_bin, &serial, &pkg)
                .map(|s| s.describe())
                .unwrap_or_else(|_| "?".to_string());
            let (ok, journal_action, msg, after) = match action {
                BulkAction::Disable => {
                    let (ok, journal_action, msg, after) =
                        disable_with_fallback(&adb_bin, &serial, &pkg, &prev);
                    (ok, journal_action.to_string(), msg, after)
                }
                BulkAction::Enable | BulkAction::Restore => {
                    let result = if action == BulkAction::Enable {
                        adb::enable_pkg(&adb_bin, &serial, &pkg)
                    } else {
                        adb::restore_pkg(&adb_bin, &serial, &pkg)
                    };
                    thread::sleep(Duration::from_millis(20));
                    let after_state = adb::pkg_state(&adb_bin, &serial, &pkg).ok();
                    let after = after_state
                        .as_ref()
                        .map(|s| s.describe())
                        .unwrap_or_else(|| "?".to_string());
                    let (ok, msg) = match result {
                        Ok(out) => {
                            let verified = after_state
                                .as_ref()
                                .map(|s| s.is_active())
                                .unwrap_or(false);
                            if verified {
                                (true, format!("{}. 现在：{after}", action.past()))
                            } else {
                                let detail =
                                    out.trim().lines().last().unwrap_or("").to_string();
                                (false, format!("命令已执行，但状态仍为「{after}」{detail}"))
                            }
                        }
                        Err(e) => (false, e),
                    };
                    (ok, action.verb().to_string(), msg, after)
                }
            };
            let entry = Entry {
                ts: now_ts(),
                serial: serial.clone(),
                pkg: pkg.clone(),
                stage: stage.clone(),
                action: journal_action,
                ok,
                prev,
                now: after.clone(),
                note: msg.clone(),
            };
            if let Err(e) = journal::append(&journal_path, &entry) {
                let _ = tx.send(Msg::Error(format!("写记录失败：{e}")));
            }
            let _ = tx.send(Msg::Bulk { pkg, ok, msg });
        }
        let _ = tx.send(Msg::BulkDone { label });
    });
}

pub fn spawn_pkg_action(
    adb_bin: String,
    serial: String,
    pkg: String,
    action: PkgAction,
    stage: String,
    journal_path: PathBuf,
    tx: Sender<Msg>,
) {
    thread::spawn(move || {
        let mut prev = adb::pkg_state(&adb_bin, &serial, &pkg)
            .map(|s| s.describe())
            .unwrap_or_else(|_| "?".to_string());
        let mut journal_action = match action {
            PkgAction::Launch => "launch",
            PkgAction::ForceStop => "stop",
            PkgAction::Enable => "enable",
            PkgAction::Disable => "disable",
            PkgAction::ClearData => "clear",
            PkgAction::Uninstall => "uninstall",
            PkgAction::Restore => "restore",
            PkgAction::ToggleLock => "lock",
            PkgAction::Info => "info",
        }
        .to_string();
        let mut ui_action = action;

        let (ok, msg, after) = match action {
            PkgAction::Launch => match adb::launch_pkg(&adb_bin, &serial, &pkg) {
                Ok(out) => {
                    let failed = out.contains("No activities found")
                        || out.contains("aborted")
                        || out.contains("Error");
                    if failed {
                        (false, format!("没有可启动的界面：{}", out.trim()), prev.clone())
                    } else {
                        (true, "已发送启动请求".to_string(), prev.clone())
                    }
                }
                Err(e) => (false, e, prev.clone()),
            },
            PkgAction::ForceStop => match adb::force_stop(&adb_bin, &serial, &pkg) {
                Ok(_) => {
                    thread::sleep(Duration::from_millis(120));
                    let after = adb::pkg_state(&adb_bin, &serial, &pkg)
                        .map(|s| s.describe())
                        .unwrap_or_else(|_| "?".to_string());
                    (true, "已强行停止".to_string(), after)
                }
                Err(e) => (false, e, prev.clone()),
            },
            PkgAction::Enable => {
                let result = adb::enable_pkg(&adb_bin, &serial, &pkg);
                match result {
                    Ok(out) => {
                        thread::sleep(Duration::from_millis(20));
                        let state = adb::pkg_state(&adb_bin, &serial, &pkg).ok();
                        let after = state
                            .as_ref()
                            .map(|s| s.describe())
                            .unwrap_or_else(|| "?".to_string());
                        let verified = state
                            .as_ref()
                            .map(|s| s.is_active())
                            .unwrap_or(false);
                        let msg = if verified {
                            format!("已启用。现在：{after}")
                        } else {
                            let detail = out.trim().lines().last().unwrap_or("").to_string();
                            format!("命令已执行，但状态仍为「{after}」{detail}")
                        };
                        (verified, msg, after)
                    }
                    Err(e) => (false, e, prev.clone()),
                }
            }
            PkgAction::Disable => {
                let (ok, journal, msg, after) =
                    disable_with_fallback(&adb_bin, &serial, &pkg, &prev);
                journal_action = journal.to_string();
                if journal == "uninstall-keep" {
                    // 停用被拒后实际做了卸载：让界面按卸载处理（清掉表单/用户包里的占位）。
                    ui_action = PkgAction::Uninstall;
                }
                (ok, msg, after)
            }
            PkgAction::Info => (true, "已读取软件信息".to_string(), prev.clone()),
            PkgAction::ClearData => match adb::clear_data(&adb_bin, &serial, &pkg) {
                Ok(out) => {
                    let ok = out.contains("Success");
                    let msg = if ok {
                        "数据已清除".to_string()
                    } else {
                        format!("清除失败：{}", out.trim())
                    };
                    (ok, msg, prev.clone())
                }
                Err(e) => (false, e, prev.clone()),
            },
            PkgAction::Uninstall => {
                // 预装包和用户自己装的包不在 /system 里，卸完想装回只能靠预装目录里的 APK
                // 或重新下载，数据丢了就找不回来：默认 `-k` 保留数据。真正的系统应用
                // （SystemUI、设置这类）不保留，它们的 APK 在系统分区里，恢复是干净的。
                let keep = !adb::is_system_package(&adb_bin, &serial, &pkg).unwrap_or(true);
                if keep {
                    // 回执/记录里写清是「卸载保留数据」，回滚时就能找回数据。
                    journal_action = "uninstall-keep".to_string();
                }
                let uninstall = if keep {
                    adb::uninstall_with_backup(&adb_bin, &serial, &pkg)
                } else {
                    adb::uninstall_pkg(&adb_bin, &serial, &pkg, false)
                };
                match uninstall {
                    Ok(out) => {
                        thread::sleep(Duration::from_millis(20));
                        let state = adb::pkg_state(&adb_bin, &serial, &pkg).ok();
                        let after = state
                            .as_ref()
                            .map(|s| s.describe())
                            .unwrap_or_else(|| "?".to_string());
                        let ok = state.as_ref().map(|s| !s.installed).unwrap_or(false)
                            || out.contains("Success");
                        let msg = if ok {
                            if keep {
                                "已卸载，保留数据".to_string()
                            } else {
                                "已卸载".to_string()
                            }
                        } else {
                            format!("卸载失败：{}", out.trim())
                        };
                        (ok, msg, after)
                    }
                    Err(e) => (false, e, prev.clone()),
                }
            }
            PkgAction::Restore => match adb::restore_pkg(&adb_bin, &serial, &pkg) {
                Ok(out) => {
                    thread::sleep(Duration::from_millis(20));
                    let state = adb::pkg_state(&adb_bin, &serial, &pkg).ok();
                    let after = state
                        .as_ref()
                        .map(|s| s.describe())
                        .unwrap_or_else(|| "?".to_string());
                    let ok = state.as_ref().map(|s| s.installed).unwrap_or(false)
                        || out.contains("Success");
                    let msg = if ok {
                        "已恢复".to_string()
                    } else {
                        format!("恢复失败：{}", out.trim())
                    };
                    (ok, msg, after)
                }
                Err(e) => (false, e, prev.clone()),
            },
            PkgAction::ToggleLock => match adb::uninstall_lock(&adb_bin, &serial, &pkg, None) {
                Ok(current) => {
                    prev = if current { "卸载锁定：开" } else { "卸载锁定：关" }.to_string();
                    match adb::uninstall_lock(&adb_bin, &serial, &pkg, Some(!current)) {
                        Ok(now) => {
                            journal_action = if now { "lock" } else { "unlock" }.to_string();
                            let after = if now { "卸载锁定：开" } else { "卸载锁定：关" }.to_string();
                            (true, format!("现在：{after}"), after)
                        }
                        Err(e) => (false, e, prev.clone()),
                    }
                }
                Err(e) => (false, e, prev.clone()),
            },
        };

        let entry = Entry {
            ts: now_ts(),
            serial: serial.clone(),
            pkg: pkg.clone(),
            stage: stage.clone(),
            action: journal_action,
            ok,
            prev,
            now: after,
            note: msg.clone(),
        };
        if let Err(e) = journal::append(&journal_path, &entry) {
            let _ = tx.send(Msg::Error(format!("写记录失败：{e}")));
        }
        let _ = tx.send(Msg::PkgAction { pkg, action: ui_action, ok, msg });
    });
}

/// 停用并校验；被 ROM 拦截或命令没生效时自动改为无 root 兜底：
/// 先备份 APK，再卸载到当前用户（`-k` 保留数据，之后可用「恢复」装回）。
/// 返回值：`(是否成功, 写进 journal 的动作名, 提示文字, 操作后状态)`。
fn disable_with_fallback(
    adb_bin: &str,
    serial: &str,
    pkg: &str,
    prev: &str,
) -> (bool, &'static str, String, String) {
    let rejected = match adb::disable_pkg(adb_bin, serial, pkg) {
        Ok(out) => {
            thread::sleep(Duration::from_millis(20));
            let state = adb::pkg_state(adb_bin, serial, pkg).ok();
            let after = state
                .as_ref()
                .map(|s| s.describe())
                .unwrap_or_else(|| "?".to_string());
            if state.as_ref().map(|s| s.is_disabled()).unwrap_or(false) {
                return (true, "disable", format!("已停用。现在：{after}"), after);
            }
            let detail = out.trim().lines().last().unwrap_or("");
            format!("命令没有生效（现在：{after}）{detail}")
        }
        Err(e) => e,
    };

    let fallback = adb::uninstall_with_backup(adb_bin, serial, pkg);
    thread::sleep(Duration::from_millis(20));
    let state = adb::pkg_state(adb_bin, serial, pkg).ok();
    let after = state
        .as_ref()
        .map(|s| s.describe())
        .unwrap_or_else(|| "?".to_string());
    let gone = state.as_ref().map(|s| !s.installed).unwrap_or(false)
        || fallback
            .as_ref()
            .map(|out| out.contains("Success"))
            .unwrap_or(false);
    if gone {
        let after = if after == "?" { "未安装".to_string() } else { after };
        (
            true,
            "uninstall-keep",
            format!(
                "系统拒绝停用（{rejected}）；已自动备份 APK 并卸载到当前用户（保留数据），可用「恢复」装回"
            ),
            after,
        )
    } else {
        let why = match fallback {
            Ok(out) => format!("自动卸载没有生效：{}", out.trim()),
            Err(e) => format!("自动卸载也失败：{e}"),
        };
        let after = if after == "?" { prev.to_string() } else { after };
        (false, "disable", format!("停用失败：{rejected}；{why}"), after)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn aac_env_is_not_inherited() {
        // 模拟用户 shell 里残留的测试开关，确认不会漏给引擎子进程。
        std::env::set_var("AAC_HOST", "1");
        std::env::set_var("AAC_LEFTOVER", "x");
        let (tx, rx) = std::sync::mpsc::channel();
        let _run = spawn_stream(
            JobKind::Status,
            "sh",
            vec![
                "-c".to_string(),
                "echo \"host=[${AAC_HOST:-none}] leftover=[${AAC_LEFTOVER:-none}] kept=[$AAC_KEPT]\""
                    .to_string(),
            ],
            None,
            vec![("AAC_KEPT".to_string(), "yes".to_string())],
            tx,
        )
        .expect("应该能启动 sh");
        let output = loop {
            match rx.recv_timeout(Duration::from_secs(10)) {
                Ok(Msg::Done { output, .. }) => break output,
                Ok(_) => continue,
                Err(e) => panic!("等不到子进程结束：{e}"),
            }
        };
        std::env::remove_var("AAC_HOST");
        std::env::remove_var("AAC_LEFTOVER");
        assert!(output.contains("host=[none]"), "{output}");
        assert!(output.contains("leftover=[none]"), "{output}");
        assert!(output.contains("kept=[yes]"), "{output}");
    }

    #[test]
    fn disable_falls_back_to_uninstall_when_system_rejects() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let tmp = std::env::temp_dir().join(format!("aac-fallback-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let script = tmp.join("adb");
        let ok_mark = tmp.join("ok.disabled");
        let gone_mark = tmp.join("blocked.gone");
        let body = format!(
            r#"#!/bin/sh
OK='{ok}'
GONE='{gone}'
LAST=""
for a in "$@"; do LAST="$a"; done
case "$*" in
  *"pm disable-user --user 0 com.ok"*)
    : > "$OK"; echo "Package com.ok new state: disabled-user" ;;
  *"pm disable-user --user 0 com.blocked"*)
    echo "java.lang.SecurityException: Cannot disable system packages." >&2; exit 1 ;;
  *"dumpsys package com.ok"*)
    if [ -f "$OK" ]; then echo "    User 0: installed=true enabled=3"; else echo "    User 0: installed=true enabled=0"; fi ;;
  *"dumpsys package com.blocked"*)
    if [ -f "$GONE" ]; then echo "Unable to find package: com.blocked"; else echo "    User 0: installed=true enabled=0"; fi ;;
  *"pm path com.blocked"*)
    echo "package:/system/app/Blocked/Blocked.apk" ;;
  *"pull /system/app/Blocked/Blocked.apk"*)
    echo apk > "$LAST" ;;
  *"pm uninstall -k --user 0 com.blocked"*)
    : > "$GONE"; echo "Success" ;;
  *)
    exit 1 ;;
esac
"#,
            ok = ok_mark.display(),
            gone = gone_mark.display(),
        );
        std::fs::write(&script, body).unwrap();
        use std::os::unix::fs::PermissionsExt;
        let mut perm = std::fs::metadata(&script).unwrap().permissions();
        perm.set_mode(0o755);
        std::fs::set_permissions(&script, perm).unwrap();
        let adb = script.to_string_lossy().to_string();

        std::env::set_var("XDG_STATE_HOME", tmp.join("state"));

        // 正常停用：不会被兜底成卸载。
        let (ok, action, msg, after) = disable_with_fallback(&adb, "S1", "com.ok", "启用中");
        assert!(ok, "{msg}");
        assert_eq!(action, "disable");
        assert_eq!(after, "已停用");
        assert!(msg.contains("已停用"), "{msg}");

        // 厂商拦截：自动备份 APK 后卸载到当前用户（-k），记成卸载保留数据。
        let (ok, action, msg, after) =
            disable_with_fallback(&adb, "S1", "com.blocked", "启用中");
        assert!(ok, "{msg}");
        assert_eq!(action, "uninstall-keep");
        assert_eq!(after, "未安装");
        assert!(msg.contains("系统拒绝停用"), "{msg}");
        assert!(msg.contains("已自动备份 APK"), "{msg}");
        assert!(msg.contains("保留数据"), "{msg}");
        let backup = tmp.join("state/aac-tui/apks/S1/com.blocked.apk");
        assert!(backup.is_file(), "{} 应该存在", backup.display());

        std::env::remove_var("XDG_STATE_HOME");
        let _ = std::fs::remove_dir_all(&tmp);
    }
}

/// 安装一个本地 APK 文件（在后台跑，界面不卡）。
pub fn spawn_install(adb_bin: String, serial: String, path: PathBuf, tx: Sender<Msg>) {
    thread::spawn(move || {
        let result = adb::install_any(&adb_bin, &serial, &path);
        let (ok, msg) = match result {
            Ok(out) => (true, out),
            Err(e) => (false, e),
        };
        let _ = tx.send(Msg::Installed { path, ok, msg });
    });
}

/// 扫描一批本地 APK，逐个认包名和应用名（读 zip 里的清单，不装不跑）。
pub fn spawn_apk_scan(paths: Vec<PathBuf>, tx: Sender<Msg>) {
    thread::spawn(move || {
        for path in paths {
            let info = crate::labels::local_apk_info(&path);
            let _ = tx.send(Msg::ApkInfo { path, info });
        }
        let _ = tx.send(Msg::ApkScanDone);
    });
}

/// 清理页：后台扫描候选项和存储占用。
pub fn spawn_clean_scan(adb_bin: String, serial: String, seq: u64, tx: Sender<Msg>) {
    thread::spawn(move || {
        let items = adb::scan_clean(&adb_bin, &serial);
        let space = adb::storage_space(&adb_bin, &serial);
        let (used_kb, total_kb) = match space {
            Some((u, t)) => (Some(u), Some(t)),
            None => (None, None),
        };
        let _ = tx.send(Msg::CleanData {
            serial,
            seq,
            items,
            used_kb,
            total_kb,
        });
    });
}

/// 清理页：全局清应用缓存（pm trim-caches）。
pub fn spawn_clean_trim(adb_bin: String, serial: String, tx: Sender<Msg>) {
    thread::spawn(move || {
        let result = adb::trim_caches(&adb_bin, &serial);
        let space = adb::storage_space(&adb_bin, &serial);
        let (ok, msg) = match result {
            Ok(m) => (true, m),
            Err(e) => (false, e),
        };
        let _ = tx.send(Msg::CleanTrimmed {
            serial,
            ok,
            msg,
            space,
        });
    });
}

/// 清理页：分块批量删除勾选路径（每条都经 adb::valid_clean_path 校验）。
pub fn spawn_clean_delete(
    adb_bin: String,
    serial: String,
    paths: Vec<String>,
    cancel: Arc<AtomicBool>,
    tx: Sender<Msg>,
) {
    thread::spawn(move || {
        let mut ok = 0usize;
        let mut failed = 0usize;
        let mut cancelled = false;
        for chunk in paths.chunks(20) {
            if cancel.load(Ordering::Relaxed) {
                cancelled = true;
                break;
            }
            for (path, result) in adb::remove_clean_paths(&adb_bin, &serial, chunk) {
                match result {
                    Ok(_) => {
                        ok += 1;
                        let _ = tx.send(Msg::CleanDeleted {
                            serial: serial.clone(),
                            path,
                            ok: true,
                            msg: String::new(),
                        });
                    }
                    Err(e) => {
                        failed += 1;
                        let _ = tx.send(Msg::CleanDeleted {
                            serial: serial.clone(),
                            path,
                            ok: false,
                            msg: e,
                        });
                    }
                }
            }
        }
        let space = adb::storage_space(&adb_bin, &serial);
        let _ = tx.send(Msg::CleanDeleteDone {
            serial,
            ok,
            failed,
            cancelled,
            space,
        });
    });
}
