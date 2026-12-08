mod adb;
mod app;
mod bundle;
mod engine;
mod form;
mod journal;
mod labels;
mod ui;

fn main() {
    if let Err(e) = app::run() {
        eprintln!("aac-tui 出错：{e}");
        std::process::exit(1);
    }
}
