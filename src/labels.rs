//! 从 APK 里读应用名（`<application android:label>`）。
//!
//! adb 没有「给我应用名」的命令：`pm list packages` 只有包名，`dumpsys package`
//! 只有 `labelRes` 这种资源 id。所以这里自己读：
//!
//! 1. `pm list packages -f` 拿到 APK 路径；
//! 2. 只从设备上抓需要的几段字节（zip 尾目录、AndroidManifest.xml、resources.arsc），
//!    不整包 pull（预装应用动辄 100 MB）；
//! 3. 解析二进制 XML 拿 label；是 `@string/...` 就去 resources.arsc 里查。
//!
//! 结果按设备缓存在 `~/.local/state/aac-tui/labels/<序列号>.tsv`，
//! 下次启动直接用，包重装了（路径变了）才重新解析。

use std::collections::HashMap;
use std::io::Read;
use std::path::PathBuf;

use crate::adb;
use crate::bundle;

/// zip 尾目录读这么多字节就够（EOCD 在最后 22 字节，留足注释的余量）。
const TAIL: u64 = 64 * 1024;
/// 局部文件头 + 文件名 + extra 的余量。
const LOCAL_SLACK: u64 = 4 * 1024;

/// 一台设备的「包名 → (APK, 应用名)」。
pub type Labels = HashMap<String, (String, String)>;

pub fn cache_path(serial: &str) -> Option<PathBuf> {
    bundle::labels_dir()
        .ok()
        .map(|dir| dir.join(format!("{}.tsv", file_safe(serial))))
}

pub fn load_cache(serial: &str) -> Labels {
    let Some(path) = cache_path(serial) else {
        return Labels::new();
    };
    let Ok(text) = std::fs::read_to_string(&path) else {
        return Labels::new();
    };
    text.lines()
        .filter_map(|line| {
            let mut it = line.split('\t');
            let (pkg, apk, label) = (it.next()?, it.next()?, it.next()?);
            (!pkg.is_empty() && !label.is_empty())
                .then(|| (pkg.to_string(), (apk.to_string(), label.to_string())))
        })
        .collect()
}

pub fn save_cache(serial: &str, labels: &Labels) {
    let Some(path) = cache_path(serial) else {
        return;
    };
    let mut keys: Vec<&String> = labels.keys().collect();
    keys.sort();
    let mut text = String::new();
    for pkg in keys {
        let (apk, label) = &labels[pkg];
        text.push_str(&format!("{pkg}\t{apk}\t{label}\n"));
    }
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(&path, text);
}

/// 文件名安全化：序列号里偶尔有 `:` `/`。
pub fn file_safe(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// 读一个包的应用名；解析不出来返回 `Ok(None)`（界面退回显示包名）。
pub fn read_label(adb_bin: &str, serial: &str, apk: &str) -> Result<Option<String>, String> {
    let entries = zip_entries(adb_bin, serial, apk)?;
    let Some(manifest) = entries.get("AndroidManifest.xml") else {
        return Ok(None);
    };
    let xml = read_entry(adb_bin, serial, apk, manifest)?;
    match axml_label(&xml) {
        Some(Label::Text(text)) => Ok(Some(text)),
        Some(Label::Ref(id)) => {
            let Some(arsc) = entries.get("resources.arsc") else {
                return Ok(None);
            };
            let table = read_entry(adb_bin, serial, apk, arsc)?;
            Ok(arsc_lookup(&table, id))
        }
        None => Ok(None),
    }
}

// ---------------------------------------------------------------- 本地 APK

fn local_slice(path: &std::path::Path, off: u64, len: usize) -> Result<Vec<u8>, String> {
    use std::io::Seek;
    let mut f = std::fs::File::open(path).map_err(|e| format!("{}：{e}", path.display()))?;
    f.seek(std::io::SeekFrom::Start(off))
        .map_err(|e| format!("{}：{e}", path.display()))?;
    let mut buf = vec![0u8; len];
    let mut got = 0usize;
    while got < len {
        match f.read(&mut buf[got..]) {
            Ok(0) => break,
            Ok(n) => got += n,
            Err(e) => return Err(format!("{}：{e}", path.display())),
        }
    }
    buf.truncate(got);
    Ok(buf)
}

fn local_entries(path: &std::path::Path) -> Result<HashMap<String, Entry>, String> {
    let size = std::fs::metadata(path)
        .map_err(|e| format!("{}：{e}", path.display()))?
        .len();
    let tail_len = TAIL.min(size);
    let tail = local_slice(path, size - tail_len, tail_len as usize)?;
    let (cd_off, cd_size) =
        parse_eocd(&tail).ok_or_else(|| format!("{}：不是完整的 zip（zip64？）", path.display()))?;
    let cd = local_slice(path, cd_off, cd_size as usize)?;
    Ok(parse_cd(&cd))
}

fn local_entry(path: &std::path::Path, entry: &Entry) -> Result<Vec<u8>, String> {
    let want = 30 + LOCAL_SLACK + entry.csize;
    let buf = local_slice(path, entry.lho, want as usize)?;
    entry_payload(&buf, entry).ok_or_else(|| format!("{}：zip 条目解压失败", path.display()))
}

/// 本地 APK 的（包名, 应用名），用来在「安装 APK」页认人。读不出来就返回 None。
pub fn local_apk_info(path: &std::path::Path) -> Option<(String, Option<String>)> {
    // .apks/.xapk/.apkm 是 zip 套 zip：把里面的 base.apk 落到临时文件再读。
    let ext = path
        .extension()
        .map(|x| x.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    if matches!(ext.as_str(), "apks" | "xapk" | "apkm") {
        let entries = local_entries(path).ok()?;
        let key = entries
            .keys()
            .find(|k| k.to_ascii_lowercase().ends_with("base.apk"))
            .cloned()?;
        let data = local_entry(path, entries.get(&key)?).ok()?;
        let tmp = std::env::temp_dir().join(format!(
            "aac-base-{}-{}.apk",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::write(&tmp, &data).ok()?;
        let info = local_apk_info(&tmp);
        let _ = std::fs::remove_file(&tmp);
        return info;
    }
    let entries = local_entries(path).ok()?;
    let man = entries.get("AndroidManifest.xml")?;
    let xml = local_entry(path, man).ok()?;
    let pkg = axml_manifest_package(&xml)?;
    let label = match axml_label(&xml) {
        Some(Label::Text(text)) => Some(text),
        Some(Label::Ref(id)) => entries
            .get("resources.arsc")
            .and_then(|e| local_entry(path, e).ok())
            .and_then(|table| arsc_lookup(&table, id)),
        None => None,
    };
    Some((pkg, label))
}

// ---------------------------------------------------------------- zip

#[derive(Clone, Copy, Debug)]
struct Entry {
    method: u16,
    csize: u64,
    lho: u64,
}

fn zip_entries(
    adb_bin: &str,
    serial: &str,
    apk: &str,
) -> Result<HashMap<String, Entry>, String> {
    let tail = adb::exec_out(adb_bin, serial, &format!("tail -c {TAIL} '{apk}'"))?;
    let (cd_off, cd_size) = parse_eocd(&tail)
        .ok_or_else(|| format!("{apk}：读不到 zip 目录（zip64 或分裂 APK？）"))?;
    let cd = adb::exec_out(
        adb_bin,
        serial,
        &format!("tail -c +{} '{apk}' | head -c {cd_size}", cd_off + 1),
    )?;
    Ok(parse_cd(&cd))
}

/// EOCD：返回（中央目录偏移, 中央目录长度）。
fn parse_eocd(tail: &[u8]) -> Option<(u64, u64)> {
    let pos = tail.windows(4).rposition(|w| w == b"PK\x05\x06")?;
    let buf = tail.get(pos..pos + 22)?;
    let cd_size = read_u32(buf, 12)? as u64;
    let cd_off = read_u32(buf, 16)? as u64;
    if cd_off == 0xFFFF_FFFF || cd_size == 0xFFFF_FFFF {
        return None;
    }
    Some((cd_off, cd_size))
}

fn parse_cd(cd: &[u8]) -> HashMap<String, Entry> {
    let mut out = HashMap::new();
    let mut off = 0usize;
    while off + 46 <= cd.len() && &cd[off..off + 4] == b"PK\x01\x02" {
        let (Some(method), Some(csize), Some(nlen), Some(elen), Some(clen), Some(lho)) = (
            read_u16(cd, off + 10),
            read_u32(cd, off + 20),
            read_u16(cd, off + 28),
            read_u16(cd, off + 30),
            read_u16(cd, off + 32),
            read_u32(cd, off + 42),
        ) else {
            break;
        };
        let start = off + 46;
        let end = start + nlen as usize;
        if end > cd.len() {
            break;
        }
        let name = String::from_utf8_lossy(&cd[start..end]).into_owned();
        out.insert(
            name,
            Entry {
                method,
                csize: csize as u64,
                lho: lho as u64,
            },
        );
        off = end + elen as usize + clen as usize;
    }
    out
}

/// 只抓这一个条目的字节（局部文件头 + 没用到的名字/extra + 压缩后的数据）。
fn read_entry(adb_bin: &str, serial: &str, apk: &str, entry: &Entry) -> Result<Vec<u8>, String> {
    let want = 30 + LOCAL_SLACK + entry.csize;
    let buf = adb::exec_out(
        adb_bin,
        serial,
        &format!("tail -c +{} '{apk}' | head -c {want}", entry.lho + 1),
    )?;
    entry_payload(&buf, entry).ok_or_else(|| format!("{apk}：zip 条目解压失败"))
}

fn entry_payload(buf: &[u8], entry: &Entry) -> Option<Vec<u8>> {
    if buf.len() < 30 || &buf[0..4] != b"PK\x03\x04" {
        return None;
    }
    let nlen = read_u16(buf, 26)? as usize;
    let elen = read_u16(buf, 28)? as usize;
    let start = 30 + nlen + elen;
    let end = start + entry.csize as usize;
    let raw = buf.get(start..end)?;
    match entry.method {
        0 => Some(raw.to_vec()),
        8 => {
            let mut out = Vec::new();
            flate2::read::DeflateDecoder::new(raw)
                .read_to_end(&mut out)
                .ok()?;
            Some(out)
        }
        _ => None,
    }
}

// ---------------------------------------------------------------- 二进制 XML

#[derive(Debug)]
enum Label {
    Text(String),
    Ref(u32),
}

const RES_STRING_POOL: u16 = 0x0001;
const RES_XML_START_ELEMENT: u16 = 0x0102;

fn axml_label(buf: &[u8]) -> Option<Label> {
    let mut off = read_u16(buf, 2)? as usize; // 文件头长度
    let mut strings: Vec<String> = Vec::new();
    while off + 8 <= buf.len() {
        let typ = read_u16(buf, off)?;
        let size = read_u32(buf, off + 4)? as usize;
        if size < 8 {
            return None;
        }
        match typ {
            RES_STRING_POOL => strings = str_pool(buf, off)?,
            RES_XML_START_ELEMENT => {
                let name_index = read_u32(buf, off + 20)? as usize;
                let attr_start = read_u16(buf, off + 24)? as usize;
                let attr_size = read_u16(buf, off + 26)? as usize;
                let attr_count = read_u16(buf, off + 28)? as usize;
                let name = strings.get(name_index).cloned().unwrap_or_default();
                if name == "application" {
                    for i in 0..attr_count {
                        let a = off + 16 + attr_start + i * attr_size.max(1);
                        let attr_name = strings
                            .get(read_u32(buf, a + 4)? as usize)
                            .cloned()
                            .unwrap_or_default();
                        if attr_name != "label" {
                            continue;
                        }
                        let dtype = *buf.get(a + 15)?;
                        let data = read_u32(buf, a + 16)?;
                        return match dtype {
                            0x03 => strings.get(data as usize).map(|s| Label::Text(s.clone())),
                            0x01 => Some(Label::Ref(data)),
                            _ => None,
                        };
                    }
                }
            }
            _ => {}
        }
        off += size;
    }
    None
}

/// 读 APK 里 `<manifest package="…">` 的包名（用来确认「这个 apk 是不是那个包」）。
pub fn read_package_name(adb: &str, serial: &str, apk: &str) -> Result<Option<String>, String> {
    let entries = zip_entries(adb, serial, apk)?;
    let Some(man) = entries.get("AndroidManifest.xml") else {
        return Ok(None);
    };
    let buf = read_entry(adb, serial, apk, man)?;
    Ok(axml_manifest_package(&buf))
}

fn axml_manifest_package(buf: &[u8]) -> Option<String> {
    let mut off = read_u16(buf, 2)? as usize;
    let mut strings: Vec<String> = Vec::new();
    while off + 8 <= buf.len() {
        let typ = read_u16(buf, off)?;
        let size = read_u32(buf, off + 4)? as usize;
        if size < 8 {
            return None;
        }
        match typ {
            RES_STRING_POOL => strings = str_pool(buf, off)?,
            RES_XML_START_ELEMENT => {
                let name_index = read_u32(buf, off + 20)? as usize;
                let attr_start = read_u16(buf, off + 24)? as usize;
                let attr_size = read_u16(buf, off + 26)? as usize;
                let attr_count = read_u16(buf, off + 28)? as usize;
                if strings.get(name_index).map(|s| s.as_str()) != Some("manifest") {
                    off += size;
                    continue;
                }
                for i in 0..attr_count {
                    let a = off + 16 + attr_start + i * attr_size.max(1);
                    let attr_name = strings
                        .get(read_u32(buf, a + 4)? as usize)
                        .cloned()
                        .unwrap_or_default();
                    if attr_name != "package" {
                        continue;
                    }
                    return strings.get(read_u32(buf, a + 16)? as usize).cloned();
                }
                return None;
            }
            _ => {}
        }
        off += size;
    }
    None
}

fn str_pool(buf: &[u8], off: usize) -> Option<Vec<String>> {
    let count = read_u32(buf, off + 8)? as usize;
    let flags = read_u32(buf, off + 16)?;
    let strings_start = read_u32(buf, off + 20)? as usize;
    let utf8 = flags & 0x100 != 0;
    let base = off.checked_add(strings_start)?;
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let rel = read_u32(buf, off + 28 + i * 4)? as usize;
        let mut p = base + rel;
        if utf8 {
            let (_, n) = utf8_len(buf, p)?;
            p = n;
            let (len, n) = utf8_len(buf, p)?;
            let s = buf.get(n..n + len)?;
            out.push(String::from_utf8_lossy(s).into_owned());
        } else {
            let mut n = read_u16(buf, p)? as usize;
            p += 2;
            if n & 0x8000 != 0 {
                n = ((n & 0x7fff) << 16) | read_u16(buf, p)? as usize;
                p += 2;
            }
            let bytes = buf.get(p..p + n * 2)?;
            let units: Vec<u16> = bytes
                .chunks_exact(2)
                .map(|c| u16::from_le_bytes([c[0], c[1]]))
                .collect();
            out.push(String::from_utf16_lossy(&units));
        }
    }
    Some(out)
}

/// UTF-8 字符串池里的长度字段（1 或 2 字节），返回（长度, 内容起点）。
fn utf8_len(buf: &[u8], p: usize) -> Option<(usize, usize)> {
    let first = *buf.get(p)?;
    if first & 0x80 == 0 {
        Some((first as usize, p + 1))
    } else {
        let second = *buf.get(p + 1)?;
        Some((((first as usize & 0x7f) << 8) | second as usize, p + 2))
    }
}

// ---------------------------------------------------------------- 资源表

const RES_TABLE_PACKAGE: u16 = 0x0200;
const RES_TABLE_TYPE: u16 = 0x0201;

fn arsc_lookup(buf: &[u8], resid: u32) -> Option<String> {
    let hsz = read_u16(buf, 2)? as usize;
    let total = (read_u32(buf, 4)? as usize).min(buf.len());
    let mut global: Vec<String> = Vec::new();
    let mut off = hsz;
    while off + 8 <= total {
        let typ = read_u16(buf, off)?;
        let size = read_u32(buf, off + 4)? as usize;
        if typ == RES_STRING_POOL {
            global = str_pool(buf, off)?;
            break;
        }
        if size < 8 {
            return None;
        }
        off += size;
    }
    if global.is_empty() {
        return None;
    }

    let want_type = ((resid >> 16) & 0xff) as u8;
    let want_entry = (resid & 0xffff) as usize;
    let mut best: Option<(i32, String)> = None;

    let mut off = hsz;
    while off + 8 <= total {
        let typ = read_u16(buf, off)?;
        let hsz2 = read_u16(buf, off + 2)? as usize;
        let size = read_u32(buf, off + 4)? as usize;
        if size < 8 {
            return None;
        }
        if typ == RES_TABLE_PACKAGE {
            let mut p = off + hsz2;
            let end = (off + size).min(total);
            while p + 8 <= end {
                let t2 = read_u16(buf, p)?;
                let h2 = read_u16(buf, p + 2)? as usize;
                let s2 = read_u32(buf, p + 4)? as usize;
                if s2 < 8 {
                    break;
                }
                if t2 == RES_TABLE_TYPE && p + s2 <= total {
                    if let Some((score, text)) =
                        type_entry(buf, p, h2, want_type, want_entry, &global)
                    {
                        if best.as_ref().map(|(b, _)| score > *b).unwrap_or(true) {
                            best = Some((score, text));
                        }
                    }
                }
                p += s2;
            }
        }
        off += size;
    }
    best.map(|(_, text)| text)
}

fn type_entry(
    buf: &[u8],
    p: usize,
    hsz: usize,
    want_type: u8,
    want_entry: usize,
    global: &[String],
) -> Option<(i32, String)> {
    if *buf.get(p + 8)? != want_type {
        return None;
    }
    let flags = *buf.get(p + 9)?;
    let count = read_u32(buf, p + 12)? as usize;
    let entries_start = read_u32(buf, p + 16)? as usize;
    if want_entry >= count {
        return None;
    }
    // 三种编码：普通 u32 偏移、稀疏（idx+偏移 对）、u16 偏移（单位 4 字节）。
    let offset = if flags & 0x01 != 0 {
        let mut found = None;
        for i in 0..count {
            let at = p + hsz + i * 4;
            if read_u16(buf, at)? as usize != want_entry {
                continue;
            }
            found = Some(read_u16(buf, at + 2)? as usize * 4);
            break;
        }
        found?
    } else if flags & 0x02 != 0 {
        let raw = read_u16(buf, p + hsz + want_entry * 2)?;
        if raw == 0xFFFF {
            return None;
        }
        raw as usize * 4
    } else {
        let raw = read_u32(buf, p + hsz + want_entry * 4)?;
        if raw == 0xFFFF_FFFF {
            return None;
        }
        raw as usize
    };
    let entry = p + entries_start + offset;
    let entry_size = read_u16(buf, entry)? as usize;
    let entry_flags = read_u16(buf, entry + 2)?;
    if entry_flags & 0x0001 != 0 {
        return None; // 复杂条目（bag/数组），label 不会是这种
    }
    let value = entry + entry_size.max(8);
    let dtype = *buf.get(value + 3)?;
    let data = read_u32(buf, value + 4)? as usize;
    if dtype != 0x03 {
        return None;
    }
    let text = global.get(data)?.clone();
    Some((locale_score(buf, p + 20, hsz.saturating_sub(20)), text))
}

/// 默认语言 0 分，`zh` 1 分，`zh-TW/HK` 2 分，`zh-CN` 3 分：挑最像中文的 label。
fn locale_score(buf: &[u8], cfg: usize, len: usize) -> i32 {
    if len < 12 {
        return 0;
    }
    let Some(lang) = buf.get(cfg + 8..cfg + 10) else {
        return 0;
    };
    let Some(country) = buf.get(cfg + 10..cfg + 12) else {
        return 0;
    };
    if lang != b"zh" {
        return 0;
    }
    match country {
        b"CN" => 3,
        b"TW" | b"HK" => 2,
        _ => 1,
    }
}

// ---------------------------------------------------------------- 小工具

fn read_u16(buf: &[u8], off: usize) -> Option<u16> {
    Some(u16::from_le_bytes(buf.get(off..off + 2)?.try_into().ok()?))
}

fn read_u32(buf: &[u8], off: usize) -> Option<u32> {
    Some(u32::from_le_bytes(buf.get(off..off + 4)?.try_into().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 造一个最小的 zip（一条 deflate 条目），验证「尾目录→局部头→解压」这条链。
    fn tiny_zip(name: &str, content: &[u8]) -> (Vec<u8>, Entry) {
        let mut comp = Vec::new();
        let mut enc =
            flate2::write::DeflateEncoder::new(&mut comp, flate2::Compression::default());
        std::io::Write::write_all(&mut enc, content).unwrap();
        std::io::Write::flush(&mut enc).unwrap();
        drop(enc);

        let mut zip = Vec::new();
        zip.extend_from_slice(b"PK\x03\x04");
        zip.extend_from_slice(&20u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&8u16.to_le_bytes());
        zip.extend_from_slice(&[0u8; 8]);
        zip.extend_from_slice(&(comp.len() as u32).to_le_bytes());
        zip.extend_from_slice(&(content.len() as u32).to_le_bytes());
        zip.extend_from_slice(&(name.len() as u16).to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(name.as_bytes());
        zip.extend_from_slice(&comp);

        let cd_off = zip.len();
        zip.extend_from_slice(b"PK\x01\x02");
        zip.extend_from_slice(&20u16.to_le_bytes());
        zip.extend_from_slice(&20u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&8u16.to_le_bytes());
        zip.extend_from_slice(&[0u8; 8]);
        zip.extend_from_slice(&(comp.len() as u32).to_le_bytes());
        zip.extend_from_slice(&(content.len() as u32).to_le_bytes());
        zip.extend_from_slice(&(name.len() as u16).to_le_bytes());
        zip.extend_from_slice(&[0u8; 12]); // elen/clen/disk/intattr/extattr
        zip.extend_from_slice(&0u32.to_le_bytes()); // 局部头偏移
        zip.extend_from_slice(name.as_bytes());
        let cd_size = zip.len() - cd_off;

        zip.extend_from_slice(b"PK\x05\x06");
        zip.extend_from_slice(&[0u8; 4]);
        zip.extend_from_slice(&1u16.to_le_bytes());
        zip.extend_from_slice(&1u16.to_le_bytes());
        zip.extend_from_slice(&(cd_size as u32).to_le_bytes());
        zip.extend_from_slice(&(cd_off as u32).to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());

        (
            zip,
            Entry {
                method: 8,
                csize: comp.len() as u64,
                lho: 0,
            },
        )
    }

    #[test]
    fn reads_entry_out_of_zip_bytes() {
        let (zip, entry) = tiny_zip("hello.txt", "你好，世界".as_bytes());
        let (cd_off, cd_size) = parse_eocd(&zip).expect("EOCD");
        assert_eq!(cd_off as usize + cd_size as usize, zip.len() - 22);
        let entries = parse_cd(&zip[cd_off as usize..]);
        let found = entries.get("hello.txt").expect("中央目录里有条目");
        assert_eq!(found.csize, entry.csize);
        let payload = entry_payload(&zip, found).expect("解压");
        assert_eq!(String::from_utf8(payload).unwrap(), "你好，世界");
    }

    #[test]
    fn file_safe_keeps_serial_readable() {
        assert_eq!(file_safe("ZY32N7NFBM"), "ZY32N7NFBM");
        assert_eq!(file_safe("emulator-5554"), "emulator-5554");
        assert_eq!(file_safe("a:b/c"), "a_b_c");
    }
}



/// 把 `.apks`（zip：base + split）里的所有 `.apk` 取出来，供 `adb install-multiple` 用。
pub fn extract_apks(path: &std::path::Path, out_dir: &std::path::Path) -> Result<Vec<std::path::PathBuf>, String> {
    let entries = local_entries(path)?;
    std::fs::create_dir_all(out_dir).map_err(|e| format!("{}：{e}", out_dir.display()))?;
    let mut out = Vec::new();
    for (name, entry) in entries.iter() {
        if !name.to_ascii_lowercase().ends_with(".apk") {
            continue;
        }
        let data = local_entry(path, entry)?;
        let file_name = name.rsplit('/').next().unwrap_or(name.as_str());
        let dest = out_dir.join(file_name);
        std::fs::write(&dest, &data).map_err(|e| format!("{}：{e}", dest.display()))?;
        out.push(dest);
    }
    if out.is_empty() {
        return Err(format!("{} 里没有 .apk", path.display()));
    }
    Ok(out)
}
