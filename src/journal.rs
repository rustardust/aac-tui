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

/// 导出 Markdown 回执。一台设备固定一个文件（`<序列号>.md`），
/// 每次完整重写该设备的全部历史，adb 断连/重连不会分裂成多份。
pub fn export_receipt(dir: &Path, serial: &str, entries: &[Entry]) -> Result<PathBuf, String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("建目录 {}：{e}", dir.display()))?;
    let safe_serial: String = serial
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    let path = dir.join(format!("{safe_serial}.md"));

    let mut mine: Vec<&Entry> = entries.iter().filter(|e| e.serial == serial).collect();
    mine.sort_by(|a, b| a.ts.cmp(&b.ts));

    let mut out = String::new();
    out.push_str("# aac-tui 操作回执\n\n");
    out.push_str(&format!(
        "- 设备：`{serial}`\n- 生成时间：{}\n- 记录条数：{}\n\n",
        chrono::Local::now().format("%Y-%m-%d %H:%M:%S"),
        mine.len()
    ));

    let mut by_stage: HashMap<&str, (usize, usize, usize)> = HashMap::new();
    for e in &mine {
        let slot = by_stage.entry(e.stage_label()).or_default();
        slot.0 += 1;
        if e.ok {
            slot.1 += 1;
        } else {
            slot.2 += 1;
        }
    }
    out.push_str("## 按步骤汇总\n\n");
    out.push_str("| 步骤 | 记录 | 成功 | 失败 |\n|---|---:|---:|---:|\n");
    let mut stages: Vec<_> = by_stage.into_iter().collect();
    stages.sort_by(|a, b| a.0.cmp(b.0));
    for (stage, (total, ok, fail)) in stages {
        out.push_str(&format!("| {stage} | {total} | {ok} | {fail} |\n"));
    }
    out.push('\n');

    out.push_str("## 明细\n\n");
    out.push_str("| 时间 | 步骤 | 操作 | 包名 | 结果 | 之前 | 之后 | 说明 |\n");
    out.push_str("|---|---|---|---|---|---|---|---|\n");
    for e in &mine {
        let cell = |s: &str| s.replace('|', "\\|").replace('\n', " ");
        out.push_str(&format!(
            "| {} | {} | {} | `{}` | {} | {} | {} | {} |\n",
            e.ts,
            cell(e.stage_label()),
            e.action_label(),
            e.pkg,
            if e.ok { "✔" } else { "✖ 失败" },
            cell(&e.prev),
            cell(&e.now),
            cell(&e.note),
        ));
    }
    if mine.is_empty() {
        out.push_str("| - | - | - | - | - | - | - | 暂无记录 |\n");
    }

    std::fs::write(&path, out).map_err(|e| format!("写 {}：{e}", path.display()))?;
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
