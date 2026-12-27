use ratatui::layout::{Alignment, Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, Borders, Cell, Clear, List, ListItem, ListState, Paragraph, Row, Table, TableState, Tabs,
    Wrap,
};
use ratatui::Frame;

use crate::adb;
use crate::app::{fmt_space, App, DiscoverOnly, Modal, PkgStatus, StepState, Tab};

const ACCENT: Color = Color::Cyan;
const OK: Color = Color::Green;
const WARN: Color = Color::Yellow;
const BAD: Color = Color::Red;
const DIM: Color = Color::DarkGray;
const SEL_BG: Color = Color::Indexed(236);
const SEL_FG: Color = Color::Indexed(253);

pub fn draw(f: &mut Frame, app: &mut App) {
    let chunks = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(3),
        Constraint::Length(1),
    ])
    .split(f.area());
    draw_header(f, chunks[0], app);
    match app.tab {
        Tab::Flow => draw_flow(f, chunks[1], app),
        Tab::Foreground => draw_foreground(f, chunks[1], app),
        Tab::Packages => draw_packages(f, chunks[1], app),
        Tab::Journal => draw_journal(f, chunks[1], app),
        Tab::Discover => draw_discover(f, chunks[1], app),
        Tab::UserPkgs => draw_userpk(f, chunks[1], app),
        Tab::Apk => draw_apk(f, chunks[1], app),
        Tab::Clean => draw_clean(f, chunks[1], app),
    }
    draw_footer(f, chunks[2], app);
    if let Some(modal) = &app.modal {
        draw_modal(f, f.area(), app, modal);
    }
}

fn spinner(tick: u64) -> &'static str {
    const FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
    FRAMES[(tick as usize) % FRAMES.len()]
}

fn draw_header(f: &mut Frame, area: Rect, app: &App) {
    let tabs = Tabs::new(vec![
        Line::from(" 1 流程 "),
        Line::from(" 2 前台 "),
        Line::from(" 3 包筛选 "),
        Line::from(" 4 发现 "),
        Line::from(" 5 用户包 "),
        Line::from(" 6 装 APK "),
        Line::from(" 7 清理 "),
        Line::from(" 8 记录 "),
    ])
    .select(app.tab.index())
    .style(Style::default().fg(DIM))
    .highlight_style(
        Style::default()
            .fg(Color::Black)
            .bg(ACCENT)
            .add_modifier(Modifier::BOLD),
    );

    let cols = Layout::horizontal([Constraint::Min(20), Constraint::Length(46)]).split(area);
    f.render_widget(tabs, cols[0]);

    let right = match &app.serial {
        Some(serial) => {
            let model = app
                .info
                .as_ref()
                .map(|i| i.model.clone())
                .unwrap_or_default();
            if model.is_empty() {
                serial.clone()
            } else {
                format!("{model} · {serial}")
            }
        }
        None => "未选择设备".to_string(),
    };
    let busy = if let Some(r) = &app.running {
        format!("{} {} {}s · ", spinner(app.tick), r.label, r.elapsed())
    } else if let Some(b) = &app.bulk {
        format!(
            "{} {} {}/{} · ",
            spinner(app.tick),
            b.label,
            b.done,
            b.total
        )
    } else if app.clean.deleting {
        format!(
            "{} 清理 {}/{} · ",
            spinner(app.tick),
            app.clean.delete_done,
            app.clean.delete_total
        )
    } else if app.clean.trimming {
        format!("{} 清缓存 · ", spinner(app.tick))
    } else if app.clean.scanning {
        format!("{} 扫描清理 · ", spinner(app.tick))
    } else {
        String::new()
    };
    let line = Line::from(vec![
        Span::styled(busy, Style::default().fg(WARN)),
        Span::styled(right, Style::default().fg(ACCENT)),
    ]);
    f.render_widget(Paragraph::new(line).alignment(Alignment::Right), cols[1]);
}

fn draw_footer(f: &mut Frame, area: Rect, app: &App) {
    // 失败提示压过轮询消息，直到用户按下一个键。
    let status = app.last_error.clone().unwrap_or_else(|| app.status.clone());
    let status_style = if app.last_error.is_some() || app.status.contains("失败")
        || app.status.contains("错误")
        || app.status.contains("不可用")
        || app.status.contains("没找到")
    {
        Style::default().fg(BAD)
    } else {
        Style::default().fg(Color::Gray)
    };
    let hint = match app.tab {
        Tab::Flow => {
            "Enter 执行 · F 连跑（用不上的步骤自动跳过） · Esc 中止 · p 清单 · PgUp/PgDn 日志 · F5 刷新 adb · q 退出"
        }
        Tab::Foreground => "d 停用 · u 卸载 · o/Enter 菜单 · r 重读 · F5 刷新 adb",
        Tab::Packages => {
            "Space 选 · o 操作 · d 停用 · e 启用 · f 筛选 · t 检测出厂停用 · Esc 停止批量 · l 表单 · F5 刷新"
        }
        Tab::Journal => {
            "Enter 回滚这一条 · Space 勾选 · a 全选 · r 回滚勾选 · M 导出回执 · v 关开发者模式 · R 重载"
        }
        Tab::Discover => "o 操作 · d/e 停用启用 · y 全部/出厂停用/用户停用 · Esc 回全部 · t 重测 · a 加表单 · i 加表单 · Enter 详情 · / 搜索",
        Tab::UserPkgs => "y 厂商预装/手动安装 · d 停用 · e 启用 · o/Enter 菜单 · / 搜索 · r 重读 · F5 刷新 adb",
        Tab::Apk => {
            "Enter 装这一个 · a 全部装一遍 · / 搜索 · r 重扫 · 批量的放 ~/Downloads/aac-tui-apks"
        }
        Tab::Clean => {
            "Space 勾选 · a 全选/清空 · d 删除勾选 · c 清应用缓存 · r 重扫 · Esc 停清理"
        }
    };
    let cols = Layout::horizontal([Constraint::Min(20), Constraint::Length(80)]).split(area);
    f.render_widget(Paragraph::new(status).style(status_style), cols[0]);
    f.render_widget(
        Paragraph::new(hint).alignment(Alignment::Right).style(Style::default().fg(DIM)),
        cols[1],
    );
}

fn draw_flow(f: &mut Frame, area: Rect, app: &mut App) {
    let rows = Layout::vertical([Constraint::Length(5), Constraint::Min(5)]).split(area);
    draw_overview(f, rows[0], app);

    let cols = Layout::horizontal([Constraint::Percentage(43), Constraint::Percentage(57)])
        .split(rows[1]);
    draw_steps(f, cols[0], app);
    draw_log(f, cols[1], app);
}

fn draw_overview(f: &mut Frame, area: Rect, app: &App) {
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Indexed(240)))
        .title(Span::styled(" 概览 ", Style::default().fg(ACCENT)));
    let inner = block.inner(area);
    f.render_widget(block, area);

    let mut lines: Vec<Line> = Vec::new();
    match &app.info {
        Some(i) => {
            lines.push(Line::from(vec![
                Span::styled("机型  ", Style::default().fg(DIM)),
                Span::raw(format!("{} {} · Android {}", i.brand, i.model, i.android)),
                Span::styled("   脚本  ", Style::default().fg(DIM)),
                Span::styled(
                    i.recipe
                        .clone()
                        .map(|r| if i.recipe_ok { r } else { format!("{r}（校验不通过）") })
                        .unwrap_or_else(|| "无".to_string()),
                    Style::default().fg(if i.recipe.is_some() && i.recipe_ok { OK } else { WARN }),
                ),
            ]));
            lines.push(Line::from(vec![
                Span::styled("快照  ", Style::default().fg(DIM)),
                Span::raw(i.backup.clone().unwrap_or_else(|| "还没有".to_string())),
                Span::styled("   开发者模式  ", Style::default().fg(DIM)),
                Span::styled(
                    if i.dev { "开" } else { "关" },
                    Style::default().fg(if i.dev { WARN } else { OK }),
                ),
                Span::styled("   广告包  ", Style::default().fg(DIM)),
                Span::raw(format!("{} 个 / 已挂起 {}", i.ads, i.ads_suspended)),
            ]));
            if i.recipe.is_none() {
                lines.push(Line::from(Span::styled(
                    "该机型没有脚本：流程可跳过，直接去 2 前台 / 3 包筛选 / 4 发现。",
                    Style::default().fg(WARN),
                )));
            } else {
                lines.push(Line::from(Span::styled(
                    "有脚本：可按 F 一次跑完；前台、包筛选、发现仍可单独用。",
                    Style::default().fg(DIM),
                )));
            }
        }
        None => {
            // 没插手机的时候别一直吊在「等待…」，直接说清怎么办。
            if app.devices.is_empty() {
                lines.push(Line::from(Span::styled(
                    "没有在线设备：插上 USB、在手机上允许调试后按 s 重试。",
                    Style::default().fg(WARN),
                )));
                lines.push(Line::from(Span::styled(
                    "没有手机也能看记录（7）和装 APK（6）。",
                    Style::default().fg(DIM),
                )));
            } else {
                lines.push(Line::from(Span::styled(
                    "正在读设备状态（按 s 重读 status-json）…",
                    Style::default().fg(DIM),
                )));
            }
        }
    }
    f.render_widget(Paragraph::new(lines), inner);
}

fn draw_steps(f: &mut Frame, area: Rect, app: &mut App) {
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Indexed(240)))
        .title(Span::styled(
            format!(" 步骤 · {} ", app.engine_label()),
            Style::default().fg(ACCENT),
        ));
    let inner = block.inner(area);
    f.render_widget(block, area);

    let parts = Layout::vertical([Constraint::Min(3), Constraint::Length(4)]).split(inner);

    // 先算好每一步对这台设备是否用不上，避免在迭代里借用整个 app。
    let skips: Vec<Option<String>> = (0..app.flow.steps.len())
        .map(|i| app.step_skip(i))
        .collect();
    let items: Vec<ListItem> = app
        .flow
        .steps
        .iter()
        .enumerate()
        .map(|(i, step)| {
            let skip = skips.get(i).cloned().flatten();
            let (icon, color) = match step.state {
                StepState::Skipped => ("⊘", DIM),
                StepState::Pending if skip.is_some() => ("⊘", DIM),
                StepState::Pending => ("○", DIM),
                StepState::Running => (spinner(app.tick), WARN),
                StepState::Ok => ("✔", OK),
                StepState::Failed => ("✖", BAD),
            };
            let risk = if step.mutating {
                Span::styled(" 改", Style::default().fg(WARN))
            } else {
                Span::raw("")
            };
            let mut spans = vec![
                Span::styled(icon, Style::default().fg(color)),
                Span::raw(format!(" {}. {}", i + 1, step.title)),
                risk,
            ];
            if skip.is_some() && matches!(step.state, StepState::Pending | StepState::Skipped) {
                spans.push(Span::styled(" 跳过", Style::default().fg(DIM)));
            }
            ListItem::new(Line::from(spans))
        })
        .collect();

    let list = List::new(items)
        .highlight_style(
            Style::default()
                .bg(SEL_BG)
                .fg(SEL_FG)
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol("▶ ");
    let mut state = ListState::default().with_selected(Some(app.flow.sel));
    f.render_stateful_widget(list, parts[0], &mut state);

    let step = app.flow.steps.get(app.flow.sel);
    let cmd = app.preview_command(app.flow.sel);
    let cmd_block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Indexed(240)))
        .title(Span::styled(" 命令 ", Style::default().fg(DIM)));
    let inner_cmd = cmd_block.inner(parts[1]);
    f.render_widget(cmd_block, parts[1]);
    let mut lines = vec![Line::raw(cmd)];
    if let Some(skip) = app.step_skip(app.flow.sel) {
        lines.push(Line::from(Span::styled(
            format!("⊘ {skip}"),
            Style::default().fg(WARN),
        )));
        if step.is_some_and(|s| s.args.contains(&"$CHAN")) {
            lines.push(Line::from(Span::styled(
                "按 p 填路径（chan-scan 会生成 channels.tsv）",
                Style::default().fg(DIM),
            )));
        }
    }
    f.render_widget(
        Paragraph::new(lines)
            .style(Style::default().fg(Color::Gray))
            .wrap(Wrap { trim: false }),
        inner_cmd,
    );
}

fn draw_log(f: &mut Frame, area: Rect, app: &mut App) {
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Indexed(240)))
        .title(Span::styled(
            format!(
                " 输出 · {} 行{} ",
                app.flow.log.len(),
                if app.flow.scroll_back > 0 { " · 已上翻" } else { "" }
            ),
            Style::default().fg(ACCENT),
        ));
    let inner = block.inner(area);
    f.render_widget(block, area);

    let height = inner.height as usize;
    let total = app.flow.log.len();
    let back = app.flow.scroll_back.min(total.saturating_sub(1));
    let end = total.saturating_sub(back);
    let start = end.saturating_sub(height);
    let lines: Vec<Line> = app
        .flow
        .log
        .iter()
        .skip(start)
        .take(end.saturating_sub(start))
        .map(|s| {
            let style = if s.starts_with("✖") || s.starts_with("[err]") {
                Style::default().fg(BAD)
            } else if s.starts_with('▶') {
                Style::default().fg(ACCENT)
            } else if s.starts_with('✔') {
                Style::default().fg(OK)
            } else {
                Style::default().fg(Color::Gray)
            };
            Line::styled(s.clone(), style)
        })
        .collect();
    if lines.is_empty() {
        f.render_widget(
            Paragraph::new("还没有输出。左栏选一步，Enter 执行。").style(Style::default().fg(DIM)),
            inner,
        );
    } else {
        f.render_widget(Paragraph::new(lines), inner);
    }
}

fn status_style(status: PkgStatus) -> (&'static str, Style) {
    match status {
        PkgStatus::Unknown => ("待检测", Style::default().fg(DIM)),
        PkgStatus::Missing => ("未安装", Style::default().fg(DIM)),
        PkgStatus::Enabled => ("启用中", Style::default().fg(WARN)),
        PkgStatus::Disabled => ("已停用", Style::default().fg(OK)),
    }
}

/// 「停用」要分两种：厂商预装就关着的（2/4）和我们用 pm disable-user 关的（3）。
/// 字符显示宽度：东亚宽字符算 2 格。
fn disp_width(s: &str) -> usize {
    s.chars()
        .map(|c| {
            let u = c as u32;
            if u >= 0x1100
                && (u <= 0x115f
                    || (0x2e80..=0xa4cf).contains(&u)
                    || (0xac00..=0xd7a3).contains(&u)
                    || (0xf900..=0xfaff).contains(&u)
                    || (0xfe30..=0xfe6f).contains(&u)
                    || (0xff00..=0xff60).contains(&u)
                    || (0xffe0..=0xffe6).contains(&u)
                    || u >= 0x1f300)
            {
                2
            } else {
                1
            }
        })
        .sum()
}

/// 按显示宽度截断（超出部分用 `…` 收尾）。
fn fit(s: &str, width: usize) -> String {
    if disp_width(s) <= width {
        return s.to_string();
    }
    let mut out = String::new();
    let mut used = 0;
    for c in s.chars() {
        let w = disp_width(&c.to_string());
        if used + w > width.saturating_sub(1) {
            break;
        }
        out.push(c);
        used += w;
    }
    out.push('…');
    out
}

fn label_cell(app: &App, pkg: &str, width: usize) -> Cell<'static> {
    match app.label_of(pkg) {
        Some(label) => Cell::from(fit(label, width)),
        None => Cell::from("—").style(Style::default().fg(DIM)),
    }
}

fn status_cell(status: PkgStatus, factory: bool) -> (&'static str, Style) {
    if factory && status == PkgStatus::Disabled {
        return ("出厂停用", Style::default().fg(DIM));
    }
    status_style(status)
}

fn status_label(status: PkgStatus) -> &'static str {
    status_style(status).0
}

fn draw_foreground(f: &mut Frame, area: Rect, app: &mut App) {
    let title = match &app.foreground {
        Some((pkg, act)) => format!(" 前台 · 当前 {pkg}/{act} · 最近 {} 个 ", app.fg.items.len()),
        None => " 前台 · 等待读取（r 重读，F5 刷新 adb） ".to_string(),
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Indexed(240)))
        .title(Span::styled(title, Style::default().fg(ACCENT)));
    let inner = block.inner(area);
    f.render_widget(block, area);

    if app.fg.items.is_empty() {
        f.render_widget(
            Paragraph::new(
                "还没有前台记录。先在手机上打开要检查的应用，或按 r 读取；\n\
                 系统应用按 d 停用，用户应用按 u 卸载，Enter/o 打开完整操作菜单。",
            )
            .style(Style::default().fg(DIM)),
            inner,
        );
        return;
    }

    let rows: Vec<Row> = app
        .fg
        .items
        .iter()
        .map(|it| {
            let (text, style) = status_cell(it.status, app.factory.contains(&it.pkg));
            Row::new(vec![
                Cell::from(if it.current { "●" } else { " " })
                    .style(Style::default().fg(if it.current { OK } else { DIM })),
                Cell::from(it.pkg.clone()),
                Cell::from(it.activity.clone()).style(Style::default().fg(DIM)),
                Cell::from(match it.system {
                    Some(true) => "系统",
                    Some(false) => "用户",
                    None => "检测中",
                })
                .style(Style::default().fg(DIM)),
                Cell::from(Span::styled(text, style)),
            ])
        })
        .collect();
    let header = Row::new(vec!["", "包名", "当前活动", "类型", "状态"])
        .style(Style::default().fg(ACCENT).add_modifier(Modifier::BOLD));
    let widths = [
        Constraint::Length(1),
        Constraint::Length(38),
        Constraint::Min(16),
        Constraint::Length(6),
        Constraint::Length(8),
    ];
    let table = Table::new(rows, widths)
        .header(header)
        .column_spacing(1)
        .row_highlight_style(
            Style::default()
                .bg(SEL_BG)
                .fg(SEL_FG)
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol("▶ ");
    let mut state = TableState::default().with_selected(Some(app.fg.sel));
    f.render_stateful_widget(table, inner, &mut state);
}

fn draw_packages(f: &mut Frame, area: Rect, app: &mut App) {
    let (total, installed, enabled, selected) = app.pkgs.counts();
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Indexed(240)))
        .title(Span::styled(
            format!(
                " 表单：{} · 筛选 {} · 共 {total} · 已装 {installed} · 启用 {enabled} · 出厂停用 {} · 选中 {selected}{} ",
                app.form_source,
                app.pkgs.filter.label(),
                app.factory.len(),
                match &app.foreground {
                    Some((pkg, act)) => format!(" · 前台 {pkg}/{act}"),
                    None => String::new(),
                }
            ),
            Style::default().fg(ACCENT),
        ));
    let inner = block.inner(area);
    f.render_widget(block, area);

    let visible = app.pkgs.visible();
    if visible.is_empty() {
        f.render_widget(
            Paragraph::new(format!(
                "这个筛选（{}）下没有包。按 f 换筛选。",
                app.pkgs.filter.label()
            ))
            .style(Style::default().fg(DIM)),
            inner,
        );
        return;
    }

    let rows: Vec<Row> = visible
        .iter()
        .map(|&idx| {
            let item = &app.pkgs.items[idx];
            let (text, style) = status_cell(item.status, app.factory.contains(&item.pkg));
            Row::new(vec![
                Cell::from(if item.selected { "[x]" } else { "[ ]" }),
                Cell::from(item.pkg.clone()),
                Cell::from(item.brand),
                Cell::from(Span::styled(text, style)),
                Cell::from(item.note.clone()).style(Style::default().fg(DIM)),
            ])
        })
        .collect();

    let header = Row::new(vec!["", "包名", "品牌", "状态", "说明"])
        .style(Style::default().fg(ACCENT).add_modifier(Modifier::BOLD));
    let widths = [
        Constraint::Length(3),
        Constraint::Length(40),
        Constraint::Length(8),
        Constraint::Length(8),
        Constraint::Min(10),
    ];
    let table = Table::new(rows, widths)
        .header(header)
        .column_spacing(1)
        .row_highlight_style(
            Style::default()
                .bg(SEL_BG)
                .fg(SEL_FG)
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol("▶ ");
    let mut state = TableState::default().with_selected(Some(app.pkgs.sel));
    f.render_stateful_widget(table, inner, &mut state);
}

fn draw_apk(f: &mut Frame, area: Rect, app: &mut App) {
    let query = if app.apktab.query.trim().is_empty() {
        String::new()
    } else {
        format!(" · 搜索「{}」", app.apktab.query.trim())
    };
    let scanning = if app.apktab.scanning { " · 正在读包名…" } else { "" };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Indexed(240)))
        .title(Span::styled(
            format!(
                " 安装 APK：本地 {} 个{scanning}{query} ",
                app.apktab.items.len()
            ),
            Style::default().fg(ACCENT),
        ));
    let inner = block.inner(area);
    f.render_widget(block, area);

    if app.serial.is_none() {
        f.render_widget(
            Paragraph::new("先选设备（D 重新扫描）。备份目录按设备分开，装之前要知道装给哪台。")
                .style(Style::default().fg(DIM)),
            inner,
        );
        return;
    }
    if app.apktab.items.is_empty() {
        let text = "没有可安装的 APK。

批量目录 ~/Downloads/aac-tui-apks（apk 或 apks 都认）：把文件丢进去、按 r 刷新，
按 a 一个个装完；从手机上卸载的包会自动备份到
~/.local/state/aac-tui/apks/<序列号>/，也一起列在这里。";
        f.render_widget(Paragraph::new(text).style(Style::default().fg(DIM)), inner);
        return;
    }

    let visible = app.apktab.visible();
    let rows: Vec<Row> = visible
        .iter()
        .map(|&idx| {
            let item = &app.apktab.items[idx];
            let size = format!("{:.1} MB", item.size as f64 / 1_048_576.0);
            Row::new(vec![
                Cell::from(fit(&item.name, 46)),
                Cell::from(item.pkg.clone().unwrap_or_else(|| "…".to_string()))
                    .style(Style::default().fg(DIM)),
                Cell::from(item.label.clone().unwrap_or_else(|| "—".to_string())),
                Cell::from(item.source).style(Style::default().fg(DIM)),
                Cell::from(size).style(Style::default().fg(DIM)),
            ])
        })
        .collect();
    let header = Row::new(vec!["文件", "包名", "应用", "来源", "大小"])
        .style(Style::default().fg(ACCENT).add_modifier(Modifier::BOLD));
    let widths = [
        Constraint::Length(46),
        Constraint::Length(34),
        Constraint::Min(10),
        Constraint::Length(6),
        Constraint::Length(9),
    ];
    let table = Table::new(rows, widths)
        .header(header)
        .row_highlight_style(Style::default().bg(Color::Indexed(236)).add_modifier(Modifier::BOLD))
        .highlight_symbol("▶ ");
    let mut state = TableState::default();
    state.select(Some(app.apktab.sel.min(visible.len().saturating_sub(1))));
    f.render_stateful_widget(table, inner, &mut state);
}

fn draw_clean(f: &mut Frame, area: Rect, app: &mut App) {
    let c = &app.clean;
    let checked: Vec<&adb::CleanCandidate> = c
        .items
        .iter()
        .filter(|i| c.checked.contains(&i.path))
        .collect();
    let checked_kb: u64 = checked.iter().map(|i| i.size_kb.unwrap_or(0)).sum();
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Indexed(240)))
        .title(Span::styled(
            format!(
                " 清理：可清理 {} 项 · 约 {} · 已勾选 {} 项（{}） ",
                c.items.len(),
                fmt_space(c.items.iter().map(|i| i.size_kb.unwrap_or(0)).sum()),
                checked.len(),
                fmt_space(checked_kb),
            ),
            Style::default().fg(ACCENT),
        ));
    let inner = block.inner(area);
    f.render_widget(block, area);

    let mut space = match c.space {
        Some((used, total)) => format!(
            "存储：已用 {} / 共 {} · 可用 {}",
            fmt_space(used),
            fmt_space(total),
            fmt_space(total.saturating_sub(used))
        ),
        None => "存储：未知（按 r 重新扫描）".to_string(),
    };
    if c.deleting {
        space.push_str(&format!(
            "  ·  {} 正在删除… {}/{}",
            spinner(app.tick),
            c.delete_done,
            c.delete_total
        ));
    } else if c.trimming {
        space.push_str(&format!("  ·  {} 正在清理应用缓存…", spinner(app.tick)));
    } else if c.scanning {
        space.push_str(&format!("  ·  {} 正在扫描可清理的项目…", spinner(app.tick)));
    }

    let rows = Layout::vertical([Constraint::Length(1), Constraint::Min(3)]).split(inner);
    f.render_widget(Paragraph::new(space).style(Style::default().fg(DIM)), rows[0]);

    if app.serial.is_none() {
        f.render_widget(
            Paragraph::new("先选设备（D 重新扫描）。清理只针对当前设备的存储。")
                .style(Style::default().fg(DIM)),
            rows[1],
        );
        return;
    }
    if c.items.is_empty() {
        let text = if !c.loaded && c.scanning {
            format!("{} 正在扫描可清理的项目…", spinner(app.tick))
        } else if !c.loaded {
            "按 r 扫描可清理项目。".to_string()
        } else {
            "没有发现可清理的项目。\n\n扫描范围：\n  · 冗余文件：Android/data 下的日志/临时/缓存规则（默认勾选）\n  · 广告垃圾：Android/obj 下的 .um 等 SDK 目录（默认勾选）\n  · 缩略图缓存：/sdcard/DCIM/.thumbnails（默认勾选）\n  · 卸载残留：Android/data、obb、media 下找不到安装包的目录\n  · 安装包：整个存储的 apk/apks/xapk/apkm（标已安装/未安装）\n  · 空文件：Android/data 下的空文件（排除 .nomedia、锁文件、隐藏文件）\n  · 隐藏项：/sdcard 顶层隐藏文件/目录\n\n按 c 清理应用缓存 · r 重新扫描".to_string()
        };
        f.render_widget(Paragraph::new(text).style(Style::default().fg(DIM)), rows[1]);
        return;
    }

    let table_rows: Vec<Row> = c
        .items
        .iter()
        .map(|it| {
            let is_checked = c.checked.contains(&it.path);
            let mark = if is_checked { "[x]" } else { "[ ]" };
            let mark_style = if is_checked {
                Style::default().fg(OK).add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(DIM)
            };
            let size = it
                .size_kb
                .map(fmt_space)
                .unwrap_or_else(|| "?".to_string());
            Row::new(vec![
                Cell::from(mark).style(mark_style),
                Cell::from(it.kind.label()).style(Style::default().fg(WARN)),
                Cell::from(size).style(Style::default().fg(DIM)),
                Cell::from(fit(&it.path, 60)),
                Cell::from(fit(&it.note, 34)).style(Style::default().fg(DIM)),
            ])
        })
        .collect();
    let header = Row::new(vec!["勾选", "类型", "大小", "路径", "说明"])
        .style(Style::default().fg(ACCENT).add_modifier(Modifier::BOLD));
    let widths = [
        Constraint::Length(4),
        Constraint::Length(10),
        Constraint::Length(10),
        Constraint::Min(30),
        Constraint::Length(34),
    ];
    let table = Table::new(table_rows, widths)
        .header(header)
        .row_highlight_style(
            Style::default()
                .bg(SEL_BG)
                .fg(SEL_FG)
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol("▶ ");
    let mut state = TableState::default();
    state.select(Some(c.sel.min(c.items.len().saturating_sub(1))));
    f.render_stateful_widget(table, rows[1], &mut state);
}

fn draw_userpk(f: &mut Frame, area: Rect, app: &mut App) {
    let (pre, man, off) = app.userpk.counts();
    let query = if app.userpk.query.trim().is_empty() {
        String::new()
    } else {
        format!(" · 搜索「{}」", app.userpk.query.trim())
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Indexed(240)))
        .title(Span::styled(
            format!(
                " 用户包：只看 {} · 厂商预装 {pre} · 手动安装 {man} · 已停用 {off}{query} ",
                app.userpk.only.label()
            ),
            Style::default().fg(ACCENT),
        ));
    let inner = block.inner(area);
    f.render_widget(block, area);

    let visible = app.userpk.visible();
    if visible.is_empty() {
        let text = if app.serial.is_none() {
            "先选设备（D 重新扫描）。".to_string()
        } else if !app.userpk.loaded {
            "正在读取本机包列表…".to_string()
        } else {
            format!("没有{}的包。按 y 切换，或按 / 清空搜索。", app.userpk.only.label())
        };
        f.render_widget(Paragraph::new(text).style(Style::default().fg(DIM)), inner);
        return;
    }

    let rows: Vec<Row> = visible
        .iter()
        .map(|&idx| {
            let item = &app.userpk.items[idx];
            let (text, style) = if item.missing {
                ("未安装", Style::default().fg(DIM))
            } else if item.disabled {
                ("已停用", Style::default().fg(WARN))
            } else {
                ("启用中", Style::default().fg(OK))
            };
            Row::new(vec![
                label_cell(app, &item.pkg, 18),
                Cell::from(item.pkg.clone()),
                Cell::from(if item.missing && !item.source_known {
                    "未知"
                } else if item.manual {
                    "手动安装"
                } else {
                    "厂商预装"
                })
                .style(Style::default().fg(DIM)),
                Cell::from(Span::styled(text, style)),
            ])
        })
        .collect();
    let header = Row::new(vec!["应用", "包名", "来源", "状态"])
        .style(Style::default().fg(ACCENT).add_modifier(Modifier::BOLD));
    let widths = [
        Constraint::Length(18),
        Constraint::Min(28),
        Constraint::Length(10),
        Constraint::Length(8),
    ];
    let table = Table::new(rows, widths)
        .header(header)
        .column_spacing(1)
        .row_highlight_style(
            Style::default()
                .bg(SEL_BG)
                .fg(SEL_FG)
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol("▶ ");
    let mut state = TableState::default().with_selected(Some(app.userpk.sel));
    f.render_stateful_widget(table, inner, &mut state);
}

fn draw_discover(f: &mut Frame, area: Rect, app: &mut App) {
    let d = &app.discover;
    let visible = d.visible();
    let title = if d.search {
        format!(
            " 发现 · 搜索：{}▏ · Enter 确认 / Esc 退出 ",
            d.query
        )
    } else {
        format!(
            " 发现 · 扫描 {} · 关键词候选 {} · 当前显示 {}{} ",
            d.scanned,
            d.candidate_count(),
            visible.len(),
            match d.only {
                DiscoverOnly::Factory => "（只看出厂停用）",
                DiscoverOnly::User => "（只看用户停用）",
                DiscoverOnly::All if d.show_all => "（全部表外包）",
                DiscoverOnly::All => "",
            }
        )
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Indexed(240)))
        .title(Span::styled(title, Style::default().fg(ACCENT)));
    let inner = block.inner(area);
    f.render_widget(block, area);

    if d.scanning {
        f.render_widget(
            Paragraph::new(format!("{} 正在扫描全机包…", spinner(app.tick)))
                .style(Style::default().fg(WARN)),
            inner,
        );
        return;
    }
    if visible.is_empty() {
        let msg = if !d.query.is_empty() {
            format!("没有包名包含「{}」的表外包。Esc 清空搜索。", d.query)
        } else if d.scanned == 0 {
            "还没有扫描结果。按 r 重新扫描，或先选设备。".to_string()
        } else {
            "没有命中关键词的表外包。按 x 显示全部，或按 / 搜索包名。".to_string()
        };
        f.render_widget(Paragraph::new(msg).style(Style::default().fg(DIM)), inner);
        return;
    }

    let rows: Vec<Row> = visible
        .iter()
        .map(|&idx| {
            let it = &app.discover.items[idx];
            let (state, style) = if it.disabled && app.factory.contains(&it.pkg) {
                ("出厂停用", Style::default().fg(DIM))
            } else if it.disabled && app.user_disabled.contains(&it.pkg) {
                ("用户停用", Style::default().fg(OK))
            } else if it.disabled {
                ("已停用", Style::default().fg(OK))
            } else {
                ("启用中", Style::default().fg(WARN))
            };
            Row::new(vec![
                Cell::from(it.pkg.clone()),
                Cell::from(it.brand),
                Cell::from(if it.system { "系统" } else { "用户" })
                    .style(Style::default().fg(DIM)),
                Cell::from(Span::styled(state, style)),
                Cell::from(if it.hits.is_empty() {
                    "—".to_string()
                } else {
                    it.hits.join("/")
                })
                .style(Style::default().fg(ACCENT)),
            ])
        })
        .collect();

    let header = Row::new(vec!["包名", "品牌", "类型", "状态", "命中"])
        .style(Style::default().fg(ACCENT).add_modifier(Modifier::BOLD));
    let widths = [
        Constraint::Length(40),
        Constraint::Length(8),
        Constraint::Length(4),
        Constraint::Length(8),
        Constraint::Min(10),
    ];
    let table = Table::new(rows, widths)
        .header(header)
        .column_spacing(1)
        .row_highlight_style(
            Style::default()
                .bg(SEL_BG)
                .fg(SEL_FG)
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol("▶ ");
    let mut state = TableState::default().with_selected(Some(app.discover.sel));
    f.render_stateful_widget(table, inner, &mut state);
}

fn draw_journal(f: &mut Frame, area: Rect, app: &mut App) {
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Indexed(240)))
        .title(Span::styled(
            format!(
                " 记录：{} · 共 {} 条 · 勾选 {} ",
                app.journal_path.display(),
                app.journal.entries.len(),
                app.journal.checked.len()
            ),
            Style::default().fg(ACCENT),
        ));
    let inner = block.inner(area);
    f.render_widget(block, area);

    let view = app.journal_view();
    if view.is_empty() {
        f.render_widget(
            Paragraph::new("还没有记录。去「包筛选」里停用一个包，记录会写到这里。")
                .style(Style::default().fg(DIM)),
            inner,
        );
        return;
    }

    let rows: Vec<Row> = view
        .iter()
        .map(|&idx| {
            let e = &app.journal.entries[idx];
            let checked = app.journal.checked.contains(&idx);
            // 只有「该包最后一条成功记录」这一行才显示当前状态，历史行一律「-」。
            let is_latest = app
                .journal
                .latest
                .get(&(e.serial.clone(), e.pkg.clone()))
                .map(|&latest| latest == idx)
                .unwrap_or(false);
            let current = if !is_latest {
                "-"
            } else {
                match e.action.as_str() {
                    "disable" => "停用",
                    "enable" => "启用",
                    "uninstall" | "uninstall-keep" => "未安装",
                    "restore" => "已安装",
                    _ => "-",
                }
            };
            let (mark, style) = if e.ok { ("✔", Style::default().fg(OK)) } else { ("✖", Style::default().fg(BAD)) };
            Row::new(vec![
                Cell::from(if checked { "[x]" } else { "[ ]" }),
                Cell::from(e.ts.clone()).style(Style::default().fg(DIM)),
                Cell::from(e.stage_label().to_string()).style(Style::default().fg(ACCENT)),
                Cell::from(e.pkg.clone()),
                Cell::from(e.action_label()),
                Cell::from(Span::styled(mark, style)),
                Cell::from(current.to_string()).style(Style::default().fg(if current == "停用" {
                    WARN
                } else {
                    OK
                })),
            ])
        })
        .collect();

    let header = Row::new(vec!["", "时间", "步骤", "包名", "操作", "结果", "当前"])
        .style(Style::default().fg(ACCENT).add_modifier(Modifier::BOLD));
    let widths = [
        Constraint::Length(3),
        Constraint::Length(19),
        Constraint::Length(10),
        Constraint::Length(36),
        Constraint::Length(4),
        Constraint::Length(4),
        Constraint::Min(4),
    ];
    let table = Table::new(rows, widths)
        .header(header)
        .column_spacing(1)
        .row_highlight_style(
            Style::default()
                .bg(SEL_BG)
                .fg(SEL_FG)
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol("▶ ");
    let mut state = TableState::default().with_selected(Some(app.journal.sel));
    f.render_stateful_widget(table, inner, &mut state);
}

fn centered(area: Rect, width_pct: u16, height: u16) -> Rect {
    let w = (area.width * width_pct / 100).max(20).min(area.width);
    let h = height.min(area.height.saturating_sub(1)).max(3);
    Rect::new(
        area.x + (area.width - w) / 2,
        area.y + (area.height - h) / 2,
        w,
        h,
    )
}

fn draw_modal(f: &mut Frame, area: Rect, app: &App, modal: &Modal) {
    match modal {
        Modal::Confirm { title, lines, .. } => {
            let h = (lines.len() as u16 + 3).clamp(5, area.height);
            let rect = centered(area, 72, h);
            f.render_widget(Clear, rect);
            let block = Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(WARN))
                .title(Span::styled(
                    format!(" {title} "),
                    Style::default().fg(WARN).add_modifier(Modifier::BOLD),
                ));
            let inner = block.inner(rect);
            f.render_widget(block, rect);
            let body: Vec<Line> = lines.iter().cloned().map(Line::raw).collect();
            f.render_widget(Paragraph::new(body).wrap(Wrap { trim: false }), inner);
        }
        Modal::Input { title, value, .. } => {
            let rect = centered(area, 70, 5);
            f.render_widget(Clear, rect);
            let block = Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(ACCENT))
                .title(Span::styled(format!(" {title} "), Style::default().fg(ACCENT)));
            let inner = block.inner(rect);
            f.render_widget(block, rect);
            let lines = vec![
                Line::from(vec![
                    Span::styled("> ", Style::default().fg(ACCENT)),
                    Span::raw(value.clone()),
                    Span::styled("▏", Style::default().fg(ACCENT)),
                ]),
                Line::from(Span::styled(
                    "Enter 确定 · Esc 取消",
                    Style::default().fg(DIM),
                )),
            ];
            f.render_widget(Paragraph::new(lines), inner);
        }
        Modal::Devices => {
            let h = (app.devices.len() as u16 + 4).clamp(6, area.height);
            let rect = centered(area, 68, h);
            f.render_widget(Clear, rect);
            let block = Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(ACCENT))
                .title(Span::styled(" 选择设备 ", Style::default().fg(ACCENT)));
            let inner = block.inner(rect);
            f.render_widget(block, rect);
            let parts = Layout::vertical([Constraint::Min(2), Constraint::Length(1)]).split(inner);
            if app.devices.is_empty() {
                f.render_widget(
                    Paragraph::new("没有设备。插 USB 并开 USB 调试，或按 w 无线连接、p 配对，按 r 重扫。")
                        .style(Style::default().fg(WARN)),
                    parts[0],
                );
            } else {
                let items: Vec<ListItem> = app
                    .devices
                    .iter()
                    .map(|d| {
                        let mut line = vec![Span::raw(d.label())];
                        if app.serial.as_deref() == Some(d.serial.as_str()) {
                            line.push(Span::styled("  ← 当前", Style::default().fg(OK)));
                        }
                        ListItem::new(Line::from(line))
                    })
                    .collect();
                let list = List::new(items).highlight_style(
                    Style::default()
                        .bg(SEL_BG)
                        .fg(SEL_FG)
                        .add_modifier(Modifier::BOLD),
                );
                let mut state = ListState::default().with_selected(Some(app.device_sel));
                f.render_stateful_widget(list, parts[0], &mut state);
            }
            f.render_widget(
                Paragraph::new("↑↓ 选 · Enter 确认 · w 无线连接 · p 配对 · d 断开无线 · r 重扫 · Esc 关闭")
                    .style(Style::default().fg(DIM)),
                parts[1],
            );
        }
        Modal::Actions { pkg, note, system, status, sel, .. } => {
            let items = app.action_menu(pkg, *status, *system);
            let h = (items.len() as u16 + 6).clamp(8, area.height);
            let rect = centered(area, 64, h);
            f.render_widget(Clear, rect);
            let block = Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(ACCENT))
                .title(Span::styled(
                    match app.label_of(pkg) {
                        Some(label) => format!(" 操作：{label}（{pkg}） "),
                        None => format!(" 操作：{pkg} "),
                    },
                    Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
                ));
            let inner = block.inner(rect);
            f.render_widget(block, rect);
            let parts =
                Layout::vertical([Constraint::Length(2), Constraint::Min(2), Constraint::Length(1)])
                    .split(inner);
            let meta = vec![
                Line::raw(format!(
                    "{} · {}{}",
                    if *system { "系统应用" } else { "用户应用" },
                    status_label(*status),
                    if note.is_empty() { String::new() } else { format!(" · {note}") }
                )),
                Line::raw(""),
            ];
            f.render_widget(Paragraph::new(meta).style(Style::default().fg(DIM)), parts[0]);
            let list_items: Vec<ListItem> = items
                .iter()
                .map(|a| {
                    let color = if a.destructive() { WARN } else { Color::Gray };
                    ListItem::new(Line::styled(a.label(), Style::default().fg(color)))
                })
                .collect();
            let list = List::new(list_items).highlight_style(
                Style::default()
                    .bg(SEL_BG)
                    .fg(SEL_FG)
                    .add_modifier(Modifier::BOLD),
            );
            let mut state = ListState::default().with_selected(Some(*sel));
            f.render_stateful_widget(list, parts[1], &mut state);
            f.render_widget(
                Paragraph::new("↑↓ 选 · Enter 执行 · Esc 关闭").style(Style::default().fg(DIM)),
                parts[2],
            );
        }
        Modal::Google { sel } => {
            let rect = centered(area, 56, 9);
            f.render_widget(Clear, rect);
            let block = Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(ACCENT))
                .title(Span::styled(" Google 套件批量管理 ", Style::default().fg(ACCENT)));
            let inner = block.inner(rect);
            f.render_widget(block, rect);
            let parts = Layout::vertical([Constraint::Min(2), Constraint::Length(1)]).split(inner);
            let items = vec![
                ListItem::new("停用全部已启用的 Google 套件"),
                ListItem::new("启用全部已停用的 Google 套件"),
            ];
            let list = List::new(items).highlight_style(
                Style::default()
                    .bg(SEL_BG)
                    .fg(SEL_FG)
                    .add_modifier(Modifier::BOLD),
            );
            let mut state = ListState::default().with_selected(Some(*sel));
            f.render_stateful_widget(list, parts[0], &mut state);
            f.render_widget(
                Paragraph::new("↑↓ 选 · Enter 确认 · Esc 关闭").style(Style::default().fg(DIM)),
                parts[1],
            );
        }
        Modal::Detail { title, lines, .. } => {
            let h = (lines.len() as u16 + 3).clamp(6, area.height);
            let rect = centered(area, 82, h);
            f.render_widget(Clear, rect);
            let block = Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(ACCENT))
                .title(Span::styled(
                    format!(" {title} "),
                    Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
                ));
            let inner = block.inner(rect);
            f.render_widget(block, rect);
            let body: Vec<Line> = lines.iter().cloned().map(Line::raw).collect();
            f.render_widget(Paragraph::new(body).wrap(Wrap { trim: false }), inner);
        }
        Modal::Help => {
            let rect = centered(area, 84, 58);
            f.render_widget(Clear, rect);
            let block = Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(ACCENT))
                .title(Span::styled(" 快捷键 ", Style::default().fg(ACCENT)));
            let inner = block.inner(rect);
            f.render_widget(block, rect);
            let text = vec![
                Line::styled("全局", Style::default().fg(ACCENT).add_modifier(Modifier::BOLD)),
                Line::raw("  1~8 或 Tab        切换页面        ? 帮助    q 退出"),
                Line::raw("  D                 设备列表（Enter 选；w 无线连接 · p 无线配对 · d 断开无线 · r 重扫）"),
                Line::raw("  Esc               中止当前步骤 / 停止批量（手机上的改动不回滚）"),
                Line::raw("  F5                重启 adb（kill-server → start-server）并重连"),
                Line::raw(""),
                Line::styled("流程", Style::default().fg(ACCENT).add_modifier(Modifier::BOLD)),
                Line::raw("  Enter             执行选中步骤（改手机前会确认）"),
                Line::raw("  Shift+Enter       强制跑被标「跳过」的步骤（例如确认有脚本时）"),
                Line::raw("  单步超时          默认 45 分钟，AAC_STEP_TIMEOUT=秒 可改，0 关闭"),
                Line::raw("  F                 从选中步骤起连续跑完；没有脚本/没清单的步骤自动跳过"),
                Line::raw("  p                 指定 chan-off 用的 channels.tsv"),
                Line::raw("  PgUp/PgDn/Home/End 翻输出        s 重读设备状态"),
                Line::raw(""),
                Line::styled("前台（正在用的应用）", Style::default().fg(ACCENT).add_modifier(Modifier::BOLD)),
                Line::raw("  d 停用（系统应用优先用这个） · u 卸载（预装/用户应用自动保留数据）"),
                Line::raw("  o 或 Enter 完整操作菜单（软件信息即详情） · r 重读前台"),
                Line::raw("  自动轮询最近 30 个前台包，可回看后再操作"),
                Line::raw(""),
                Line::styled("包筛选（只处理表单里的包）", Style::default().fg(ACCENT).add_modifier(Modifier::BOLD)),
                Line::raw("  Space 勾选 · a 选中可见的启用包 · n 清空"),
                Line::raw("  f 换筛选 · d 停用选中 · e 启用选中 · r 刷新"),
                Line::raw("  t 重新检测「出厂停用」的包（状态列标灰，别当成我们关的）"),
                Line::raw("  o 或 Enter 单包操作 · G Google 套件批量管理"),
                Line::raw("  l 载入另一个表单文件"),
                Line::raw(""),
                Line::styled("记录", Style::default().fg(ACCENT).add_modifier(Modifier::BOLD)),
                Line::raw("  Space 勾选记录 · a 勾选全部可回滚 · r 回滚"),
                Line::raw("  M 导出纯文本回执（机型/每步做了什么/停用启用卸载清单）"),
                Line::raw("  v 关闭开发者模式（手机用完后跑；adb 会断开）"),
                Line::raw("  g 显示记录文件路径 · R 重新加载"),
                Line::raw(""),
                Line::styled(
                    "发现（表单外的包，扫全机）",
                    Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
                ),
                Line::raw("  / 搜索包名 · x 显示全部表外包 · r 重新扫描"),
                Line::raw("  d 停用 / e 启用（不写表单，确认时按 a 可顺便加入）"),
                Line::raw("  i 加入表单并勾选 · o 操作 · Enter 详情"),
                Line::raw("  y 切换：全部 → 出厂停用 → 用户停用（t 检测完会自动跳到这里）"),
                Line::raw("  Esc 清搜索 → 退出「只看某一类」→ 退出「全部表外包」，逐步回到可疑包列表"),
                Line::raw("  t 重新检测出厂停用的包（逐包 dumpsys，几秒到几十秒）"),
                Line::raw("  停用/启用都记 journal，可在「记录」页回滚"),
                Line::raw(""),
                Line::styled(
                    "用户包（不含系统应用，只分厂商预装和自己手动装的）",
                    Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
                ),
                Line::raw("  y                 切换：厂商预装的用户应用 ↔ 自己手动装的"),
                Line::raw("  d 停用 · e 启用 · o 或 Enter 菜单（卸载/卸载锁定/详情）"),
                Line::raw("  / 搜索包名 · r 重读 · 这里只是列出，不改「包筛选」的表单"),
                Line::raw(""),
                Line::styled(
                    "安装 APK（列表来自备份目录、批量目录 ~/Downloads/aac-tui-apks、~/Downloads、~/桌面）",
                    Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
                ),
                Line::raw("  Enter             安装选中的 APK（adb install -r；.apks 走 install-multiple）"),
                Line::raw("  a                 把列出来的全部装一遍（一个接一个，失败不影响后面）"),
                Line::raw("  / 搜索文件名或包名 · r 重扫目录 · 批量目录 ~/Downloads/aac-tui-apks"),
                Line::raw("  卸载包之前程序会先把安装包备份到 apks/<序列号>/，装不回来就靠它"),
                Line::raw(""),
                Line::styled("清理（第 7 个标签）", Style::default().fg(ACCENT).add_modifier(Modifier::BOLD)),
                Line::raw("  Space/Enter 勾选 · a 全选/清空 · d 删除勾选 · c 清应用缓存（确认后执行）"),
                Line::raw("  r 重扫 · Esc 停止清理；默认只勾选冗余/广告/缩略图；删除不写 journal、不可恢复"),
                Line::raw("  扫描：Android/data 日志/临时/缓存规则、广告目录、空文件、根隐藏项、安装包、缩略图"),
                Line::raw(""),
                Line::styled(
                    "安全：所有操作都走 adb，逐条写入 journal；停用/卸载可回滚（清理页删除文件不写入 journal，不可回滚）。",
                    Style::default().fg(WARN),
                ),
            ];
            f.render_widget(Paragraph::new(text), inner);
        }
    }
}
