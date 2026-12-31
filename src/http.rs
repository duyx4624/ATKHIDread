//! 本地 HTTP 接口 + 设置页。
//!
//! 读接口只碰内存/磁盘，不触发 HID；写接口只有 `POST /api/config` 一个，
//! 保存后由服务自己重启，让每一项设置都按同一套语义生效。

use std::collections::HashMap;
use std::io::{Cursor, Read};
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, Result};
use chrono::Local;
use serde_json::{json, Value};
use tiny_http::{Header, Method, Request, Response, Server};

use crate::app::App;
use crate::autostart;
use crate::config::Config;
use crate::history::History;
use crate::util;

type Body = Response<Cursor<Vec<u8>>>;

pub fn bind(cfg: &Config) -> Result<Server> {
    let addr = cfg.socket_addr();
    let server = Server::http(&addr).map_err(|e| anyhow!("监听 {addr} 失败：{e}"))?;

    eprintln!(
        "[{}] hidread 已启动：http://{addr}  tick={}s  vid={:04X}  pids={:?}  data={}",
        Local::now().format("%Y-%m-%d %H:%M:%S"),
        cfg.tick_s,
        cfg.vid,
        cfg.pids.iter().map(|p| format!("{p:04X}")).collect::<Vec<_>>(),
        cfg.data_dir.display()
    );

    Ok(server)
}

/// 并发处理请求：单个慢请求（30 天曲线要读几十个 CSV）不该把 `/battery` 一起堵住。
const WORKERS: usize = 4;

pub fn run(server: Server, app: Arc<App>) -> Result<()> {
    let server = Arc::new(server);
    let mut workers = Vec::with_capacity(WORKERS);
    for i in 0..WORKERS {
        let server = Arc::clone(&server);
        let app = Arc::clone(&app);
        workers.push(
            std::thread::Builder::new()
                .name(format!("hidread-http-{i}"))
                .spawn(move || loop {
                    match server.recv() {
                        Ok(request) => handle(request, &app),
                        Err(_) => break, // 服务端关闭
                    }
                })?,
        );
    }
    for w in workers {
        let _ = w.join();
    }
    Ok(())
}

fn handle(mut request: Request, app: &App) {
    let path = request.url().to_string();
    let (route, q) = split_query(&path);
    let method = request.method().clone();

    let response = if method == Method::Post && route == "/api/config" {
        if crate::SHUTTING_DOWN.load(std::sync::atomic::Ordering::SeqCst) {
            // 重启已排队：这个进程的响应随时可能发不出去，让它明确拒绝，
            // 而不是把请求吞掉让前端干等
            json_resp(
                503,
                &json!({"ok": false, "error": "服务正在重启，请等页面提示已生效后再保存"}),
            )
        } else if !remote_is_local(&request) {
            json_resp(403, &json!({"ok": false, "error": "只允许本机修改配置"}))
        } else if !origin_ok(&request) {
            json_resp(403, &json!({"ok": false, "error": "拒绝跨站请求"}))
        } else if !is_json_content_type(&request) {
            // 必须是 application/json：跨站表单发不出这个类型，
            // 也就无法用 simple request 绕过浏览器预检
            json_resp(
                415,
                &json!({"ok": false, "error": "Content-Type 必须是 application/json"}),
            )
        } else {
            let mut body = String::new();
            let _ = request
                .as_reader()
                .take(64 * 1024)
                .read_to_string(&mut body);
            save_config(app, &body)
        }
    } else if method != Method::Get {
        json_resp(405, &json!({"error": "只支持 GET"}))
    } else {
        match route {
            "/" => html_resp(SETTINGS_HTML.replace("{{VER}}", env!("CARGO_PKG_VERSION"))),
            "/theme.css" => asset(include_str!("../web/theme.css"), "text/css"),
            "/theme.js" => asset(include_str!("../web/theme.js"), "text/javascript"),
            "/index.css" => asset(include_str!("../web/index.css"), "text/css"),
            "/cycles.js" => asset(include_str!("../web/cycles.js"), "text/javascript"),
            "/explore.js" => asset(include_str!("../web/explore.js"), "text/javascript"),
            "/index.js" => asset(include_str!("../web/index.js"), "text/javascript"),
            "/chart.css" => asset(include_str!("../web/chart.css"), "text/css"),
            "/curve.js" => asset(include_str!("../web/curve.js"), "text/javascript"),
            "/chart.js" => asset(include_str!("../web/chart.js"), "text/javascript"),
            "/battery" => {
                let (code, v) = app.battery_json();
                json_resp(code, &v)
            }
            "/health" => {
                // 退场中一律 503：否则老进程在最后几百毫秒回 200，
                // 前端会以为重启已完成，下一次保存正好砸在将死的进程上
                if crate::SHUTTING_DOWN.load(std::sync::atomic::Ordering::SeqCst) {
                    json_resp(503, &json!({"ok": false, "restarting": true}))
                } else {
                    json_resp(200, &app.health_json())
                }
            }
            "/raw" => json_resp(200, &app.raw_json()),
            "/session" => json_resp(200, &app.session_json()),
            "/sessions" => {
                let day = q
                    .get("day")
                    .cloned()
                    .unwrap_or_else(|| Local::now().format("%Y-%m-%d").to_string());
                json_resp(200, &app.sessions_json(&day))
            }
            "/daily" | "/daily.csv" => {
                let start = match q.get("start") {
                    Some(s) => match calendar_date(s) {
                        Some(d) => Some(d),
                        None => return respond_bad_date(request),
                    },
                    None => None,
                };
                let days = int_param(&q, "days", 14, 1, 366);
                let data = app.daily_json(start, days);
                if route == "/daily.csv" {
                    csv_resp(daily_csv(&data), "hidread-daily.csv")
                } else {
                    json_resp(200, &data)
                }
            }
            "/history" => {
                let hours = int_param(&q, "hours", 24, 1, 24 * 30);
                let max = int_param(&q, "max", 1200, 100, 5000) as usize;
                if let Some(id) = q.get("cycle") {
                    match id.parse::<u64>().ok().and_then(|id| crate::history::cycle(&app.cfg, id, max)) {
                        Some(data) => json_resp(200, &data),
                        None => json_resp(404, &json!({"error": "周期不存在或起止时间无效"})),
                    }
                } else if let Some(start) = q.get("start") {
                    let today = crate::session::business_today(Local::now());
                    let start = match start.as_str() {
                        "all" => None,
                        s => match calendar_date(s) {
                            Some(d) => Some(d),
                            None => return respond_bad_date(request),
                        },
                    };
                    let end = match q.get("end") {
                        None => today,
                        Some(s) => match calendar_date(s) {
                            Some(d) => d,
                            None => return respond_bad_date(request),
                        },
                    };
                    match crate::history::period(&app.cfg, start, end, max) {
                        Ok(data) => json_resp(200, &data),
                        Err(e) => json_resp(400, &json!({"error": e.to_string()})),
                    }
                } else {
                    json_resp(200, &app.history_json(hours, max))
                }
            }
            "/history.csv" => {
                let days = int_param(&q, "days", 7, 1, 30);
                csv_resp(history_csv(&app.cfg, days), "hidread-history.csv")
            }
            "/events" => {
                let days = int_param(&q, "days", 7, 1, 30);
                json_resp(200, &events_json(&app.cfg, days))
            }
            "/cycles" => {
                let limit = if q.get("limit").is_some_and(|v| v == "all") {
                    usize::MAX
                } else {
                    int_param(&q, "limit", 10, 1, 100) as usize
                };
                json_resp(200, &app.cycles_json(limit))
            }
            "/api/config" => json_resp(200, &config_json(app)),
            "/usage" => {
                let days = int_param(&q, "days", 14, 1, 90);
                json_resp(200, &app.usage_json(days))
            }
            "/week" => {
                let start = q.get("start").map(String::as_str);
                if start.is_some_and(|s| calendar_date(s).is_none()) {
                    return respond_bad_date(request);
                }
                let days = int_param(&q, "days", 7, 1, 366);
                json_resp(200, &app.week_json(start, days))
            }
            "/chart" => {
                let hours = int_param(&q, "hours", 24, 1, 24 * 30);
                html_resp(chart_html(hours))
            }
            _ => json_resp(
                404,
                &json!({"error": "未知路径", "paths": [
                    "/", "/battery", "/health", "/raw", "/session", "/sessions", "/daily",
                    "/history", "/history.csv", "/daily.csv", "/events", "/cycles",
                    "/usage", "/week", "/api/config", "/chart"
                ]}),
            ),
        }
    };

    if let Err(e) = request.respond(response) {
        eprintln!("响应失败：{e}");
    }
}

/// 只接受同源（或没有 Origin 的本地客户端）的写请求，挡住浏览器跨站表单。
fn origin_ok(req: &Request) -> bool {
    let Some(h) = req
        .headers()
        .iter()
        .find(|h| h.field.as_str().as_str().eq_ignore_ascii_case("origin"))
    else {
        return true;
    };
    // 不能用 contains：`127.0.0.1.nip.io` / `localhost.evil.com` 都含关键字
    match origin_host(h.value.as_str()) {
        Some(host) => is_loopback_host(host),
        None => false,
    }
}

fn is_loopback_host(host: &str) -> bool {
    let h = host.trim_start_matches('[').trim_end_matches(']');
    if h.eq_ignore_ascii_case("localhost") {
        return true;
    }
    // 127.0.0.0/8 与 ::1 都是回环，不能只认 127.0.0.1
    h.parse::<std::net::IpAddr>()
        .map(|ip| ip.is_loopback())
        .unwrap_or(false)
}

/// 从 `scheme://host[:port]` 里取 host（IPv6 保留方括号）。
fn origin_host(origin: &str) -> Option<&str> {
    let rest = origin.split_once("://")?.1;
    let authority = rest
        .split(|c| c == '/' || c == '?' || c == '#')
        .next()?;
    let authority = authority
        .rsplit_once('@')
        .map(|(_, h)| h)
        .unwrap_or(authority);
    if let Some(after) = authority.strip_prefix('[') {
        let end = after.find(']')? + 1;
        return authority.get(..=end);
    }
    Some(match authority.rsplit_once(':') {
        Some((h, port)) if port.chars().all(|c| c.is_ascii_digit()) => h,
        _ => authority,
    })
}

fn is_json_content_type(req: &Request) -> bool {
    req.headers()
        .iter()
        .find(|h| h.field.as_str().as_str().eq_ignore_ascii_case("content-type"))
        .map(|h| {
            h.value
                .as_str()
                .split(';')
                .next()
                .unwrap_or("")
                .trim()
                .eq_ignore_ascii_case("application/json")
        })
        .unwrap_or(false)
}

fn remote_is_local(req: &Request) -> bool {
    req.remote_addr()
        .map(|a| a.ip().is_loopback())
        .unwrap_or(false)
}

fn config_json(app: &App) -> Value {
    let mut v = app.settings.to_json();
    // 自启不在 config.json 里，实时读注册表
    v["autostart"] = json!(autostart::status().map(|s| s.is_some()).unwrap_or(false));
    // 文件里可能是相对路径，这里给出实际生效的绝对路径
    v["data_dir_effective"] = json!(app.cfg.data_dir.display().to_string());
    v
}

/// 保存与重启是一个受控事务：同一时刻只允许一个保存在跑。
///
/// `SHUTTING_DOWN` 只是"对外张贴"的牌子，不能当互斥量用——四个 worker 可以同时
/// 通过它的检查，于是两份有效保存互相覆盖、各自排一次重启（审查 P2-08）。
/// 真正串行化靠这把锁；牌子在副作用之前竖起，后来者会拿到明确的 503。
static SAVE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn save_config(app: &App, body: &str) -> Body {
    let Ok(v) = serde_json::from_str::<Value>(body) else {
        return json_resp(400, &json!({"ok": false, "error": "请求体不是合法 JSON"}));
    };

    // 先校验原始值，再应用到配置（顺序不能反：apply_json 会做防御性 clamp）
    if let Err(e) = Config::check_raw(&v) {
        return json_resp(400, &json!({"ok": false, "error": format!("{e}")}));
    }

    let mut next = app.settings.clone();
    next.apply_json(&v);

    if let Err(e) = next.validate(app.cfg.port) {
        return json_resp(400, &json!({"ok": false, "error": format!("{e}")}));
    }

    // 以上都是只读校验；下面开始动副作用，全程持锁
    let Ok(_guard) = SAVE_LOCK.lock() else {
        return json_resp(
            500,
            &json!({"ok": false, "error": "保存锁不可用，请重启服务"}),
        );
    };
    if crate::SHUTTING_DOWN.load(Ordering::SeqCst) {
        return json_resp(
            503,
            &json!({"ok": false, "error": "服务正在重启，请等页面提示已生效后再保存"}),
        );
    }
    // 副作用开始前先竖牌子：并发的第二个保存会拿到 503，而不是各排一次重启
    crate::SHUTTING_DOWN.store(true, Ordering::SeqCst);

    let want_auto = v.get("autostart").and_then(Value::as_bool);
    let has_auto = autostart::status().map(|s| s.is_some()).unwrap_or(false);
    let want = want_auto.unwrap_or(has_auto);
    let changed = next.to_json() != app.settings.to_json();

    if !changed {
        // 只改了开机自启：写注册表即生效，不重启
        let mut auto_changed = false;
        if want != has_auto {
            if let Err(e) = set_autostart(want) {
                crate::SHUTTING_DOWN.store(false, Ordering::SeqCst);
                return json_resp(
                    500,
                    &json!({"ok": false, "error": format!("设置开机自启失败：{e:#}")}),
                );
            }
            auto_changed = true;
        }
        crate::SHUTTING_DOWN.store(false, Ordering::SeqCst);
        return json_resp(
            200,
            &json!({
                "ok": true,
                "restarting": false,
                "changed": auto_changed,
                "autostart": want,
            }),
        );
    }

    // 回滚用：配置写坏之前的样子
    // 回滚需要两件事：原来的字节（读得到才有），以及"原本到底有没有这个文件"。
    // 首次保存时文件本来不存在，回滚就得把它删掉——只写回旧字节是不够的。
    let cfg_path = crate::config::config_path();
    let existed = cfg_path.as_ref().map(|p| p.exists()).unwrap_or(false);
    let prev = cfg_path.as_ref().and_then(|p| std::fs::read(p).ok());
    let path = match next.save() {
        Ok(p) => p,
        Err(e) => {
            crate::SHUTTING_DOWN.store(false, Ordering::SeqCst);
            return json_resp(
                500,
                &json!({"ok": false, "error": format!("写配置文件失败：{e:#}")}),
            );
        }
    };

    // 自启命令里只有 exe + `serve --autostart`，数据目录由这份配置决定。
    // 命令与注册表里的不同才重写：改了数据目录/换了 exe 位置能跟上，
    // 其余情况不白动注册表。
    //
    // 配置与注册表是一个事务：**任何一步失败都回滚配置并明确报错**。
    // 以前关闭自启失败会被 `let _ =` 吞掉、照样回 200，用户以为关掉了其实没关
    // （审查 P2-08 第二轮）。
    let auto_result = if want {
        let desired = autostart::command().unwrap_or_default();
        let current = if has_auto {
            autostart::status().ok().flatten()
        } else {
            None
        };
        if current.as_deref() == Some(desired.as_str()) {
            Ok(())
        } else {
            set_autostart(true)
        }
    } else if has_auto {
        set_autostart(false)
    } else {
        Ok(())
    };
    if let Err(e) = auto_result {
        // 回滚本身也可能失败（文件被占用 / 目录只读）。那种情况下不能对用户
        // 说"已回滚"——他需要知道磁盘上现在是新配置。
        let rolled_back = restore_config(&path, prev.as_ref(), existed);
        crate::SHUTTING_DOWN.store(false, Ordering::SeqCst);
        let detail = if rolled_back {
            "配置已回滚".to_string()
        } else {
            // 写回失败时文件可能既不是旧内容、也不算完整的新内容，
            // 所以只说"无法确认"，不要替用户断言磁盘上是什么
            format!(
                "回滚未成功，无法确认 {} 的磁盘内容，请检查或删除后重新保存",
                path.display()
            )
        };
        return json_resp(
            500,
            &json!({
                "ok": false,
                "rolled_back": rolled_back,
                "error": format!("设置开机自启失败（{detail}）：{e:#}"),
            }),
        );
    }

    // 监听地址变了：新实例不再答复旧地址，页面必须被明确告知去新地址，
    // 否则它只能对着一个永远不会有人接的端口轮询（审查 P2-08）
    let next_url = if next.socket_addr() != app.cfg.socket_addr() {
        Some(format!("http://{}/", next.socket_addr()))
    } else {
        None
    };

    // 先把响应发回去，再重启，避免浏览器拿到连接重置
    std::thread::spawn(|| {
        std::thread::sleep(Duration::from_millis(700));
        if let Err(e) = crate::restart() {
            eprintln!("自动重启失败：{e:#}");
            // 没退成就得把牌子摘了，否则服务从此拒收保存
            crate::SHUTTING_DOWN.store(false, Ordering::SeqCst);
        }
    });

    json_resp(
        200,
        &json!({
            "ok": true,
            "restarting": true,
            "path": path.display().to_string(),
            "next_url": next_url,
            "autostart": want,
        }),
    )
}

/// 把配置文件恢复成保存前的样子。
///
/// 首次保存时本来就没有这个文件：回滚要把它**删掉**，否则下次启动会悄悄
/// 应用一份用户以为"保存失败"的配置（审查 P2-08 第二轮）。
/// 只有"原本不存在"才删；原本存在却读不出来时宁可留着，也不销毁用户的配置。
fn restore_config(path: &Path, prev: Option<&Vec<u8>>, existed: bool) -> bool {
    match prev {
        // 回滚本身也要原子：直接覆盖写万一中途失败，文件会变成半截内容，
        // 既不是旧配置也不是完整的新配置
        Some(bytes) => {
            let tmp = path.with_extension("json.rb");
            if std::fs::write(&tmp, bytes).is_err() {
                return false;
            }
            match std::fs::rename(&tmp, path) {
                Ok(()) => true,
                Err(_) => {
                    let _ = std::fs::remove_file(&tmp);
                    false
                }
            }
        }
        // 原本不存在：删掉新写的文件；已经不在磁盘上也算成功
        None if !existed => !path.exists() || std::fs::remove_file(path).is_ok(),
        // 原本存在却读不出来：没法恢复，如实返回失败
        None => false,
    }
}

fn set_autostart(want: bool) -> Result<()> {
    if want {
        autostart::install().map(|_| ())
    } else {
        autostart::uninstall().map(|_| ())
    }
}

fn split_query(url: &str) -> (&str, HashMap<String, String>) {
    let mut map = HashMap::new();
    let (route, query) = match url.split_once('?') {
        Some((r, q)) => (r, q),
        None => (url, ""),
    };
    for pair in query.split('&').filter(|s| !s.is_empty()) {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        map.insert(k.to_string(), v.to_string());
    }
    (route, map)
}

fn calendar_date(s: &str) -> Option<chrono::NaiveDate> {
    if s.len() != 10 { return None; }
    chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d").ok()
}

fn respond_bad_date(request: Request) {
    let _ = request.respond(json_resp(400, &json!({"error": "日期应为 YYYY-MM-DD"})));
}

fn int_param(q: &HashMap<String, String>, key: &str, default: i64, min: i64, max: i64) -> i64 {
    q.get(key)
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(default)
        .clamp(min, max)
}

fn json_resp(status: u16, value: &Value) -> Body {
    let body = serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec());
    Response::from_data(body)
        .with_status_code(status)
        .with_header(header("Content-Type", "application/json; charset=utf-8"))
        .with_header(header("Cache-Control", "no-store"))
}

fn csv_resp(text: String, filename: &str) -> Body {
    Response::from_data(text.into_bytes())
        .with_status_code(200)
        .with_header(header("Content-Type", "text/csv; charset=utf-8"))
        .with_header(header(
            "Content-Disposition",
            &format!("attachment; filename=\"{filename}\""),
        ))
}

fn asset(text: &str, mime: &str) -> Body {
    Response::from_data(text.as_bytes())
        .with_header(header("Content-Type", &format!("{mime}; charset=utf-8")))
        .with_header(header("Cache-Control", "no-store"))
}

fn html_resp(html: String) -> Body {
    Response::from_data(html.into_bytes())
        .with_status_code(200)
        .with_header(header("Content-Type", "text/html; charset=utf-8"))
        .with_header(header("Cache-Control", "no-store"))
}

fn header(name: &str, value: &str) -> Header {
    Header::from_bytes(name.as_bytes(), value.as_bytes()).expect("header")
}

fn history_csv(cfg: &Config, days: i64) -> String {
    let now = Local::now();
    let from = now - chrono::Duration::days(days);
    let points = History::load_range(cfg, from, now);

    let mut out = String::from("ts,ts_unix,level,wired,link,read_ms\n");
    for p in points {
        out.push_str(&format!(
            "{},{},{},{},{},{}\n",
            util::rfc3339(p.at),
            util::unix(p.at),
            p.level.map(|v| v.to_string()).unwrap_or_default(),
            if p.wired { 1 } else { 0 },
            if p.online { "online" } else { "offline" },
            p.read_ms
        ));
    }
    out
}

fn daily_csv(v: &Value) -> String {
    let mut out = String::from(
        "date,sessions,online_s,online_text,offline_s,first_wake,last_sleep,longest_s,level_first,level_last,level_min,level_max,wired_s\n",
    );
    if let Some(rows) = v.get("days").and_then(Value::as_array) {
        for r in rows {
            out.push_str(&format!(
                "{},{},{},{},{},{},{},{},{},{},{},{},{}\n",
                r["date"].as_str().unwrap_or(""),
                r["sessions"],
                r["online_s"],
                r["online_text"].as_str().unwrap_or(""),
                r["offline_s"],
                r["first_wake"].as_str().unwrap_or(""),
                r["last_sleep"].as_str().unwrap_or(""),
                r["longest_s"],
                opt(&r["level"]["first"]),
                opt(&r["level"]["last"]),
                opt(&r["level"]["min"]),
                opt(&r["level"]["max"]),
                r["wired_s"],
            ));
        }
    }
    out
}

fn opt(v: &Value) -> String {
    if v.is_null() {
        String::new()
    } else {
        v.to_string()
    }
}

fn events_json(cfg: &Config, days: i64) -> Value {
    let today = Local::now().date_naive();
    let mut items = Vec::new();

    for offset in (0..days.max(1)).rev() {
        let date = today - chrono::Duration::days(offset);
        let path = cfg.events_path(&date.format("%Y-%m-%d").to_string());
        for row in util::read_rows(&path) {
            if row.len() < 4 || row[0] == "ts" {
                continue;
            }
            let Ok(ts) = row[1].parse::<i64>() else {
                continue;
            };
            items.push(json!({"t": ts, "at": row[0], "event": row[2], "detail": row[3]}));
        }
    }

    json!({"count": items.len(), "events": items})
}

// 静态资源由编译器嵌入，部署时只需 exe。
const SETTINGS_HTML: &str = include_str!("../web/index.html");

fn chart_html(hours: i64) -> String {
    include_str!("../web/chart.html").replace("{hours}", &hours.clamp(1, 24 * 30).to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn origin_host_parses_scheme_and_port() {
        assert_eq!(origin_host("http://127.0.0.1:8731"), Some("127.0.0.1"));
        assert_eq!(origin_host("http://localhost"), Some("localhost"));
        assert_eq!(origin_host("https://[::1]:8731"), Some("[::1]"));
        assert_eq!(origin_host("null"), None);
    }

    #[test]
    fn origin_host_keeps_attacker_suffix() {
        // 这俩就是旧 contains 校验的绕过样本：host 不等于回环地址
        assert!(!is_loopback_host(
            origin_host("http://127.0.0.1.nip.io").unwrap()
        ));
        assert!(!is_loopback_host(
            origin_host("http://localhost.evil.com").unwrap()
        ));
    }

    #[test]
    fn loopback_hosts_are_accepted() {
        for h in ["127.0.0.1", "localhost", "LOCALHOST", "[::1]", "::1"] {
            assert!(is_loopback_host(h), "{h} 应视为回环");
        }
    }
}
