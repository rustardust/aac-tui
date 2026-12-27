use std::collections::{HashMap, HashSet, VecDeque};
use std::env;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::backend::CrosstermBackend;
use ratatui::Terminal;

use crate::adb::{self, Device};
use crate::bundle;
use crate::engine::{self, BulkAction, JobKind, Msg, PkgAction, Running};
use crate::form::{self, FormEntry};
use crate::journal::{self, Entry};
use crate::ui;
use crate::labels;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Flow,
    Foreground,
    Packages,
    Discover,
    UserPkgs,
    /// 安装 APK：列本地备份和下载目录里的安装包。
    Apk,
    /// 清理：空间、清缓存、卸载残留和下载安装包。
    Clean,
    Journal,
}

impl Tab {
    fn next(self) -> Tab {
        match self {
            Tab::Flow => Tab::Foreground,
            Tab::Foreground => Tab::Packages,
            Tab::Packages => Tab::Discover,
            Tab::Discover => Tab::UserPkgs,
            Tab::UserPkgs => Tab::Apk,
            Tab::Apk => Tab::Clean,
            Tab::Clean => Tab::Journal,
            Tab::Journal => Tab::Flow,
        }
    }

    fn prev(self) -> Tab {
        match self {
            Tab::Flow => Tab::Journal,
            Tab::Foreground => Tab::Flow,
            Tab::Packages => Tab::Foreground,
            Tab::Discover => Tab::Packages,
            Tab::UserPkgs => Tab::Discover,
            Tab::Apk => Tab::UserPkgs,
            Tab::Clean => Tab::Apk,
            Tab::Journal => Tab::Clean,
        }
    }

    pub fn index(self) -> usize {
        match self {
            Tab::Flow => 0,
            Tab::Foreground => 1,
            Tab::Packages => 2,
            Tab::Discover => 3,
            Tab::UserPkgs => 4,
            Tab::Apk => 5,
            Tab::Clean => 6,
            Tab::Journal => 7,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum PkgStatus {
    Unknown,
    Missing,
    Enabled,
    Disabled,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Filter {
    All,
    Installed,
    Enabled,
    Disabled,
    Selected,
}

impl Filter {
    fn next(self) -> Filter {
        match self {
            Filter::All => Filter::Installed,
            Filter::Installed => Filter::Enabled,
            Filter::Enabled => Filter::Disabled,
            Filter::Disabled => Filter::Selected,
            Filter::Selected => Filter::All,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Filter::All => "全部",
            Filter::Installed => "已安装",
            Filter::Enabled => "启用中",
            Filter::Disabled => "已停用",
            Filter::Selected => "仅选中",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum StepState {
    Pending,
    Running,
    Ok,
    Failed,
    /// 这台设备用不上这一步（例如机型没有脚本、还没生成 channels.tsv）。
    Skipped,
}

pub struct FlowStep {
    pub title: &'static str,
    pub args: &'static [&'static str],
    pub mutating: bool,
    pub state: StepState,
}

pub struct DeviceInfo {
    pub model: String,
    pub brand: String,
    pub android: String,
    pub recipe: Option<String>,
    pub recipe_ok: bool,
    pub backup: Option<String>,
    pub dev: bool,
    pub ads: usize,
    pub ads_suspended: usize,
}

pub struct PkgItem {
    pub pkg: String,
    pub note: String,
    pub brand: &'static str,
    pub status: PkgStatus,
    pub selected: bool,
}

pub struct FlowTab {
    pub steps: Vec<FlowStep>,
    pub sel: usize,
    pub log: VecDeque<String>,
    pub scroll_back: usize,
    pub chan_path: String,
}

pub struct PkgTab {
    pub items: Vec<PkgItem>,
    pub sel: usize,
    pub filter: Filter,
    pub loaded: bool,
}

impl PkgTab {
    pub fn visible(&self) -> Vec<usize> {
        (0..self.items.len())
            .filter(|&i| match self.filter {
                Filter::All => true,
                Filter::Installed => self.items[i].status != PkgStatus::Missing,
                Filter::Enabled => self.items[i].status == PkgStatus::Enabled,
                Filter::Disabled => self.items[i].status == PkgStatus::Disabled,
                Filter::Selected => self.items[i].selected,
            })
            .collect()
    }

    pub fn view_len(&self) -> usize {
        self.visible().len()
    }

    pub fn counts(&self) -> (usize, usize, usize, usize) {
        let total = self.items.len();
        let installed = self
            .items
            .iter()
            .filter(|i| matches!(i.status, PkgStatus::Enabled | PkgStatus::Disabled))
            .count();
        let enabled = self
            .items
            .iter()
            .filter(|i| i.status == PkgStatus::Enabled)
            .count();
        let selected = self.items.iter().filter(|i| i.selected).count();
        (total, installed, enabled, selected)
    }
}

pub const DISCOVER_KEYWORDS: &[&str] = &[
    "regservice",
    "registration",
    "devicereg",
    "autoreg",
    "analytics",
    "statistics",
    "telemetry",
    "tracker",
    "dcservice",
    "prl",
    "activation",
    "adsdk",
    "advert",
    "ctdm",
];

pub struct DiscoverItem {
    pub pkg: String,
    pub brand: &'static str,
    pub system: bool,
    pub disabled: bool,
    pub hits: Vec<&'static str>,
}

/// 发现页「只看某一类」的开关（y 键循环）。
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum DiscoverOnly {
    All,
    /// 只看厂商预装就停用的（enabled=2/4）
    Factory,
    /// 只看被用户/本程序停用的（enabled=3）
    User,
}

/// 「用户包」页只看哪一类：厂商预装的用户应用，还是用户自己装的。
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum UserOnly {
    Preinstall,
    Manual,
}

impl UserOnly {
    fn toggle(self) -> UserOnly {
        match self {
            UserOnly::Preinstall => UserOnly::Manual,
            UserOnly::Manual => UserOnly::Preinstall,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            UserOnly::Preinstall => "厂商预装",
            UserOnly::Manual => "手动安装",
        }
    }
}

pub struct UserPkg {
    pub pkg: String,
    /// `true` = 用户自己装的（`pm list packages -3` 且 APK 不在 preinstall 目录）；
    /// `false` = 厂商预装的用户应用（APK 在 `/product/preinstall/…`）。
    /// 真正的系统应用（`pm list packages -s`）不进这一页。
    pub manual: bool,
    pub disabled: bool,
    /// 之前卸载过、现在不在机器上（从记录里补出来，状态列显示「未安装」，可以恢复）。
    pub missing: bool,
    /// 来源是不是已知（装机时缓存过）；未知的卸载包只能显示「未知」。
    pub source_known: bool,
}

/// 本地一个 APK 文件（备份下来的或下载目录里的）。
pub struct LocalApk {
    pub path: PathBuf,
    pub name: String,
    /// 「备份」「下载」「桌面」
    pub source: &'static str,
    /// 从 APK 里读出来的包名（还没读到时是 None）。
    pub pkg: Option<String>,
    pub label: Option<String>,
    pub size: u64,
}

pub struct ApkTab {
    pub items: Vec<LocalApk>,
    pub sel: usize,
    pub query: String,
    pub search: bool,
    pub loaded: bool,
    /// 后台认包名的线程还在跑。
    pub scanning: bool,
}

impl ApkTab {
    pub fn visible(&self) -> Vec<usize> {
        let q = self.query.trim().to_lowercase();
        (0..self.items.len())
            .filter(|&i| {
                let it = &self.items[i];
                q.is_empty()
                    || it.name.to_lowercase().contains(&q)
                    || it.pkg.as_deref().unwrap_or("").to_lowercase().contains(&q)
                    || it.label.as_deref().unwrap_or("").to_lowercase().contains(&q)
            })
            .collect()
    }

    pub fn current(&self) -> Option<&LocalApk> {
        let vis = self.visible();
        vis.get(self.sel).map(|&i| &self.items[i])
    }
}

pub struct CleanTab {
    pub items: Vec<adb::CleanCandidate>,
    pub sel: usize,
    /// 勾选的路径（按路径存，删除成功后列表缩短也不会串位）。
    pub checked: HashSet<String>,
    pub loaded: bool,
    pub scanning: bool,
    pub trimming: bool,
    pub deleting: bool,
    /// 存储（已用, 总量）KB。
    pub space: Option<(u64, u64)>,
    pub delete_total: usize,
    pub delete_done: usize,
}

impl CleanTab {
    fn new() -> CleanTab {
        CleanTab {
            items: Vec::new(),
            sel: 0,
            checked: HashSet::new(),
            loaded: false,
            scanning: false,
            trimming: false,
            deleting: false,
            space: None,
            delete_total: 0,
            delete_done: 0,
        }
    }
}

pub struct UserPkTab {
    pub items: Vec<UserPkg>,
    pub sel: usize,
    pub only: UserOnly,
    pub query: String,
    pub search: bool,
    pub loaded: bool,
}

impl UserPkTab {
    pub fn visible(&self) -> Vec<usize> {
        let q = self.query.trim().to_lowercase();
        (0..self.items.len())
            .filter(|&i| {
                let it = &self.items[i];
                let kind = match self.only {
                    UserOnly::Preinstall => !it.manual,
                    UserOnly::Manual => it.manual,
                };
                kind && (q.is_empty() || it.pkg.to_lowercase().contains(&q))
            })
            .collect()
    }

    /// (厂商预装数, 手动安装数, 其中已停用数)
    pub fn counts(&self) -> (usize, usize, usize) {
        let pre = self.items.iter().filter(|i| !i.manual).count();
        (
            pre,
            self.items.len() - pre,
            self.items.iter().filter(|i| i.disabled).count(),
        )
    }
}

pub struct DiscoverTab {
    pub items: Vec<DiscoverItem>,
    pub sel: usize,
    pub query: String,
    pub search: bool,
    pub show_all: bool,
    pub loaded: bool,
    pub scanning: bool,
    pub scanned: usize,
    /// 出厂就停用的包名，和 App::factory 同步，用来做「只看这个」筛选。
    pub factory: HashSet<String>,
    /// 用户/本程序停用的包名，和 App::user_disabled 同步。
    pub by_user: HashSet<String>,
    /// 只看哪一类（y 键循环）：全部 → 出厂停用 → 用户停用 → 全部。
    pub only: DiscoverOnly,
    /// 进入「只看某一类」之前的 show_all，退出时还原，避免停在「全部表外包」。
    pub prev_show_all: bool,
}

impl DiscoverTab {
    pub fn visible(&self) -> Vec<usize> {
        let q = self.query.trim().to_lowercase();
        (0..self.items.len())
            .filter(|&i| {
                let keep = match self.only {
                    DiscoverOnly::All => true,
                    DiscoverOnly::Factory => self.factory.contains(&self.items[i].pkg),
                    DiscoverOnly::User => self.by_user.contains(&self.items[i].pkg),
                };
                if !keep {
                    return false;
                }
                if !q.is_empty() {
                    self.items[i].pkg.to_lowercase().contains(&q)
                } else if self.show_all {
                    true
                } else {
                    !self.items[i].hits.is_empty()
                }
            })
            .collect()
    }

    pub fn view_len(&self) -> usize {
        self.visible().len()
    }

    pub fn candidate_count(&self) -> usize {
        self.items.iter().filter(|i| !i.hits.is_empty()).count()
    }
}

pub struct FgItem {
    pub pkg: String,
    pub activity: String,
    pub system: Option<bool>,
    pub status: PkgStatus,
    pub current: bool,
}

pub struct ForegroundTab {
    pub items: Vec<FgItem>,
    pub sel: usize,
}

pub struct JournalTab {
    pub entries: Vec<Entry>,
    pub sel: usize,
    pub checked: HashSet<usize>,
    /// (序列号, 包名) → 该包最后一条成功记录的下标
    pub latest: HashMap<(String, String), usize>,
}

#[derive(Clone)]
pub enum ConfirmAction {
    Flow(usize),
    Chain(usize),
    Bulk(Vec<(String, BulkAction)>, String),
    Rollback(Vec<(String, BulkAction)>),
    /// `to_form`：执行完是否顺带把包写进用户表单。发现页默认不写，按 a 才写。
    DiscoverAction { pkg: String, note: String, action: BulkAction, to_form: bool },
    /// 记录页：关掉开发者模式（会让 adb 断开）。
    DevOff,
    PkgAction { pkg: String, action: PkgAction, stage: String },
    /// 清理页：清应用缓存。
    CleanTrim,
    /// 清理页：删除勾选的路径（已经过扫描器产生和路径校验）。
    CleanDelete(Vec<String>),
    Quit,
}

pub enum InputTarget {
    ChanPath,
    FormPath,
    /// 无线连接：输入 IP:端口 → `adb connect`
    WirelessConnect,
    /// 无线配对第 1 步：输入配对端口 → 接着输入配对码
    WirelessPairAddr,
    /// 无线配对第 2 步：6 位配对码
    WirelessPairCode { addr: String },
}

pub enum Modal {
    Confirm {
        title: String,
        lines: Vec<String>,
        action: ConfirmAction,
    },
    Input {
        title: String,
        value: String,
        target: InputTarget,
    },
    Devices,
    Actions {
        pkg: String,
        note: String,
        system: bool,
        status: PkgStatus,
        sel: usize,
        stage: &'static str,
    },
    Google {
        sel: usize,
    },
    Detail {
        title: String,
        lines: Vec<String>,
        /// 从发现页打开的详情，按 i 可加入表单。
        addable: Option<String>,
    },
    Help,
}

pub struct BulkState {
    pub label: String,
    pub total: usize,
    pub done: usize,
    pub ok: usize,
    pub failed: usize,
}

pub struct App {
    pub engine_dir: PathBuf,
    pub backups_dir: PathBuf,
    captures_dir: PathBuf,
    pub python: String,
    pub adb_bin: String,
    pub journal_path: PathBuf,
    pub form_source: String,
    pub serial: Option<String>,
    pub devices: Vec<Device>,
    pub device_sel: usize,
    /// 上次用过的无线地址，下次打开无线连接时预填
    pub wireless_addr: String,
    pub info: Option<DeviceInfo>,
    pub status: String,
    pub tab: Tab,
    pub flow: FlowTab,
    pub fg: ForegroundTab,
    pub pkgs: PkgTab,
    pub journal: JournalTab,
    pub discover: DiscoverTab,
    pub userpk: UserPkTab,
    pub apktab: ApkTab,
    pub clean: CleanTab,
    /// 清理扫描批次号：换设备/重扫后丢弃旧结果。
    clean_scan_seq: u64,
    /// 清理删除的取消标志（Esc / 退出）。
    clean_cancel: Arc<AtomicBool>,
    /// 全机已安装包（`pm list packages --user 0`），「用户包」页用。
    pub all_installed: Vec<String>,
    /// 其中用户自己装的（`pm list packages -3`）。
    pub third_party: HashSet<String>,
    /// 其中厂商预装的用户应用（APK 在 `/product/preinstall/…`）。
    pub preinstall: HashSet<String>,
    /// 包名 → 应用名（后台从 APK 里读出来，可能还没解析完）。
    pub labels: HashMap<String, String>,
    /// 应用名正在解析的是哪台设备（避免同一台重复起线程）。
    pub labels_for: Option<String>,
    pub all_disabled: HashSet<String>,
    /// 包名 → 是否手动安装（true）/ 厂商预装（false），来自每次读包时的分类。
    /// 卸载后包就查不到了，靠这份缓存把「来源」标对。
    pub sources: HashMap<String, bool>,
    /// 最近一次失败的提示：停在状态栏里，直到用户按下一个键（免得被轮询消息顶掉）。
    /// 批量安装的排队（「装 APK」页按 a）：装完一个自动接着下一个。
    pub install_queue: Vec<PathBuf>,
    pub install_total: usize,
    pub install_ok: usize,
    pub install_fail: usize,
    pub last_error: Option<String>,
    /// 状态栏文案是第几拍设的：后台轮询的统计信息别盖掉刚做完的操作结果。
    pub status_tick: u64,
    pub modal: Option<Modal>,
    pub running: Option<Running>,
    active_kind: Option<JobKind>,
    /// 当前步骤被用户按 Esc 或超时终止时记下原因，等子进程真正退出后一并回显。
    flow_stopped: Option<String>,
    auto_run: bool,
    pub bulk: Option<BulkState>,
    bulk_cancel: Arc<AtomicBool>,
    pub foreground: Option<(String, String)>,
    fg_pending: bool,
    pub quit: bool,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    pub tick: u64,
    /// 当前按键是否带着 Shift（流程页用来区分 Enter 与 Shift+Enter）。
    pub shift_held: bool,
    /// 出厂就停用的包（厂商预装默认关闭），来自 adb::disabled_split。
    pub factory: HashSet<String>,
    /// 用户/本程序停用的包（enabled=3）。
    pub user_disabled: HashSet<String>,
    /// 检测进行中，避免重复发请求。
    pub factory_pending: bool,
    /// 本次检测是不是按 t 手动触发的（自动检测不抢当前页面）。
    factory_jump: bool,
}

impl App {
    fn new(
        engine_dir: PathBuf,
        backups_dir: PathBuf,
        captures_dir: PathBuf,
        python: String,
        adb_bin: String,
        journal_path: PathBuf,
        entries: Vec<FormEntry>,
        form_source: String,
        tx: Sender<Msg>,
        rx: Receiver<Msg>,
    ) -> App {
        let items = entries
            .into_iter()
            .map(|e| PkgItem {
                brand: form::brand_of(&e.pkg),
                status: PkgStatus::Unknown,
                selected: false,
                note: e.note,
                pkg: e.pkg,
            })
            .collect();

        let mut app = App {
            shift_held: false,
            factory: HashSet::new(),
            user_disabled: HashSet::new(),
            factory_pending: false,
            factory_jump: false,
            engine_dir,
            backups_dir,
            captures_dir,
            python,
            adb_bin,
            journal_path,
            form_source,
            serial: None,
            devices: Vec::new(),
            device_sel: 0,
            wireless_addr: String::new(),
            info: None,
            status: String::new(),
            tab: Tab::Flow,
            flow: FlowTab {
                steps: build_steps(),
                sel: 0,
                log: VecDeque::new(),
                scroll_back: 0,
                chan_path: String::new(),
            },
            fg: ForegroundTab { items: Vec::new(), sel: 0 },
            pkgs: PkgTab { items, sel: 0, filter: Filter::Installed, loaded: false },
            journal: JournalTab {
                entries: Vec::new(),
                sel: 0,
                checked: HashSet::new(),
                latest: HashMap::new(),
            },
            sources: HashMap::new(),
            install_queue: Vec::new(),
            install_total: 0,
            install_ok: 0,
            install_fail: 0,
            last_error: None,
            status_tick: 0,
            userpk: UserPkTab {
                items: Vec::new(),
                sel: 0,
                only: UserOnly::Preinstall,
                query: String::new(),
                search: false,
                loaded: false,
            },
            apktab: ApkTab {
                items: Vec::new(),
                sel: 0,
                query: String::new(),
                search: false,
                loaded: false,
                scanning: false,
            },
            clean: CleanTab::new(),
            clean_scan_seq: 0,
            clean_cancel: Arc::new(AtomicBool::new(false)),
            all_installed: Vec::new(),
            third_party: HashSet::new(),
            preinstall: HashSet::new(),
            labels: HashMap::new(),
            labels_for: None,
            all_disabled: HashSet::new(),
            discover: DiscoverTab {
                items: Vec::new(),
                sel: 0,
                query: String::new(),
                search: false,
                show_all: false,
                loaded: false,
                scanning: false,
                scanned: 0,
                factory: HashSet::new(),
                by_user: HashSet::new(),
                only: DiscoverOnly::All,
                prev_show_all: false,
            },
            modal: None,
            running: None,
            active_kind: None,
            auto_run: false,
            bulk: None,
            bulk_cancel: Arc::new(AtomicBool::new(false)),
            flow_stopped: None,
            foreground: None,
            fg_pending: false,
            quit: false,
            tx,
            rx,
            tick: 0,
        };

        app.log(format!("引擎：{}", app.engine_dir.display()));
        app.log(format!("备份：{}", app.backups_dir.display()));
        app.log(format!("Python：{}", app.python));
        app.log(format!("表单：{}", app.form_source));
        app.log(format!(
            "用户表单：{}（存在时自动合并）",
            form::user_form_path().display()
        ));

        match adb::list_devices(&app.adb_bin) {
            Ok(ds) => app.devices = ds,
            Err(e) => app.status = format!("adb 不可用：{e}"),
        }
        app.reload_journal();

        let online: Vec<&Device> = app.devices.iter().filter(|d| d.state == "device").collect();
        if online.len() == 1 {
            let serial = online[0].serial.clone();
            app.select_device(serial);
        } else if app.devices.is_empty() {
            app.status = "没找到设备：插上 USB、打开 USB 调试，然后按 D 刷新".to_string();
            app.log("没有检测到设备。");
        } else if app.devices.len() > 1 {
            app.modal = Some(Modal::Devices);
            app.status = "有多台设备，先在列表里选一台".to_string();
        } else {
            app.modal = Some(Modal::Devices);
            app.status = "设备不在线（未授权/离线），检查手机弹窗".to_string();
        }
        app
    }

    /// 「流程」页每跑完一步就写一条记录（stage=流程，pkg 存步骤名），
    /// 这样回执里能看出这次到底跑了哪些步骤、成功还是失败。
    fn journal_step(&mut self, title: &str, ok: bool, note: String) {
        let Some(serial) = self.serial.clone() else {
            return;
        };
        let entry = journal::Entry {
            ts: chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string(),
            serial,
            pkg: title.to_string(),
            stage: "流程".to_string(),
            action: "step".to_string(),
            ok,
            prev: String::new(),
            now: String::new(),
            note,
        };
        if let Err(e) = journal::append(&self.journal_path, &entry) {
            self.log(format!("写记录失败：{e}"));
            return;
        }
        self.reload_journal();
    }

    fn log(&mut self, line: impl Into<String>) {
        self.flow.log.push_back(line.into());
        while self.flow.log.len() > 4000 {
            self.flow.log.pop_front();
        }
    }

    fn reload_journal(&mut self) {
        self.journal.entries = journal::load(&self.journal_path);
        self.journal.latest = journal::latest_success(&self.journal.entries);
        self.journal.checked.clear();
        self.journal.sel = 0;
    }

    fn select_device(&mut self, serial: String) {
        self.serial = Some(serial.clone());
        self.info = None;
        self.foreground = None;
        self.fg_pending = false;
        self.fg.items.clear();
        self.fg.sel = 0;
        self.pkgs.loaded = false;
        for item in &mut self.pkgs.items {
            item.status = PkgStatus::Unknown;
        }
        self.flow.chan_path = detect_channels(
            &self.backups_dir,
            self.info.as_ref().map(|i| i.model.as_str()),
        );
        self.modal = None;
        self.reload_journal();
        self.discover.items.clear();
        self.discover.loaded = false;
        self.discover.scanned = 0;
        self.discover.sel = 0;
        self.clean_cancel.store(false, Ordering::Relaxed);
        self.clean_scan_seq = self.clean_scan_seq.wrapping_add(1);
        self.clean = CleanTab::new();
        self.status = format!("已选择设备 {serial}");
        self.refresh_status();
        self.refresh_packages();
        self.refresh_discover();
    }

    fn refresh_discover(&mut self) {
        let Some(serial) = self.serial.clone() else {
            return;
        };
        if self.discover.scanning {
            return;
        }
        self.discover.scanning = true;
        self.status = "正在扫描全机包…".to_string();
        engine::spawn_discover_query(self.adb_bin.clone(), serial, self.tx.clone());
    }

    fn refresh_status(&mut self) {
        let Some(serial) = self.serial.clone() else {
            self.status = "先选设备".to_string();
            return;
        };
        if self.running.is_some() {
            self.status = "有任务在跑，等它结束".to_string();
            return;
        }
        let mut args = vec!["tool/run.py".to_string(), "-s".to_string(), serial];
        args.push("status-json".to_string());
        match engine::spawn_stream(
            JobKind::Status,
            &self.python,
            args,
            Some(self.engine_dir.clone()),
            self.engine_envs(),
            self.tx.clone(),
        ) {
            Ok(run) => {
                self.active_kind = Some(JobKind::Status);
                self.running = Some(run);
                self.status = "正在读取设备状态…".to_string();
            }
            Err(e) => self.status = e,
        }
    }

    fn refresh_packages(&mut self) {
        self.load_sources();
        let Some(serial) = self.serial.clone() else {
            return;
        };
        engine::spawn_pkg_query(self.adb_bin.clone(), serial.clone(), self.tx.clone());
        self.refresh_labels();
        self.refresh_factory(false);
    }

    /// 后台把包名翻成应用名（每台设备解析一次，结果缓存在 state 目录）。
    fn refresh_labels(&mut self) {
        let Some(serial) = self.serial.clone() else {
            return;
        };
        if self.labels_for.as_deref() == Some(serial.as_str()) {
            return;
        }
        self.labels_for = Some(serial.clone());
        self.labels.clear();
        self.labels = crate::labels::load_cache(&serial)
            .into_iter()
            .map(|(pkg, (_, label))| (pkg, label))
            .collect();
        engine::spawn_label_query(self.adb_bin.clone(), serial, self.tx.clone());
    }

    /// 应用名；还没解析出来就返回 None（界面退回显示包名）。
    pub fn label_of(&self, pkg: &str) -> Option<&str> {
        self.labels.get(pkg).map(|s| s.as_str()).filter(|s| !s.is_empty())
    }

    /// 检测「出厂就停用」的包（厂商预装默认关着的那些），后台跑，回来再标状态列。
    fn refresh_factory(&mut self, jump: bool) {
        let Some(serial) = self.serial.clone() else {
            return;
        };
        if self.factory_pending {
            return;
        }
        self.factory_jump = jump;
        self.factory.clear();
        self.user_disabled.clear();
        self.discover.factory.clear();
        self.discover.by_user.clear();
        self.factory_pending = true;
        if self.tick.saturating_sub(self.status_tick) > 30 {
            self.status = "正在检测出厂就停用的包…".to_string();
        }
        engine::spawn_factory_query(self.adb_bin.clone(), serial, self.tx.clone());
    }

    fn busy(&self) -> bool {
        self.running.is_some()
            || self.bulk.is_some()
            || self.clean.trimming
            || self.clean.deleting
    }

    /// 步骤页标题里显示的引擎名：内置的解包目录名字太长，换成固定说法。
    pub fn engine_label(&self) -> String {
        let name = self
            .engine_dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let embedded = name.starts_with("engine-")
            && self
                .engine_dir
                .parent()
                .and_then(|p| p.file_name())
                .map(|n| n == "aac-tui")
                .unwrap_or(false);
        if embedded {
            "内置引擎".to_string()
        } else {
            name
        }
    }

    /// 引擎子进程要用的目录：备份和失败现场都放在 aac-tui 自己的状态目录里。
    fn engine_envs(&self) -> Vec<(String, String)> {
        vec![
            ("AAC_BACKUPS".to_string(), self.backups_dir.display().to_string()),
            ("AAC_CAPTURES".to_string(), self.captures_dir.display().to_string()),
            ("PYTHONUTF8".to_string(), "1".to_string()),
            // 不写 __pycache__（否则引擎目录里会多出字节码，编译期会拒绝），也不攒缓冲。
            ("PYTHONDONTWRITEBYTECODE".to_string(), "1".to_string()),
            ("PYTHONUNBUFFERED".to_string(), "1".to_string()),
        ]
    }

    fn on_msg(&mut self, msg: Msg) {
        match msg {
            Msg::Labels { serial, labels, done } => {
                if self.labels_for.as_deref() == Some(serial.as_str()) {
                    self.labels = labels;
                    if !done {
                        self.status = format!(
                            "正在读应用名…（已认出来 {} 个）",
                            self.labels.len()
                        );
                    }
                }
            }
            Msg::Line(line) => {
                if matches!(self.active_kind, Some(JobKind::Flow(_))) {
                    self.log(line);
                }
            }
            Msg::Done { kind, code, output } => {
                match &kind {
                    JobKind::Flow(idx) => {
                        let idx = *idx;
                        if let Some(step) = self.flow.steps.get_mut(idx) {
                            step.state = if code == 0 {
                                StepState::Ok
                            } else {
                                StepState::Failed
                            };
                        }
                        let title = self
                            .flow
                            .steps
                            .get(idx)
                            .map(|s| s.title)
                            .unwrap_or("?");
                        let stopped = self.flow_stopped.take();
                        let ok = code == 0 && stopped.is_none();
                        // 回执里要能看到「流程」页跑过什么，所以每一步也进 journal。
                        let note = match (&stopped, code) {
                            (Some(reason), _) => reason.clone(),
                            (None, 0) => String::new(),
                            (None, c) => format!("退出码 {c}"),
                        };
                        self.journal_step(title, ok, note);
                        if let Some(reason) = stopped {
                            let reason = if reason.contains("中止") {
                                reason
                            } else {
                                format!("{title} {reason}")
                            };
                            self.log(format!("—— {reason}"));
                            self.status = reason;
                        } else if code == 0 {
                            self.log(format!("—— 完成：{title}"));
                            self.status = format!("{title} 完成");
                            if self.flow.chan_path.trim().is_empty() {
                                let detected = detect_channels(
                                    &self.backups_dir,
                                    self.info.as_ref().map(|i| i.model.as_str()),
                                );
                                if !detected.is_empty() {
                                    self.flow.chan_path = detected.clone();
                                    self.log(format!("—— 发现 channels.tsv：{detected}"));
                                }
                            }
                        } else {
                            self.log(format!("—— 失败（退出码 {code}）：{title}"));
                            self.status = format!("{title} 失败，退出码 {code}，看输出");
                        }
                    }
                    JobKind::DevOff => {
                        for line in output.lines().rev().take(6).collect::<Vec<_>>().iter().rev() {
                            if !line.trim().is_empty() {
                                self.log(format!("dev-off：{line}"));
                            }
                        }
                        if code == 0 {
                            self.status = "开发者模式已关闭（手机上的 USB 调试随之关掉）".to_string();
                            self.log("—— 开发者模式已关闭；要再连 adb 需在手机上重新打开 USB 调试");
                        } else {
                            self.status = format!("关闭开发者模式失败，退出码 {code}");
                            self.log(format!("—— 关闭开发者模式失败（退出码 {code}）"));
                        }
                        self.refresh_devices();
                    }
                    JobKind::Status => {
                        if code == 0 {
                            if self.apply_status(&output) {
                                self.status = "设备状态已刷新".to_string();
                            }
                        } else {
                            self.status = "读取状态失败，看流程页输出".to_string();
                            for line in output.lines().rev().take(3) {
                                self.log(format!("状态：{line}"));
                            }
                        }
                    }
                }
                self.running = None;
                self.active_kind = None;
                if let JobKind::Flow(idx) = kind {
                    if self.auto_run {
                        self.advance_chain(idx, code);
                    }
                }
            }
            Msg::DiscoverData(list) => {
                let form_set: HashSet<String> =
                    self.pkgs.items.iter().map(|i| i.pkg.clone()).collect();
                let mut items: Vec<DiscoverItem> = list
                    .iter()
                    .filter(|p| !form_set.contains(&p.pkg))
                    .map(|p| {
                        let hits: Vec<&'static str> = DISCOVER_KEYWORDS
                            .iter()
                            .copied()
                            .filter(|k| p.pkg.contains(k))
                            .collect();
                        DiscoverItem {
                            pkg: p.pkg.clone(),
                            brand: form::brand_of(&p.pkg),
                            system: p.system,
                            disabled: p.disabled,
                            hits,
                        }
                    })
                    .collect();
                items.sort_by(|a, b| {
                    b.hits.len().cmp(&a.hits.len()).then_with(|| a.pkg.cmp(&b.pkg))
                });
                let scanned = list.len();
                let candidates = items.iter().filter(|i| !i.hits.is_empty()).count();
                self.discover.items = items;
                self.discover.scanned = scanned;
                self.discover.loaded = true;
                self.discover.scanning = false;
                self.clamp_discover_sel();
                self.status = format!("扫描 {scanned} 个包，表单外候选 {candidates} 个");
            }
            Msg::FactoryDisabled { serial, factory, by_user } => {
                self.factory_pending = false;
                if self.serial.as_deref() == Some(serial.as_str()) {
                    self.factory = factory.iter().cloned().collect();
                    self.user_disabled = by_user.iter().cloned().collect();
                    self.discover.factory = factory.iter().cloned().collect();
                    self.discover.by_user = by_user.iter().cloned().collect();
                    let only = if !factory.is_empty() {
                        DiscoverOnly::Factory
                    } else if !by_user.is_empty() {
                        DiscoverOnly::User
                    } else {
                        DiscoverOnly::All
                    };
                    let empty = factory.is_empty() && by_user.is_empty();
                    let jump = self.factory_jump;
                    self.factory_jump = false;
                    if empty {
                        self.status = "没有检测到停用的包".to_string();
                    } else if !jump {
                        // 自动检测（选设备/刷新时跑）不抢页面，也不抢状态栏。
                        if self.tab == Tab::Discover {
                            self.status = format!(
                                "出厂停用 {} 个，用户停用 {} 个（发现页 y 切换查看）",
                                factory.len(),
                                by_user.len()
                            );
                        }
                    } else {
                        // 按 t 手动检测：切到「发现」页并只显示这一类。
                        self.discover.only = only;
                        if self.discover.only == DiscoverOnly::All {
                            self.discover.prev_show_all = self.discover.show_all;
                        }
                        self.discover.show_all = true;
                        self.discover.sel = 0;
                        self.discover.search = false;
                        self.tab = Tab::Discover;
                        // 发现页的包列表可能还没扫过，先扫一次，扫完会按 only 过滤。
                        if self.discover.items.is_empty() && !self.discover.scanning {
                            self.refresh_discover();
                        }
                        self.clamp_discover_sel();
                        self.status = format!(
                            "出厂停用 {} 个，用户停用 {} 个（已在「发现」页，y 切换看哪一类）",
                            factory.len(),
                            by_user.len()
                        );
                    }
                }
            }
            Msg::PkgData { installed, disabled, third_party, preinstall } => {
                self.all_installed = installed.clone();
                self.all_disabled = disabled.iter().cloned().collect();
                self.third_party = third_party.iter().cloned().collect();
                self.preinstall = preinstall.iter().cloned().collect();
                for p in &preinstall {
                    self.sources.insert(p.clone(), false);
                }
                for p in &third_party {
                    // 从预装 APK 重装回来的包会变成 /data/app 下的「第三方」包，
                    // 但它的出身还是厂商预装，别让来源在这次恢复后翻脸。
                    self.sources.entry(p.clone()).or_insert(true);
                }
                self.save_sources();
                let inst: HashSet<&str> = installed.iter().map(|s| s.as_str()).collect();
                let dis: HashSet<&str> = disabled.iter().map(|s| s.as_str()).collect();
                for item in &mut self.pkgs.items {
                    item.status = if !inst.contains(item.pkg.as_str()) {
                        if item.selected {
                            item.selected = false;
                        }
                        PkgStatus::Missing
                    } else if dis.contains(item.pkg.as_str()) {
                        PkgStatus::Disabled
                    } else {
                        PkgStatus::Enabled
                    };
                }
                self.pkgs.loaded = true;
                let form_set: HashSet<&str> =
                    self.pkgs.items.iter().map(|i| i.pkg.as_str()).collect();
                self.discover.items.retain(|d| !form_set.contains(d.pkg.as_str()));
                let (total, installed, enabled, _) = self.pkgs.counts();
                // 刚做完操作（卸载/安装）时别用它盖掉结果提示。
                if self.tick.saturating_sub(self.status_tick) > 90 {
                    self.status = format!(
                        "表单 {total} 个包：已安装 {installed}，启用中 {enabled}（本机已停用 {} 个包）",
                        disabled.len()
                    );
                }
                self.clamp_pkg_sel();
                self.clamp_discover_sel();
                self.rebuild_userpk();
            }
            Msg::Bulk { pkg, ok, msg } => {
                let (done, total, mut okn, mut fail) = match &self.bulk {
                    Some(b) => (b.done + 1, b.total, b.ok, b.failed),
                    None => (0, 0, 0, 0),
                };
                if ok {
                    okn += 1;
                } else {
                    fail += 1;
                }
                if let Some(b) = &mut self.bulk {
                    b.done = done;
                    b.ok = okn;
                    b.failed = fail;
                }
                let mark = if ok { "✔" } else { "✖" };
                self.log(format!("{mark} {pkg}：{msg}"));
                // 失败时把原因直接摆在状态栏，别只留一个 ✖ 让人去翻日志。
                if ok {
                    self.status = format!("{done}/{total} · {pkg} {mark}");
                    self.status_tick = self.tick;
                } else {
                    let short: String = msg.replace('\n', " ").chars().take(90).collect();
                    self.last_error = Some(format!("{pkg} 失败：{short}"));
                }
            }
            Msg::BulkDone { label } => {
                let (ok, fail) = self
                    .bulk
                    .as_ref()
                    .map(|b| (b.ok, b.failed))
                    .unwrap_or((0, 0));
                self.bulk = None;
                self.reload_journal();
                self.refresh_packages();
                self.auto_export_receipt();
                self.status = format!("{label}完成：成功 {ok}，失败 {fail}");
                self.status_tick = self.tick;
            }
            Msg::PkgAction { pkg, action, ok, msg } => {
                let mark = if ok { "✔" } else { "✖" };
                self.log(format!("{mark} {pkg} · {}：{msg}", action.label()));
                // 单个操作失败时同样把原因留在状态栏（轮询消息会顶掉 status，所以走 last_error）。
                if ok {
                    self.status = format!("{}完成：{pkg}", action.label());
                    self.status_tick = self.tick;
                } else {
                    let short: String = msg.replace('\n', " ").chars().take(90).collect();
                    self.last_error = Some(format!("{pkg} {}失败：{short}", action.label()));
                }
                if action == PkgAction::Uninstall && ok {
                    // 又多了一份备份，下次进「安装 APK」页要重新列目录。
                    self.apktab.loaded = false;
                }
                if let Some(item) = self.pkgs.items.iter_mut().find(|i| i.pkg == pkg) {
                    match action {
                        PkgAction::Disable => item.status = PkgStatus::Disabled,
                        PkgAction::Enable | PkgAction::Restore => {
                            item.status = PkgStatus::Enabled
                        }
                        PkgAction::Uninstall => {
                            item.status = PkgStatus::Missing;
                            item.selected = false;
                        }
                        _ => {}
                    }
                }
                if let Some(item) = self.fg.items.iter_mut().find(|i| i.pkg == pkg) {
                    match action {
                        PkgAction::Disable => item.status = PkgStatus::Disabled,
                        PkgAction::Enable | PkgAction::Restore => {
                            item.status = PkgStatus::Enabled
                        }
                        PkgAction::Uninstall => {
                            item.status = PkgStatus::Missing;
                        }
                        _ => {}
                    }
                }
                if let Some(d) = self.discover.items.iter_mut().find(|d| d.pkg == pkg) {
                    match action {
                        PkgAction::Disable => d.disabled = true,
                        PkgAction::Enable | PkgAction::Restore => d.disabled = false,
                        PkgAction::Uninstall => {
                            self.discover.items.retain(|x| x.pkg != pkg);
                        }
                        _ => {}
                    }
                }
                if let Some(u) = self.userpk.items.iter_mut().find(|u| u.pkg == pkg) {
                    match action {
                        PkgAction::Disable => {
                            u.disabled = true;
                            self.all_disabled.insert(pkg.clone());
                        }
                        PkgAction::Enable | PkgAction::Restore => {
                            u.disabled = false;
                            self.all_disabled.remove(&pkg);
                        }
                        PkgAction::Uninstall => {
                            self.userpk.items.retain(|x| x.pkg != pkg);
                            self.all_installed.retain(|x| x != &pkg);
                        }
                        _ => {}
                    }
                }
                self.status = format!("{pkg} · {}：{msg}", action.label());
                self.reload_journal();
                self.refresh_packages();
                self.auto_export_receipt();
            }
            Msg::Foreground(focus) => {
                self.fg_pending = false;
                self.foreground = focus.clone();
                for item in &mut self.fg.items {
                    item.current = false;
                }
                if let Some((pkg, activity)) = focus {
                    let mut need_meta = true;
                    if let Some(pos) = self.fg.items.iter().position(|i| i.pkg == pkg) {
                        let mut item = self.fg.items.remove(pos);
                        item.activity = activity;
                        item.current = true;
                        need_meta = item.system.is_none();
                        self.fg.items.insert(0, item);
                        self.fg.sel = 0;
                    } else {
                        self.fg.items.insert(
                            0,
                            FgItem {
                                pkg: pkg.clone(),
                                activity,
                                system: None,
                                status: PkgStatus::Unknown,
                                current: true,
                            },
                        );
                        self.fg.sel = 0;
                    }
                    self.fg.items.truncate(30);
                    if need_meta {
                        if let Some(serial) = self.serial.clone() {
                            engine::spawn_fg_meta(
                                self.adb_bin.clone(),
                                serial,
                                pkg,
                                self.tx.clone(),
                            );
                        }
                    }
                }
            }
            Msg::FgMeta { pkg, system, state } => {
                if let Some(item) = self.fg.items.iter_mut().find(|i| i.pkg == pkg) {
                    if let Some(s) = system {
                        item.system = Some(s);
                    }
                    if let Some(st) = state {
                        item.status = if !st.installed {
                            PkgStatus::Missing
                        } else if st.is_disabled() {
                            PkgStatus::Disabled
                        } else {
                            PkgStatus::Enabled
                        };
                    }
                }
            }
            Msg::AdbRestarted(result) => {
                match result {
                    Ok(msg) => {
                        self.log(format!("↻ {msg}"));
                        self.refresh_devices();
                        let still_here = self.serial.as_ref().is_some_and(|s| {
                            self.devices.iter().any(|d| &d.serial == s && d.state == "device")
                        });
                        if still_here {
                            if let Some(serial) = self.serial.clone() {
                                self.select_device(serial);
                            }
                        } else if let Some(dev) =
                            self.devices.iter().find(|d| d.state == "device")
                        {
                            let serial = dev.serial.clone();
                            self.select_device(serial);
                        } else {
                            self.serial = None;
                            self.status = "ADB 已重启，但没有在线设备".to_string();
                        }
                    }
                    Err(e) => {
                        self.log(format!("✖ {e}"));
                        self.status = e;
                    }
                }
            }
            Msg::ApkInfo { path, info } => {
                if let Some(item) = self.apktab.items.iter_mut().find(|i| i.path == path) {
                    if let Some((pkg, label)) = info {
                        item.pkg = Some(pkg);
                        item.label = label;
                    }
                }
            }
            Msg::ApkScanDone => {
                self.apktab.scanning = false;
                if self.tick.saturating_sub(self.status_tick) > 30 {
                    self.status = format!("找到 {} 个本地 APK", self.apktab.items.len());
                }
            }
            Msg::Installed { path, ok, msg } => {
                let name = path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                if ok {
                    self.log(format!("✔ 安装 {name}：{msg}"));
                    self.status = format!("已安装 {name}");
                    self.status_tick = self.tick;
                    // 装完把 APK 收进本机备份目录：以后卸载、回滚都用得上。
                    let pkg = self
                        .apktab
                        .items
                        .iter()
                        .find(|i| i.path == path)
                        .and_then(|i| i.pkg.clone());
                    if let (Some(pkg), Some(serial), Ok(dir)) =
                        (pkg, self.serial.clone(), crate::bundle::apks_dir())
                    {
                        let dir = dir.join(crate::labels::file_safe(&serial));
                        let _ = std::fs::create_dir_all(&dir);
                        // 保留原扩展名：.apks 是分包 zip，改名成 .apk 就再也装不上了。
                        let ext = path
                            .extension()
                            .map(|x| x.to_string_lossy().into_owned())
                            .unwrap_or_else(|| "apk".to_string());
                        let dest = dir.join(format!("{pkg}.{ext}"));
                        if !dest.is_file() {
                            let _ = std::fs::copy(&path, &dest);
                        }
                    }
                    self.install_ok += 1;
                    self.status_tick = self.tick;
                    self.refresh_packages();
                    if self.install_queue.is_empty() {
                        self.scan_apks();
                    }
                } else {
                    let short: String = msg.replace('\n', " ").chars().take(90).collect();
                    self.install_fail += 1;
                    self.last_error = Some(format!("安装 {name} 失败：{short}"));
                }
                if !self.install_queue.is_empty() || self.install_total > 0 {
                    self.next_install();
                }
            }
            Msg::CleanData { serial, seq, items, used_kb, total_kb } => {
                if seq != self.clean_scan_seq || self.serial.as_deref() != Some(serial.as_str()) {
                    return;
                }
                self.clean.scanning = false;
                self.clean.loaded = true;
                self.clean.items = items;
                self.clean.sel = 0;
                self.clean.checked = self
                    .clean
                    .items
                    .iter()
                    .filter(|i| i.kind.default_checked())
                    .map(|i| i.path.clone())
                    .collect();
                if let (Some(u), Some(t)) = (used_kb, total_kb) {
                    self.clean.space = Some((u, t));
                }
                if !self.clean.deleting && !self.clean.trimming {
                    let defaults = self.clean.checked.len();
                    self.status = format!(
                        "清理扫描完成：{} 项（默认勾选 {} 项，其余需手动勾选）",
                        self.clean.items.len(),
                        defaults
                    );
                    self.status_tick = self.tick;
                }
            }
            Msg::CleanTrimmed { serial, ok, msg, space } => {
                self.clean.trimming = false;
                if self.serial.as_deref() != Some(serial.as_str()) {
                    return;
                }
                if let Some(sp) = space {
                    self.clean.space = Some(sp);
                }
                if ok {
                    let first = msg
                        .lines()
                        .map(str::trim)
                        .find(|l| !l.is_empty())
                        .unwrap_or("");
                    let detail: String = if first.is_empty() {
                        "已执行".to_string()
                    } else {
                        first.chars().take(60).collect()
                    };
                    self.log(format!("✔ 清理应用缓存：{msg}"));
                    self.status = format!("清缓存完成：{detail}");
                    self.status_tick = self.tick;
                } else {
                    let short: String = msg.replace('\n', " ").chars().take(90).collect();
                    self.log(format!("✖ 清缓存失败：{msg}"));
                    self.last_error = Some(format!("清缓存失败：{short}"));
                }
            }
            Msg::CleanDeleted { serial, path, ok, msg } => {
                if self.serial.as_deref() != Some(serial.as_str()) {
                    return;
                }
                self.clean.delete_done = self.clean.delete_done.saturating_add(1);
                if ok {
                    self.clean.items.retain(|i| i.path != path);
                    self.clean.checked.remove(&path);
                    self.clamp_clean_sel();
                    self.log(format!("✔ 已删除 {path}"));
                    if self.clean.delete_total > 0 {
                        self.status = format!(
                            "正在删除… {}/{}",
                            self.clean.delete_done, self.clean.delete_total
                        );
                        self.status_tick = self.tick;
                    }
                } else {
                    let short: String = msg.replace('\n', " ").chars().take(90).collect();
                    self.log(format!("✖ 删除失败 {path}：{msg}"));
                    self.last_error = Some(format!("删除 {path} 失败：{short}"));
                }
            }
            Msg::CleanDeleteDone { serial, ok, failed, cancelled, space } => {
                self.clean.deleting = false;
                self.clean.delete_total = 0;
                self.clean.delete_done = 0;
                if self.serial.as_deref() != Some(serial.as_str()) {
                    return;
                }
                if let Some(sp) = space {
                    self.clean.space = Some(sp);
                }
                let summary = if cancelled {
                    format!("清理已停止：成功 {ok}，失败 {failed}")
                } else {
                    format!("清理完成：成功 {ok}，失败 {failed}")
                };
                self.log(format!("—— {summary}"));
                self.status = summary.clone();
                self.status_tick = self.tick;
                if failed > 0 {
                    self.last_error = Some(format!("{summary}；失败原因见日志"));
                }
            }
            Msg::Error(e) => {
                self.log(format!("错误：{e}"));
                self.status = e;
            }
        }
    }

    fn apply_status(&mut self, output: &str) -> bool {
        let parsed = output
            .lines()
            .rev()
            .find(|l| l.trim_start().starts_with('{'))
            .and_then(|l| serde_json::from_str::<serde_json::Value>(l).ok());
        let Some(v) = parsed else {
            self.status = "状态 JSON 解析失败（看流程页输出）".to_string();
            return false;
        };
        let info = &v["info"];
        self.info = Some(DeviceInfo {
            model: info["model"].as_str().unwrap_or("?").to_string(),
            brand: info["brand"].as_str().unwrap_or("").to_string(),
            android: info["android"].as_str().unwrap_or("?").to_string(),
            recipe: v["recipe"].as_str().map(str::to_string),
            recipe_ok: v["recipe_ok"].as_bool().unwrap_or(false),
            backup: v["backup"].as_str().map(str::to_string),
            dev: v["dev"].as_bool().unwrap_or(false),
            ads: v["ads"].as_array().map(|a| a.len()).unwrap_or(0),
            ads_suspended: v["ads"]
                .as_array()
                .map(|a| a.iter().filter(|x| x["suspended"] == true).count())
                .unwrap_or(0),
        });
        if let Some(i) = &self.info {
            self.log(format!(
                "设备：{} {} · Android {} · 脚本 {}",
                i.brand,
                i.model,
                i.android,
                i.recipe.clone().unwrap_or_else(|| "无".to_string())
            ));
        }
        true
    }

    fn clamp_pkg_sel(&mut self) {
        let n = self.pkgs.view_len();
        if n == 0 {
            self.pkgs.sel = 0;
        } else if self.pkgs.sel >= n {
            self.pkgs.sel = n - 1;
        }
    }

    fn clamp_discover_sel(&mut self) {
        let n = self.discover.view_len();
        if n == 0 {
            self.discover.sel = 0;
        } else if self.discover.sel >= n {
            self.discover.sel = n - 1;
        }
    }

    fn on_key(&mut self, key: KeyEvent) {
        self.shift_held = key.modifiers.contains(KeyModifiers::SHIFT);
        self.last_error = None;
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            self.request_quit();
            return;
        }
        if let Some(modal) = self.modal.take() {
            self.modal = self.handle_modal(modal, key);
            return;
        }
        if self.tab == Tab::Discover && self.discover.search {
            self.discover_search_key(key.code);
            return;
        }
        if self.tab == Tab::UserPkgs && self.userpk.search {
            self.userpk_search_key(key.code);
            return;
        }
        if self.tab == Tab::Apk && self.apktab.search {
            self.apk_search_key(key.code);
            return;
        }
        match key.code {
            KeyCode::Tab => self.goto(self.tab.next()),
            KeyCode::BackTab => self.goto(self.tab.prev()),
            KeyCode::Char('1') => self.goto(Tab::Flow),
            KeyCode::Char('2') => self.goto(Tab::Foreground),
            KeyCode::Char('3') => self.goto(Tab::Packages),
            KeyCode::Char('4') => self.goto(Tab::Discover),
            KeyCode::Char('5') => self.goto(Tab::UserPkgs),
            KeyCode::Char('6') => self.goto(Tab::Apk),
            KeyCode::Char('7') => self.goto(Tab::Clean),
            KeyCode::Char('8') => self.goto(Tab::Journal),
            KeyCode::Char('q') => self.request_quit(),
            KeyCode::Char('?') => self.modal = Some(Modal::Help),
            KeyCode::F(5) => self.restart_adb(),
            KeyCode::Esc => {
                self.stop_current("已中止当前任务（手机上的改动不会自动回滚）")
            }
            KeyCode::Char('D') => {
                self.refresh_devices();
                self.modal = Some(Modal::Devices);
            }
            _ => match self.tab {
                Tab::Flow => self.flow_key(key.code),
                Tab::Foreground => self.fg_key(key.code),
                Tab::Packages => self.pkg_key(key.code),
                Tab::Journal => self.journal_key(key.code),
                Tab::Apk => self.apk_key(key.code),
                Tab::Clean => self.clean_key(key.code),
                Tab::Discover => self.discover_key(key.code),
                Tab::UserPkgs => self.userpk_key(key.code),
            },
        }
    }

    /// Esc / 退出时停掉正在跑的东西：先杀子进程，批量则置取消标志。
    fn stop_current(&mut self, reason: &str) {
        if let Some(running) = &self.running {
            running.kill();
            if matches!(self.active_kind, Some(JobKind::Flow(_))) {
                self.flow_stopped = Some(reason.to_string());
            } else {
                self.log(format!("—— {reason}"));
            }
            self.status = reason.to_string();
        } else if self.bulk.is_some() {
            self.bulk_cancel.store(true, Ordering::Relaxed);
            self.status = "已请求停止批量操作（当前这一条会先跑完）".to_string();
            self.log("—— 已请求停止批量操作");
        } else if self.clean.deleting {
            self.clean_cancel.store(true, Ordering::Relaxed);
            self.status = "已请求停止清理（当前这一项会先跑完）".to_string();
            self.log("—— 已请求停止清理");
        } else if self.clean.trimming {
            self.status = "清缓存命令无法中途取消，请等它结束".to_string();
        }
    }

    fn goto(&mut self, tab: Tab) {
        self.tab = tab;
        if tab == Tab::Foreground && self.fg.items.is_empty() {
            if let Some(serial) = self.serial.clone() {
                if !self.fg_pending {
                    self.fg_pending = true;
                    engine::spawn_foreground(self.adb_bin.clone(), serial, self.tx.clone());
                }
            }
        }
        if tab == Tab::UserPkgs && !self.userpk.loaded && !self.busy() {
            if self.serial.is_some() {
                self.refresh_packages();
            } else {
                self.status = "先选设备".to_string();
            }
        }
        if tab == Tab::Apk && !self.apktab.loaded && !self.apktab.scanning {
            self.scan_apks();
        }
        if tab == Tab::Discover && !self.discover.loaded && !self.discover.scanning {
            if self.serial.is_some() {
                self.refresh_discover();
            } else {
                self.status = "先选设备".to_string();
            }
        }
        if tab == Tab::Clean && !self.clean.loaded && !self.clean.scanning {
            if self.serial.is_none() {
                self.status = "先选设备".to_string();
            } else if self.busy() {
                self.status = "有任务在跑，等它结束再扫描清理项".to_string();
            } else {
                self.clean_scan();
            }
        }
    }

    fn restart_adb(&mut self) {
        if self.busy() {
            self.status = "有任务在跑，等它结束再刷新".to_string();
            return;
        }
        self.status = "正在重启 adb（kill-server → start-server）…".to_string();
        self.log("↻ 刷新：adb kill-server / start-server");
        engine::spawn_adb_restart(self.adb_bin.clone(), self.tx.clone());
    }

    fn fg_key(&mut self, code: KeyCode) {
        match code {
            KeyCode::Up | KeyCode::Char('k') => {
                self.fg.sel = self.fg.sel.saturating_sub(1);
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if self.fg.sel + 1 < self.fg.items.len() {
                    self.fg.sel += 1;
                }
            }
            KeyCode::Enter | KeyCode::Char('o') => self.open_fg_action(),
            KeyCode::Char('d') => {
                let Some(item) = self.fg.items.get(self.fg.sel) else {
                    return;
                };
                match item.status {
                    PkgStatus::Disabled => {
                        self.status = format!("{} 已经停用", item.pkg);
                        return;
                    }
                    PkgStatus::Missing => {
                        self.status = format!("{} 未安装", item.pkg);
                        return;
                    }
                    _ => {}
                }
                let pkg = item.pkg.clone();
                self.ask_pkg_action(pkg, PkgAction::Disable, "前台");
            }
            KeyCode::Char('u') => {
                let (pkg, cached) = match self.fg.items.get(self.fg.sel) {
                    Some(item) => (item.pkg.clone(), item.system),
                    None => return,
                };
                let system = match cached {
                    Some(v) => v,
                    None => match self.serial.clone() {
                        Some(serial) => {
                            let v = adb::is_system_package(&self.adb_bin, &serial, &pkg)
                                .unwrap_or(false);
                            if let Some(it) = self.fg.items.get_mut(self.fg.sel) {
                                it.system = Some(v);
                            }
                            v
                        }
                        None => {
                            self.status = "先选设备".to_string();
                            return;
                        }
                    },
                };
                if system {
                    self.status =
                        "系统应用建议按 d 停用；确要卸载请用 o 打开操作菜单".to_string();
                    return;
                }
                self.ask_pkg_action(pkg, PkgAction::Uninstall, "前台");
            }
            KeyCode::Char('r') => {
                if let Some(serial) = self.serial.clone() {
                    self.status = "正在读取前台应用…".to_string();
                    engine::spawn_foreground(self.adb_bin.clone(), serial, self.tx.clone());
                }
            }
            _ => {}
        }
    }

    fn open_fg_action(&mut self) {
        if self.busy() {
            self.status = "有任务在跑，等它结束".to_string();
            return;
        }
        let (pkg, status, cached_system, note) = match self.fg.items.get(self.fg.sel) {
            Some(item) => (
                item.pkg.clone(),
                item.status,
                item.system,
                item.activity.clone(),
            ),
            None => return,
        };
        let Some(serial) = self.serial.clone() else {
            self.status = "先选设备".to_string();
            return;
        };
        let system = match cached_system {
            Some(v) => v,
            None => {
                let v = adb::is_system_package(&self.adb_bin, &serial, &pkg).unwrap_or(false);
                if let Some(it) = self.fg.items.get_mut(self.fg.sel) {
                    it.system = Some(v);
                }
                v
            }
        };
        self.modal =
            Some(Modal::Actions { pkg, note, system, status, sel: 0, stage: "前台" });
    }

    fn refresh_devices(&mut self) {
        match adb::list_devices(&self.adb_bin) {
            Ok(ds) => {
                self.devices = ds;
                if self.device_sel >= self.devices.len() {
                    self.device_sel = 0;
                }
                self.status = format!("{} 台设备", self.devices.len());
            }
            Err(e) => self.status = format!("adb 不可用：{e}"),
        }
    }

    fn flow_key(&mut self, code: KeyCode) {
        match code {
            KeyCode::Up | KeyCode::Char('k') => {
                self.flow.sel = self.flow.sel.saturating_sub(1);
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if self.flow.sel + 1 < self.flow.steps.len() {
                    self.flow.sel += 1;
                }
            }
            KeyCode::Enter => {
                let force = self.shift_held;
                self.ask_flow(self.flow.sel, force)
            }
            KeyCode::Char('F') => self.ask_chain(self.flow.sel),
            KeyCode::Char('p') => {
                self.modal = Some(Modal::Input {
                    title: "channels.tsv 路径（chan-off 用）".to_string(),
                    value: self.flow.chan_path.clone(),
                    target: InputTarget::ChanPath,
                });
            }
            KeyCode::PageUp => self.flow.scroll_back = self.flow.scroll_back.saturating_add(10),
            KeyCode::PageDown => {
                self.flow.scroll_back = self.flow.scroll_back.saturating_sub(10)
            }
            KeyCode::Home => self.flow.scroll_back = self.flow.log.len(),
            KeyCode::End => self.flow.scroll_back = 0,
            KeyCode::Char('c') => {
                self.flow.log.clear();
                self.flow.scroll_back = 0;
            }
            KeyCode::Char('s') => self.refresh_status(),
            _ => {}
        }
    }

    fn pkg_key(&mut self, code: KeyCode) {
        match code {
            KeyCode::Up | KeyCode::Char('k') => self.move_pkg(-1),
            KeyCode::Down | KeyCode::Char('j') => self.move_pkg(1),
            KeyCode::Char(' ') => {
                if let Some(&idx) = self.pkgs.visible().get(self.pkgs.sel) {
                    let item = &mut self.pkgs.items[idx];
                    if item.status != PkgStatus::Missing {
                        item.selected = !item.selected;
                    }
                }
            }
            KeyCode::Char('a') => {
                for &idx in &self.pkgs.visible() {
                    if self.pkgs.items[idx].status == PkgStatus::Enabled {
                        self.pkgs.items[idx].selected = true;
                    }
                }
                self.status = "已选中可见范围内所有「启用中」的包".to_string();
            }
            KeyCode::Char('n') => {
                for item in &mut self.pkgs.items {
                    item.selected = false;
                }
                self.status = "已清空选择".to_string();
            }
            KeyCode::Char('f') => {
                self.pkgs.filter = self.pkgs.filter.next();
                self.pkgs.sel = 0;
                self.status = format!("筛选：{}", self.pkgs.filter.label());
            }
            KeyCode::Char('d') => self.ask_bulk(BulkAction::Disable),
            KeyCode::Char('e') => self.ask_bulk(BulkAction::Enable),
            KeyCode::Char('o') | KeyCode::Enter => self.open_selected_action(),
            KeyCode::Char('G') => self.open_google_menu(),
            KeyCode::Char('r') => self.refresh_packages(),
            KeyCode::Char('t') => self.refresh_factory(true),
            KeyCode::Char('l') => {
                self.modal = Some(Modal::Input {
                    title: "载入表单文件（一行一个包名）".to_string(),
                    value: String::new(),
                    target: InputTarget::FormPath,
                });
            }
            _ => {}
        }
    }

    fn move_discover(&mut self, delta: isize) {
        let n = self.discover.view_len() as isize;
        if n == 0 {
            self.discover.sel = 0;
            return;
        }
        let mut s = self.discover.sel.min(n as usize - 1) as isize + delta;
        s = s.max(0).min(n - 1);
        self.discover.sel = s as usize;
    }

    /// 用最新的「已安装 / 第三方 / 已停用」三个集合重建「用户包」页。
    fn rebuild_userpk(&mut self) {
        let mut rows: Vec<UserPkg> = self
            .all_installed
            .iter()
            .filter_map(|p| {
                // 系统应用（SystemUI、设置之类）不属于「用户包」，直接不列。
                if self.preinstall.contains(p) {
                    Some(UserPkg {
                        pkg: p.clone(),
                        manual: false,
                        disabled: self.all_disabled.contains(p),
                        missing: false,
                        source_known: true,
                    })
                } else if self.third_party.contains(p) {
                    // 用缓存里的出身：预装包被卸载再装回来后仍算「厂商预装」。
                    Some(UserPkg {
                        pkg: p.clone(),
                        manual: self.sources.get(p).copied().unwrap_or(true),
                        disabled: self.all_disabled.contains(p),
                        missing: false,
                        source_known: true,
                    })
                } else {
                    None
                }
            })
            .collect();
        // 记录里卸载过、机器上已经没了的包也列出来，不然卸载完就没地方点「恢复」了。
        let installed: std::collections::HashSet<&str> =
            self.all_installed.iter().map(|p| p.as_str()).collect();
        let mut gone: Vec<String> = self
            .journal
            .entries
            .iter()
            .filter(|e| e.ok && e.action.starts_with("uninstall"))
            .filter(|e| !installed.contains(e.pkg.as_str()))
            .filter(|e| !rows.iter().any(|r| r.pkg == e.pkg))
            .map(|e| e.pkg.clone())
            .collect();
        gone.sort();
        gone.dedup();
        for pkg in gone {
            let manual = self.sources.get(&pkg).copied().unwrap_or(true);
            let source_known = self.sources.contains_key(&pkg);
            rows.push(UserPkg {
                pkg,
                manual,
                disabled: false,
                missing: true,
                source_known,
            });
        }
        rows.sort_by(|a, b| a.pkg.cmp(&b.pkg));
        self.userpk.items = rows;
        self.userpk.loaded = true;
        let n = self.userpk.visible().len();
        if n == 0 {
            self.userpk.sel = 0;
        } else if self.userpk.sel >= n {
            self.userpk.sel = n - 1;
        }
    }

    /// `~/.local/state/aac-tui/sources-<序列号>.tsv`：包名 → manual / preinstall。
    /// 卸载掉的包查不到了，靠这份缓存把「来源」标对（不然会一律显示成厂商预装）。
    fn sources_file(&self) -> Option<std::path::PathBuf> {
        let serial = self.serial.as_deref()?;
        let dir = bundle::state_dir().ok()?;
        Some(dir.join(format!("sources-{}.tsv", crate::labels::file_safe(serial))))
    }

    pub fn load_sources(&mut self) {
        let Some(path) = self.sources_file() else { return };
        let Ok(text) = std::fs::read_to_string(&path) else { return };
        for line in text.lines() {
            let mut it = line.split('\t');
            let (Some(pkg), Some(kind)) = (it.next(), it.next()) else { continue };
            if pkg.is_empty() {
                continue;
            }
            self.sources.insert(pkg.to_string(), kind.trim() == "manual");
        }
    }

    fn save_sources(&self) {
        let Some(path) = self.sources_file() else { return };
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let mut keys: Vec<(&String, &bool)> = self.sources.iter().collect();
        keys.sort();
        let mut text = String::new();
        for (pkg, manual) in keys {
            text.push_str(pkg);
            text.push('\t');
            text.push_str(if *manual { "manual" } else { "preinstall" });
            text.push('\n');
        }
        let _ = std::fs::write(&path, text);
    }

    fn move_userpk(&mut self, delta: i32) {
        let n = self.userpk.visible().len();
        if n == 0 {
            self.userpk.sel = 0;
            return;
        }
        let cur = self.userpk.sel.min(n - 1) as i32;
        self.userpk.sel = (cur + delta).clamp(0, n as i32 - 1) as usize;
    }

    fn userpk_key(&mut self, code: KeyCode) {
        match code {
            KeyCode::Up | KeyCode::Char('k') => self.move_userpk(-1),
            KeyCode::Down | KeyCode::Char('j') => self.move_userpk(1),
            KeyCode::PageUp => self.move_userpk(-10),
            KeyCode::PageDown => self.move_userpk(10),
            KeyCode::Home => {
                self.userpk.sel = 0;
            }
            KeyCode::End => {
                self.userpk.sel = self.userpk.visible().len().saturating_sub(1);
            }
            KeyCode::Char('y') => {
                self.userpk.only = self.userpk.only.toggle();
                self.userpk.sel = 0;
                let (pre, man, _) = self.userpk.counts();
                self.status = format!(
                    "只看{}（厂商预装 {pre} 个，手动安装 {man} 个）",
                    self.userpk.only.label()
                );
            }
            KeyCode::Char('/') => {
                self.userpk.search = true;
                self.userpk.sel = 0;
                self.status = "输入包名子串，Enter 确认，Esc 退出搜索".to_string();
            }
            KeyCode::Char('d') => self.userpk_quick(PkgAction::Disable),
            KeyCode::Char('e') => self.userpk_quick(PkgAction::Enable),
            KeyCode::Char('o') | KeyCode::Enter => self.open_userpk_action(),
            KeyCode::Char('r') => {
                self.status = "重读本机包列表…".to_string();
                self.refresh_packages();
            }
            KeyCode::Char('q') => {}
            _ => {}
        }
    }

    fn userpk_search_key(&mut self, code: KeyCode) {
        match code {
            KeyCode::Esc => {
                self.userpk.search = false;
                self.status = "搜索已关闭".to_string();
            }
            KeyCode::Enter => {
                self.userpk.search = false;
                self.status = format!(
                    "筛选：{}",
                    if self.userpk.query.is_empty() { "无" } else { &self.userpk.query }
                );
            }
            KeyCode::Backspace => {
                self.userpk.query.pop();
                self.userpk.sel = 0;
            }
            KeyCode::Up => self.move_userpk(-1),
            KeyCode::Down => self.move_userpk(1),
            KeyCode::Char(c) if !c.is_control() => {
                self.userpk.query.push(c);
                self.userpk.sel = 0;
            }
            _ => {}
        }
    }

    /// 「安装 APK」页要看的目录：本机备份目录、下载、桌面。
    fn apks_dirs(&self) -> Vec<(PathBuf, &'static str)> {
        let mut out: Vec<(PathBuf, &'static str)> = Vec::new();
        if let (Some(serial), Ok(dir)) = (&self.serial, crate::bundle::apks_dir()) {
            out.push((dir.join(crate::labels::file_safe(serial)), "备份"));
        }
        if let Ok(dir) = crate::bundle::batch_dir() {
            out.push((dir, "批量"));
        }
        if let Ok(home) = crate::bundle::home() {
            out.push((home.join("Downloads"), "下载"));
            out.push((home.join("桌面"), "桌面"));
        }
        out
    }

    /// 列目录 + 后台认包名（读 APK 清单，不装不跑）。
    pub fn scan_apks(&mut self) {
        let mut items: Vec<LocalApk> = Vec::new();
        let mut seen: HashSet<PathBuf> = HashSet::new();
        for (dir, source) in self.apks_dirs() {
            if source == "批量" {
                // 第一次进来把目录建出来，省得用户自己找路径。
                let _ = std::fs::create_dir_all(&dir);
            }
            let Ok(rd) = std::fs::read_dir(&dir) else {
                continue;
            };
            let mut files: Vec<(PathBuf, u64, std::time::SystemTime)> = rd
                .flatten()
                .filter_map(|e| {
                    let path = e.path();
                    let ext = path
                        .extension()
                        .map(|x| x.to_string_lossy().to_ascii_lowercase())
                        .unwrap_or_default();
                    if !matches!(ext.as_str(), "apk" | "apks" | "xapk" | "apkm") {
                        return None;
                    }
                    let md = e.metadata().ok()?;
                    let mtime = md.modified().ok()?;
                    Some((path, md.len(), mtime))
                })
                .collect();
            files.sort_by(|a, b| b.2.cmp(&a.2));
            for (path, size, _) in files.into_iter().take(200) {
                if !seen.insert(path.clone()) {
                    continue;
                }
                let name = path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                items.push(LocalApk { path, name, source, pkg: None, label: None, size });
            }
        }
        let paths: Vec<PathBuf> = items.iter().map(|i| i.path.clone()).collect();
        self.apktab.items = items;
        self.apktab.sel = 0;
        self.apktab.loaded = true;
        if paths.is_empty() {
            self.apktab.scanning = false;
            self.status = "本地没找到 APK（备份目录、~/Downloads、~/桌面 都是空的）".to_string();
        } else {
            self.apktab.scanning = true;
            if self.tick.saturating_sub(self.status_tick) > 30 {
                self.status = format!("找到 {} 个本地 APK，正在读包名…", paths.len());
            }
            engine::spawn_apk_scan(paths, self.tx.clone());
        }
    }

    fn move_apk(&mut self, delta: isize) {
        let len = self.apktab.visible().len();
        if len == 0 {
            return;
        }
        let cur = self.apktab.sel as isize;
        self.apktab.sel = (cur + delta).clamp(0, len as isize - 1) as usize;
    }

    fn apk_key(&mut self, code: KeyCode) {
        match code {
            KeyCode::Up | KeyCode::Char('k') => self.move_apk(-1),
            KeyCode::Down | KeyCode::Char('j') => self.move_apk(1),
            KeyCode::PageUp => self.move_apk(-10),
            KeyCode::PageDown => self.move_apk(10),
            KeyCode::Home => self.apktab.sel = 0,
            KeyCode::End => self.apktab.sel = self.apktab.visible().len().saturating_sub(1),
            KeyCode::Enter => {
                if let Some(item) = self.apktab.current() {
                    let path = item.path.clone();
                    self.install_apk(path);
                }
            }
            KeyCode::Char('/') => {
                self.apktab.search = true;
                self.apktab.sel = 0;
                self.status = "输入文件名或包名片段，Enter 确认，Esc 退出搜索".to_string();
            }
            KeyCode::Char('r') => {
                self.apktab.loaded = false;
                self.scan_apks();
            }
            KeyCode::Char('a') => self.install_all(),
            _ => {}
        }
    }

    /// 把当前列出来的（搜索结果也算）全部装一遍，装完一个自动下一个。
    fn install_all(&mut self) {
        let paths: Vec<PathBuf> = self
            .apktab
            .visible()
            .iter()
            .filter_map(|&i| self.apktab.items.get(i).map(|it| it.path.clone()))
            .collect();
        if paths.is_empty() {
            self.status = "没有可装的 APK".to_string();
            return;
        }
        if self.busy() {
            self.status = "有任务在跑，等它结束".to_string();
            return;
        }
        self.install_ok = 0;
        self.install_fail = 0;
        self.install_total = paths.len();
        self.install_queue = paths;
        self.status = format!("批量安装：共 {} 个", self.install_queue.len());
        self.status_tick = self.tick;
        self.next_install();
    }

    fn next_install(&mut self) {
        if self.install_queue.is_empty() {
            if self.install_total > 0 {
                let (ok, fail) = (self.install_ok, self.install_fail);
                self.status = format!("批量安装结束：成功 {ok}，失败 {fail}");
                self.status_tick = self.tick;
                self.log(format!("批量安装结束：成功 {ok}，失败 {fail}"));
                if fail > 0 {
                    // 汇总 + 最后一条失败原因，一起挂在状态栏（按任意键清掉）。
                    self.last_error = Some(format!(
                        "批量安装结束：成功 {ok}，失败 {fail}；失败原因见日志（{fail} 条）"
                    ));
                }
                self.install_total = 0;
            }
            return;
        }
        let path = self.install_queue.remove(0);
        let left = self.install_queue.len();
        self.log(format!(
            "▶ 安装 {}（还剩 {} 个排队）",
            path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
            left
        ));
        self.install_apk(path);
    }

    fn apk_search_key(&mut self, code: KeyCode) {
        match code {
            KeyCode::Esc => {
                self.apktab.search = false;
                self.status = "搜索已关闭".to_string();
            }
            KeyCode::Enter => {
                self.apktab.search = false;
                self.status = format!(
                    "筛选：{}",
                    if self.apktab.query.is_empty() { "无" } else { &self.apktab.query }
                );
            }
            KeyCode::Backspace => {
                self.apktab.query.pop();
                self.apktab.sel = 0;
            }
            KeyCode::Up => self.move_apk(-1),
            KeyCode::Down => self.move_apk(1),
            KeyCode::Char(c) if !c.is_control() => {
                self.apktab.query.push(c);
                self.apktab.sel = 0;
            }
            _ => {}
        }
    }

    fn install_apk(&mut self, path: PathBuf) {
        let Some(serial) = self.serial.clone() else {
            self.status = "先选设备".to_string();
            return;
        };
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        self.log(format!("▶ 安装 {name}"));
        self.status = format!("安装中… {name}");
        engine::spawn_install(self.adb_bin.clone(), serial, path, self.tx.clone());
    }

    fn clean_scan(&mut self) {
        let Some(serial) = self.serial.clone() else {
            self.status = "先选设备".to_string();
            return;
        };
        if self.clean.scanning || self.busy() {
            self.status = "有任务在跑，等它结束再扫描清理项".to_string();
            return;
        }
        self.clean_scan_seq = self.clean_scan_seq.wrapping_add(1);
        let seq = self.clean_scan_seq;
        self.clean.scanning = true;
        self.status = "正在扫描可清理的项目…".to_string();
        self.status_tick = self.tick;
        engine::spawn_clean_scan(self.adb_bin.clone(), serial, seq, self.tx.clone());
    }

    fn clamp_clean_sel(&mut self) {
        let n = self.clean.items.len();
        if n == 0 {
            self.clean.sel = 0;
        } else if self.clean.sel >= n {
            self.clean.sel = n - 1;
        }
    }

    fn move_clean(&mut self, delta: isize) {
        let n = self.clean.items.len();
        if n == 0 {
            return;
        }
        let cur = self.clean.sel as isize;
        self.clean.sel = (cur + delta).clamp(0, n as isize - 1) as usize;
    }

    fn selected_clean_paths(&self) -> Vec<String> {
        self.clean
            .items
            .iter()
            .filter(|i| self.clean.checked.contains(&i.path))
            .map(|i| i.path.clone())
            .collect()
    }

    fn clean_key(&mut self, code: KeyCode) {
        if self.clean.deleting || self.clean.trimming {
            self.status = "清理进行中，等它结束（Esc 可请求停止）".to_string();
            self.status_tick = self.tick;
            return;
        }
        match code {
            KeyCode::Up | KeyCode::Char('k') => self.move_clean(-1),
            KeyCode::Down | KeyCode::Char('j') => self.move_clean(1),
            KeyCode::PageUp => self.move_clean(-10),
            KeyCode::PageDown => self.move_clean(10),
            KeyCode::Home => self.clean.sel = 0,
            KeyCode::End => {
                self.clean.sel = self.clean.items.len().saturating_sub(1);
            }
            KeyCode::Enter | KeyCode::Char(' ') => {
                if let Some(item) = self.clean.items.get(self.clean.sel) {
                    let path = item.path.clone();
                    if !self.clean.checked.remove(&path) {
                        self.clean.checked.insert(path);
                    }
                }
            }
            KeyCode::Char('a') => {
                if self.clean.items.is_empty() {
                    return;
                }
                if self.clean.items.iter().all(|i| self.clean.checked.contains(&i.path)) {
                    self.clean.checked.clear();
                    self.status = "已取消全选".to_string();
                } else {
                    self.clean.checked =
                        self.clean.items.iter().map(|i| i.path.clone()).collect();
                    self.status = format!("已全选 {} 项", self.clean.items.len());
                }
                self.status_tick = self.tick;
            }
            KeyCode::Char('d') => self.ask_clean_delete(),
            KeyCode::Char('c') => self.ask_clean_trim(),
            KeyCode::Char('r') => self.clean_scan(),
            _ => {}
        }
    }

    fn ask_clean_trim(&mut self) {
        let Some(serial) = self.serial.clone() else {
            self.status = "先选设备".to_string();
            return;
        };
        if self.busy() {
            self.status = "有任务在跑，等它结束".to_string();
            return;
        }
        let lines = vec![
            format!("设备：{serial}"),
            "执行：pm trim-caches（系统清理各应用的临时缓存）".to_string(),
            "只清缓存，不动应用数据；应用下次打开会重建缓存。".to_string(),
        ];
        self.modal = Some(Modal::Confirm {
            title: "清理应用缓存？".to_string(),
            lines,
            action: ConfirmAction::CleanTrim,
        });
    }

    fn ask_clean_delete(&mut self) {
        if self.busy() {
            self.status = "有任务在跑，等它结束".to_string();
            return;
        }
        let paths = self.selected_clean_paths();
        if paths.is_empty() {
            self.status = "先用空格勾选要删除的项目".to_string();
            return;
        }
        let total: u64 = self
            .clean
            .items
            .iter()
            .filter(|i| self.clean.checked.contains(&i.path))
            .map(|i| i.size_kb.unwrap_or(0))
            .sum();
        let mut lines = vec!["将删除以下项目（删除后不可恢复）：".to_string()];
        for p in paths.iter().take(8) {
            lines.push(format!("  {p}"));
        }
        if paths.len() > 8 {
            lines.push(format!("  …等共 {} 项", paths.len()));
        }
        lines.push(format!("合计大小：{}", fmt_space(total)));
        lines.push("按 y 确认删除，Esc 取消。".to_string());
        self.modal = Some(Modal::Confirm {
            title: format!("删除 {} 个清理项？", paths.len()),
            lines,
            action: ConfirmAction::CleanDelete(paths),
        });
    }

    fn start_clean_delete(&mut self, paths: Vec<String>) {
        let Some(serial) = self.serial.clone() else {
            self.status = "先选设备".to_string();
            return;
        };
        if self.busy() || paths.is_empty() {
            return;
        }
        // 丢弃可能还在跑的旧扫描结果，免得删除完成后旧列表又把它加回来。
        self.clean_scan_seq = self.clean_scan_seq.wrapping_add(1);
        self.clean.scanning = false;
        self.clean_cancel.store(false, Ordering::Relaxed);
        self.clean.deleting = true;
        self.clean.delete_total = paths.len();
        self.clean.delete_done = 0;
        self.log(format!("▶ 删除 {} 个清理项", paths.len()));
        self.status = format!("正在删除清理项… 0/{}", paths.len());
        self.status_tick = self.tick;
        engine::spawn_clean_delete(
            self.adb_bin.clone(),
            serial,
            paths,
            self.clean_cancel.clone(),
            self.tx.clone(),
        );
    }

    fn start_clean_trim(&mut self) {
        let Some(serial) = self.serial.clone() else {
            self.status = "先选设备".to_string();
            return;
        };
        if self.busy() {
            return;
        }
        self.clean_scan_seq = self.clean_scan_seq.wrapping_add(1);
        self.clean.scanning = false;
        self.clean.trimming = true;
        self.log("▶ 清理应用缓存（pm trim-caches）");
        self.status = "正在清理应用缓存…".to_string();
        self.status_tick = self.tick;
        engine::spawn_clean_trim(self.adb_bin.clone(), serial, self.tx.clone());
    }

    fn userpk_quick(&mut self, action: PkgAction) {
        let Some(&idx) = self.userpk.visible().get(self.userpk.sel) else {
            return;
        };
        let item = &self.userpk.items[idx];
        let pkg = item.pkg.clone();
        if item.missing {
            self.status = format!("{pkg} 现在没装，用 o 菜单里的「恢复」");
            return;
        }
        let wanted = match action {
            PkgAction::Disable => !item.disabled,
            _ => item.disabled,
        };
        if !wanted {
            self.status = format!(
                "{pkg} {}",
                if action == PkgAction::Disable {
                    "已经是停用状态"
                } else {
                    "当前不是停用状态"
                }
            );
            return;
        }
        self.ask_pkg_action(pkg, action, "用户包");
    }

    fn open_userpk_action(&mut self) {
        if self.busy() {
            self.status = "有任务在跑，等它结束".to_string();
            return;
        }
        let Some(&idx) = self.userpk.visible().get(self.userpk.sel) else {
            return;
        };
        let item = &self.userpk.items[idx];
        let pkg = item.pkg.clone();
        let manual = item.manual;
        let status = if item.missing {
            PkgStatus::Missing
        } else if item.disabled {
            PkgStatus::Disabled
        } else {
            PkgStatus::Enabled
        };
        self.modal = Some(Modal::Actions {
            pkg,
            note: if item.missing {
                if !item.source_known {
                    "已卸载 · 来源未知".to_string()
                } else if manual {
                    "手动安装 · 已卸载".to_string()
                } else {
                    "厂商预装 · 已卸载".to_string()
                }
            } else if manual {
                "手动安装".to_string()
            } else {
                "厂商预装".to_string()
            },
            system: !manual,
            status,
            sel: 0,
            stage: "用户包",
        });
    }

    fn discover_key(&mut self, code: KeyCode) {
        match code {
            KeyCode::Up | KeyCode::Char('k') => self.move_discover(-1),
            KeyCode::Down | KeyCode::Char('j') => self.move_discover(1),
            KeyCode::Char('/') => {
                self.discover.search = true;
                self.discover.sel = 0;
                self.status = "输入包名子串，Enter 确认，Esc 退出搜索".to_string();
            }
            KeyCode::Esc => {
                if !self.discover.query.is_empty() {
                    self.discover.query.clear();
                    self.discover.sel = 0;
                    self.status = "已清空搜索".to_string();
                } else if self.discover.only != DiscoverOnly::All {
                    // 退出「只看某一类」，回到原来那个「可疑包列表」。
                    self.discover.only = DiscoverOnly::All;
                    self.discover.show_all = self.discover.prev_show_all;
                    self.discover.sel = 0;
                    self.status = if self.discover.show_all {
                        "已回到全部表外包".to_string()
                    } else {
                        format!(
                            "已回到可疑包列表（命中关键词 {} 个）",
                            self.discover.candidate_count()
                        )
                    };
                } else if self.discover.show_all {
                    self.discover.show_all = false;
                    self.discover.sel = 0;
                    self.status = format!(
                        "已回到可疑包列表（命中关键词 {} 个）",
                        self.discover.candidate_count()
                    );
                } else {
                    self.status = "没有搜索条件".to_string();
                }
            }
            KeyCode::Char('x') => {
                self.discover.show_all = !self.discover.show_all;
                self.discover.sel = 0;
                self.status = if self.discover.show_all {
                    "显示全部表单外包".to_string()
                } else {
                    "只显示关键词候选".to_string()
                };
            }
            KeyCode::Char('y') => {
                let d = &mut self.discover;
                if d.factory.is_empty() && d.by_user.is_empty() {
                    self.status = "还没检测过停用的包：按 t 检测一次".to_string();
                } else {
                    d.only = match d.only {
                        DiscoverOnly::All => DiscoverOnly::Factory,
                        DiscoverOnly::Factory => DiscoverOnly::User,
                        DiscoverOnly::User => DiscoverOnly::All,
                    };
                    d.sel = 0;
                    if d.only == DiscoverOnly::All {
                        d.show_all = d.prev_show_all;
                    }
                    self.status = match d.only {
                        DiscoverOnly::All if d.show_all => "显示全部表外包".to_string(),
                        DiscoverOnly::All => format!(
                            "回到可疑包列表（命中关键词 {} 个）",
                            d.candidate_count()
                        ),
                        DiscoverOnly::Factory => {
                            format!("只看出厂停用的包（{} 个）", d.factory.len())
                        }
                        DiscoverOnly::User => {
                            format!("只看用户停用的包（{} 个）", d.by_user.len())
                        }
                    };
                }
            }
            KeyCode::Char('i') => self.add_discovered(),
            KeyCode::Char('o') => self.open_discover_action(),
            KeyCode::Enter => self.show_discover_detail(),
            KeyCode::Char('d') => self.ask_discover_action(BulkAction::Disable),
            KeyCode::Char('e') => self.ask_discover_action(BulkAction::Enable),
            KeyCode::Char('r') => {
                self.discover.loaded = false;
                self.refresh_discover();
            }
            KeyCode::Char('t') => self.refresh_factory(true),
            _ => {}
        }
    }

    fn discover_search_key(&mut self, code: KeyCode) {
        match code {
            KeyCode::Esc => {
                self.discover.search = false;
                self.status = "搜索已关闭（再按 Esc 清空条件）".to_string();
            }
            KeyCode::Enter => {
                self.discover.search = false;
                self.status = format!("筛选：{}", if self.discover.query.is_empty() { "无" } else { &self.discover.query });
            }
            KeyCode::Backspace => {
                self.discover.query.pop();
                self.discover.sel = 0;
            }
            KeyCode::Up => self.move_discover(-1),
            KeyCode::Down => self.move_discover(1),
            KeyCode::Char(c) if !c.is_control() => {
                self.discover.query.push(c);
                self.discover.sel = 0;
            }
            _ => {}
        }
    }

    fn discover_notes(&self, idx: usize) -> String {
        let item = &self.discover.items[idx];
        if item.hits.is_empty() {
            "发现页手动加入".to_string()
        } else {
            format!("发现：{}", item.hits.join("/"))
        }
    }

    fn add_discovered(&mut self) {
        let Some(&idx) = self.discover.visible().get(self.discover.sel) else {
            self.status = "没有选中项".to_string();
            return;
        };
        let pkg = self.discover.items[idx].pkg.clone();
        let note = self.discover_notes(idx);
        let status = if self.discover.items[idx].disabled {
            PkgStatus::Disabled
        } else {
            PkgStatus::Enabled
        };
        self.add_pkg_to_form(&pkg, &note, status);
        self.discover.items.remove(idx);
        self.clamp_discover_sel();
    }

    fn add_pkg_to_form(&mut self, pkg: &str, note: &str, status: PkgStatus) {
        if self.pkgs.items.iter().any(|i| i.pkg == pkg) {
            self.status = format!("{pkg} 已经在表单里");
            return;
        }
        let saved = form::append_user_form(pkg, note);
        self.pkgs.items.push(PkgItem {
            pkg: pkg.to_string(),
            note: note.to_string(),
            brand: form::brand_of(pkg),
            status,
            selected: status == PkgStatus::Enabled,
        });
        self.pkgs.loaded = true;
        match saved {
            Ok(true) => {
                self.log(format!("＋ 加入用户表单：{pkg}"));
                self.status = format!("已加入表单并选中：{pkg}");
            }
            Ok(false) => {
                self.status = format!("{pkg} 已在用户表单里，本次会话也加入了");
            }
            Err(e) => {
                self.log(format!("保存用户表单失败：{e}"));
                self.status = format!("只在本次会话里加入（保存失败：{e}）");
            }
        }
    }

    fn show_discover_detail(&mut self) {
        let Some(&idx) = self.discover.visible().get(self.discover.sel) else {
            return;
        };
        let pkg = self.discover.items[idx].pkg.clone();
        self.open_detail(&pkg, Some(pkg.clone()));
    }

    fn open_detail(&mut self, pkg: &str, addable: Option<String>) {
        let Some(serial) = self.serial.clone() else {
            self.status = "先选设备".to_string();
            return;
        };
        let system = adb::is_system_package(&self.adb_bin, &serial, pkg).unwrap_or(false);
        let state = adb::pkg_state(&self.adb_bin, &serial, pkg)
            .map(|s| s.describe())
            .unwrap_or_else(|_| "?".to_string());
        match adb::package_detail(&self.adb_bin, &serial, pkg) {
            Ok(d) => {
                let dash = |s: &str| if s.is_empty() { "-".to_string() } else { s.to_string() };
                let mut lines = vec![
                    format!("包名      {pkg}"),
                    format!(
                        "类型      {} · {state}",
                        if system { "系统" } else { "用户" }
                    ),
                    format!("版本      {}", dash(&d.version)),
                    format!("APK       {}", dash(&d.code_path)),
                    format!("uid       {}", dash(&d.uid)),
                    format!("安装来源  {}", dash(&d.installer)),
                    format!("pkgFlags  {}", dash(&d.flags)),
                    String::new(),
                    "敏感权限".to_string(),
                ];
                if d.permissions.is_empty() {
                    lines.push("  （没有命中常见敏感权限）".to_string());
                } else {
                    for p in &d.permissions {
                        lines.push(format!("  {p}"));
                    }
                }
                if addable.is_some() {
                    lines.push(String::new());
                    lines.push("按 i 加入表单".to_string());
                }
                self.modal = Some(Modal::Detail { title: d.pkg.clone(), lines, addable });
            }
            Err(e) => self.status = e,
        }
    }

    fn open_selected_action(&mut self) {
        if self.busy() {
            self.status = "有任务在跑，等它结束".to_string();
            return;
        }
        let Some(&idx) = self.pkgs.visible().get(self.pkgs.sel) else {
            return;
        };
        let item = &self.pkgs.items[idx];
        let pkg = item.pkg.clone();
        let note = item.note.clone();
        let status = item.status;
        let Some(serial) = self.serial.clone() else {
            self.status = "先选设备".to_string();
            return;
        };
        let system = adb::is_system_package(&self.adb_bin, &serial, &pkg).unwrap_or(false);
        self.modal =
            Some(Modal::Actions { pkg, note, system, status, sel: 0, stage: "包筛选" });
    }

    fn open_discover_action(&mut self) {
        if self.busy() {
            self.status = "有任务在跑，等它结束".to_string();
            return;
        }
        let Some(&idx) = self.discover.visible().get(self.discover.sel) else {
            return;
        };
        let item = &self.discover.items[idx];
        let pkg = item.pkg.clone();
        let note = self.discover_notes(idx);
        let status = if item.disabled { PkgStatus::Disabled } else { PkgStatus::Enabled };
        let system = item.system;
        self.modal =
            Some(Modal::Actions { pkg, note, system, status, sel: 0, stage: "发现" });
    }

    pub fn action_menu(&self, pkg: &str, status: PkgStatus, system: bool) -> Vec<PkgAction> {
        if status == PkgStatus::Missing {
            // 没装的包只剩「恢复」有意义，别把「卸载/清除数据」摆出来；
            // 自己装的应用卸载后安装包已经没了，「恢复」给不出来，只剩「软件信息」。
            if self.sources.get(pkg) == Some(&true) {
                return vec![PkgAction::Info];
            }
            return vec![PkgAction::Restore, PkgAction::Info];
        }
        let mut items = vec![PkgAction::Launch, PkgAction::ForceStop];
        match status {
            PkgStatus::Enabled => items.push(PkgAction::Disable),
            PkgStatus::Disabled => items.push(PkgAction::Enable),
            _ => {}
        }
        items.push(PkgAction::ClearData);
        items.push(PkgAction::Uninstall);
        items.push(PkgAction::Restore);
        if !system {
            items.push(PkgAction::ToggleLock);
        }
        items.push(PkgAction::Info);
        items
    }

    fn action_command(&self, pkg: &str, action: PkgAction) -> String {
        match action {
            PkgAction::Launch => format!("monkey -p {pkg} -c android.intent.category.LAUNCHER 1"),
            PkgAction::ForceStop => format!("am force-stop {pkg}"),
            PkgAction::Enable => format!("pm enable --user 0 {pkg}"),
            PkgAction::Disable => format!("pm disable-user --user 0 {pkg}"),
            PkgAction::ClearData => format!("pm clear --user 0 {pkg}"),
            PkgAction::Uninstall => format!(
                "pm uninstall -k --user 0 {pkg}（预装/用户应用保留数据；系统应用不带 -k）"
            ),
            PkgAction::Restore => format!("cmd package install-existing --user 0 {pkg}"),
            PkgAction::ToggleLock => {
                format!("service call package <版本对应 opcode> s16 {pkg} …（读当前状态后取反）")
            }
            PkgAction::Info => format!("dumpsys package {pkg}"),
        }
    }

    fn status_of(&self, pkg: &str) -> PkgStatus {
        if let Some(i) = self.pkgs.items.iter().find(|i| i.pkg == pkg) {
            return i.status;
        }
        if let Some(i) = self.fg.items.iter().find(|i| i.pkg == pkg) {
            return i.status;
        }
        if let Some(i) = self.userpk.items.iter().find(|i| i.pkg == pkg) {
            return if i.disabled { PkgStatus::Disabled } else { PkgStatus::Enabled };
        }
        if let Some(i) = self.discover.items.iter().find(|i| i.pkg == pkg) {
            return if i.disabled { PkgStatus::Disabled } else { PkgStatus::Enabled };
        }
        PkgStatus::Unknown
    }

    fn ask_pkg_action(&mut self, pkg: String, action: PkgAction, stage: &'static str) {
        if action == PkgAction::Info {
            self.open_detail(&pkg, None);
            return;
        }
        if self.serial.is_none() {
            self.status = "先选设备".to_string();
            return;
        }
        if action == PkgAction::Restore && self.sources.get(&pkg) == Some(&true) {
            self.status = format!(
                "{pkg} 是自己装的，卸载后机器上没有它的安装包；需重新下载 APK"
            );
            return;
        }
        let blocked = matches!(
            action,
            PkgAction::Disable
                | PkgAction::ClearData
                | PkgAction::Uninstall
                | PkgAction::ToggleLock
        ) && adb::NEVER.contains(&pkg.as_str());
        if blocked {
            self.status = format!("{pkg} 在安全名单里，不能执行{}", action.label());
            return;
        }
        let system = self
            .serial
            .clone()
            .map(|s| adb::is_system_package(&self.adb_bin, &s, &pkg).unwrap_or(false))
            .unwrap_or(false);
        let mut lines = vec![
            format!("命令：{}", self.action_command(&pkg, action)),
            String::new(),
            format!(
                "类型：{} · 当前：{}",
                if system { "系统应用" } else { "用户应用" },
                match self.status_of(&pkg) {
                    PkgStatus::Enabled => "启用中",
                    PkgStatus::Disabled => "已停用",
                    PkgStatus::Missing => "未安装",
                    PkgStatus::Unknown => "待检测",
                }
            ),
        ];
        if action == PkgAction::Restore
            && self
                .userpk
                .items
                .iter()
                .any(|i| i.pkg == pkg && i.missing && i.manual)
        {
            lines.push("注意：这是自己装的应用，卸载时安装包已经删掉了，程序里没有副本；".to_string());
            lines.push("「恢复」大概率失败，需要重新下载 APK 再装一次。".to_string());
        }
        if action == PkgAction::Uninstall && self.sources.get(&pkg) == Some(&true) {
            lines.push("注意：这是你自己装的应用，卸载会把安装包一起删掉，程序里没有副本；".to_string());
            lines.push("以后想再用只能重新下载 APK，恢复不了。".to_string());
        }
        if system && action.destructive() {
            lines.push("注意：这是系统应用。卸载/清数据可能影响系统功能；".to_string());
            lines.push("预装包和用户应用按 -k 卸载（保留数据），恢复后数据还在。".to_string());
            lines.push("卸载后可用「恢复系统软件」找回来。".to_string());
        }
        if action == PkgAction::Uninstall {
            lines.push("注意：会连应用数据一起删除，不能靠 journal 恢复数据。".to_string());
        }
        if action == PkgAction::Disable {
            lines.push(
                "若系统拒绝停用，会自动备份 APK 并卸载到当前用户（保留数据，可用「恢复」装回）。"
                    .to_string(),
            );
        }
        lines.push(String::new());
        lines.push("结果会写入 journal；停用/卸载可回滚。".to_string());
        lines.push("按 y 确认，Esc 取消。".to_string());
        self.modal = Some(Modal::Confirm {
            title: format!("{}「{pkg}」？", action.label()),
            lines,
            action: ConfirmAction::PkgAction { pkg, action, stage: stage.to_string() },
        });
    }

    fn open_google_menu(&mut self) {
        if self.serial.is_none() {
            self.status = "先选设备".to_string();
            return;
        }
        self.modal = Some(Modal::Google { sel: 0 });
    }

    fn ask_google(&mut self, disable: bool) {
        let Some(serial) = self.serial.clone() else {
            self.status = "先选设备".to_string();
            return;
        };
        if self.busy() {
            self.status = "有任务在跑，等它结束".to_string();
            return;
        }
        let installed = match adb::list_packages(&self.adb_bin, &serial, false) {
            Ok(v) => v,
            Err(e) => {
                self.status = format!("读取包列表失败：{e}");
                return;
            }
        };
        let disabled = match adb::list_packages(&self.adb_bin, &serial, true) {
            Ok(v) => v,
            Err(e) => {
                self.status = format!("读取停用列表失败：{e}");
                return;
            }
        };
        let inst: HashSet<&str> = installed.iter().map(|s| s.as_str()).collect();
        let dis: HashSet<&str> = disabled.iter().map(|s| s.as_str()).collect();
        let mut items: Vec<(String, BulkAction)> = Vec::new();
        for (_, pkg) in adb::GOOGLE_PACKAGES {
            if !inst.contains(pkg) || adb::NEVER.contains(pkg) {
                continue;
            }
            if disable && !dis.contains(pkg) {
                items.push((pkg.to_string(), BulkAction::Disable));
            } else if !disable && dis.contains(pkg) {
                items.push((pkg.to_string(), BulkAction::Enable));
            }
        }
        if items.is_empty() {
            self.status = if disable {
                "没有可停用的 Google 套件（可能都已停用或未安装）".to_string()
            } else {
                "没有已停用的 Google 套件".to_string()
            };
            return;
        }
        let mut lines = vec![format!("共 {} 个：", items.len())];
        for (pkg, _) in items.iter().take(20) {
            lines.push(format!("  {pkg}"));
        }
        lines.push(String::new());
        lines.push("不受表单限制，但仍会跳过安全名单；每条写入 journal。".to_string());
        lines.push("按 y 确认，Esc 取消。".to_string());
        self.modal = Some(Modal::Confirm {
            title: format!(
                "{} {} 个 Google 套件？",
                if disable { "停用" } else { "启用" },
                items.len()
            ),
            lines,
            action: ConfirmAction::Bulk(items, "Google 批量".to_string()),
        });
    }

    fn ask_discover_action(&mut self, action: BulkAction) {
        if self.busy() {
            self.status = "有任务在跑，等它结束".to_string();
            return;
        }
        if self.serial.is_none() {
            self.status = "先选设备".to_string();
            return;
        }
        let Some(&idx) = self.discover.visible().get(self.discover.sel) else {
            return;
        };
        let item = &self.discover.items[idx];
        let pkg = item.pkg.clone();
        if adb::NEVER.contains(&pkg.as_str()) {
            self.status = format!("{pkg} 在安全名单里，不能动");
            return;
        }
        let actionable = match action {
            BulkAction::Disable => !item.disabled,
            BulkAction::Enable => item.disabled,
            BulkAction::Restore => false,
        };
        if !actionable {
            self.status = match action {
                BulkAction::Disable => format!("{pkg} 已经是停用状态"),
                BulkAction::Enable => format!("{pkg} 当前不是停用状态"),
                BulkAction::Restore => "发现页不提供恢复系统软件".to_string(),
            };
            return;
        }
        let note = self.discover_notes(idx);
        let lines = vec![
            format!("说明：{note}"),
            String::new(),
            match action {
                BulkAction::Disable => {
                    "y = 只停用这一次（pm disable-user；系统拒绝时自动备份 APK 并卸载到当前用户，保留数据），不写表单；记录写入 journal，可回滚。"
                }
                BulkAction::Enable => "y = 只启用这一次（pm enable），不写表单；记录写入 journal。",
                BulkAction::Restore => "y = 只恢复这一次（install-existing，预装包会回预装目录重装），不写表单。",
            }
            .to_string(),
            "a = 顺带加入表单（custom.txt），以后能在「包筛选」里批量处理。".to_string(),
            String::new(),
            "y / Enter 直接执行 · a 执行并加入表单 · Esc 取消".to_string(),
        ];
        self.modal = Some(Modal::Confirm {
            title: format!("{}「{}」？", action.label(), pkg),
            lines,
            action: ConfirmAction::DiscoverAction { pkg, note, action, to_form: false },
        });
    }

    fn journal_key(&mut self, code: KeyCode) {
        match code {
            KeyCode::Up | KeyCode::Char('k') => {
                self.journal.sel = self.journal.sel.saturating_sub(1);
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if self.journal.sel + 1 < self.journal.entries.len() {
                    self.journal.sel += 1;
                }
            }
            KeyCode::Char(' ') => {
                let view = self.journal_view();
                if let Some(&idx) = view.get(self.journal.sel) {
                    if !self.journal.checked.remove(&idx) {
                        self.journal.checked.insert(idx);
                    }
                }
            }
            KeyCode::Char('a') => {
                for i in 0..self.journal.entries.len() {
                    if self.rollbackable(i) {
                        self.journal.checked.insert(i);
                    }
                }
                self.status = "已勾选所有可回滚的停用记录".to_string();
            }
            KeyCode::Char('n') => {
                self.journal.checked.clear();
                self.status = "已清空勾选".to_string();
            }
            KeyCode::Enter => self.ask_rollback_one(),
            KeyCode::Char('r') => self.ask_rollback(),
            KeyCode::Char('R') => {
                self.reload_journal();
                self.status = "记录已重新加载".to_string();
            }
            KeyCode::Char('g') => {
                self.status = format!("记录文件：{}", self.journal_path.display());
            }
            KeyCode::Char('M') => self.export_receipt(),
            KeyCode::Char('v') => self.ask_dev_off(),
            _ => {}
        }
    }

    /// 记录页：关掉开发者模式（adb 会断开，需要重新打开 USB 调试才能再连）。
    fn ask_dev_off(&mut self) {
        if self.busy() {
            self.status = "有任务在跑，等它结束".to_string();
            return;
        }
        if self.serial.is_none() {
            self.status = "先选设备".to_string();
            return;
        }
        self.modal = Some(Modal::Confirm {
            title: "关闭开发者模式？".to_string(),
            lines: vec![
                format!(
                    "将运行：{} tool/run.py -s {} dev-off --yes",
                    self.python,
                    self.serial.clone().unwrap_or_default()
                ),
                String::new(),
                "关闭后 adb 会断开，本程序要等你重新打开「USB 调试」才能继续操作。".to_string(),
                "一般流程跑完、手机不再需要连电脑时才关。".to_string(),
                String::new(),
                "按 y 确认，Esc 取消。".to_string(),
            ],
            action: ConfirmAction::DevOff,
        });
    }

    fn start_dev_off(&mut self) {
        let Some(serial) = self.serial.clone() else {
            self.status = "先选设备".to_string();
            return;
        };
        let cmd = vec![
            "tool/run.py".to_string(),
            "-s".to_string(),
            serial,
            "dev-off".to_string(),
            "--yes".to_string(),
        ];
        match engine::spawn_stream(
            JobKind::DevOff,
            &self.python,
            cmd,
            Some(self.engine_dir.clone()),
            self.engine_envs(),
            self.tx.clone(),
        ) {
            Ok(run) => {
                self.running = Some(run);
                self.active_kind = Some(JobKind::DevOff);
                self.status = "正在关闭开发者模式…".to_string();
                self.log("▶ dev-off --yes（关闭后 adb 会断开）");
            }
            Err(e) => {
                self.status = e.clone();
                self.log(format!("无法启动：{e}"));
            }
        }
    }

    fn export_receipt(&mut self) {
        let Some(serial) = self.serial.clone() else {
            self.status = "先选设备".to_string();
            return;
        };
        let dir = self
            .journal_path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join("receipts");
        let (device, android) = self.device_desc();
        match journal::export_receipt(&dir, &serial, &device, &android, &self.journal.entries) {
            Ok(path) => {
                self.log(format!("回执已导出：{}", path.display()));
                let name = path
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default();
                self.status = format!("回执：{name}");
            }
            Err(e) => {
                self.log(format!("导出回执失败：{e}"));
                self.status = e;
            }
        }
    }

    /// 每次操作后静默重写该设备的回执，保证断连前磁盘上已是最新。
    fn auto_export_receipt(&mut self) {
        let Some(serial) = self.serial.clone() else {
            return;
        };
        let dir = self
            .journal_path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join("receipts");
        let (device, android) = self.device_desc();
        if let Err(e) =
            journal::export_receipt(&dir, &serial, &device, &android, &self.journal.entries)
        {
            self.log(format!("自动更新回执失败：{e}"));
        }
    }

    /// 回执用的机型：`(品牌 型号, Android 版本)`，取不到就退回序列号。
    fn device_desc(&self) -> (String, String) {
        match &self.info {
            Some(i) if !i.model.is_empty() => {
                let name = if i.brand.is_empty() {
                    i.model.clone()
                } else {
                    format!("{} {}", i.brand, i.model)
                };
                (name, i.android.clone())
            }
            _ => (self.serial.clone().unwrap_or_default(), String::new()),
        }
    }

    fn move_pkg(&mut self, delta: isize) {
        let n = self.pkgs.view_len() as isize;
        if n == 0 {
            self.pkgs.sel = 0;
            return;
        }
        let mut s = self.pkgs.sel.min(n as usize - 1) as isize + delta;
        s = s.max(0).min(n - 1);
        self.pkgs.sel = s as usize;
    }

    fn request_quit(&mut self) {
        if self.busy() {
            self.modal = Some(Modal::Confirm {
                title: "任务还在跑，退出会终止它".to_string(),
                lines: vec![
                    "正在执行的子进程会被杀掉。".to_string(),
                    "手机上的改动不会自动回滚。".to_string(),
                    String::new(),
                    "确定退出？".to_string(),
                ],
                action: ConfirmAction::Quit,
            });
        } else {
            self.quit = true;
        }
    }

    fn handle_modal(&mut self, modal: Modal, key: KeyEvent) -> Option<Modal> {
        match modal {
            Modal::Confirm { title, lines, action } => match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter => {
                    self.execute(action);
                    None
                }
                // 发现页的确认框多给一个选项：执行完顺手把包写进用户表单。
                KeyCode::Char('a') if matches!(action, ConfirmAction::DiscoverAction { .. }) => {
                    if let ConfirmAction::DiscoverAction { pkg, note, action, .. } = action {
                        self.execute(ConfirmAction::DiscoverAction {
                            pkg,
                            note,
                            action,
                            to_form: true,
                        });
                    }
                    None
                }
                KeyCode::Esc | KeyCode::Char('n') | KeyCode::Char('N') => None,
                _ => Some(Modal::Confirm { title, lines, action }),
            },
            Modal::Input { title, mut value, target } => match key.code {
                KeyCode::Esc => None,
                KeyCode::Enter => {
                    // apply_input 可能自己弹下一个框（无线配对第 2 步 / 连接失败重试），
                    // 所以要把 apply_input 留下的 modal 接回来，而不是无条件 None。
                    self.apply_input(target, value);
                    self.modal.take()
                }
                KeyCode::Backspace => {
                    value.pop();
                    Some(Modal::Input { title, value, target })
                }
                KeyCode::Char(c) if !c.is_control() => {
                    value.push(c);
                    Some(Modal::Input { title, value, target })
                }
                _ => Some(Modal::Input { title, value, target }),
            },
            Modal::Devices => {
                if self.clean.deleting || self.clean.trimming {
                    return match key.code {
                        KeyCode::Esc | KeyCode::Char('q') => None,
                        _ => {
                            self.status =
                                "清理进行中，等它结束再切换/刷新设备".to_string();
                            self.status_tick = self.tick;
                            Some(Modal::Devices)
                        }
                    };
                }
                match key.code {
                KeyCode::Up | KeyCode::Char('k') => {
                    self.device_sel = self.device_sel.saturating_sub(1);
                    Some(Modal::Devices)
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    if self.device_sel + 1 < self.devices.len() {
                        self.device_sel += 1;
                    }
                    Some(Modal::Devices)
                }
                KeyCode::Enter => {
                    if let Some(d) = self.devices.get(self.device_sel) {
                        if d.state == "device" {
                            let serial = d.serial.clone();
                            self.select_device(serial);
                            None
                        } else {
                            self.status = format!("{}：{}", d.serial, d.state);
                            Some(Modal::Devices)
                        }
                    } else {
                        None
                    }
                }
                KeyCode::Char('w') => {
                    let found = adb::mdns_services(&self.adb_bin)
                        .into_iter()
                        .find(|(k, _)| *k == "connect")
                        .map(|(_, a)| a);
                    let value = found.clone().unwrap_or_else(|| self.wireless_addr.clone());
                    if let Some(a) = found {
                        self.status = format!("mDNS 发现无线调试：{a}");
                    }
                    Some(Modal::Input {
                        title: "无线连接：手机「无线调试」里的 IP:端口".to_string(),
                        value,
                        target: InputTarget::WirelessConnect,
                    })
                }
                KeyCode::Char('p') => {
                    let found = adb::mdns_services(&self.adb_bin)
                        .into_iter()
                        .find(|(k, _)| *k == "pair")
                        .map(|(_, a)| a);
                    Some(Modal::Input {
                        title: "无线配对 1/2：手机「使用配对码配对设备」里的 IP:端口".to_string(),
                        value: found.unwrap_or_default(),
                        target: InputTarget::WirelessPairAddr,
                    })
                }
                KeyCode::Char('d') => {
                    if let Some(d) = self.devices.get(self.device_sel) {
                        if d.serial.contains(':') {
                            let serial = d.serial.clone();
                            self.refresh_devices();
                            self.status = match adb::disconnect_wireless(&self.adb_bin, &serial) {
                                Ok(_) => format!("已断开无线设备：{serial}"),
                                Err(e) => format!("断开失败：{e}"),
                            };
                            if self.serial.as_deref() == Some(serial.as_str()) {
                                self.serial = None;
                                self.info = None;
                            }
                        } else {
                            self.status =
                                "选中的是 USB 设备，只能断开无线设备（序列号是 IP:端口）".to_string();
                        }
                    }
                    Some(Modal::Devices)
                }
                KeyCode::Char('r') => {
                    self.refresh_devices();
                    Some(Modal::Devices)
                }
                KeyCode::Esc | KeyCode::Char('q') => None,
                _ => Some(Modal::Devices),
                }
            },
            Modal::Actions { pkg, note, system, status, sel, stage } => {
                let menu = self.action_menu(&pkg, status, system);
                match key.code {
                    KeyCode::Up | KeyCode::Char('k') => Some(Modal::Actions {
                        pkg,
                        note,
                        system,
                        status,
                        sel: sel.saturating_sub(1),
                        stage,
                    }),
                    KeyCode::Down | KeyCode::Char('j') => Some(Modal::Actions {
                        pkg,
                        note,
                        system,
                        status,
                        sel: (sel + 1).min(menu.len().saturating_sub(1)),
                        stage,
                    }),
                    KeyCode::Enter => {
                        if let Some(action) = menu.get(sel).copied() {
                            self.ask_pkg_action(pkg, action, stage);
                        }
                        self.modal.take()
                    }
                    KeyCode::Esc | KeyCode::Char('q') => None,
                    _ => Some(Modal::Actions { pkg, note, system, status, sel, stage }),
                }
            }
            Modal::Google { sel } => match key.code {
                KeyCode::Up | KeyCode::Char('k') => Some(Modal::Google { sel: sel.saturating_sub(1) }),
                KeyCode::Down | KeyCode::Char('j') => Some(Modal::Google { sel: (sel + 1).min(1) }),
                KeyCode::Enter => {
                    self.ask_google(sel == 0);
                    self.modal.take()
                }
                KeyCode::Esc | KeyCode::Char('q') => None,
                _ => Some(Modal::Google { sel }),
            },
            Modal::Detail { title, lines, addable } => match key.code {
                KeyCode::Esc
                | KeyCode::Enter
                | KeyCode::Char('q')
                | KeyCode::Char('?') => None,
                KeyCode::Char('i') => {
                    if let Some(pkg) = addable {
                        let note = format!("发现页加入：{pkg}");
                        let status = self
                            .discover
                            .items
                            .iter()
                            .find(|d| d.pkg == pkg)
                            .map(|d| if d.disabled { PkgStatus::Disabled } else { PkgStatus::Enabled })
                            .unwrap_or(PkgStatus::Enabled);
                        self.add_pkg_to_form(&pkg, &note, status);
                        self.discover.items.retain(|d| d.pkg != pkg);
                        self.clamp_discover_sel();
                    }
                    None
                }
                _ => Some(Modal::Detail { title, lines, addable }),
            },
            Modal::Help => match key.code {
                KeyCode::Esc
                | KeyCode::Enter
                | KeyCode::Char('q')
                | KeyCode::Char('?') => None,
                _ => Some(Modal::Help),
            },
        }
    }

    fn apply_input(&mut self, target: InputTarget, value: String) {
        match target {
            InputTarget::ChanPath => {
                self.flow.chan_path = value;
                self.status = "channels.tsv 路径已更新".to_string();
            }
            InputTarget::FormPath => {
                if value.trim().is_empty() {
                    self.status = "路径为空".to_string();
                    return;
                }
                match form::load(Path::new(value.trim())) {
                    Ok(entries) => {
                        self.set_form(entries, value.trim().to_string());
                        self.status = format!("已载入表单：{value}");
                    }
                    Err(e) => self.status = e,
                }
            }
            InputTarget::WirelessConnect => {
                let addr = match adb::normalize_wireless_addr(&value, Some("5555")) {
                    Ok(a) => a,
                    Err(e) => {
                        self.status = e;
                        return;
                    }
                };
                self.wireless_addr = addr.clone();
                match adb::connect_wireless(&self.adb_bin, &addr) {
                    Ok(msg) => {
                        self.refresh_devices();
                        let state = self
                            .devices
                            .iter()
                            .find(|d| d.serial == addr)
                            .map(|d| d.state.clone());
                        if state.as_deref() == Some("device") {
                            self.select_device(addr.clone());
                            self.status = format!("无线已连接并选中：{addr}");
                        } else {
                            self.status = match state {
                                Some(s) => format!("{addr}：{s}"),
                                None => format!(
                                    "{msg} · 但设备列表里没有 {addr}（手机「无线调试」开了吗？端口对吗？）"
                                ),
                            };
                            self.modal = Some(Modal::Devices);
                        }
                    }
                    Err(e) => {
                        self.status = format!("无线连接失败：{e}");
                        self.modal = Some(Modal::Input {
                            title: "无线连接（重试）：手机「无线调试」里的 IP:端口".to_string(),
                            value,
                            target: InputTarget::WirelessConnect,
                        });
                    }
                }
            }
            InputTarget::WirelessPairAddr => {
                let addr = match adb::normalize_wireless_addr(&value, None) {
                    Ok(a) => a,
                    Err(e) => {
                        self.status = e;
                        return;
                    }
                };
                self.modal = Some(Modal::Input {
                    title: format!("无线配对 2/2：手机弹窗上的 6 位配对码（{addr}）"),
                    value: String::new(),
                    target: InputTarget::WirelessPairCode { addr },
                });
            }
            InputTarget::WirelessPairCode { addr } => {
                let code: String = value.chars().filter(|c| !c.is_whitespace() && *c != '-').collect();
                if code.len() != 6 || !code.chars().all(|c| c.is_ascii_digit()) {
                    self.status = "配对码是手机弹窗上的 6 位数字".to_string();
                    self.modal = Some(Modal::Input {
                        title: format!("无线配对 2/2：手机弹窗上的 6 位配对码（{addr}）"),
                        value,
                        target: InputTarget::WirelessPairCode { addr },
                    });
                    return;
                }
                match adb::pair_wireless(&self.adb_bin, &addr, &code) {
                    Ok(_) => {
                        self.status = format!(
                            "已配对 {addr} · 接着按 w 用「无线调试」的 IP:端口 连接（配对端口 ≠ 连接端口）"
                        );
                    }
                    Err(e) => self.status = format!("配对失败：{e}"),
                }
                self.modal = Some(Modal::Devices);
            }
        }
    }

    fn set_form(&mut self, entries: Vec<FormEntry>, source: String) {
        self.pkgs.items = entries
            .into_iter()
            .map(|e| PkgItem {
                brand: form::brand_of(&e.pkg),
                status: PkgStatus::Unknown,
                selected: false,
                note: e.note,
                pkg: e.pkg,
            })
            .collect();
        self.form_source = source;
        self.pkgs.sel = 0;
        self.pkgs.filter = Filter::All;
        self.pkgs.loaded = false;
        self.refresh_packages();
    }

    fn ask_flow(&mut self, idx: usize, force: bool) {
        if self.busy() {
            self.status = "有任务在跑，等它结束".to_string();
            return;
        }
        let Some(step) = self.flow.steps.get(idx) else { return };
        if self.serial.is_none() {
            self.status = "先选设备".to_string();
            return;
        }
        // 用不上的步骤默认不跑；确实要试可以用 Shift+Enter。
        if !force {
            if let Some(reason) = self.step_skip(idx) {
                self.status = format!("{reason}（Shift+Enter 仍可强制执行）");
                return;
            }
        }
        if step.args.contains(&"$CHAN") && self.flow.chan_path.trim().is_empty() {
            self.status = "先按 p 指定 channels.tsv（chan-scan 会生成）".to_string();
            return;
        }
        if step.mutating {
            let cmd = self.preview_command(idx);
            self.modal = Some(Modal::Confirm {
                title: format!("执行「{}」？", step.title),
                lines: vec![
                    "将运行：".to_string(),
                    format!("  {cmd}"),
                    String::new(),
                    "这一步会改动手机状态。停用/启用记录会写进 journal，可回滚。".to_string(),
                    "按 y 确认，Esc 取消。".to_string(),
                ],
                action: ConfirmAction::Flow(idx),
            });
        } else {
            self.start_flow(idx);
        }
    }

    fn ask_chain(&mut self, idx: usize) {
        if self.busy() {
            self.status = "有任务在跑，等它结束".to_string();
            return;
        }
        if self.serial.is_none() {
            self.status = "先选设备".to_string();
            return;
        }
        if idx >= self.flow.steps.len() {
            return;
        }
        let mut lines = vec![format!("从第 {} 步开始，按顺序跑到最后：", idx + 1)];
        for (i, step) in self.flow.steps.iter().enumerate().skip(idx) {
            let note = match self.step_skip(i) {
                Some(_) => " [跳过：这台设备用不上]",
                None if step.mutating => " [改]",
                None => "",
            };
            lines.push(format!("  {}. {}{}", i + 1, step.title, note));
        }
        lines.push(String::new());
        lines.push("没有机型脚本/没有 channels.tsv 的步骤会自动跳过；其它步骤失败才停。".to_string());
        lines.push("停用/启用记录照常写 journal。".to_string());
        lines.push("按 y 开始，Esc 取消。".to_string());
        self.modal = Some(Modal::Confirm {
            title: "连续跑完整流程？".to_string(),
            lines,
            action: ConfirmAction::Chain(idx),
        });
    }

    fn advance_chain(&mut self, done_idx: usize, code: i32) {
        if code != 0 {
            self.auto_run = false;
            self.status = "流程在某步失败，已停止".to_string();
            self.log("—— 连续执行已停止（有步骤失败）");
            return;
        }
        let mut next = None;
        for i in (done_idx + 1)..self.flow.steps.len() {
            if let Some(reason) = self.step_skip(i) {
                let title = self.flow.steps[i].title;
                self.flow.steps[i].state = StepState::Skipped;
                self.log(format!("—— 跳过：{title}（{reason}）"));
                continue;
            }
            next = Some(i);
            break;
        }
        match next {
            Some(i) => {
                self.log(format!("—— 继续：{}", self.flow.steps[i].title));
                self.start_flow(i);
            }
            None => {
                self.auto_run = false;
                self.status = "全流程结束".to_string();
                self.log("—— 全流程结束");
            }
        }
    }

    /// 这一步对当前设备是否用不上：返回原因（用不上）或 None（照常跑）。
    /// 连跑时这种步骤直接跳过，不算失败。
    pub fn step_skip(&self, idx: usize) -> Option<String> {
        let step = self.flow.steps.get(idx)?;
        if step.args.contains(&"$CHAN") && self.flow.chan_path.trim().is_empty() {
            return Some("还没有 channels.tsv（先跑到 chan-scan 或按 p 指定）".to_string());
        }
        if step.args.first() == Some(&"recipe") {
            if let Some(info) = &self.info {
                if info.recipe.is_none() {
                    return Some(format!(
                        "{} {} 没有机型脚本，这一步跳过",
                        info.brand, info.model
                    ));
                }
            }
        }
        None
    }

    pub fn preview_command(&self, idx: usize) -> String {
        let step = match self.flow.steps.get(idx) {
            Some(s) => s,
            None => return String::new(),
        };
        let serial = self.serial.clone().unwrap_or_else(|| "<序列号>".to_string());
        let args: Vec<String> = step
            .args
            .iter()
            .map(|a| {
                if *a == "$CHAN" {
                    self.flow.chan_path.clone()
                } else {
                    (*a).to_string()
                }
            })
            .collect();
        format!("{} tool/run.py -s {} {}", self.python, serial, args.join(" "))
    }

    fn start_flow(&mut self, idx: usize) {
        let serial = match self.serial.clone() {
            Some(s) => s,
            None => return,
        };
        let step = match self.flow.steps.get(idx) {
            Some(s) => s,
            None => return,
        };
        let args: Vec<String> = step
            .args
            .iter()
            .map(|a| {
                if *a == "$CHAN" {
                    self.flow.chan_path.clone()
                } else {
                    (*a).to_string()
                }
            })
            .collect();
        let mut cmd = vec!["tool/run.py".to_string(), "-s".to_string(), serial];
        cmd.extend(args);

        let preview = format!("{} {}", self.python, cmd.join(" "));
        match engine::spawn_stream(
            JobKind::Flow(idx),
            &self.python,
            cmd,
            Some(self.engine_dir.clone()),
            self.engine_envs(),
            self.tx.clone(),
        ) {
            Ok(run) => {
                self.flow_stopped = None;
                self.running = Some(run);
                self.active_kind = Some(JobKind::Flow(idx));
                if let Some(s) = self.flow.steps.get_mut(idx) {
                    s.state = StepState::Running;
                }
                self.flow.scroll_back = 0;
                self.log(String::new());
                self.log(format!("▶ {preview}"));
                self.status = "运行中…".to_string();
            }
            Err(e) => {
                self.status = e.clone();
                self.log(format!("无法启动：{e}"));
            }
        }
    }

    fn selected_targets(&self, action: BulkAction) -> Vec<(String, BulkAction)> {
        self.pkgs
            .items
            .iter()
            .filter(|i| {
                i.selected
                    && match action {
                        BulkAction::Disable => i.status == PkgStatus::Enabled,
                        BulkAction::Enable => i.status == PkgStatus::Disabled,
                        BulkAction::Restore => false,
                    }
            })
            .map(|i| (i.pkg.clone(), action))
            .collect()
    }

    fn ask_bulk(&mut self, action: BulkAction) {
        if self.busy() {
            self.status = "有任务在跑，等它结束".to_string();
            return;
        }
        if self.serial.is_none() {
            self.status = "先选设备".to_string();
            return;
        }
        let mut targets = self.selected_targets(action);
        if targets.is_empty() {
            self.status = match action {
                BulkAction::Disable => "没有可停用的选中包（需要状态为「启用中」）".to_string(),
                BulkAction::Enable => "没有可启用的选中包（需要状态为「已停用」）".to_string(),
                BulkAction::Restore => "没有可恢复的选中包".to_string(),
            };
            return;
        }
        let blocked: Vec<String> = targets
            .iter()
            .map(|(p, _)| p)
            .filter(|p| adb::NEVER.contains(&p.as_str()))
            .cloned()
            .collect();
        if !blocked.is_empty() {
            targets.retain(|(p, _)| !adb::NEVER.contains(&p.as_str()));
            self.log(format!("已跳过会坏功能的包：{}", blocked.join(", ")));
        }
        if targets.is_empty() {
            self.status = "剩下的包都在安全名单里，不能动".to_string();
            return;
        }

        let mut lines = vec![format!("表单里共选中 {} 个：", targets.len())];
        for (p, _) in targets.iter().take(12) {
            lines.push(format!("  {p}"));
        }
        if targets.len() > 12 {
            lines.push(format!("  … 另有 {} 个", targets.len() - 12));
        }
        lines.push(String::new());
        lines.push(match action {
            BulkAction::Disable => {
                "会执行 pm disable-user --user 0；停用记录写入 journal，可随时回滚。".to_string()
            }
            BulkAction::Enable => "会执行 pm enable；同样写入 journal。".to_string(),
            BulkAction::Restore => "会执行 cmd package install-existing；预装包（/product/preinstall）找不到时用原 APK 重装。".to_string(),
        });
        if action == BulkAction::Disable {
            lines.push(
                "若系统拒绝停用，会自动备份 APK 并卸载到当前用户（保留数据，可用「恢复」装回）。"
                    .to_string(),
            );
        }
        lines.push("按 y 确认，Esc 取消。".to_string());

        self.modal = Some(Modal::Confirm {
            title: format!("{} {} 个包？", action.label(), targets.len()),
            lines,
            action: ConfirmAction::Bulk(targets, "包筛选".to_string()),
        });
    }

    fn start_bulk(&mut self, items: Vec<(String, BulkAction)>, stage: String) {
        let Some(serial) = self.serial.clone() else {
            self.status = "先选设备".to_string();
            return;
        };
        if items.is_empty() {
            return;
        }
        let label = {
            let mut kinds: Vec<BulkAction> = items.iter().map(|(_, a)| *a).collect();
            kinds.sort_by_key(|a| a.verb());
            kinds.dedup();
            if kinds.len() == 1 {
                kinds[0].label().to_string()
            } else {
                "回滚".to_string()
            }
        };
        let total = items.len();
        engine::spawn_bulk(
            self.adb_bin.clone(),
            serial,
            items,
            label.clone(),
            stage,
            self.journal_path.clone(),
            self.bulk_cancel.clone(),
            self.tx.clone(),
        );
        self.bulk_cancel.store(false, Ordering::Relaxed);
        self.bulk = Some(BulkState { label: label.clone(), total, done: 0, ok: 0, failed: 0 });
        self.log(format!("开始{label}：共 {total} 个包"));
        self.status = format!("{label}中… 0/{total}");
    }

    fn rollbackable(&self, idx: usize) -> bool {
        let entry = match self.journal.entries.get(idx) {
            Some(e) => e,
            None => return false,
        };
        entry.ok
            && entry.rollback_action().is_some()
            && self.serial.as_deref() == Some(entry.serial.as_str())
            && self
                .journal
                .latest
                .get(&(entry.serial.clone(), entry.pkg.clone()))
                .map(|&latest| latest == idx)
                .unwrap_or(false)
    }

    pub fn journal_view(&self) -> Vec<usize> {
        (0..self.journal.entries.len()).rev().collect()
    }

    fn ask_rollback(&mut self) {
        if self.busy() {
            self.status = "有任务在跑，等它结束".to_string();
            return;
        }
        if self.serial.is_none() {
            self.status = "先选设备".to_string();
            return;
        }
        let mut items: Vec<(String, BulkAction)> = Vec::new();
        for &idx in &self.journal.checked {
            if !self.rollbackable(idx) {
                continue;
            }
            let entry = &self.journal.entries[idx];
            let act = match entry.rollback_action() {
                Some("enable") => BulkAction::Enable,
                Some("restore") => BulkAction::Restore,
                _ => continue,
            };
            if !items.iter().any(|(p, _)| p == &entry.pkg) {
                items.push((entry.pkg.clone(), act));
            }
        }
        if items.is_empty() {
            self.status = "没有可回滚的勾选项（只有当前设备、且仍是最后一次停用/卸载的记录能回滚）"
                .to_string();
            return;
        }
        self.confirm_rollback(items);
    }

    /// 光标所在那一条，直接回滚（不用先按空格勾选）。
    fn ask_rollback_one(&mut self) {
        if self.busy() {
            self.status = "有任务在跑，等它结束".to_string();
            return;
        }
        let view = self.journal_view();
        let Some(&idx) = view.get(self.journal.sel) else {
            return;
        };
        let entry = &self.journal.entries[idx];
        let act = match entry.rollback_action() {
            Some("enable") => BulkAction::Enable,
            Some("restore") => BulkAction::Restore,
            _ => {
                self.status = format!("{} 这一条不是停用/卸载，没有可回滚的动作", entry.pkg);
                return;
            }
        };
        if !entry.ok {
            self.status = format!("{} 这一条当时就失败了，没有可回滚的动作", entry.pkg);
            return;
        }
        if self.serial.as_deref() != Some(entry.serial.as_str()) {
            self.status = format!("这条记录属于 {}，先把设备切过去", entry.serial);
            return;
        }
        if !self.rollbackable(idx) {
            self.status = format!("{} 之后还有新记录，先回滚更新的那条", entry.pkg);
            return;
        }
        let pkg = entry.pkg.clone();
        self.confirm_rollback(vec![(pkg, act)]);
    }

    fn confirm_rollback(&mut self, items: Vec<(String, BulkAction)>) {
        let mut lines = vec![format!("将对 {} 个包执行还原：", items.len())];
        for (p, act) in items.iter().take(12) {
            lines.push(format!("  {p}  → {}", act.label()));
        }
        if items.len() > 12 {
            lines.push(format!("  … 另有 {} 个", items.len() - 12));
        }
        lines.push(String::new());
        lines.push(
            "停用会用 pm enable；卸载先用本地备份的 APK 重装，没有备份才试 install-existing。回滚也追加记录，历史不丢。"
                .to_string(),
        );
        lines.push("按 y 确认，Esc 取消。".to_string());

        self.modal = Some(Modal::Confirm {
            title: format!("回滚 {} 个包？", items.len()),
            lines,
            action: ConfirmAction::Rollback(items),
        });
    }

    fn execute(&mut self, action: ConfirmAction) {
        match action {
            ConfirmAction::Flow(idx) => self.start_flow(idx),
            ConfirmAction::Chain(idx) => {
                self.auto_run = true;
                self.log("▶ 连续执行流程");
                self.start_flow(idx);
            }
            ConfirmAction::Bulk(items, stage) => self.start_bulk(items, stage),
            ConfirmAction::Rollback(items) => {
                self.start_bulk(items, "回滚".to_string())
            }
            ConfirmAction::PkgAction { pkg, action, stage } => {
                let Some(serial) = self.serial.clone() else {
                    self.status = "先选设备".to_string();
                    return;
                };
                engine::spawn_pkg_action(
                    self.adb_bin.clone(),
                    serial,
                    pkg.clone(),
                    action,
                    stage,
                    self.journal_path.clone(),
                    self.tx.clone(),
                );
                self.log(format!("▶ {} · {}", action.label(), pkg));
                self.status = format!("{}中… {pkg}", action.label());
            }
            ConfirmAction::DiscoverAction { pkg, note, action, to_form } => {
                if to_form {
                    let status = match action {
                        BulkAction::Disable => PkgStatus::Enabled,
                        BulkAction::Enable => PkgStatus::Disabled,
                        BulkAction::Restore => PkgStatus::Missing,
                    };
                    self.add_pkg_to_form(&pkg, &note, status);
                    self.discover.items.retain(|d| d.pkg != pkg);
                } else if let Some(item) = self.discover.items.iter_mut().find(|d| d.pkg == pkg) {
                    // 不进表单：就地更新这一行，免得还要重扫全机。
                    item.disabled = action == BulkAction::Disable;
                }
                self.clamp_discover_sel();
                self.start_bulk(vec![(pkg, action)], "发现".to_string());
            }
            ConfirmAction::DevOff => self.start_dev_off(),
            ConfirmAction::CleanTrim => self.start_clean_trim(),
            ConfirmAction::CleanDelete(paths) => self.start_clean_delete(paths),
            ConfirmAction::Quit => {
                if let Some(r) = &self.running {
                    r.kill();
                }
                // 批量线程自己轮询这个标志；已发出的那一条 adb 命令会跑完并写回记录。
                self.bulk_cancel.store(true, Ordering::Relaxed);
                self.clean_cancel.store(true, Ordering::Relaxed);
                self.quit = true;
            }
        }
    }

    fn main_loop(&mut self, terminal: &mut Terminal<CrosstermBackend<io::Stdout>>) -> Result<(), String> {
        loop {
            self.tick = self.tick.wrapping_add(1);
            while let Ok(msg) = self.rx.try_recv() {
                self.on_msg(msg);
            }
            if self.flow_stopped.is_none() {
                if let Some(running) = &self.running {
                    let limit = step_timeout().as_secs();
                    if running.elapsed() >= limit {
                        running.kill();
                        let span = if limit >= 60 && limit % 60 == 0 {
                            format!("{} 分钟", limit / 60)
                        } else {
                            format!("{limit} 秒")
                        };
                        let reason = format!("超过 {span} 没有结束，已终止");
                        self.status = reason.clone();
                        if matches!(self.active_kind, Some(JobKind::Flow(_))) {
                            self.flow_stopped = Some(reason);
                        } else {
                            self.log(format!("—— {reason}"));
                        }
                    }
                }
            }
            if self.tick % 16 == 0 && !self.fg_pending && !self.busy() {
                if let Some(serial) = self.serial.clone() {
                    self.fg_pending = true;
                    engine::spawn_foreground(self.adb_bin.clone(), serial, self.tx.clone());
                }
            }
            terminal
                .draw(|frame| ui::draw(frame, self))
                .map_err(|e| format!("绘制失败：{e}"))?;
            if self.quit {
                break;
            }
            if event::poll(Duration::from_millis(120)).map_err(|e| e.to_string())? {
                match event::read().map_err(|e| e.to_string())? {
                    Event::Key(key) if key.kind == KeyEventKind::Press => self.on_key(key),
                    _ => {}
                }
            }
        }
        Ok(())
    }
}

impl Drop for App {
    fn drop(&mut self) {
        if let Some(r) = &self.running {
            r.kill();
        }
        self.bulk_cancel.store(true, Ordering::Relaxed);
        self.clean_cancel.store(true, Ordering::Relaxed);
    }
}

pub fn fmt_space(kb: u64) -> String {
    if kb >= 1024 * 1024 {
        format!("{:.2} GB", kb as f64 / 1024.0 / 1024.0)
    } else if kb >= 1024 {
        format!("{:.1} MB", kb as f64 / 1024.0)
    } else {
        format!("{kb} KB")
    }
}

fn build_steps() -> Vec<FlowStep> {
    let s = |title: &'static str, args: &'static [&'static str], mutating: bool| FlowStep {
        title,
        args,
        mutating,
        state: StepState::Pending,
    };
    vec![
        s("设备状态检查 check", &["check"], false),
        s("改动前备份 backup", &["backup"], false),
        s("跑机型脚本 recipe", &["recipe"], true),
        s("通知渠道扫描 chan-scan", &["chan-scan"], false),
        s("关闭通知渠道 chan-off", &["chan-off", "$CHAN"], true),
        s("快应用检测 quickapp", &["quickapp"], false),
        s("关闭快应用 quickapp off", &["quickapp", "off"], true),
    ]
}

/// 单个步骤的硬上限，可用 AAC_STEP_TIMEOUT（秒）覆盖，0 表示不设限。
fn step_timeout() -> Duration {
    std::env::var("AAC_STEP_TIMEOUT")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map(Duration::from_secs)
        .filter(|d| !d.is_zero())
        .unwrap_or(Duration::from_secs(45 * 60))
}

fn detect_channels(backups: &Path, model: Option<&str>) -> String {
    let root = backups;
    let mut best: Option<(SystemTime, PathBuf)> = None;
    let Ok(rd) = std::fs::read_dir(&root) else {
        return String::new();
    };
    for entry in rd.flatten() {
        // 备份目录是 <model>-<时间>；知道机型时别拿别的机型的渠道清单去关渠道。
        if let Some(model) = model {
            let name = entry.file_name();
            if !name.to_string_lossy().starts_with(&format!("{model}-")) {
                continue;
            }
        }
        let candidate = entry.path().join("channels.tsv");
        let Ok(meta) = std::fs::metadata(&candidate) else {
            continue;
        };
        let Ok(modified) = meta.modified() else {
            continue;
        };
        if best.as_ref().map(|(t, _)| modified > *t).unwrap_or(true) {
            best = Some((modified, candidate));
        }
    }
    best.map(|(_, p)| p.display().to_string()).unwrap_or_default()
}

fn resolve_engine(arg: Option<String>) -> Result<PathBuf, String> {
    if let Some(path) = arg.or_else(|| env::var("AAC_ENGINE").ok()) {
        let candidate = PathBuf::from(path);
        if candidate.join("tool/run.py").is_file() {
            return Ok(candidate);
        }
        return Err(format!(
            "{} 里没有 tool/run.py；--engine 要指向含 tool/run.py 的引擎目录",
            candidate.display()
        ));
    }
    // 内置引擎：编译期打进二进制，首次运行释放到 ~/.local/share/aac-tui/engine-<摘要>/
    bundle::ensure_engine()
}

/// 引擎的首选解释器：显式指定 > 内置 venv > python3。
fn resolve_python(arg: Option<String>) -> (String, Option<String>) {
    let explicit = arg
        .or_else(|| env::var("AAC_PYTHON").ok())
        .filter(|p| !p.is_empty());
    if let Some(python) = explicit {
        return (python, None);
    }
    if let Ok(data) = bundle::data_dir() {
        let venv = data.join("venv");
        let python = venv.join("bin/python");
        if python.is_file() {
            return (python.display().to_string(), None);
        }
        if venv.exists() {
            return (
                "python3".to_string(),
                Some(format!(
                    "{} 里的解释器不可用（多半是系统升级后失效），请重跑：aac-tui --setup",
                    venv.display()
                )),
            );
        }
    }
    ("python3".to_string(), None)
}

/// `--setup`：在数据目录建 venv 并安装引擎需要的 Python 依赖。
fn setup(arg_python: Option<String>, engine_arg: Option<String>) -> Result<(), String> {
    let engine = resolve_engine(engine_arg)?;
    let base = bundle::data_dir()?.join("venv");
    let python = base.join("bin/python");
    let system_python = arg_python
        .or_else(|| env::var("AAC_PYTHON").ok())
        .filter(|p| !p.is_empty())
        .unwrap_or_else(|| "python3".to_string());
    let venv_ok = python.is_file()
        && std::process::Command::new(&python)
            .arg("-c")
            .arg("import sys")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
    if !venv_ok {
        println!("创建虚拟环境：{}", base.display());
        let status = std::process::Command::new(&system_python)
            .arg("-m")
            .arg("venv")
            .arg("--clear")
            .arg(&base)
            .status()
            .map_err(|e| format!("无法启动 {system_python} -m venv：{e}"))?;
        if !status.success() {
            return Err("创建虚拟环境失败（需要 python3-venv）".to_string());
        }
    }
    let req = engine.join("requirements.txt");
    println!("安装依赖：{}", req.display());
    let status = std::process::Command::new(&python)
        .arg("-m")
        .arg("pip")
        .arg("install")
        .arg("--disable-pip-version-check")
        .arg("-r")
        .arg(&req)
        .status()
        .map_err(|e| format!("无法启动 pip：{e}"))?;
    if !status.success() {
        return Err("依赖安装失败；网络不通时可先开代理再重试".to_string());
    }
    println!("完成：{}", python.display());
    Ok(())
}

fn journal_path(arg: Option<String>) -> Result<PathBuf, String> {
    let explicit = arg
        .or_else(|| env::var("AAC_JOURNAL").ok())
        .filter(|p| !p.is_empty());
    match explicit {
        Some(path) => Ok(PathBuf::from(path)),
        None => Ok(bundle::state_dir()?.join("journal.jsonl")),
    }
}

/// `--labels`：不开界面，把当前设备的「包名 → 应用名」打印出来（调试/检查用）。
fn dump_labels(adb_bin: &str) -> Result<(), String> {
    let devices = adb::list_devices(adb_bin)?;
    let device = devices
        .iter()
        .find(|d| d.state == "device")
        .ok_or_else(|| "没有在线设备（先插 USB、开 USB 调试）".to_string())?;
    let list = adb::list_packages_with_paths(adb_bin, &device.serial)?;
    let mut ok = 0usize;
    let mut miss = 0usize;
    for (pkg, apk) in list {
        match labels::read_label(adb_bin, &device.serial, &apk) {
            Ok(Some(label)) => {
                ok += 1;
                println!("{label}\t{pkg}");
            }
            Ok(None) => {
                miss += 1;
                println!("—\t{pkg}");
            }
            Err(e) => {
                miss += 1;
                println!("!{e}\t{pkg}");
            }
        }
    }
    eprintln!("解析出 {ok} 个名字，{miss} 个没解析出来");
    Ok(())
}

/// `--receipt`：不开界面，给记录里出现过的设备都重写一份纯文本回执。
fn export_receipts(adb_bin: &str, journal_path: &Path) -> Result<(), String> {
    let entries = journal::load(journal_path);
    if entries.is_empty() {
        return Err(format!("{} 里还没有记录", journal_path.display()));
    }
    let dir = journal_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("receipts");
    let mut serials: Vec<String> = Vec::new();
    for e in &entries {
        if !serials.contains(&e.serial) {
            serials.push(e.serial.clone());
        }
    }
    for serial in serials {
        let (device, android) = adb::device_info(adb_bin, &serial);
        let device = if device.is_empty() {
            serial.clone()
        } else {
            device
        };
        let path = journal::export_receipt(&dir, &serial, &device, &android, &entries)?;
        println!("{}", path.display());
    }
    Ok(())
}

fn print_help() {    println!(
        "aac-tui —— 跑「肉呆去广告」流程 + 按表单筛选/停用包 + 可回滚记录

用法：
  aac-tui [--engine <引擎目录>] [--form <表单文件>]
          [--python <解释器>] [--adb <adb 路径>] [--journal <记录文件>]
  aac-tui --setup        创建内置 venv 并安装 uiautomator2（首次使用跑一次）
  aac-tui --receipt      不开界面，直接把记录导出成纯文本回执（receipts/<序列号>.txt）
  aac-tui --labels       不开界面，把设备的「包名 → 应用名」打印出来（调试用）
  aac-tui --version      版本号与内嵌引擎摘要

  引擎：默认用编译期内嵌的 android-ad-cleaner（首次运行解包到
        ~/.local/share/aac-tui/engine-<摘要>/），$AAC_ENGINE 或 --engine 可覆盖
  默认表单：内置跨品牌清单 + ~/.config/aac-tui/forms/*.txt（运行时合并，改完不用重编译）
  备份/现场：~/.local/state/aac-tui/{{backups,captures}}
  默认记录：~/.local/state/aac-tui/journal.jsonl

界面：1 流程 · 2 前台 · 3 包筛选 · 4 发现 · 5 记录，Tab 切换，? 看快捷键。
      F5 重启 adb；记录页 M 导出纯文本回执（含机型、步骤、停用/卸载清单）。"
    );
}

pub fn run() -> Result<(), String> {
    let args: Vec<String> = env::args().skip(1).collect();
    let mut i = 0;
    let (mut engine_arg, mut py_arg, mut adb_arg, mut journal_arg, mut form_arg) =
        (None, None, None, None, None);
    let mut setup_mode = false;
    let mut receipt_mode = false;
    let mut labels_mode = false;
    while i < args.len() {
        let need = |i: usize| -> Result<String, String> {
            args.get(i + 1).cloned().ok_or_else(|| format!("{} 需要参数", args[i]))
        };
        match args[i].as_str() {
            "--engine" | "--repo" => {
                engine_arg = Some(need(i)?);
                i += 1;
            }
            "--setup" => setup_mode = true,
            "--receipt" | "--export-receipt" => receipt_mode = true,
            "--labels" => labels_mode = true,
            "--python" => {
                py_arg = Some(need(i)?);
                i += 1;
            }
            "--adb" => {
                adb_arg = Some(need(i)?);
                i += 1;
            }
            "--journal" => {
                journal_arg = Some(need(i)?);
                i += 1;
            }
            "--form" => {
                form_arg = Some(need(i)?);
                i += 1;
            }
            "-h" | "--help" => {
                print_help();
                return Ok(());
            }
            "-V" | "--version" => {
                println!("aac-tui {}（引擎 {}）", env!("CARGO_PKG_VERSION"), crate::bundle::ENGINE_HASH);
                return Ok(());
            }
            other => return Err(format!("不认识的参数：{other}（--help 看用法）")),
        }
        i += 1;
    }

    if setup_mode {
        return setup(py_arg, engine_arg);
    }
    let engine_dir = resolve_engine(engine_arg)?;
    let backups_dir = bundle::backups_dir()?;
    let captures_dir = bundle::captures_dir()?;
    let (python, python_warning) = resolve_python(py_arg);
    let adb_bin = adb_arg
        .or_else(|| env::var("AAC_ADB").ok())
        .filter(|p| !p.is_empty())
        .unwrap_or_else(|| "adb".to_string());
    let journal_path = journal_path(journal_arg)?;

    if receipt_mode {
        return export_receipts(&adb_bin, &journal_path);
    }
    if labels_mode {
        return dump_labels(&adb_bin);
    }

    let (base, base_label) = match form_arg {
        Some(path) => {
            let p = PathBuf::from(&path);
            (form::load(&p)?, p.display().to_string())
        }
        None => (form::parse(form::DEFAULT_FORM), "内置表单".to_string()),
    };
    let user = form::load_user_forms();
    let user_count = user.len();
    let entries = form::merge(base, user);
    let form_source = if user_count > 0 {
        format!("{base_label} + 用户表单 {user_count}")
    } else {
        base_label
    };

    let (tx, rx) = mpsc::channel();

    let previous_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = disable_raw_mode();
        let _ = execute!(io::stdout(), LeaveAlternateScreen, crossterm::cursor::Show);
        previous_hook(info);
    }));

    enable_raw_mode().map_err(|e| format!("进不了 raw 模式：{e}"))?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen, crossterm::cursor::Hide)
        .map_err(|e| format!("初始化终端失败：{e}"))?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend).map_err(|e| e.to_string())?;
    terminal.clear().map_err(|e| e.to_string())?;

    let mut app = App::new(
        engine_dir,
        backups_dir,
        captures_dir,
        python,
        adb_bin,
        journal_path,
        entries,
        form_source,
        tx,
        rx,
    );
    if let Some(warning) = python_warning {
        app.log(warning);
    }

    let result = app.main_loop(&mut terminal);

    disable_raw_mode().ok();
    execute!(io::stdout(), LeaveAlternateScreen, crossterm::cursor::Show).ok();

    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tab(factory: &[&str], by_user: &[&str], only: DiscoverOnly, show_all: bool) -> DiscoverTab {
        let mk = |pkg: &str, hit: bool| DiscoverItem {
            pkg: pkg.to_string(),
            brand: "测试",
            system: true,
            disabled: factory.contains(&pkg) || by_user.contains(&pkg),
            hits: if hit { vec!["activation"] } else { Vec::new() },
        };
        DiscoverTab {
            items: vec![
                mk("com.a.factory", false),
                mk("com.b.user", true),
                mk("com.c.normal", false),
            ],
            sel: 0,
            query: String::new(),
            search: false,
            show_all,
            loaded: true,
            scanning: false,
            scanned: 3,
            factory: factory.iter().map(|s| s.to_string()).collect(),
            by_user: by_user.iter().map(|s| s.to_string()).collect(),
            only,
            prev_show_all: false,
        }
    }

    #[test]
    fn discover_only_cycles_between_three_views() {
        let t = tab(&["com.a.factory"], &["com.b.user"], DiscoverOnly::All, false);
        // 默认：只有命中关键词的「可疑包」
        assert_eq!(t.visible().len(), 1);

        let t = tab(&["com.a.factory"], &["com.b.user"], DiscoverOnly::Factory, true);
        assert_eq!(t.visible().len(), 1);

        let t = tab(&["com.a.factory"], &["com.b.user"], DiscoverOnly::User, true);
        assert_eq!(t.visible(), vec![1]);

        // 回到全部 + 还原 show_all=false：可疑包列表
        let t = tab(&["com.a.factory"], &["com.b.user"], DiscoverOnly::All, false);
        assert_eq!(t.visible(), vec![1]);
        // 回到全部 + show_all=true：全部表外包
        let t = tab(&["com.a.factory"], &["com.b.user"], DiscoverOnly::All, true);
        assert_eq!(t.visible().len(), 3);
    }
}
