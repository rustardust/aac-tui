use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Entry {
    pub ts: String,
    pub serial: String,
    pub pkg: String,
    /// 工作流步骤：流程 / 前台 / 包筛选 / 发现 / Google 批量 / 回滚
    #[serde(default)]
    pub stage: String,
    /// disable / enable / launch / stop / clear / uninstall / uninstall-keep /
    /// restore / lock / unlock
    pub action: String,
    pub ok: bool,
    pub prev: String,
    pub now: String,
    pub note: String,
}

impl Entry {
    pub fn action_label(&self) -> &'static str {
        match self.action.as_str() {
            "disable" => "停用",
            "enable" => "启用",
            "launch" => "运行",
            "stop" => "强行停止",
            "clear" => "清除数据",
            "uninstall" => "卸载",
            "uninstall-keep" => "卸载保留数据",
            "restore" => "恢复",
            "lock" => "卸载锁定开",
            "unlock" => "卸载锁定关",
            _ => "?",
        }
    }

    pub fn stage_label(&self) -> &str {
        if self.stage.is_empty() {
            "未标注"
        } else {
            &self.stage
        }
    }

    /// 这条记录能否撤销：停用→启用，卸载→恢复系统软件。
    pub fn rollback_action(&self) -> Option<&'static str> {
        match self.action.as_str() {
            "disable" => Some("enable"),
            "uninstall" | "uninstall-keep" => Some("restore"),
            _ => None,
        }
    }
}

pub fn load(path: &Path) -> Vec<Entry> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|l| serde_json::from_str::<Entry>(l).ok())
        .collect()
}

pub fn append(path: &Path, entry: &Entry) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("建目录 {}：{e}", dir.display()))?;
    }
    let line = serde_json::to_string(entry).map_err(|e| e.to_string())?;
    let mut f = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|e| format!("打开 {}：{e}", path.display()))?;
    writeln!(f, "{line}").map_err(|e| format!("写 {}：{e}", path.display()))
}

/// 显示宽度（CJK 记 2），用于对齐。
fn width(s: &str) -> usize {
    s.chars().map(|c| if (c as u32) < 0x2e80 { 1 } else { 2 }).sum()
}

fn pad(s: &str, w: usize) -> String {
    format!("{s}{}", " ".repeat(w.saturating_sub(width(s))))
}

/// 文件名里只留安全字符，空格保留（用户要求「时间 机型 序列号」这种可读名字）。
fn file_safe(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_alphanumeric() || c == ' ' || c == '-' || c == '_' || c == '.' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// 导出纯文本回执：`receipts/<生成时间> <机型> <序列号>.txt`。
/// 每次完整重写该设备的全部历史，并删掉这台设备上一版回执，
/// adb 断连/重连不会分裂成多份。
pub fn export_receipt(
    dir: &Path,
    serial: &str,
    device: &str,
    android: &str,
    entries: &[Entry],
) -> Result<PathBuf, String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("建目录 {}：{e}", dir.display()))?;
    let now = chrono::Local::now();
    let stamp = now.format("%Y%m%d%H%M%S").to_string();
    let name = if android.is_empty() {
        device.to_string()
    } else {
        format!("{device}（Android {android}）")
    };
    // 读不到机型（手机没连）时别把序列号写两遍。
    let base = if device.is_empty() || device == serial {
        file_safe(serial)
    } else {
        format!("{} {}", file_safe(device), file_safe(serial))
    };
    let path = dir.join(format!("{stamp} {base}.txt"));

    let mut mine: Vec<&Entry> = entries.iter().filter(|e| e.serial == serial).collect();
    mine.sort_by(|a, b| a.ts.cmp(&b.ts));

    let ok = mine.iter().filter(|e| e.ok).count();
    let fail = mine.len() - ok;
    let mut out = String::new();
    out.push_str("aac-tui 操作回执\n");
    out.push_str(&format!("机型：{name}\n"));
    out.push_str(&format!("序列号：{serial}\n"));
    out.push_str(&format!(
        "生成：{}\n",
        now.format("%Y-%m-%d %H:%M:%S")
    ));
    match (mine.first(), mine.last()) {
        (Some(a), Some(b)) => out.push_str(&format!(
            "记录：{} 条（成功 {ok}，失败 {fail}）  {} ~ {}\n",
            mine.len(),
            a.ts,
            b.ts
        )),
        _ => out.push_str("记录：0 条\n"),
    }

    out.push_str("\n一、每一步\n");
    if mine.is_empty() {
        out.push_str("  （无）\n");
    }
    for e in &mine {
        let time = e.ts.split_once(' ').map(|(_, t)| t).unwrap_or(&e.ts);
        let mut line = format!(
            "  {}  {}  {}  {}{}",
            pad(time, 8),
            pad(e.stage_label(), 8),
            pad(e.action_label(), 8),
            pad(&e.pkg, 40),
            if e.ok { "成功" } else { "失败" }
        );
        if !e.prev.is_empty() || !e.now.is_empty() {
            line.push_str(&format!("  {} → {}", e.prev, e.now));
        }
        // 备注只在带来额外信息时才写（例如失败原因），别和「变化」重复一遍。
        let redundant = !e.now.is_empty() && e.note.contains(&e.now);
        if !e.note.is_empty() && !redundant {
            line.push_str(&format!("  （{}）", e.note));
        }
        out.push_str(&line);
        out.push('\n');
    }

    let list = |out: &mut String, title: &str, pick: &dyn Fn(&str) -> bool| {
        let hits: Vec<&&Entry> = mine.iter().filter(|e| pick(&e.action)).collect();
        if hits.is_empty() {
            out.push_str(&format!("  {title}：无\n"));
            return;
        }
        let pkgs: Vec<&str> = hits.iter().map(|e| e.pkg.as_str()).collect();
        let failed = hits.iter().filter(|e| !e.ok).count();
        out.push_str(&format!(
            "  {title} {} 个{}{}：{}\n",
            hits.len(),
            if failed > 0 { "（其中失败 " } else { "" },
            if failed > 0 {
                format!("{failed} 个）")
            } else {
                String::new()
            },
            pkgs.join("、")
        ));
    };
    out.push_str("\n二、合计\n");
    list(&mut out, "停用", &|a| a == "disable");
    list(&mut out, "启用", &|a| a == "enable");
    list(&mut out, "卸载", &|a| a == "uninstall" || a == "uninstall-keep");
    list(&mut out, "其它", &|a| {
        !matches!(a, "disable" | "enable" | "uninstall" | "uninstall-keep")
    });
    out.push_str("\n  停用/卸载可在「记录」页勾选后一键回滚；本文件每次操作后自动重写。\n");

    std::fs::write(&path, out).map_err(|e| format!("写 {}：{e}", path.display()))?;
    // 历史回执保留（文件名带时间戳，按名字排序就是按时间排序），
    // 只给同一台设备设个上限，免得目录无限长；顺带清掉旧版 .md。
    const KEEP_PER_DEVICE: usize = 30;
    if let Ok(read) = std::fs::read_dir(dir) {
        let tail = format!(" {}.txt", file_safe(serial));
        let md = format!("{}.md", file_safe(serial));
        let mut mine: Vec<PathBuf> = Vec::new();
        for entry in read.flatten() {
            let p = entry.path();
            let fname = entry.file_name().to_string_lossy().to_string();
            if p == path {
                continue;
            }
            if fname == md {
                let _ = std::fs::remove_file(&p);
            } else if fname.ends_with(&tail) || fname == format!("{}.txt", file_safe(serial)) {
                mine.push(p);
            }
        }
        mine.sort();
        let drop = mine.len().saturating_sub(KEEP_PER_DEVICE - 1);
        for p in mine.into_iter().take(drop) {
            let _ = std::fs::remove_file(p);
        }
    }
    Ok(path)
}

/// (serial, pkg) → 最后一条记录的动作，用来判断“当前到底是停用还是启用”。
pub fn latest_actions(entries: &[Entry]) -> HashMap<(String, String), String> {
    let mut map = HashMap::new();
    for e in entries {
        map.insert((e.serial.clone(), e.pkg.clone()), e.action.clone());
    }
    map
}
