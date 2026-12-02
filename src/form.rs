use std::env;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

pub const DEFAULT_FORM: &str = include_str!("../forms/default.txt");

#[derive(Clone, Debug)]
pub struct FormEntry {
    pub pkg: String,
    pub note: String,
}

/// 解析表单文件：一行一个包名，`#` 开头是注释，包名后面的文字当说明。
pub fn parse(text: &str) -> Vec<FormEntry> {
    let mut out = Vec::new();
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut it = line.splitn(2, char::is_whitespace);
        let pkg = it.next().unwrap_or("").trim();
        if pkg.is_empty() || !looks_like_pkg(pkg) {
            continue;
        }
        if out.iter().any(|e: &FormEntry| e.pkg == pkg) {
            continue;
        }
        let note = it.next().unwrap_or("").trim().to_string();
        out.push(FormEntry { pkg: pkg.to_string(), note });
    }
    out
}

pub fn load(path: &Path) -> Result<Vec<FormEntry>, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("读不了表单 {}：{e}", path.display()))?;
    let entries = parse(&text);
    if entries.is_empty() {
        return Err(format!("表单 {} 里没有有效包名", path.display()));
    }
    Ok(entries)
}

fn looks_like_pkg(s: &str) -> bool {
    s.contains('.')
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// 用户表单目录：`$XDG_CONFIG_HOME/aac-tui/forms`（默认 `~/.config/...`）。
pub fn user_dir() -> PathBuf {
    let base = env::var("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            env::var("HOME")
                .map(|h| PathBuf::from(h).join(".config"))
                .unwrap_or_else(|_| PathBuf::from("."))
        });
    base.join("aac-tui/forms")
}

pub fn user_form_path() -> PathBuf {
    user_dir().join("custom.txt")
}

/// 读取用户表单目录下所有 `.txt`，按文件名排序后合并去重。
pub fn load_user_forms() -> Vec<FormEntry> {
    let dir = user_dir();
    let Ok(rd) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().map(|x| x == "txt").unwrap_or(false))
        .collect();
    files.sort();
    let mut out: Vec<FormEntry> = Vec::new();
    for file in files {
        let Ok(text) = fs::read_to_string(&file) else {
            continue;
        };
        for entry in parse(&text) {
            if !out.iter().any(|e| e.pkg == entry.pkg) {
                out.push(entry);
            }
        }
    }
    out
}

/// 把 `extra` 里还没出现在 `base` 中的条目追加到后面。
pub fn merge(base: Vec<FormEntry>, extra: Vec<FormEntry>) -> Vec<FormEntry> {
    let mut out = base;
    for entry in extra {
        if !out.iter().any(|e| e.pkg == entry.pkg) {
            out.push(entry);
        }
    }
    out
}

/// 把包追加到 `custom.txt`；已经存在时返回 `Ok(false)`，不重复写。
pub fn append_user_form(pkg: &str, note: &str) -> Result<bool, String> {
    let path = user_form_path();
    let existing = fs::read_to_string(&path).unwrap_or_default();
    if parse(&existing).iter().any(|e| e.pkg == pkg) {
        return Ok(false);
    }
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)
            .map_err(|e| format!("建目录 {} 失败：{e}", dir.display()))?;
    }
    let mut text = String::new();
    if existing.is_empty() {
        text.push_str("# 在「发现」页按 i 加入的包，可以手工编辑\n");
    }
    text.push_str(pkg);
    let note = note.trim();
    if !note.is_empty() {
        text.push_str("  ");
        text.push_str(note);
    }
    text.push('\n');
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .map_err(|e| format!("打开 {} 失败：{e}", path.display()))?;
    file.write_all(text.as_bytes())
        .map_err(|e| format!("写 {} 失败：{e}", path.display()))?;
    Ok(true)
}

/// 包名里能认出来的品牌，用于界面上的分组提示。
pub fn brand_of(pkg: &str) -> &'static str {
    if pkg.starts_with("com.hihonor") {
        "荣耀"
    } else if pkg.starts_with("com.huawei") {
        "华为"
    } else if pkg.starts_with("com.miui") || pkg.starts_with("com.xiaomi") {
        "小米"
    } else if pkg.starts_with("com.oppo") || pkg.starts_with("com.coloros") || pkg.starts_with("com.oplus")
    {
        "OPPO"
    } else if pkg.starts_with("com.vivo") {
        "vivo"
    } else if pkg.starts_with("com.meizu") {
        "魅族"
    } else if pkg.starts_with("cn.nubia") || pkg.starts_with("com.zui") {
        "努比亚"
    } else if pkg.starts_with("com.cmcc") {
        "移动"
    } else if pkg.starts_with("com.motorola") {
        "摩托罗拉"
    } else {
        "通用"
    }
}
