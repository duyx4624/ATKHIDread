// 双击运行时不要弹出黑窗口；从终端启动时再把父控制台挂回来。
#![cfg_attr(not(test), windows_subsystem = "windows")]

mod app;
mod atk;
mod autostart;
mod backup;
mod config;
mod cycle;
mod hid;
mod history;
mod http;
mod insights;
mod session;
mod notice;
mod tray;
mod util;

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use chrono::Local;
use serde_json::Value;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, BOOL, ERROR_ALREADY_EXISTS, HANDLE};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows::Win32::System::Console::{
    AttachConsole, GetConsoleWindow, GetStdHandle, SetStdHandle, ATTACH_PARENT_PROCESS,
    STD_ERROR_HANDLE, STD_OUTPUT_HANDLE,
};
use windows::Win32::System::Threading::CreateMutexW;

use crate::app::App;
use crate::config::Config;

fn main() {
    setup_console();

    if let Err(e) = run() {
        eprintln!("错误：{e:#}");
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let cmd = args.first().map(String::as_str).unwrap_or("serve");
    let rest = if args.is_empty() { &args[..] } else { &args[1..] };

    match cmd {
        "serve" => cmd_serve(rest),
        "once" => cmd_once(rest),
        "list" => cmd_list(rest),
        "probe" => cmd_probe(rest),
        "sessions" => cmd_sessions(rest),
        "cycles" => cmd_cycles(rest),
        "daily" => cmd_daily(rest),
        "history" => cmd_history(rest),
        "autostart" => cmd_autostart(rest),
        "--install-autostart" => cmd_autostart(&[String::from("install")]),
        "--uninstall-autostart" => cmd_autostart(&[String::from("uninstall")]),
        "--help" | "-h" | "help" => {
            println!("{}", config::HELP);
            Ok(())
        }
        other => bail!("未知子命令 `{other}`（--help 查看用法）"),
    }
}

fn cmd_serve(args: &[String]) -> Result<()> {
    // 自启注册的命令带 --autostart：开机启动时不打扰，只在手动双击时提示
    let notify = !args.iter().any(|a| a == "--autostart");
    let filtered: Vec<String> = args.iter().filter(|a| *a != "--autostart").cloned().collect();
    if !acquire_single_instance(restart_wait_ms())? {
        eprintln!("hidread 已经在运行，本次启动直接退出");
        return Ok(());
    }

    let cfg = Config::load_for_service(&filtered)?;
    // 取得单实例锁后才打开日志，绑定和恢复失败仍能留下诊断。
    if !has_console() {
        let default = cfg.data_dir.join("hidread.log");
        match cfg.log_file.as_deref().map(|path| open_log(path, false)) {
            Some(Ok(file)) => redirect_output(file),
            custom => {
                // 默认日志也不可用时，保留现有标准错误输出，避免日志故障阻止采样。
                match open_log(&default, true) {
                    Ok(file) => redirect_output(file),
                    Err(e) => eprintln!("无法打开默认日志：{e:#}"),
                }
                if let Some(Err(e)) = custom {
                    eprintln!("未使用自定义日志：{e:#}");
                }
            }
        }
    }

    // 先绑定端口：端口被占用时立即失败，而不是静默跑在后台。
    // 顺序很关键——放在清理、预热与账本恢复之前，否则"启动失败"也会顺手
    // 清理历史文件、归档会话（审查 P2-16）。
    let server = bind_server(&cfg)?;

    // 自启命令已改成不带 --data-dir（数据目录由 config.json 决定）。
    // 迁移的判据是"摘掉覆盖参数后会用哪个目录"，不是"当前实例在用哪个目录"：
    // 当前实例可能正是靠 --data-dir 指到别处的，两者不同就不能动这条命令。
    let default_dir = Config::load_for_service(&[]).map(|c| c.data_dir).unwrap_or_else(|_| cfg.data_dir.clone());
    if let Err(e) = autostart::migrate_if_stale(&default_dir) {
        eprintln!("迁移自启命令失败：{e:#}");
    }

    let app = Arc::new(App::new(cfg.clone())?);
    app.warmup();

    let ticker = Arc::clone(&app);
    // 节拍是动态的：读取失败后进入"快速探测"，确认离线或恢复后回到常规节拍
    std::thread::Builder::new()
        .name("hidread-tick".into())
        .spawn(move || {
            // 首次预热后和跨日时先备份再清理。失败不影响采样，稍后重试。
            let mut checked = None;
            let mut retry = None;
            loop {
                let today = Local::now().date_naive();
                if checked != Some(today) && retry.is_none_or(|t| std::time::Instant::now() >= t) {
                    match backup::run(&ticker.cfg, &ticker.settings, today) {
                        Ok(day) => {
                            ticker.set_backup_status(format!("最近账本备份 {day}"));
                            history::History::purge(&ticker.cfg);
                            checked = Some(today);
                            retry = None;
                        }
                        Err(e) => {
                            eprintln!("自动备份失败：{e:#}");
                            ticker.set_backup_status("自动备份失败，稍后重试，请检查日志".into());
                            retry = Some(std::time::Instant::now() + Duration::from_secs(3600));
                        }
                    }
                }
                std::thread::sleep(Duration::from_secs(ticker.next_interval_s()));
                ticker.tick();
                tray::refresh();
            }
        })?;

    let http_app = Arc::clone(&app);
    std::thread::Builder::new()
        .name("hidread-http".into())
        .spawn(move || {
            if let Err(e) = http::run(server, http_app) {
                eprintln!("HTTP 服务退出：{e:#}");
            }
        })?;

    let url = format!("http://{}", cfg.socket_addr());
    if cfg.tray {
        if let Err(e) = tray::run(url, notify, &app) {
            eprintln!("托盘不可用（{e:#}），转为纯后台运行");
            park();
        }
    } else {
        park();
    }
    Ok(())
}

/// 绑定监听端口。
///
/// 重启出来的子进程要多等一会儿：旧实例释放互斥量之后，进程真正退出之前
/// 还可能握着一小段时间的监听套接字。子进程这时绑定会撞 `AddrInUse`，
/// 一失败就退出等于把服务停了（审查 P2-16 第二轮）。
/// 手动启动不重试——端口真被别的程序占着就该立刻报错。
fn bind_server(cfg: &Config) -> Result<tiny_http::Server> {
    let restarting = std::env::var_os("HIDREAD_RESTART").is_some();
    let attempts = if restarting { 40 } else { 1 };
    let mut last = None;
    for i in 0..attempts {
        match http::bind(cfg) {
            Ok(server) => return Ok(server),
            Err(e) => {
                last = Some(e);
                if i + 1 < attempts {
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        }
    }
    Err(last.unwrap_or_else(|| anyhow::anyhow!("绑定监听端口失败")))
}

/// 主线程停住（没有托盘时）。
fn park() {
    loop {
        std::thread::sleep(Duration::from_secs(3600));
    }
}

fn cmd_once(args: &[String]) -> Result<()> {
    let cfg = Config::load(args)?;
    let (iface, mut dev) = app::open_device(&cfg)?;
    let started = std::time::Instant::now();
    let reply = dev.exchange(
        cfg.retries,
        Duration::from_millis(cfg.read_timeout_ms),
        Duration::from_millis(cfg.read_deadline_ms),
    )?;
    let ms = started.elapsed().as_millis();
    let raw = match reply {
        hid::Exchange::Valid(raw) => raw,
        hid::Exchange::Invalid(raw) => bail!("无效电量帧：{}", atk::hex(&raw)),
        hid::Exchange::NoReply => {
            bail!("设备没有给出有效回复（鼠标可能已休眠，动一下鼠标再试）")
        }
    };
    let info = atk::parse(&raw).with_context(|| format!("无效电量帧：{}", atk::hex(&raw)))?;

    println!(
        "{} 电量 {}%（{}，{}）  {}ms",
        iface.product,
        info.level,
        if info.wired { "有线" } else { "无线" },
        iface.vid_pid(),
        ms
    );
    println!("raw = {}", atk::hex(&raw));
    Ok(())
}

fn cmd_list(args: &[String]) -> Result<()> {
    let cfg = Config::load(args)?;
    let ifaces = hid::enumerate()?;
    println!("共 {} 个 HID 接口", ifaces.len());
    for i in ifaces {
        let mark = if i.vid == cfg.vid { " *" } else { "" };
        println!("{}{}", i.label(), mark);
    }
    Ok(())
}

fn cmd_probe(args: &[String]) -> Result<()> {
    let cfg = Config::load(args)?;
    let ifaces = hid::enumerate()?;
    let targets: Vec<_> = ifaces
        .iter()
        .filter(|i| i.vid == cfg.vid && cfg.pids.contains(&i.pid))
        .collect();

    if targets.is_empty() {
        println!("没有找到 VID={:04X} 的目标设备", cfg.vid);
        return Ok(());
    }

    for iface in targets {
        println!("{}", iface.label());
        if iface.usage_page != cfg.usage_page || iface.output_len < atk::FRAME_LEN {
            continue;
        }
        match hid::Device::open(iface) {
            Ok(mut dev) => {
                match dev.exchange(
                    cfg.retries,
                    Duration::from_millis(cfg.read_timeout_ms),
                    Duration::from_millis(cfg.read_deadline_ms),
                ) {
                    Ok(hid::Exchange::Valid(raw)) | Ok(hid::Exchange::Invalid(raw)) => {
                        let parsed = atk::parse(&raw);
                        println!(
                            "    raw = {}\n    → {:?}{}",
                            atk::hex(&raw),
                            parsed,
                            if parsed.is_none() { "（校验未通过）" } else { "" }
                        );
                    }
                    Ok(hid::Exchange::NoReply) => {
                        println!("    没有回复（鼠标可能已休眠，动一下鼠标再试）")
                    }
                    Err(e) => println!("    读取失败：{e:#}"),
                }
            }
            Err(e) => println!("    打开失败：{e:#}"),
        }
    }
    Ok(())
}

fn cmd_sessions(args: &[String]) -> Result<()> {
    let cfg = Config::load_readonly(args)?;
    let day = arg_value(args, "--day");

    // 只读构造：查询命令不得归档会话、不得删状态文件（审查 P1-01）
    let app = App::new_readonly(cfg)?;
    let v = app.sessions_json(day.as_deref(), Local::now());

    println!(
        "{} 共 {} 段，唤醒 {} 次，当日在线 {}",
        v["day"].as_str().unwrap_or("-"),
        v["count"].as_u64().unwrap_or(0),
        v["wake_count"],
        v["online_text"].as_str().unwrap_or("-")
    );
    for s in v["sessions"].as_array().cloned().unwrap_or_default() {
        println!(
            "  {} → {}  当日 {:>7}  {}",
            short_hm(&s["wake_at"]),
            short_hm(&s["sleep_at"]),
            s["online_text"].as_str().unwrap_or("-"),
            s["end_reason"].as_str().unwrap_or("-")
        );
    }
    Ok(())
}

fn cmd_cycles(args: &[String]) -> Result<()> {
    let cfg = Config::load_readonly(args)?;
    let limit = arg_value(args, "--limit")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(10);
    let app = App::new_readonly(cfg)?;
    let v = app.cycles_json(limit);

    if let Some(cur) = v.get("current").filter(|c| !c.is_null()) {
        let tail = if cur["pending"].as_bool().unwrap_or(false) {
            "（已插线，待防抖确认）"
        } else {
            ""
        };
        println!(
            "进行中：{} 起，已放电 {}（在线 {}，起点 {}%，{}）{tail}",
            short_dt(&cur["start_at"]),
            cur["elapsed_text"].as_str().unwrap_or("-"),
            cur["online_text"].as_str().unwrap_or("-"),
            num(&cur["start_level"]),
            cur["quality"].as_str().unwrap_or("-")
        );
    }
    if let Some(ch) = v.get("charge").filter(|c| !c.is_null()) {
        println!(
            "充电中：{} 起，已充 {}（在线 {}，起点 {}%）",
            short_dt(&ch["start_at"]),
            ch["elapsed_text"].as_str().unwrap_or("-"),
            ch["online_text"].as_str().unwrap_or("-"),
            num(&ch["start_level"]),
        );
    }
    if v["current"].is_null() && v["charge"].is_null() {
        println!("当前没有进行中的周期（等下一次拔线或插线开始）");
    }

    for c in v["history"].as_array().cloned().unwrap_or_default() {
        // 失联收尾的周期没有结束电量，显示 — 而不是 0
        let end = c["end_level"]
            .as_u64()
            .map(|x| format!("{x}%"))
            .unwrap_or_else(|| "—".into());
        let kind = if c["kind"] == "charge" { "充" } else { "放" };
        println!(
            "  [{kind}]#{} {} → {}  {:>7}（在线 {}）  {}%→{}  {}",
            c["cycle_id"],
            short_dt(&c["start_at"]),
            short_dt(&c["end_at"]),
            c["duration_text"].as_str().unwrap_or("-"),
            c["online_text"].as_str().unwrap_or("-"),
            num(&c["start_level"]),
            end,
            c["quality"].as_str().unwrap_or("-")
        );
    }

    if let Some(st) = v.get("stats").filter(|s| !s.is_null()) {
        println!(
            "统计：{} 个合格周期，平均 {}，最佳 {}，最差 {}",
            st["count"],
            st["avg_duration_text"].as_str().unwrap_or("-"),
            st["best"].as_str().unwrap_or("-"),
            st["worst"].as_str().unwrap_or("-")
        );
    } else {
        println!("统计：还没有满电出发的周期");
    }
    Ok(())
}

fn cmd_daily(args: &[String]) -> Result<()> {
    let cfg = Config::load_readonly(args)?;
    let days = arg_value(args, "--days")
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(14);
    let app = App::new_readonly(cfg)?;
    let v = app.daily_json(None, days, Local::now());

    println!("日期        唤醒  在线    首次   末次   电量 首/末/低/高  有线");
    for d in v["days"].as_array().cloned().unwrap_or_default() {
        println!(
            "{}  {:>3}  {:>6}  {:>5}  {:>5}   {}/{}/{}/{}   {}",
            d["date"].as_str().unwrap_or("-"),
            d["sessions"],
            d["online_text"].as_str().unwrap_or("-"),
            d["first_wake"].as_str().unwrap_or("--:--"),
            d["last_sleep"].as_str().unwrap_or("--:--"),
            num(&d["level"]["first"]),
            num(&d["level"]["last"]),
            num(&d["level"]["min"]),
            num(&d["level"]["max"]),
            crate::util::dur_text(d["wired_s"].as_i64().unwrap_or(0)),
        );
    }
    Ok(())
}

fn cmd_history(args: &[String]) -> Result<()> {
    let cfg = Config::load_readonly(args)?;
    let days = arg_value(args, "--days")
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(7);
    let now = Local::now();
    let points = history::History::load_range(&cfg, now - chrono::Duration::days(days), now);

    println!("ts,ts_unix,level,wired,link,read_ms");
    for p in points {
        println!(
            "{},{},{},{},{},{}",
            util::rfc3339(p.at),
            util::unix(p.at),
            p.level.map(|v| v.to_string()).unwrap_or_default(),
            if p.wired { 1 } else { 0 },
            if p.online { "online" } else { "offline" },
            p.read_ms
        );
    }
    Ok(())
}

fn cmd_autostart(args: &[String]) -> Result<()> {
    match args.first().map(String::as_str).unwrap_or("status") {
        "install" | "on" => {
            let cmd = autostart::install()?;
            println!("已写入开机自启（仅当前用户）：");
            println!("  {cmd}");
            println!("撤销：hidread autostart uninstall");
        }
        "uninstall" | "off" => {
            if autostart::uninstall()? {
                println!("已移除开机自启");
            } else {
                println!("本来就没有自启项");
            }
        }
        "status" => match autostart::status()? {
            Some(cmd) => {
                println!("已启用：");
                println!("  {cmd}");
            }
            None => println!("未启用（hidread autostart install 可开启）"),
        },
        other => bail!("未知动作 `{other}`，可用：install | uninstall | status"),
    }
    Ok(())
}

fn arg_value(args: &[String], key: &str) -> Option<String> {
    args.iter()
        .position(|a| a == key)
        .and_then(|i| args.get(i + 1))
        .cloned()
}

fn short_hm(v: &Value) -> String {
    v.as_str()
        .and_then(|s| s.get(11..16))
        .unwrap_or("--")
        .to_string()
}

fn short_dt(v: &Value) -> String {
    match v.as_str() {
        Some(s) if s.len() >= 16 => format!("{} {}", &s[5..10], &s[11..16]),
        _ => "--".into(),
    }
}

fn num(v: &Value) -> String {
    if v.is_null() {
        "--".into()
    } else {
        v.to_string()
    }
}

// ---------------------------------------------------------------------------
// Windows 外壳：控制台、单实例
// ---------------------------------------------------------------------------

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 从终端启动时把父控制台挂回来（双击启动时这里会失败，属预期）。
///
/// 只在标准句柄**无效**时才回挂：`hidread history > out.csv` 这类重定向
/// 已经给了有效句柄，无条件 SetStdHandle(CONOUT$) 会让输出写进控制台、
/// 文件恒为空（管道同理）。
fn setup_console() {
    unsafe {
        let out_ok = GetStdHandle(STD_OUTPUT_HANDLE)
            .map(|h| !h.is_invalid())
            .unwrap_or(false);
        let err_ok = GetStdHandle(STD_ERROR_HANDLE)
            .map(|h| !h.is_invalid())
            .unwrap_or(false);
        if out_ok && err_ok {
            return;
        }

        if AttachConsole(ATTACH_PARENT_PROCESS).is_ok() {
            let name = wide("CONOUT$");
            if let Ok(h) = CreateFileW(
                PCWSTR(name.as_ptr()),
                (windows::Win32::Foundation::GENERIC_READ
                    | windows::Win32::Foundation::GENERIC_WRITE)
                    .0,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                None,
                OPEN_EXISTING,
                FILE_FLAGS_AND_ATTRIBUTES(0),
                None,
            ) {
                if !out_ok {
                    let _ = SetStdHandle(STD_OUTPUT_HANDLE, h);
                }
                if !err_ok {
                    let _ = SetStdHandle(STD_ERROR_HANDLE, h);
                }
            }
        }
    }
}

fn has_console() -> bool {
    unsafe { !GetConsoleWindow().0.is_null() }
}

/// 只有默认日志由程序轮换。自定义目标只允许追加。
fn open_log(path: &Path, managed: bool) -> Result<std::fs::File> {
    config::check_log_path(path)?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let rotate = managed && path.metadata().is_ok_and(|m| m.len() > 2 * 1024 * 1024);
    std::fs::OpenOptions::new()
        .create(true)
        .write(rotate)
        .append(!rotate)
        .truncate(rotate)
        .open(path)
        .with_context(|| format!("打开日志失败：{}", path.display()))
}

fn redirect_output(file: std::fs::File) {
    use std::os::windows::io::AsRawHandle;
    let raw = file.as_raw_handle();
    unsafe {
        let _ = SetStdHandle(STD_ERROR_HANDLE, HANDLE(raw));
        let _ = SetStdHandle(STD_OUTPUT_HANDLE, HANDLE(raw));
    }
    // 句柄交给标准输出，进程生命周期内不关闭
    std::mem::forget(file);
}

#[test]
fn log_targets_preserve_ledgers_and_custom_files() {
    use std::{fs, io::Write};
    let dir = std::env::temp_dir().join(format!("hidread-logs-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    for name in ["Sessions.CSV", "cycles.csv", "CONFIG.json", "session-state.JSON",
                 "cycle-state.json", "cycle-state.json.tmp", "config.json.rb", ".hidread-backup",
                 "sessions.csv/debug.log",
                 "records/2026/12/History-2026-12-31.csv",
                 "records/2026/12/EVENTS-2026-12-31.csv"] {
        let path = dir.join(name);
        assert!(open_log(&path, false).is_err());
        assert!(!path.exists());
    }
    assert!(Config::check_raw(&serde_json::json!({"log_file":"logs/../Sessions.CSV"})).is_err());
    let data = vec![b'x'; 2 * 1024 * 1024 + 1];
    for (name, managed) in [("sessions.csv", false), ("custom.log", false), ("hidread.log", true)] {
        let path = dir.join(name);
        fs::write(&path, &data).unwrap();
        if name == "sessions.csv" {
            assert!(open_log(&path, managed).is_err());
            assert_eq!(fs::read(&path).unwrap(), data);
        } else {
            open_log(&path, managed).unwrap().write_all(b"ok").unwrap();
            let bytes = fs::read(&path).unwrap();
            assert_eq!(bytes.strip_suffix(b"ok").unwrap(), if managed { &[][..] } else { &data[..] });
        }
    }
    fs::remove_dir_all(dir).unwrap();
}

/// 命名互斥量保证只跑一份，避免两个进程抢同一个设备的输入队列。
/// 重启时新进程会等旧进程释放互斥量，所以这里允许等待一小段时间。
static SINGLETON: AtomicIsize = AtomicIsize::new(0);

/// 已经决定重启：此刻起本进程不再接受写请求，`/health` 也报 503。
///
/// 少了这个标志，重启前的最后几百毫秒里 `/health` 仍由老进程回 200，
/// 前端误判"已重启完成"，用户紧接着的第二次保存就打进正在退出的进程里
/// —— 请求被内核接住却没人处理，页面永远停在"保存中"。
pub(crate) static SHUTTING_DOWN: AtomicBool = AtomicBool::new(false);

fn restart_wait_ms() -> u64 {
    if std::env::var_os("HIDREAD_RESTART").is_some() {
        4000
    } else {
        0
    }
}

fn acquire_single_instance(wait_ms: u64) -> Result<bool> {
    // 允许通过 HIDREAD_INSTANCE 起多个实例（调试/并行测试用），默认仍是全局单例
    let suffix = std::env::var("HIDREAD_INSTANCE")
        .ok()
        .filter(|v| !v.is_empty())
        .map(|v| format!("-{v}"))
        .unwrap_or_default();
    let name = wide(&format!(r"Local\hidread-singleton{suffix}"));
    let deadline = std::time::Instant::now() + Duration::from_millis(wait_ms);

    loop {
        unsafe {
            let handle =
                CreateMutexW(None, BOOL(1), PCWSTR(name.as_ptr())).context("创建互斥量失败")?;
            let already = windows::Win32::Foundation::GetLastError() == ERROR_ALREADY_EXISTS;
            if !already {
                SINGLETON.store(handle.0 as isize, Ordering::SeqCst);
                return Ok(true);
            }
            let _ = CloseHandle(handle);
        }

        if std::time::Instant::now() >= deadline {
            return Ok(false);
        }
        std::thread::sleep(Duration::from_millis(120));
    }
}

/// 重启自身：拉起新进程（带 `HIDREAD_RESTART`）→ 释放互斥量 → 退出。
///
/// 顺序不能反：旧的互斥量要**保留到子进程成功创建之后**。先释放再 spawn 的话，
/// 万一 spawn 失败（exe 被删/被拦），旧实例就失去了单实例保护，第二个实例能直接
/// 启动并抢同一个 HID 设备（审查 P2-16）。子进程会因为 `HIDREAD_RESTART` 等
/// 最多 4 秒，正好接住这里释放的那一刻。
pub(crate) fn restart() -> Result<()> {
    // 从这一行起对外宣告"我在退场"，避免新请求落到将死的进程上
    SHUTTING_DOWN.store(true, Ordering::SeqCst);
    let exe = std::env::current_exe().context("定位 exe 失败")?;
    let args: Vec<String> = std::env::args().skip(1).collect();

    let child = std::process::Command::new(&exe)
        .args(&args)
        .env("HIDREAD_RESTART", "1")
        .spawn()
        .with_context(|| format!("启动新实例失败：{}", exe.display()))?;

    let handle = SINGLETON.swap(0, Ordering::SeqCst);
    if handle != 0 {
        unsafe {
            let _ = CloseHandle(HANDLE(handle as *mut core::ffi::c_void));
        }
    }
    drop(child);
    // 给系统一点时间销毁互斥量对象，然后退出由子进程接管
    std::thread::sleep(Duration::from_millis(150));

    std::process::exit(0);
}
