// 把内嵌引擎（engine/）的内容摘要编进二进制：内容一变，运行时的解包目录名就变，
// 开发时改了 Python 代码不会读到上一次留下的旧副本。
use std::fs;
use std::path::{Path, PathBuf};

fn walk(dir: &Path, out: &mut Vec<PathBuf>) -> std::io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path.is_dir() {
            walk(&path, out)?;
        } else if path.is_file() {
            out.push(path);
        }
    }
    Ok(())
}

fn main() {
    let root = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap()).join("engine");
    println!("cargo:rerun-if-changed=engine");

    let mut files = Vec::new();
    walk(&root, &mut files).expect("无法读取 engine/ 目录");

    // 按相对路径排序，保证同一份内容在不同文件系统上得到同一个摘要。
    let mut entries: Vec<(String, Vec<u8>)> = files
        .into_iter()
        .map(|p| {
            let rel = p
                .strip_prefix(&root)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            (rel, fs::read(&p).expect("无法读取 engine 文件"))
        })
        .collect();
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
