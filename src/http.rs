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
            "/session" => json_resp(200, &app.session_json(Local::now())),
            "/sessions" => {
                json_resp(200, &app.sessions_json(q.get("day").map(String::as_str), Local::now()))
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
                let data = app.daily_json(start, days, Local::now());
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
                json_resp(200, &app.usage_json(days, Local::now()))
            }
            "/week" => {
                let start = q.get("start").map(String::as_str);
                if start.is_some_and(|s| calendar_date(s).is_none()) {
                    return respond_bad_date(request);
                }
                let days = int_param(&q, "days", 7, 1, 366);
                json_resp(200, &app.week_json(start, days, Local::now()))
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
    // 文件里可能是相对路径，这里给出实际生效的绝对路径
    v["data_dir_effective"] = json!(app.cfg.data_dir.display().to_string());
    with_autostart(v, autostart::status(), None)
}

fn with_autostart(mut v: Value, current: Result<Option<String>>, updated: Option<bool>) -> Value {
    match current {
        Ok(cmd) => v["autostart"] = json!(updated.unwrap_or(cmd.is_some())),
        Err(e) => {
            v["autostart"] = Value::Null;
            v["autostart_error"] = json!(format!("读取开机自启失败：{e:#}"));
        }
    }
    v
}

/// None 表示无需写注册表。状态不可读时只允许保存未指定自启的普通设置。
fn autostart_update(
    current: &Result<Option<String>>, requested: Option<bool>, config_changed: bool,
) -> Result<Option<bool>> {
    let cmd = match current {
        Ok(cmd) => cmd.as_deref(),
        Err(_) if requested.is_none() => return Ok(None),
        Err(e) => return Err(anyhow!("读取开机自启失败：{e:#}")),
    };
    let want = requested.unwrap_or(cmd.is_some());
    if want != cmd.is_some() {
        return Ok(Some(want));
    }
    // 保存普通设置时仍沿用旧约定，必要时更新已启用的旧版自启命令。
    if want && config_changed && cmd != Some(autostart::command()?.as_str()) {
        return Ok(Some(true));
    }
    Ok(None)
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

    let next_url = match next.validate(&app.cfg) {
        Ok(url) => url,
        Err(e) => return json_resp(400, &json!({"ok": false, "error": format!("{e}")})),
    };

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
    let changed = next.to_json() != app.settings.to_json();
    let current = autostart::status();
    let requested = v.get("autostart").and_then(Value::as_bool);
    let update = match autostart_update(&current, requested, changed) {
        Ok(update) => update,
        Err(e) => return json_resp(500, &json!({"ok": false, "error": format!("{e:#}")})),
    };

    if !changed {
        // 只改了开机自启：仍持有保存锁，但无需标记服务正在重启。
        if let Some(want) = update {
            if let Err(e) = set_autostart(want) {
                return json_resp(
                    500,
                    &json!({"ok": false, "error": format!("设置开机自启失败：{e:#}")}),
                );
            }
        }
        let result = json!({"ok": true, "restarting": false, "changed": update.is_some()});
        return json_resp(200, &with_autostart(result, current, update));
    }

    // 将要联动修改自启时，先确保能够回滚配置。只有原件不存在才允许回滚时删除。
    let prev = if update.is_some() {
        match crate::config::config_path().map(std::fs::read) {
            Some(Ok(bytes)) => Some(bytes),
            Some(Err(e)) if e.kind() == std::io::ErrorKind::NotFound => None,
            Some(Err(e)) => return json_resp(500, &json!({
                "ok": false, "error": format!("读取原配置失败，无法保证回滚：{e}"),
            })),
            None => return json_resp(500, &json!({"ok": false, "error": "无法定位配置文件"})),
        }
    } else {
        None
    };
    // 副作用开始前先竖牌子：并发的第二个保存会拿到 503，而不是各排一次重启
    crate::SHUTTING_DOWN.store(true, Ordering::SeqCst);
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

    if let Err(e) = update.map(set_autostart).transpose() {
        let failure = autostart_failure(&path, prev.as_deref(), e);
        crate::SHUTTING_DOWN.store(false, Ordering::SeqCst);
        return json_resp(500, &failure);
    }

    // 先把响应发回去，再重启，避免浏览器拿到连接重置
    std::thread::spawn(|| {
        std::thread::sleep(Duration::from_millis(700));
        if let Err(e) = crate::restart() {
            eprintln!("自动重启失败：{e:#}");
            // 没退成就得把牌子摘了，否则服务从此拒收保存
            crate::SHUTTING_DOWN.store(false, Ordering::SeqCst);
        }
    });

    let result = json!({
        "ok": true,
        "restarting": true,
        "started_unix": util::unix(app.started),
        "path": path.display().to_string(),
        "next_url": next_url,
    });
    json_resp(200, &with_autostart(result, current, update))
}

fn autostart_failure(path: &Path, prev: Option<&[u8]>, error: anyhow::Error) -> Value {
    let rolled_back = restore_config(path, prev);
    let detail = if rolled_back {
        "配置已回滚".to_string()
    } else {
        format!("回滚未成功，无法确认 {} 的磁盘内容，请检查后重新保存", path.display())
    };
    json!({
        "ok": false,
        "rolled_back": rolled_back,
        "error": format!("设置开机自启失败（{detail}）：{error:#}"),
    })
}

/// 把配置文件恢复成保存前的样子。
///
/// 首次保存时本来就没有这个文件：回滚要把它**删掉**，否则下次启动会悄悄
/// 应用一份用户以为"保存失败"的配置（审查 P2-08 第二轮）。
fn restore_config(path: &Path, prev: Option<&[u8]>) -> bool {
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
        None => match std::fs::remove_file(path) {
            Ok(()) => true,
            Err(e) => e.kind() == std::io::ErrorKind::NotFound,
        },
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
        let path = cfg.events_path(date);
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
    fn unreadable_autostart_is_unknown_and_cannot_be_changed() {
        let current = Err(anyhow!("拒绝访问"));
        for changed in [false, true] {
            for enabled in [false, true] {
                let err = autostart_update(&current, Some(enabled), changed).unwrap_err();
                assert!(err.to_string().contains("拒绝访问"));
            }
            assert_eq!(autostart_update(&current, None, changed).unwrap(), None);
        }
        let response = with_autostart(json!({}), current, None);
        assert_eq!(response.get("autostart"), Some(&Value::Null));
        assert!(response["autostart_error"].as_str().unwrap().contains("拒绝访问"));
    }

    #[test]
    fn autostart_changes_only_when_needed() {
        let missing = Ok(None);
        let old = Ok(Some("old.exe serve --autostart".to_string()));
        let installed = Ok(Some(autostart::command().unwrap()));
        assert_eq!(autostart_update(&missing, Some(false), true).unwrap(), None);
        assert_eq!(autostart_update(&missing, Some(true), false).unwrap(), Some(true));
        assert_eq!(autostart_update(&installed, None, true).unwrap(), None);
        assert_eq!(autostart_update(&installed, Some(false), false).unwrap(), Some(false));
        assert_eq!(autostart_update(&old, None, true).unwrap(), Some(true));
        assert_eq!(with_autostart(json!({}), installed, Some(false))["autostart"], false);
    }

    #[test]
    fn autostart_write_denied_rolls_back_config_and_reports_failure() {
        let dir = std::env::temp_dir().join(format!("hidread-rollback-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("config.json");
        let prev = br#"{"tray":false}"#;
        let next = br#"{"tray":true}"#;
        for previous in [Some(prev.as_slice()), None] {
            std::fs::write(&path, next).unwrap();
            let failure = autostart_failure(&path, previous, anyhow!("删除自启项失败：拒绝访问"));
            assert_eq!(failure["ok"], false);
            assert_eq!(failure["rolled_back"], true);
            assert!(failure["error"].as_str().unwrap().contains("拒绝访问"));
            match previous {
                Some(bytes) => assert_eq!(std::fs::read(&path).unwrap(), bytes),
                None => assert!(!path.exists()),
            }
        }
        // 用目录模拟回滚目标不可写，不能向用户声称已回滚。
        std::fs::create_dir(&path).unwrap();
        let failure = autostart_failure(&path, None, anyhow!("拒绝访问"));
        assert_eq!(failure["rolled_back"], false);
        assert!(failure["error"].as_str().unwrap().contains("回滚未成功"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn business_day_totals_match_across_views() {
        use chrono::{Duration, TimeZone};
        let mut cfg = Config::default();
        cfg.data_dir = std::env::temp_dir().join(format!("hidread-views-{}", std::process::id()));
        std::fs::create_dir(&cfg.data_dir).unwrap();
        let day = chrono::NaiveDate::from_ymd_opt(2026, 12, 31).unwrap();
        let date = day.to_string();
        let at = |h, m| Local.from_local_datetime(&day.and_hms_opt(h, m, 0).unwrap()).unwrap();
        for (id, a, b) in [(1, at(3, 30), at(4, 30)), (2, at(4, 32), at(5, 0))] {
            util::append_line(&cfg.sessions_path(), &format!(
                "{id},{},{},{},{},{},no_reply", util::rfc3339(a), a.timestamp(),
                util::rfc3339(b), b.timestamp(), (b - a).num_seconds()
            )).unwrap();
        }
        let app = App::new_readonly(cfg).unwrap();
        let now = at(3, 0) + Duration::days(1);
        let daily = app.daily_json(Some(day), 1, now);
        let week = app.week_json(Some(&date), 1, now);
        let list = app.sessions_json(None, now);
        let prev = app.sessions_json(Some("2026-12-30"), now);
        let usage = app.usage_json(1, now);
        let today = app.session_json(now);
        std::fs::remove_dir_all(&app.cfg.data_dir).unwrap();
        assert_eq!(daily["days"][0]["online_s"], 3480);
        assert!(daily_csv(&daily).contains(&format!("{date},1,3480,")));
        assert_eq!(week["total_s"], 3480);
        assert_eq!(today["today"]["online_s"], 3480);
        assert_eq!(usage["days"][0]["date"], date);
        assert_eq!(usage["days"][0]["total_s"], 3480);
        assert_eq!(usage["days"][0]["hours"][0], 58);
        assert_eq!(list["day"], date);
        assert_eq!(list["online_s"], 3480);
        assert_eq!(list["count"], 2);
        assert_eq!(list["wake_count"], 1);
        assert_eq!(list["sessions"][0]["duration_s"], 3600);
        assert_eq!(list["sessions"][0]["online_s"], 1800);
        assert_eq!(prev["online_s"], 1800);
        assert_eq!(prev["wake_count"], 1);
        assert_eq!(daily["days"][0]["longest_s"], 1800);
    }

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
