// 把内嵌引擎（engine/）的内容摘要编进二进制：内容一变，运行时的解包目录名就变，
// 开发时改了 Python 代码不会读到上一次留下的旧副本。
use std::fs;
use std::path::{Path, PathBuf};

/// 收集文件与目录（目录也要算，否则新增空目录不会换解包目录）。
fn walk(dir: &Path, files: &mut Vec<PathBuf>, dirs: &mut Vec<PathBuf>) -> std::io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let meta = entry.metadata()?;
        if meta.file_type().is_symlink() {
            panic!("engine/ 里不能有符号链接：{}", path.display());
        } else if meta.is_dir() {
            dirs.push(path.clone());
            walk(&path, files, dirs)?;
        } else if meta.is_file() {
            files.push(path);
        } else {
            panic!("engine/ 里有非常规文件：{}", path.display());
        }
    }
    Ok(())
}

/// include_dir! 会照单全收，所以字节码混进 engine/ 时直接拒绝编译，
/// 不然它会既算进摘要、又被打进二进制。
fn reject_bytecode(path: &Path) {
    let bad = path
        .components()
        .any(|c| c.as_os_str() == "__pycache__")
        || path.extension().map(|e| e == "pyc").unwrap_or(false);
    if bad {
        panic!(
            "engine/ 里混进了 Python 字节码：{}\n先清掉再编译：find engine -name __pycache__ -prune -exec rm -rf {{}} +",
            path.display()
        );
    }
}

fn main() {
    let root = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap()).join("engine");
    println!("cargo:rerun-if-changed=engine");

    let mut files = Vec::new();
    let mut dirs = Vec::new();
    walk(&root, &mut files, &mut dirs).expect("无法读取 engine/ 目录");
    for file in &files {
        reject_bytecode(file);
    }

    let rel = |p: &PathBuf| {
        p.strip_prefix(&root)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/")
    };

    // 按相对路径排序，保证同一份内容在不同文件系统上得到同一个摘要。
    let mut entries: Vec<(String, Vec<u8>)> = Vec::new();
    for dir in &dirs {
        entries.push((format!("D:{}", rel(dir)), Vec::new()));
    }
    for file in &files {
        entries.push((format!("F:{}", rel(file)), fs::read(file).expect("无法读取 engine 文件")));
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));

    // FNV-1a 64 位：只用来给缓存目录命名，不需要抗碰撞。
    let mut hash: u64 = 0xcbf29ce484222325;
    for (rel, bytes) in &entries {
        for b in rel.as_bytes().iter().chain(b"\0").chain(bytes.iter()) {
            hash ^= *b as u64;
            hash = hash.wrapping_mul(0x100000001b3);
        }
    }

    println!("cargo:rustc-env=AAC_ENGINE_HASH={hash:016x}");
}
