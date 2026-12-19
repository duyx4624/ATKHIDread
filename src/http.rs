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
            "/daily" => {
                let days = int_param(&q, "days", 14, 1, 90);
                json_resp(200, &app.daily_json(days))
            }
            "/history" => {
                let hours = int_param(&q, "hours", 24, 1, 24 * 30);
                let max = int_param(&q, "max", 1200, 100, 5000) as usize;
                json_resp(200, &app.history_json(hours, max))
            }
            "/history.csv" => {
                let days = int_param(&q, "days", 7, 1, 30);
                csv_resp(history_csv(&app.cfg, days), "hidread-history.csv")
            }
            "/daily.csv" => {
                let days = int_param(&q, "days", 14, 1, 90);
                csv_resp(daily_csv(app, days), "hidread-daily.csv")
            }
            "/events" => {
                let days = int_param(&q, "days", 7, 1, 30);
                json_resp(200, &events_json(&app.cfg, days))
            }
            "/cycles" => {
                let limit = int_param(&q, "limit", 10, 1, 100) as usize;
                json_resp(200, &app.cycles_json(limit))
            }
            "/api/config" => json_resp(200, &config_json(app)),
            "/usage" => {
                let days = int_param(&q, "days", 14, 1, 90);
                json_resp(200, &app.usage_json(days))
            }
            "/week" => {
                let start = q.get("start").map(String::as_str);
                let days = int_param(&q, "days", 7, 1, 60);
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

fn html_resp(html: String) -> Body {
    Response::from_data(html.into_bytes())
        .with_status_code(200)
        .with_header(header("Content-Type", "text/html; charset=utf-8"))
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

fn daily_csv(app: &App, days: i64) -> String {
    let v = app.daily_json(days);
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

/// 设置页：状态卡片 + 表单，单文件、无外部依赖。
const SETTINGS_HTML: &str = r##"<!doctype html><html lang="zh-CN"><head>
<meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<title>hidread 设置</title>
<style>
:root{--bg:#f6f8fb;--card:#fff;--line:#e3e9f0;--text:#111827;--sub:#5b6b7c;--accent:#185fa5;--ok:#3b6d11;--bad:#a32d2d}
*{box-sizing:border-box}
body{margin:0;padding:28px 20px 60px;background:var(--bg);color:var(--text);font:14px/1.6 system-ui,"Segoe UI",sans-serif}
.wrap{max-width:860px;margin:0 auto}
header{display:flex;align-items:center;gap:10px;margin-bottom:18px}
h1{font-size:18px;font-weight:600;margin:0}
.badge{font-size:12px;padding:2px 8px;border-radius:999px;border:1px solid var(--line);color:var(--sub);background:#fff}
.badge.on{color:var(--ok);border-color:#c0dd97;background:#eaf3de}
.badge.off{color:var(--bad);border-color:#f7c1c1;background:#fcebeb}
.cards{display:grid;grid-template-columns:repeat(auto-fit,minmax(180px,1fr));gap:12px;margin-bottom:22px}
.card{background:var(--card);border:1px solid var(--line);border-radius:12px;padding:14px 16px}
.card .k{font-size:12px;color:var(--sub);margin-bottom:2px}
.card .v{font-size:26px;font-weight:600;line-height:1.2}
.card .v small{font-size:14px;font-weight:400;color:var(--sub)}
.card .s{font-size:12px;color:var(--sub);margin-top:2px}
.bar{height:6px;background:#eef2f7;border-radius:999px;margin-top:8px;overflow:hidden}
.bar i{display:block;height:100%;width:0;background:var(--accent);border-radius:999px;transition:width .3s}
form{background:var(--card);border:1px solid var(--line);border-radius:12px;padding:6px 18px 18px}
fieldset{border:0;border-top:1px solid var(--line);margin:0;padding:14px 0 6px}
details.fold{margin-top:16px;border:1px solid var(--line);border-radius:10px;background:#fff;overflow:hidden}
details.fold>summary{cursor:pointer;list-style:none;padding:11px 14px;font-size:13px;font-weight:600;display:flex;align-items:center;gap:8px;user-select:none}
details.fold>summary::-webkit-details-marker{display:none}
details.fold>summary::before{content:'\25B8';color:var(--sub);font-size:11px;transition:transform .15s}
details.fold[open]>summary::before{transform:rotate(90deg)}
details.fold>summary .sub{font-weight:400;color:var(--sub);font-size:12px}
details.fold>form{padding:0 14px 14px}
details.fold>form>fieldset:first-of-type{border-top:0}
fieldset:first-of-type{border-top:0}
legend{font-size:12px;color:var(--sub);padding:0 6px 0 0;letter-spacing:.02em}
.grid{display:grid;grid-template-columns:repeat(auto-fit,minmax(230px,1fr));gap:12px 18px}
label{display:flex;flex-direction:column;gap:4px;font-size:13px;color:var(--sub)}
label input[type=text],label input[type=number],label select{font:inherit;color:var(--text);padding:7px 9px;border:1px solid var(--line);border-radius:8px;background:#fff;width:100%}
label select{appearance:none;-webkit-appearance:none;padding-right:30px;background-image:url("data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' width='10' height='6'%3E%3Cpath d='M1 1l4 4 4-4' stroke='%238b98a5' fill='none' stroke-width='1.5'/%3E%3C/svg%3E");background-repeat:no-repeat;background-position:right 10px center}
label input:focus{outline:2px solid #cfe2f7;border-color:var(--accent)}
label .hint{font-size:11px;color:#8b98a5}
label.check{flex-direction:row;align-items:center;gap:8px;color:var(--text);margin-top:22px}
details{margin:6px 0 4px}
summary{cursor:pointer;font-size:12px;color:var(--sub);padding:10px 0}
.actions{display:flex;align-items:center;gap:12px;margin-top:18px;padding-top:14px;border-top:1px solid var(--line)}
button{font:inherit;padding:8px 18px;border-radius:9px;border:1px solid var(--accent);background:var(--accent);color:#fff;cursor:pointer}
button:disabled{opacity:.55;cursor:default}
.msg{font-size:13px;color:var(--sub)}
.msg.err{color:var(--bad)}
footer{margin-top:18px;font-size:12px;color:var(--sub)}
footer a{color:var(--accent);text-decoration:none;margin-right:10px}
.panels{display:grid;grid-template-columns:1.55fr 1fr;gap:12px;margin-bottom:22px}
.panel{background:var(--card);border:1px solid var(--line);border-radius:12px;padding:12px 14px;cursor:zoom-in}
.panel.week{grid-column:1/-1}
.panel[data-zoom="curve"]{display:flex;flex-direction:column}
#curve-thumb{width:100%;flex:1;min-height:120px}
.ph{display:flex;justify-content:space-between;align-items:center;font-size:12px;color:var(--sub);margin-bottom:8px}
.ph .more{color:var(--accent);text-decoration:none;font-size:11px}
#curve-thumb{width:100%;height:150px;display:block}
#week-thumb{width:100%;display:block}
.week-bar{display:flex;align-items:center;gap:10px;margin-bottom:10px;font-size:12px;color:var(--sub)}
.week-bar button{all:unset;cursor:pointer;padding:3px 10px;border:1px solid var(--line);border-radius:8px;color:var(--sub)}
.week-bar button:hover{border-color:var(--accent);color:var(--accent)}
.week-bar .wk-sum{margin-left:auto}
.week-body{display:flex;position:relative;align-items:flex-start}
#week-axis{width:42px;flex:0 0 42px;display:block}
.week-scroll{flex:1;overflow-x:auto;overflow-y:hidden;cursor:grab}
.week-scroll.dragging{cursor:grabbing}
.week-scroll::-webkit-scrollbar{height:8px}
.week-scroll::-webkit-scrollbar-thumb{background:#d5dde6;border-radius:4px}
.week-scroll canvas{display:block}
.mini{width:100%;border-collapse:collapse;font-size:12px}
.mini th{text-align:left;color:#8b98a5;font-weight:500;padding:2px 4px;border-bottom:1px solid var(--line);white-space:nowrap}
.mini td{padding:3px 4px;border-bottom:1px solid #f4f7fa;white-space:nowrap}
.mini td.n{font-variant-numeric:tabular-nums}
.cyc-wrap{overflow-x:auto}
.panel.cycles{grid-column:1/-1;cursor:default}
.tag{display:inline-block;font-size:11px;line-height:1.5;padding:0 6px;border-radius:6px;white-space:nowrap}
.tag.d{background:#e8f1fa;color:var(--accent)}
.tag.c{background:#fdf1e3;color:#ba7517}
.legend-heat{font-size:11px;color:#8b98a5;margin-top:8px;display:flex;align-items:center;gap:2px;flex-wrap:wrap}
.legend-heat i{width:9px;height:9px;border-radius:2px;display:inline-block;margin:0 3px 0 8px}
.heat-sum{font-size:12px;color:var(--sub);margin-top:10px;border-top:1px solid var(--line);padding-top:8px}
#modal{position:fixed;inset:0;background:rgba(17,24,39,.45);display:none;align-items:center;justify-content:center;z-index:50;padding:20px}
#modal.show{display:flex}
.modal-box{background:#fff;border-radius:14px;padding:16px 20px 20px;width:min(94vw,1400px);max-height:88vh;overflow:auto;box-shadow:0 24px 60px rgba(0,0,0,.28)}
.modal-box h3{margin:0 0 14px;font-size:14px;font-weight:600;display:flex;justify-content:space-between;align-items:center;gap:12px}
.modal-box h3 button{all:unset;cursor:pointer;color:var(--sub);font-size:20px;line-height:1;padding:0 6px}
.modal-box table{width:100%;border-collapse:collapse;font-size:12px}
.modal-box th,.modal-box td{padding:4px 6px;border-bottom:1px solid #f1f5f9;text-align:left;white-space:nowrap}
.modal-box th{color:#8b98a5;font-weight:500}
#modal-body{position:relative}
.range-tabs{display:flex;gap:6px;margin-bottom:10px}
.range-tabs button{all:unset;cursor:pointer;font-size:12px;padding:4px 14px;border-radius:999px;border:1px solid var(--line);color:var(--sub)}
.range-tabs button.on{background:var(--accent);border-color:var(--accent);color:#fff}
.stats-line{font-size:12px;color:var(--sub);margin-bottom:10px}
.heat-tip{position:absolute;transform:translate(-50%,-115%);background:#111827;color:#fff;font-size:12px;padding:6px 10px;border-radius:8px;white-space:nowrap;pointer-events:none;display:none;z-index:10;box-shadow:0 6px 16px rgba(0,0,0,.25)}
.heat-tip b{color:#7fb2e5}
@media(max-width:760px){.panels{grid-template-columns:1fr}}
#toast{position:fixed;left:50%;bottom:26px;transform:translateX(-50%) translateY(20px);background:#111827;color:#fff;padding:10px 16px;border-radius:10px;font-size:13px;opacity:0;transition:.25s;pointer-events:none}
#toast.show{opacity:1;transform:translateX(-50%) translateY(0)}
#toast.err{background:var(--bad)}
</style></head><body><div class="wrap">
<header><h1>hidread <small class="ver">v{{VER}}</small></h1><span id="badge" class="badge">连接中…</span></header>

<section class="cards">
  <div class="card"><div class="k">电量</div><div class="v"><span id="level">--</span><small>%</small></div>
    <div class="bar"><i id="bar"></i></div><div class="s" id="bstate">--</div></div>
  <div class="card"><div class="k">模式</div><div class="v" id="mode" style="font-size:20px">--</div><div class="s" id="dev">--</div></div>
  <div class="card"><div class="k">本次在线</div><div class="v" id="uptime" style="font-size:20px">--</div><div class="s" id="since">--</div></div>
  <div class="card"><div class="k" id="cycle-k">放电周期</div><div class="v" id="cycle" style="font-size:20px">--</div><div class="s" id="cyc">--</div></div>
</section>

<section class="panels">
  <div class="panel week" data-zoom="week">
    <div class="ph"><span>使用时段 · 本周（时间轴按近 30 天活跃区间自动裁剪）</span><a class="more" href="#" data-zoom="week">双击放大</a></div>
    <canvas id="week-thumb"></canvas>
    <div class="heat-sum" id="week-sum"></div>
  </div>
  <div class="panel" data-zoom="curve">
    <div class="ph"><span>电量曲线 · 预览 1 天</span><a class="more" href="#" data-zoom="curve">双击放大</a></div>
    <canvas id="curve-thumb"></canvas>
  </div>
  <div class="panel" data-zoom="daily">
    <div class="ph"><span>每日使用</span><a class="more" href="#" data-zoom="daily">双击放大</a></div>
    <table class="mini"><thead><tr><th>日期</th><th>在线</th><th>首次</th><th>末次</th></tr></thead>
      <tbody id="daily-body"><tr><td colspan="4" style="color:#8b98a5">加载中…</td></tr></tbody></table>
  </div>
  <div class="panel cycles">
    <div class="ph"><span>周期记录 · 最近 10 个（放电 / 充电）</span><a class="more" href="#" data-zoom="cycles">查看全部</a></div>
    <div class="cyc-wrap"><table class="mini">
      <thead><tr><th>类型</th><th>开始</th><th>结束</th><th>时长</th><th>在线</th><th>电量</th><th>质量</th></tr></thead>
      <tbody id="cycle-body"><tr><td colspan="7" style="color:#8b98a5">加载中…</td></tr></tbody>
    </table></div>
    <div class="heat-sum" id="cycle-sum"></div>
  </div>
</section>

<details class="fold" id="fold">
  <summary>设置<span class="sub">采集 · 记录 · 周期 · 服务</span></summary>
<form id="f">
  <fieldset><legend>采集</legend><div class="grid">
    <label>采样节拍（秒）<input type="number" data-key="tick_s" min="5" max="3600">
      <span class="hint">越小越灵敏；实际间隔带 ±10% 抖动，避免与休眠档位锁相</span></label>
    <label>鼠标休眠档位
      <select data-key="sleep_s">
        <option value="30">30 秒</option>
        <option value="60">1 分钟</option>
        <option value="120">2 分钟</option>
        <option value="180">3 分钟</option>
        <option value="300">5 分钟</option>
        <option value="1200">20 分钟</option>
        <option value="1500">25 分钟</option>
        <option value="1800">30 分钟</option>
      </select>
      <span class="hint">与驱动里设置一致；判离线时长由它决定，改节拍不会缩短</span></label>
    <label>判离线失败次数（下限）<input type="number" data-key="offline_after_fails" min="2" max="10">
      <span class="hint" id="offline-hint">与静默阈值同时满足才判离线；调大只会更慢</span></label>
  </div></fieldset>

  <fieldset><legend>记录</legend><div class="grid">
    <label>历史基线间隔（秒）<input type="number" data-key="history_interval_s" min="10" max="86400">
      <span class="hint">数值变化时会立即补点</span></label>
    <label>数据上限（MB）<input type="number" data-key="data_max_mb" min="16" max="10240">
      <span class="hint">超过上限时从最旧的曲线/事件文件开始清理，最近 7 天始终保留</span></label>
  </div></fieldset>

  <fieldset><legend>周期记录</legend><div class="grid">
    <label>满电出发阈值（%）<input type="number" data-key="cycle_full_level" min="1" max="100">
      <span class="hint">拔线时达到此值记「满电出发」，充电周期拔线时达到此值记「已充满」；只影响标注，不决定周期是否成立</span></label>
    <label>插拔防抖（分钟）<input type="number" data-key="cycle_debounce_min" min="0" max="120">
      <span class="hint">插线后短于此间隔又拔线视为手抖；整段周期短于此值直接丢弃，避免连续插拔污染记录</span></label>
    <label>长时间失联（小时）<input type="number" data-key="cycle_dead_hours" min="1" max="720">
      <span class="hint">超过阈值后放电标为观测不完整，恢复无线时电量回升至少 10 个百分点则另起周期。充电按最后观测收尾。</span></label>
  </div></fieldset>

  <fieldset><legend>服务</legend><div class="grid">
    <label>监听地址<input type="text" data-key="bind" placeholder="127.0.0.1"></label>
    <label>端口<input type="number" data-key="port" min="1" max="65535"></label>
    <label>数据目录<input type="text" data-key="data_dir">
      <span class="hint">相对路径基于程序所在目录</span>
      <span class="hint" id="dd-effective"></span></label>
    <label class="check"><input type="checkbox" data-key="tray"> 显示托盘图标</label>
    <label class="check"><input type="checkbox" data-key="autostart"> 开机自启（登录时静默启动）</label>
  </div></fieldset>

  <details><summary>高级（HID 匹配与超时）</summary><div class="grid">
    <label>VID<input type="text" data-key="vid"></label>
    <label>PID 列表<input type="text" data-key="pids">
      <span class="hint">逗号分隔，无线,有线</span></label>
    <label>UsagePage<input type="text" data-key="usage_page"></label>
    <label>单次读超时（ms）<input type="number" data-key="read_timeout_ms" min="10" max="5000"></label>
    <label>单轮预算（ms）<input type="number" data-key="read_deadline_ms" min="50" max="10000"></label>
    <label>重试次数<input type="number" data-key="retries" min="1" max="10"></label>
  </div></details>

  <div class="actions">
    <button type="submit" id="save">保存并重启</button>
    <span class="msg" id="msg">保存后服务会自动重启，约 1 秒</span>
  </div>
</form>
</details>

<footer>
  <a href="/chart?hours=24">电量曲线</a>
  <a href="/daily?days=14">每日表</a>
  <a href="/cycles">周期记录</a>
  <a href="/daily.csv?days=14">导出每日 CSV</a>
  <a href="/history.csv?days=7">导出历史 CSV</a>
  <a href="/raw">原始帧</a>
</footer>
</div>
<div id="modal"><div class="modal-box"><h3><span id="modal-title"></span><button id="modal-close" title="关闭">×</button></h3><div id="modal-body"></div></div></div>
<div id="toast"></div>
<script>
function fieldLabel(el){
  const lab=el.closest('label'),node=lab&&lab.firstChild;
  const t=node&&node.nodeValue?node.nodeValue.trim():'';
  return t||el.dataset.key;
}
const numKeys=new Set(['port','sleep_s','tick_s','offline_after_fails','history_interval_s','data_max_mb','cycle_full_level','cycle_debounce_min','cycle_dead_hours','read_timeout_ms','read_deadline_ms','retries']);
const fields=[...document.querySelectorAll('[data-key]')];
const $=id=>document.getElementById(id);
function toast(text,err){const t=$('toast');t.textContent=text;t.className='show'+(err?' err':'');clearTimeout(t._t);t._t=setTimeout(()=>t.className='',4000);}
function fmtSince(iso){if(!iso)return '--';const d=new Date(iso);return '自 '+d.toLocaleTimeString('zh-CN',{hour:'2-digit',minute:'2-digit'});}
async function loadConfig(){
  const c=await (await fetch('/api/config',{cache:'no-store'})).json();
  for(const el of fields){
    const k=el.dataset.key;
    if(el.type==='checkbox') el.checked=!!c[k];
    else if(k==='pids') el.value=(c[k]||[]).join(',');
    else if(el.tagName==='SELECT'){
      // 配置文件里可能是下拉框没有预设的值（如 45s），补一个选项再选中，
      // 否则浏览器会落到第一项，保存时被静默改成 30s
      const v=String(c[k]??'');
      if(v&&![...el.options].some(o=>o.value===v)) el.add(new Option(v+'（当前值）',v));
      el.value=v;
    }
    else el.value=c[k]??'';
  }
  const eff=$('dd-effective');
  if(eff&&c.data_dir_effective) eff.textContent='当前实际：'+c.data_dir_effective;
  refreshOfflineHint();
}
function refreshOfflineHint(){
  const q=k=>document.querySelector('[data-key="'+k+'"]');
  const tick=Number(q('tick_s')&&q('tick_s').value)||60;
  const sleep=Number(q('sleep_s')&&q('sleep_s').value)||60;
  const fails=Math.max(1,Number(q('offline_after_fails')&&q('offline_after_fails').value)||2);
  const probe=Math.min(Math.max(Math.floor(sleep/3),10),Math.max(tick,5));
  const quiet=Math.max(probe*2,30);
  // 从最后一次成功读取算起：首次失败最多要等一个节拍，之后每 probe 秒确认一次
  const lo=Math.max(quiet,tick);
  const hi=lo+(fails-1)*probe;
  const range=hi>lo?(lo+'~'+hi+'s'):(lo+'s');
  const el=$('offline-hint');
  if(el)el.textContent=range+' 判离线 · 快探 '+probe+'s · 休眠 '+sleep+'s 已含在末次读取里';
}
['input','change'].forEach(ev=>document.addEventListener(ev,e=>{
  const k=e.target&&e.target.dataset&&e.target.dataset.key;
  if(k==='tick_s'||k==='sleep_s'||k==='offline_after_fails')refreshOfflineHint();
}));
async function loadStatus(){
  try{
    const r=await fetch('/battery',{cache:'no-store'});
    const b=await r.json();
    const lv=b.battery&&b.battery.level;
    $('level').textContent=lv==null?'--':lv;
    $('bar').style.width=(lv||0)+'%';
    $('bar').style.background=lv==null?'#c9d3de':(lv<30?'#a32d2d':lv<60?'#ba7517':'#185fa5');
    const st=b.battery&&b.battery.status;
    $('bstate').textContent=st==='wired'?'有线（读数虚高）':st==='discharging'?'无线放电':'未知';
    $('mode').textContent=b.device&&b.device.mode==='wired'?'有线':b.device&&b.device.mode==='wireless'?'2.4G 无线':'--';
    $('dev').textContent=b.device&&b.device.pid?('PID '+b.device.pid):'--';
    const up=b.link&&b.link.session_uptime_text;
    $('uptime').textContent=up||'--';
    $('since').textContent=fmtSince(b.link&&b.link.session_start_at);
    const badge=$('badge');
    if(b.link&&b.link.state==='online'){badge.className='badge on';badge.textContent='在线';}
    else{badge.className='badge off';badge.textContent='离线';}
    const cy=b.cycle, ch=b.charge;
    const q={charged:'满电出发',partial:'未充满',estimated:'起点未观测',incomplete:'观测不完整',unknown_end:'结束未知',full:'已充满',charging:'充电中'};
    const cycTitle=(obj)=>{
      const from=new Date(obj.start_at);
      return '质量：'+(q[obj.quality]||obj.quality)
        +'；起点 '+(isNaN(from)?obj.start_at:from.toLocaleString('zh-CN',{hour12:false}))
        +'；失联累计 '+obj.offline_s+' 秒';
    };
    if(ch){
      // 插着线：这张卡显示充电周期——充电时设备被线供着，在线时长应接近墙钟
      $('cycle-k').textContent='充电周期';
      $('cycle').innerHTML=ch.elapsed_text+' <small>已充</small>';
      $('cyc').textContent='在线 '+ch.online_text+(ch.start_level==null?'':' · 起点 '+ch.start_level+'%');
      $('cyc').title=cycTitle(ch);
    }else if(cy){
      $('cycle-k').textContent='放电周期';
      // 主数值是墙钟（含关机/休眠），副标题给"真正在线"的时长，两者差值一眼可见
      $('cycle').innerHTML=cy.elapsed_text+' <small>总时长</small>';
      const live='在线 '+cy.online_text;
      if(cy.pending){
        // 插线瞬间已经切到充电卡，这里只可能是采样还没跟上
        $('cyc').innerHTML='已插线待确认<br>'+live+' · '+cy.start_level+'%→'+(cy.end_level==null?'--':cy.end_level)+'%';
      }else{
        $('cyc').textContent=live+' · 起点 '+(cy.start_level==null?'--':cy.start_level+'%');
      }
      $('cyc').title=cycTitle(cy);
    }else{
      $('cycle-k').textContent='放电周期';
      $('cycle').textContent='--';
      $('cyc').textContent=(b.battery&&b.battery.wired)?'已插线，等采样确认':'当前无进行中周期';
      $('cyc').title='';
    }
  }catch(e){ $('badge').className='badge off'; $('badge').textContent='服务不可达'; }
}
$('f').addEventListener('submit',async e=>{
  e.preventDefault();
  const body={};
  for(const el of fields){
    const k=el.dataset.key;
    if(el.type==='checkbox') body[k]=el.checked;
    else if(k==='pids') body[k]=el.value.split(',').map(s=>s.trim()).filter(Boolean);
    else if(numKeys.has(k)){
      const raw=el.value.trim(),num=Number(raw);
      if(raw===''||!Number.isFinite(num)){
        $('msg').textContent='「'+fieldLabel(el)+'」不能为空，请填数字';
        $('msg').className='msg err';
        el.focus();
        return;
      }
      body[k]=num;
    }
    else body[k]=el.value.trim();
  }
  $('save').disabled=true; $('msg').textContent='保存中…'; $('msg').className='msg';
  // 记下当前实例的启动时刻：重启后 /health 必须报另一个值。
  // 只靠 uptime_s<20 会把"老进程本来就很年轻"误判成重启成功。
  let prevStart=null;
  try{
    const h0=await fetch('/health',{cache:'no-store'});
    if(h0.ok)prevStart=(await h0.json()).started_unix;
  }catch(_){}
  // fetch 默认没有超时：连接被内核接住但没人处理时会永远等下去，
  // 页面就卡在"保存中"。12 秒足够走完保存 + 一次重启。
  const ctl=new AbortController();
  const guard=setTimeout(()=>ctl.abort(),12000);
  try{
    const r=await fetch('/api/config',{method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify(body),signal:ctl.signal});
    const j=await r.json();
    if(!j.ok){ $('msg').textContent=j.error||'保存失败'; $('msg').className='msg err'; $('save').disabled=false; return; }
    if(!j.restarting){
      // 只改了开机自启：写注册表即生效，不重启
      toast(j.changed?'已保存':'没有需要保存的改动');
      $('msg').textContent='已生效';
      $('msg').className='msg';
      $('save').disabled=false;
      return;
    }
    if(j.next_url){
      // 端口/监听地址变了：旧地址马上没人听，跨源轮询也过不去，
      // 只能明确告诉用户去哪个新地址（审查 P2-08）
      toast('已保存，监听地址已变更');
      $('msg').innerHTML='服务已在 <a href="'+j.next_url+'" target="_blank" rel="noreferrer">'+j.next_url+'</a> 重启，请打开新地址';
      $('save').disabled=false;
      return;
    }
    toast('已保存，正在重启…');
    $('msg').textContent='服务重启中…';
    for(let i=0;i<25;i++){
      await new Promise(r=>setTimeout(r,600));
      try{
        const h=await fetch('/health',{cache:'no-store'});
        if(!h.ok) continue;              // 退场中的老进程会回 503
        const jh=await h.json();
        // 实例代次变了才算重启完成；拿不到 started_unix 时退回 uptime 判断
        const fresh=(typeof prevStart==='number'&&typeof jh.started_unix==='number')
          ? jh.started_unix!==prevStart
          : (typeof jh.uptime_s==='number'&&jh.uptime_s<20);
        if(jh.ok&&fresh){
          toast('已重启，设置生效'); $('msg').textContent='已生效'; $('save').disabled=false; loadStatus(); return;
        }
      }catch(_){}
    }
    toast('服务未在预期时间内恢复，请检查 data/hidread.log',true);
    $('msg').textContent='重启超时，请刷新页面确认';
    $('save').disabled=false;
  }catch(err){
    const timeout=err&&err.name==='AbortError';
    $('msg').textContent=timeout?'请求超时：设置可能已保存，请刷新页面确认':'请求失败：'+err;
    $('msg').className='msg err';
    $('save').disabled=false;
  }finally{ clearTimeout(guard); }
});
// ---------- 缩略图 / 放大 ----------
let curveHours=7;
let lastWeek=null, weekAbort=null;
const CURVE_RANGES=[1,3,7,30];
const WK=['一','二','三','四','五','六','日'];
function fitCanvas(cv,h){
  const d=window.devicePixelRatio||1;
  const w=cv.clientWidth||400, hh=h||cv.clientHeight||150;
  cv.width=Math.round(w*d);cv.height=Math.round(hh*d);
  if(h)cv.style.height=hh+'px';   // 不传高度时交给 CSS 撑满
  const ctx=cv.getContext('2d');ctx.setTransform(d,0,0,d,0,0);
  return {ctx,w,hh};
}
function drawCurve(cv,points,axes){
  const {ctx,w:W,hh:H}=fitCanvas(cv,axes?380:0);
  ctx.clearRect(0,0,W,H);
  const padL=axes?42:4,padB=axes?26:4,padT=axes?14:6,padR=axes?14:8;
  const pts=points.filter(p=>p.level!==null);
  if(!pts.length){ctx.fillStyle='#8b98a5';ctx.font='12px system-ui';ctx.textAlign='left';ctx.fillText('暂无数据',padL+4,H/2);return;}
  const t0=points[0].t,t1=points[points.length-1].t||t0+1;
  const x=t=>padL+(t-t0)/((t1-t0)||1)*(W-padL-padR);
  const y=v=>H-padB-(v/100)*(H-padT-padB);

  // 离线底带：先把碎片合并，再过滤过窄的段——
  // 鼠标休眠时采样点是"离线-在线-离线"交替的，逐点画会变成满屏竖条
  if(axes){
    const bands=[];
    let start=null;
    for(const p of points){
      const off=(p.level===null||p.link==='offline');
      if(off&&start===null)start=p.t;
      if(!off&&start!==null){bands.push([start,p.t]);start=null;}
    }
    if(start!==null)bands.push([start,t1]);

    // 相邻离线段的间隔不到 2.5 个采样间隔就并成一段
    const gapTol=Math.max(1,(t1-t0)/Math.max(1,points.length))*2.5;
    const merged=[];
    for(const b of bands){
      const last=merged[merged.length-1];
      if(last&&(b[0]-last[1])<=gapTol)last[1]=b[1];
      else merged.push([b[0],b[1]]);
    }

    ctx.fillStyle='rgba(148,163,184,.13)';
    for(const band of merged){
      const xa=x(band[0]),xb=x(band[1]);
      if(xb-xa<8)continue;   // 太窄的碎片不画，纯噪音
      ctx.fillRect(xa,padT,xb-xa,H-padT-padB);
    }
  }

  if(axes){
    ctx.strokeStyle='#eef2f5';ctx.lineWidth=1;ctx.font='10px system-ui';ctx.textAlign='right';
    for(let v=0;v<=100;v+=25){ctx.beginPath();ctx.moveTo(padL,y(v));ctx.lineTo(W-padR,y(v));ctx.stroke();ctx.fillStyle='#8b98a5';ctx.fillText(v+'%',padL-6,y(v)+3);}
    const span=(t1-t0)/3600;
    let stepH=6, dateLabel=false;
    if(span>48){ stepH=Math.max(24,Math.ceil(span/8/24)*24); dateLabel=true; }
    else if(span>12){ stepH=12; }
    ctx.textAlign='center';
    // 日期标签从当天 0 点起排，与下面每天的分隔线对齐
    let startT=t0;
    if(dateLabel){
      const d0=new Date(t0*1000);
      d0.setHours(0,0,0,0);
      if(d0.getTime()/1000<t0)d0.setDate(d0.getDate()+1);
      startT=d0.getTime()/1000;
    }
    for(let t=startT;t<=t1;t+=stepH*3600){
      const dd=new Date(t*1000);
      ctx.strokeStyle='#f3f6f9';ctx.beginPath();ctx.moveTo(x(t),padT);ctx.lineTo(x(t),H-padB);ctx.stroke();
      ctx.fillStyle='#8b98a5';
      const lbl=dateLabel
        ?String(dd.getMonth()+1).padStart(2,'0')+'-'+String(dd.getDate()).padStart(2,'0')
        :String(dd.getHours()).padStart(2,'0')+':00';
      ctx.fillText(lbl,x(t),H-6);
    }

    // 每天 0 点的分隔线：让跨天的曲线一眼能切开
    if((t1-t0)/3600>24){
      ctx.save();
      ctx.strokeStyle='#c2d1e2';
      ctx.lineWidth=1;
      ctx.setLineDash([4,4]);
      const d=new Date(t0*1000);
      d.setHours(0,0,0,0);
      if(d.getTime()/1000<t0)d.setDate(d.getDate()+1);
      for(;d.getTime()/1000<=t1;d.setDate(d.getDate()+1)){
        const px=x(d.getTime()/1000);
        ctx.beginPath();
        ctx.moveTo(px,padT);
        ctx.lineTo(px,H-padB);
        ctx.stroke();
      }
      ctx.restore();
    }
  }

  // 渐变面积（缩略图铺淡色，放大图更明显）
  if(pts.length>1){
    const g=ctx.createLinearGradient(0,padT,0,H-padB);
    g.addColorStop(0,'rgba(24,95,165,'+(axes?.16:.08)+')');
    g.addColorStop(1,'rgba(24,95,165,.02)');
    let run=[];
    const flush=()=>{
      if(run.length>1){
        ctx.beginPath();ctx.moveTo(x(run[0].t),H-padB);
        run.forEach(p=>ctx.lineTo(x(p.t),y(p.level)));
        ctx.lineTo(x(run[run.length-1].t),H-padB);ctx.closePath();
        ctx.fillStyle=g;ctx.fill();
      }
      run=[];
    };
    for(const p of points){ if(p.level===null){flush();continue;} run.push(p); }
    flush();
  }

  let prev=null;
  // 点太密时不再逐个画圆点，否则 24h/461 点会糊成一条色带
  const dense=points.length>140;
  // 间隔超过约 3 个采样周期就断开：离线期间零星读到的点不该连成直线
  const gapLimit=Math.max(1,(t1-t0)/Math.max(1,points.length))*3;
  for(const p of points){
    if(p.level===null){prev=null;continue;}
    const px=x(p.t),py=y(p.level);
    const adjacent=prev&&(p.t-prev.t)<=gapLimit;
    if(adjacent){
      ctx.beginPath();ctx.moveTo(x(prev.t),y(prev.level));ctx.lineTo(px,py);
      ctx.setLineDash(p.wired?[4,3]:[]);
      ctx.strokeStyle=p.wired?'#ba7517':'#185fa5';ctx.lineWidth=axes?2:1.6;ctx.stroke();
    }else if(axes){
      // 孤立点：画淡一点的小圆点，表明"这段只有零星读数"
      ctx.globalAlpha=.55;
      ctx.beginPath();ctx.arc(px,py,1.6,0,Math.PI*2);
      ctx.fillStyle=p.wired?'#ba7517':'#185fa5';ctx.fill();
      ctx.globalAlpha=1;
    }
    // 点数很少时补圆点：进程刚启动只有 1 个采样点，否则整张图是空的
    if(!dense){
      ctx.beginPath();ctx.arc(px,py,axes?2:1.6,0,Math.PI*2);
      ctx.fillStyle=p.wired?'#ba7517':'#185fa5';ctx.fill();
    }
    prev=p;
  }
  ctx.setLineDash([]);
  cv._curve={points,axes,x,y,W,H};
  if(axes)mountCurveHover(cv);
}
function mountCurveHover(cv){
  const host=cv.parentElement;
  if(getComputedStyle(host).position==='static')host.style.position='relative';
  // 关键：每次挂载先清掉旧的覆盖层与浮层，否则重绘一次就多叠一个
  host.querySelectorAll('.curve-ov,.curve-tip').forEach(n=>n.remove());

  const ov=document.createElement('canvas');
  ov.className='curve-ov';
  ov.style.cssText='position:absolute;pointer-events:none;z-index:4';
  host.appendChild(ov);
  const tip=document.createElement('div');
  tip.className='heat-tip curve-tip';
  tip.style.display='none';
  host.appendChild(tip);

  const dpr=window.devicePixelRatio||1;
  const w=cv.offsetWidth,h=cv.offsetHeight;
  ov.style.left=cv.offsetLeft+'px';
  ov.style.top=cv.offsetTop+'px';
  ov.style.width=w+'px';
  ov.style.height=h+'px';
  ov.width=Math.round(w*dpr);
  ov.height=Math.round(h*dpr);
  const octx=ov.getContext('2d');
  octx.setTransform(dpr,0,0,dpr,0,0);

  cv.onmousemove=e=>{
    const d=cv._curve;
    if(!d)return;
    const r=cv.getBoundingClientRect();
    const mx=e.clientX-r.left;
    let best=null,bd=1e9;
    for(const p of d.points){
      if(p.level===null)continue;
      const dd=Math.abs(d.x(p.t)-mx);
      if(dd<bd){bd=dd;best=p;}
    }
    octx.clearRect(0,0,w,h);
    if(!best||bd>60){tip.style.display='none';return;}
    const px=d.x(best.t),py=d.y(best.level);
    octx.setLineDash([3,3]);octx.strokeStyle='rgba(17,24,39,.35)';octx.lineWidth=1;
    octx.beginPath();octx.moveTo(px,10);octx.lineTo(px,h-24);octx.stroke();octx.setLineDash([]);
    octx.beginPath();octx.arc(px,py,4,0,Math.PI*2);octx.fillStyle='#111827';octx.fill();
    tip.innerHTML=best.at.replace('T',' ').slice(5,16)+' · <b>'+best.level+'%</b> '+(best.wired?'有线':'无线');
    placeTip(tip,host,cv.offsetLeft+px,cv.offsetTop+py-8);
  };
  cv.onmouseleave=()=>{
    octx.clearRect(0,0,w,h);
    tip.style.display='none';
  };
}
function rrect(ctx,x,y,w,h,r){
  ctx.beginPath();
  if(ctx.roundRect)ctx.roundRect(x,y,w,h,r);
  else{ctx.moveTo(x+r,y);ctx.arcTo(x+w,y,x+w,y+h,r);ctx.arcTo(x+w,y+h,x,y+h,r);ctx.arcTo(x,y+h,x,y,r);ctx.arcTo(x,y,x+w,y,r);}
  ctx.fill();
}
function placeTip(tip,host,x,y){
  tip.style.display='block';
  const tw=tip.offsetWidth,th=tip.offsetHeight;
  const hw=host.clientWidth||600;
  // 以鼠标为中心，但不能让左/右半边出界
  const left=Math.max(tw/2+4,Math.min(hw-tw/2-4,x));
  const top=Math.max(th*1.15+2,y);   // 浮层以底边定位，别让它顶出画布
  tip.style.left=left+'px';
  tip.style.top=top+'px';
}
// 业务日偏移（小时，映射到统一的 24 小时轴）。
// 1) 以该列自己的 04:00 为原点：旧写法把 04:00 一律映射成 0，上一列
//    "03:30→04:00"的终点被画回顶端，半小时色块缩成 3 像素（审查 P2-10）。
// 2) 用这一天真实长度归一化：夏令时切换日是 23/25 小时，固定除以 3600
//    会把多出来的那小时挤到轴末端甚至截掉（审查 P2-10 第二轮）。
function segOff(day,ts){
  const t=new Date(day.date+'T04:00:00').getTime()/1000;
  const spanSec=day.span_s||86400;
  return (ts-t)/spanSec*24;
}
function hourLabel(off){return String((4+off)%24).padStart(2,'0')+':00';}
function hhmm(t){const d=new Date(t*1000);return String(d.getHours()).padStart(2,'0')+':'+String(d.getMinutes()).padStart(2,'0');}

// 日历周视图：7 列＝周一到周日，纵轴＝自学习出来的活跃时段，色块＝一次在线区间
function drawWeek(cv,week,height){
  const dpr=window.devicePixelRatio||1;
  const W=cv.clientWidth||700,H=height;
  cv.width=Math.round(W*dpr);cv.height=Math.round(H*dpr);cv.style.height=H+'px';
  const ctx=cv.getContext('2d');ctx.setTransform(dpr,0,0,dpr,0,0);
  ctx.clearRect(0,0,W,H);

  const padL=42,padR=10,padT=34,padB=8;
  const from=week.range.from,to=week.range.to,span=Math.max(1,to-from);
  const colW=(W-padL-padR)/7,plotH=H-padT-padB;
  // 每列用自己的业务日起点换算纵坐标：跨 04:00 的区间终点才不会绕回顶端
  // 纵坐标先夹到本列的可视时段 [from,to]：色块可以画到轴线末端，但不会溢到刻度外
  const offOf=(day,ts)=>Math.min(to,Math.max(from,segOff(day,ts)));
  const yOf=(day,ts)=>padT+(offOf(day,ts)-from)/span*plotH;
  const todayIdx=week.days.findIndex(d=>d.date===week.today);

  // 今天列底色
  if(todayIdx>=0){
    ctx.fillStyle='rgba(24,95,165,.045)';
    ctx.fillRect(padL+todayIdx*colW,padT,colW,plotH);
  }

  // 横向网格 + 右侧时间刻度
  const step=span>14?2:1;
  ctx.font='10px system-ui';ctx.textBaseline='middle';ctx.textAlign='right';
  for(let h=from;h<=to;h+=step){
    const yy=padT+(h-from)/span*plotH;
    ctx.strokeStyle=h%6===0?'#e6ecf3':'#f2f6fa';
    ctx.beginPath();ctx.moveTo(padL,yy);ctx.lineTo(W-padR,yy);ctx.stroke();
    ctx.fillStyle='#8b98a5';
    ctx.fillText(hourLabel(h),padL-7,yy);
  }
  // 每天分隔线
  for(let i=0;i<=7;i++){
    ctx.strokeStyle='#e9eef4';
    ctx.beginPath();ctx.moveTo(padL+i*colW,padT);ctx.lineTo(padL+i*colW,H-padB);ctx.stroke();
  }

  // 表头：星期 + 日期，今天用蓝底胶囊
  week.days.forEach((d,i)=>{
    const cx=padL+i*colW+colW/2, dayNum=Number(d.date.slice(8,10));
    ctx.textAlign='center';
    if(i===todayIdx){
      ctx.fillStyle='#185fa5';
      rrect(ctx,cx-13,6,26,32,9);
      ctx.fillStyle='#fff';
      ctx.font='10px system-ui';
      ctx.fillText(WK[i],cx,16);
      ctx.font='11px 600 system-ui';
      ctx.fillText(String(dayNum),cx,29);
    }else{
      ctx.fillStyle='#8b98a5';ctx.font='10px system-ui';
      ctx.fillText(WK[i],cx,12);
      ctx.fillStyle='#5b6b7c';ctx.font='11px system-ui';
      ctx.fillText(String(dayNum),cx,25);
    }
  });

  // 事件块
  const blocks=[];
  week.days.forEach((d,i)=>{
    const x=padL+i*colW+3, w=Math.max(2,colW-6);
    for(const seg of d.segments){
      const y1=yOf(d,seg[0]),y2=yOf(d,seg[1]),bh=Math.max(3,y2-y1);
      ctx.fillStyle=i===todayIdx?'rgba(24,95,165,.5)':'rgba(24,95,165,.28)';
      rrect(ctx,x,y1,w,bh,Math.min(3,w/4));
      blocks.push({x:x,y:y1,w:w,h:bh,day:d.date,s:seg[0],e:seg[1]});
    }
  });

  // 当前时间线
  if(todayIdx>=0){
    const nh=segOff(week.days[todayIdx],Date.now()/1000);  // 今天这一列自己的坐标
    if(nh>=from&&nh<=to){
      const yy=padT+(nh-from)/span*plotH;
      ctx.strokeStyle='#e5533d';ctx.lineWidth=1.5;
      ctx.beginPath();ctx.moveTo(padL+todayIdx*colW,yy);ctx.lineTo(padL+(todayIdx+1)*colW,yy);ctx.stroke();
      ctx.fillStyle='#e5533d';
      ctx.beginPath();ctx.arc(padL+todayIdx*colW-1,yy,2.5,0,Math.PI*2);ctx.fill();
    }
  }
  ctx.lineWidth=1;
  cv._wkBlocks=blocks;
}
// 30 天宽视图：左侧固定时间轴 + 右侧横向拖动
function drawWeekWide(host,week,opts){
  opts = opts || {};
  const axis=host.querySelector('#week-axis');
  const cv=host.querySelector('#week-big');
  const sc=host.querySelector('#week-scroll');
  // 高度跟着窗口走：大屏更长，小屏不溢出
  const height=Math.min(780,Math.max(500,window.innerHeight-200)),padT=46,padB=10;
  const dpr=window.devicePixelRatio||1;
  const cols=week.days.length;
  const from=week.range.from,to=week.range.to,span=Math.max(1,to-from);
  const plotH=height-padT-padB;
  // 获取右侧滚动容器的宽度（如果没有，则用总宽减去左侧时间轴的 42px）
  const availW = sc.clientWidth || (host.clientWidth - 42);
  // 最小列宽 34px，如果空间足够则自动拉宽填满
  const colW = Math.max(34, Math.floor(availW / cols));
  const W = cols * colW;
  axis.width=Math.round(42*dpr);axis.height=Math.round(height*dpr);
  axis.style.height=height+'px';
  const ax=axis.getContext('2d');ax.setTransform(dpr,0,0,dpr,0,0);ax.clearRect(0,0,42,height);
  ax.font='10px system-ui';ax.textBaseline='middle';ax.textAlign='right';
  const step=span>14?2:1;
  for(let h=from;h<=to;h+=step){
    ax.fillStyle='#8b98a5';
    ax.fillText(hourLabel(h),36,padT+(h-from)/span*plotH);
  }

  cv.width=Math.round(W*dpr);cv.height=Math.round(height*dpr);
  cv.style.width=W+'px';cv.style.height=height+'px';
  const ctx=cv.getContext('2d');ctx.setTransform(dpr,0,0,dpr,0,0);
  ctx.clearRect(0,0,W,height);

  const todayIdx=week.days.findIndex(d=>d.date===week.today);
  if(todayIdx>=0){ctx.fillStyle='rgba(24,95,165,.06)';ctx.fillRect(todayIdx*colW,padT,colW,plotH);}

  for(let h=from;h<=to;h+=step){
    const yy=padT+(h-from)/span*plotH;
    ctx.strokeStyle=h%6===0?'#e6ecf3':'#f4f7fa';
    ctx.beginPath();ctx.moveTo(0,yy);ctx.lineTo(W,yy);ctx.stroke();
  }

  week.days.forEach((d,i)=>{
    const x=i*colW;
    ctx.strokeStyle='#edf1f6';
    ctx.beginPath();ctx.moveTo(x,padT);ctx.lineTo(x,height-padB);ctx.stroke();
    const cx=x+colW/2, dayNum=Number(d.date.slice(8,10));
    const wd=new Date(d.date+'T00:00:00').getDay();
    const wk='日一二三四五六'[wd];
    ctx.textAlign='center';
    if(i===todayIdx){
      ctx.fillStyle='#185fa5';rrect(ctx,cx-13,6,26,34,9);
      ctx.fillStyle='#fff';ctx.font='10px system-ui';ctx.fillText(wk,cx,19);
      ctx.font='12px 600 system-ui';ctx.fillText(String(dayNum),cx,33);
    }else{
      ctx.fillStyle='#8b98a5';ctx.font='10px system-ui';ctx.fillText(wk,cx,18);
      ctx.fillStyle='#5b6b7c';ctx.font='12px system-ui';ctx.fillText(String(dayNum),cx,32);
    }
  });

  const blocks=[];
  week.days.forEach((d,i)=>{
    const x=i*colW+2,w=colW-4;
    for(const seg of d.segments){
      const o1=Math.min(to,Math.max(from,segOff(d,seg[0])));
      const o2=Math.min(to,Math.max(from,segOff(d,seg[1])));
      const y1=padT+(o1-from)/span*plotH;
      const y2=padT+(o2-from)/span*plotH;
      const bh=Math.max(3,y2-y1);
      ctx.fillStyle=i===todayIdx?'rgba(24,95,165,.5)':'rgba(24,95,165,.3)';
      rrect(ctx,x,y1,w,bh,2);
      blocks.push({x:x,y:y1,w:w,h:bh,day:d.date,s:seg[0],e:seg[1]});
    }
  });

  if(todayIdx>=0){
    const nh=segOff(week.days[todayIdx],Date.now()/1000);
    if(nh>=from&&nh<=to){
      const yy=padT+(nh-from)/span*plotH;
      ctx.strokeStyle='#e5533d';ctx.lineWidth=1.5;
      ctx.beginPath();ctx.moveTo(todayIdx*colW,yy);ctx.lineTo((todayIdx+1)*colW,yy);ctx.stroke();
      ctx.fillStyle='#e5533d';ctx.beginPath();ctx.arc(todayIdx*colW-2,yy,2.5,0,Math.PI*2);ctx.fill();
    }
  }
  ctx.lineWidth=1;
  cv._wkBlocks=blocks;
  mountWeekWideHover(host,cv);
  // 默认停在最右：打开就看到最近几天
  if (!opts.keepScroll) {
    requestAnimationFrame(()=>{sc.scrollLeft=sc.scrollWidth;});
  }
}
function mountWeekWideHover(host,cv){
  const sc=host.querySelector('#week-scroll');
  // 两类浮层都要清：只清 .curve-tip 的话，每次重绘都会多叠一个 .heat-tip
  host.querySelectorAll('.curve-tip,.heat-tip').forEach(n=>n.remove());
  const tip=document.createElement('div');tip.className='heat-tip';tip.style.display='none';
  host.appendChild(tip);

  cv.onmousemove=e=>{
    const r=cv.getBoundingClientRect(),hr=host.getBoundingClientRect();
    const mx=e.clientX-r.left,my=e.clientY-r.top;
    const b=(cv._wkBlocks||[]).find(b=>mx>=b.x&&mx<=b.x+b.w&&my>=b.y-2&&my<=b.y+b.h+2);
    if(!b){tip.style.display='none';return;}
    tip.innerHTML=b.day.slice(5)+' '+hhmm(b.s)+'–'+hhmm(b.e)+' · <b>'+fmtDur(b.e-b.s)+'</b>';
    placeTip(tip,host,r.left-hr.left+mx,r.top-hr.top+my-10);
  };
  cv.onmouseleave=()=>{tip.style.display='none';};

  // 按住拖动 / 滚轮横向滚动；用 AbortController 统一摘除，避免弹窗关掉后还挂在 document 上
  if(weekAbort)weekAbort.abort();
  weekAbort=new AbortController();
  let down=false,sx=0,sl=0;
  sc.onmousedown=e=>{down=true;sx=e.clientX;sl=sc.scrollLeft;sc.classList.add('dragging');e.preventDefault();};
  document.addEventListener('mouseup',()=>{down=false;sc.classList.remove('dragging');},{signal:weekAbort.signal});
  document.addEventListener('mousemove',e=>{if(down)sc.scrollLeft=sl-(e.clientX-sx);},{signal:weekAbort.signal});
  sc.onwheel=e=>{if(e.deltaY&&!e.deltaX){sc.scrollLeft+=e.deltaY;e.preventDefault();}};
}
function fitOn(cv,fn){
  if(cv._ro)cv._ro.disconnect();
  let timer=null;
  cv._ro=new ResizeObserver(()=>{clearTimeout(timer);timer=setTimeout(()=>{try{fn()}catch(_){}},120);});
  cv._ro.observe(cv);
}

function renderDaily(tbody,days,full){
  tbody.innerHTML=days.map(d=>{
    if(full){
      return `<tr><td>${d.date}</td><td class="n">${d.sessions}</td><td class="n">${d.online_text}</td>`
        +`<td class="n">${d.first_wake||'--'}</td><td class="n">${d.last_sleep||'--'}</td>`
        +`<td class="n">${d.longest_s?Math.round(d.longest_s/60)+'m':'--'}</td>`
        +`<td class="n">${d.level.min??'--'}–${d.level.max??'--'}%</td>`
        +`<td class="n">${d.wired_s?Math.round(d.wired_s/60)+'m':'--'}</td></tr>`;
    }
    return `<tr><td>${d.date.slice(5)}</td><td class="n">${d.online_text}</td>`
      +`<td class="n">${d.first_wake||'--'}</td><td class="n">${d.last_sleep||'--'}</td></tr>`;
  }).join('');
}
function fmtDur(s){s=Math.round(s);let h=Math.floor(s/3600),m=Math.round((s%3600)/60);if(m===60){h++;m=0;}return h?h+'h'+String(m).padStart(2,'0')+'m':m+'m';}
// 周期记录：放电 / 充电混排，接口已按结束时间倒序
const QL={charged:'满电出发',partial:'未充满',estimated:'起点估算',incomplete:'观测不完整',unknown_end:'结束未知',full:'已充满',charging:'充电中',backfill:'历史回填'};
function fmtMDT(iso){
  if(!iso)return '--';
  const d=new Date(iso);
  if(isNaN(d))return iso;
  const p=n=>String(n).padStart(2,'0');
  return p(d.getMonth()+1)+'-'+p(d.getDate())+' '+p(d.getHours())+':'+p(d.getMinutes());
}
function cycleRow(c,withId){
  const lv=v=>v==null?'—':v+'%';
  const kind=c.kind==='charge'?'<span class="tag c">充电</span>':'<span class="tag d">放电</span>';
  const q=QL[c.quality]||c.quality||'';
  // 编号是 cycles.csv 的 cycle_id，不是行号：筛选时也不会重排
  const idx=withId?'<td class="n">'+c.cycle_id+'</td>':'';
  // 电量列的空值不是漏数据：起点空=插线前没有无线读数，终点空=失联收尾
  let tip='';
  if(c.start_level==null)tip+='起点电量未观测（插线前没有无线读数）；';
  if(c.end_level==null)tip+='结束电量未知（失联收尾）；';
  const lvCell='<td class="n"'+(tip?' title="'+tip+'"':'')+'>'+lv(c.start_level)+'→'+lv(c.end_level)+'</td>';
  return '<tr title="周期 #'+c.cycle_id+' · '+q+'">'+idx+'<td>'+kind+'</td>'
    +'<td class="n">'+fmtMDT(c.start_at)+'</td>'
    +'<td class="n">'+fmtMDT(c.end_at)+'</td>'
    +'<td class="n">'+c.duration_text+'</td>'
    +'<td class="n">'+c.online_text+'</td>'
    +lvCell
    +'<td>'+q+'</td></tr>';
}
function renderCycles(tbody,rows,withId){
  const empty='<tr><td colspan="'+(withId?8:7)+'" style="color:#8b98a5">还没有周期记录（拔线 / 插线且超过防抖窗口后才会出现）</td></tr>';
  tbody.innerHTML=rows.length?rows.map(r=>cycleRow(r,withId)).join(''):empty;
}
function cycleSummary(st){
  if(!st)return '还没有满电出发的放电周期，平均续航暂不可算';
  return '满电出发平均 '+st.avg_duration_text+' · 最佳 '+st.best+' · 最差 '+st.worst+'（最近 '+st.count+' 个）';
}
async function loadPanels(){
  try{
    const [h,d,w,cy]=await Promise.all([
      fetch('/history?hours=24',{cache:'no-store'}).then(r=>r.json()),
      fetch('/daily?days=7',{cache:'no-store'}).then(r=>r.json()),
      fetch('/week',{cache:'no-store'}).then(r=>r.json()),
      // 单独兜底：周期接口挂了不该让曲线和时段一起白屏
      fetch('/cycles?limit=100',{cache:'no-store'}).then(r=>r.json()).catch(()=>null)
    ]);
    const dailyCache=d.days.slice().reverse();
    drawCurve($('curve-thumb'),h.points,false);
    renderDaily($('daily-body'),dailyCache,false);
    lastWeek=w;
    drawWeek($('week-thumb'),w,280);
    fitOn($('week-thumb'),()=>{if(lastWeek)drawWeek($('week-thumb'),lastWeek,280);});
    $('week-sum').textContent='本周合计 '+fmtDur(w.total_s)+' · 每天平均 '+fmtDur(Math.round(w.total_s/7))
      +' · 时间轴 '+hourLabel(w.range.from)+'–'+hourLabel(w.range.to)+'（近 30 天学习）';
    if(cy){
      const cycleRows=cy.history||[];
      renderCycles($('cycle-body'),cycleRows.slice(0,10),false);
      $('cycle-sum').textContent=cycleSummary(cy.stats);
    }else{
      $('cycle-sum').textContent='周期记录读取失败';
    }
  }catch(e){}
}
function openModal(title,build){
  $('modal-title').textContent=title;
  const body=$('modal-body');body.innerHTML='';
  $('modal').classList.add('show');
  build(body);
}
function closeModal(){
  $('modal').classList.remove('show');
  if(weekAbort){weekAbort.abort();weekAbort=null;}
  const host = document.getElementById('week-body');
  if (host && host._ro) { host._ro.disconnect(); host._ro = null; }
}
$('modal-close').addEventListener('click',closeModal);
$('modal').addEventListener('click',e=>{if(e.target.id==='modal')closeModal();});
document.addEventListener('keydown',e=>{if(e.key==='Escape')closeModal();});
async function zoom(kind,range){
  if(kind==='curve'){
    if(range&&CURVE_RANGES.includes(Number(range)))curveHours=Number(range);
    openModal('电量曲线',body=>{
      body.innerHTML='<div class="range-tabs" id="curve-tabs"></div>'
        +'<div class="stats-line" id="curve-stats">加载中…</div>'
        +'<canvas id="curve-big" style="width:100%"></canvas>'
        +'<div class="legend-heat" style="margin-top:10px">'
        +'<i style="background:#185fa5"></i>无线（实线）'
        +'<i style="background:#ba7517"></i>有线（虚线·读数虚高）'
        +'<i style="background:rgba(148,163,184,.4)"></i>离线区间'
        +'<i style="background:#185fa5;border-radius:50%;width:5px;height:5px"></i>零星读数'
        +'</div>';
      const bar=body.querySelector('#curve-tabs');
      bar.innerHTML=CURVE_RANGES.map(d=>'<button data-h="'+d+'"'+(d===curveHours?' class="on"':'')+'>'+d+' 天</button>').join('');
      bar.querySelectorAll('button').forEach(b=>b.onclick=()=>{
        curveHours=Number(b.dataset.h);
        bar.querySelectorAll('button').forEach(x=>x.classList.toggle('on',x===b));
        loadCurveRange(body.querySelector('#curve-big'),curveHours);
      });
      loadCurveRange(body.querySelector('#curve-big'),curveHours);
    });
  }else if(kind==='daily'){
    const d=await fetch('/daily?days=14',{cache:'no-store'}).then(r=>r.json());
    openModal('每日使用表 · 最近 14 天',body=>{
      body.innerHTML='<table><thead><tr><th>日期</th><th>唤醒</th><th>在线</th><th>首次</th><th>末次</th><th>最长</th><th>电量</th><th>有线</th></tr></thead><tbody id="m-daily"></tbody></table>';
      renderDaily(body.querySelector('#m-daily'),d.days.slice().reverse(),true);
    });
  }else if(kind==='week'){
    openModal('使用时段 · 最近 30 天（按住拖动可左右查看）',body=>{
      body.innerHTML='<div class="week-bar"><span id="wk-label">加载中…</span>'
        +'<span class="wk-sum" id="wk-sum2"></span></div>'
        +'<div class="week-body" id="week-body">'
        +'<canvas id="week-axis"></canvas>'
        +'<div class="week-scroll" id="week-scroll"><canvas id="week-big"></canvas></div>'
        +'</div>'
        +'<div class="legend-heat" style="margin-top:10px">'
        +'<i style="background:rgba(24,95,165,.35)"></i>在线时段'
        +'<i style="background:rgba(24,95,165,.08)"></i>今天'
        +'<i style="background:#e5533d;height:2px;border-radius:1px"></i>当前时间'
        +'</div>';
      fetch('/week?days=30',{cache:'no-store'}).then(r=>r.json()).then(w=>{
        $('wk-label').textContent=w.start+' ~ '+w.end;
        $('wk-sum2').textContent='合计 '+fmtDur(w.total_s)
          +' · 活跃 '+hourLabel(w.range.from)+'–'+hourLabel(w.range.to);
        const host=body.querySelector('#week-body');
        drawWeekWide(host,w);
        if (host._ro) host._ro.disconnect();
        let timer = null;
        host._ro = new ResizeObserver(() => {
          clearTimeout(timer);
          timer = setTimeout(() => {
            const sc = host.querySelector('#week-scroll');
            const keep = sc ? sc.scrollLeft : 0;
            drawWeekWide(host, w, {keepScroll: true});
            if (sc) sc.scrollLeft = keep;
          }, 100);
        });
        host._ro.observe(host);
      });
    });
  }else if(kind==='cycles'){
    const data=await fetch('/cycles?limit=100',{cache:'no-store'}).then(r=>r.json());
    const all=data.history||[];
    openModal('周期记录 · 最近 100 个（旧 → 新）',body=>{
      body.innerHTML='<div class="range-tabs" id="cyc-tabs"></div>'
        +'<div class="stats-line" id="cyc-count"></div>'
        +'<table><thead><tr><th>编号</th><th>类型</th><th>开始</th><th>结束</th><th>时长</th><th>在线</th><th>电量</th><th>质量</th></tr></thead>'
        +'<tbody id="m-cyc"></tbody></table>';
      const tabs=body.querySelector('#cyc-tabs');
      const kinds=[['all','全部'],['discharge','放电'],['charge','充电']];
      let sel='all';
      const paint=()=>{
        const rows=sel==='all'?all:all.filter(r=>r.kind===sel);
        // 弹窗按时间正序展示：编号（cycle_id）从 1 递增，和 cycles.csv 对齐
        renderCycles(body.querySelector('#m-cyc'),rows.slice().reverse(),true);
        body.querySelector('#cyc-count').textContent=
          (sel==='all'?'全部':(sel==='charge'?'充电':'放电'))+' '+rows.length+' 条 · '+cycleSummary(data.stats);
      };
      tabs.innerHTML=kinds.map(([k,t])=>'<button data-k="'+k+'"'+(k===sel?' class="on"':'')+'>'+t+'</button>').join('');
      tabs.querySelectorAll('button').forEach(b=>b.onclick=()=>{
        sel=b.dataset.k;
        tabs.querySelectorAll('button').forEach(x=>x.classList.toggle('on',x===b));
        paint();
      });
      paint();
    });
  }
}
async function loadCurveRange(cv,hours){
  const st=$('curve-stats');
  if(st)st.textContent='加载中…';
  const h=await fetch('/history?hours='+hours*24+'&max=1500',{cache:'no-store'}).then(r=>r.json());
  cv._pts=h.points;
  drawCurve(cv,h.points,true);
  fitOn(cv,()=>{if(cv._pts)drawCurve(cv,cv._pts,true);});
  // 弹窗刚插入时容器还没定宽，等一帧再按真实宽度重绘
  requestAnimationFrame(()=>requestAnimationFrame(()=>{if(cv._pts)drawCurve(cv,cv._pts,true);}));
  const lv=h.stats||{};
  if(st)st.textContent='最低 '+(lv.min??'--')+'% · 最高 '+(lv.max??'--')+'% · '+h.count+' 个采样点（已降采样）';
}
document.querySelectorAll('.more[data-zoom]').forEach(el=>{
  el.addEventListener('click',e=>{e.preventDefault();e.stopPropagation();zoom(el.dataset.zoom);});
});
document.querySelectorAll('.panel[data-zoom]').forEach(el=>{
  el.addEventListener('dblclick',e=>{
    if(e.target.closest('.more'))return;
    e.preventDefault();zoom(el.dataset.zoom);
  });
});
const _q=new URLSearchParams(location.search);
const _zoomRaw=_q.get('zoom');
const _zoom=_zoomRaw==='usage'?'week':_zoomRaw;   // 兼容旧链接
const _zoomR=_q.get('range');
if(_zoom)setTimeout(()=>zoom(_zoom,_zoomR),400);
loadPanels();
setInterval(loadPanels,60000);
loadConfig().catch(e=>toast('读取配置失败：'+e,true));
loadStatus();
setInterval(loadStatus,5000);
</script></body></html>"##;

fn chart_html(hours: i64) -> String {
    // 与路由层的 int_param 上限一致（30 天）；这里是二次防御
    let hours = hours.clamp(1, 24 * 30);
    format!(
        r#"<!doctype html>
<html lang="zh-CN">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>hidread 电量</title>
<style>
body{{font:13px/1.5 system-ui,sans-serif;margin:24px;color:#111;background:#fff}}
canvas{{width:100%;height:320px;border:1px solid #dde3ea;border-radius:8px}}
.legend{{color:#5b6b7c;margin:8px 0}}
a{{color:#185fa5;text-decoration:none}}
</style>
</head>
<body>
<p><a href="/">← 返回设置</a></p>
<h2 style="font-size:15px;font-weight:500;margin:0 0 4px">最近 {hours} 小时电量</h2>
<div class="legend">实线＝无线（放电）；虚线＝有线（读数虚高，不可当真）</div>
<canvas id="c"></canvas>
<script>
const cv=document.getElementById('c'),ctx=cv.getContext('2d');
function draw(d){{
  const dpr=window.devicePixelRatio||1;
  const W=cv.clientWidth,H=cv.clientHeight;
  // 用 setTransform 而不是 scale：重复绘制时才不会把缩放累乘上去
  cv.width=Math.round(W*dpr);cv.height=Math.round(H*dpr);
  ctx.setTransform(dpr,0,0,dpr,0,0);
  ctx.clearRect(0,0,W,H);
  const pad=32;
  const pts=d.points.filter(p=>p.level!==null);
  if(!pts.length){{ctx.fillStyle='#888';ctx.fillText('暂无数据',pad,pad);return}}
  const t0=pts[0].t,t1=pts[pts.length-1].t||t0+1;
  const x=t=>pad+(t-t0)/(t1-t0||1)*(W-pad*2);
  const y=v=>H-pad-(v/100)*(H-pad*2);
  ctx.strokeStyle='#eef1f5';ctx.lineWidth=1;
  for(let v=0;v<=100;v+=25){{ctx.beginPath();ctx.moveTo(pad,y(v));ctx.lineTo(W-pad,y(v));ctx.stroke();
    ctx.fillStyle='#8b98a5';ctx.fillText(v+'%',6,y(v)+4)}}
  // 超过约 3 个采样间隔就断开：程序停机几天时不会拉出一条假直线
  const gapLimit=Math.max(1,(t1-t0)/Math.max(1,pts.length))*3;
  for(let i=1;i<pts.length;i++){{
    const a=pts[i-1],b=pts[i];
    if(b.t-a.t>gapLimit)continue;
    ctx.beginPath();ctx.moveTo(x(a.t),y(a.level));ctx.lineTo(x(b.t),y(b.level));
    ctx.setLineDash(b.wired?[4,3]:[]);
    ctx.strokeStyle=b.wired?'#ba7517':'#185fa5';ctx.lineWidth=1.5;ctx.stroke();
  }}
  ctx.setLineDash([]);
  // 孤立点（前后都断开）用淡色圆点标出，否则它在图上什么都看不到
  ctx.fillStyle='rgba(24,95,165,.45)';
  for(let i=0;i<pts.length;i++){{
    const a=pts[i-1],b=pts[i+1];
    const gapA=!a||pts[i].t-a.t>gapLimit;
    const gapB=!b||b.t-pts[i].t>gapLimit;
    if(gapA&&gapB){{ctx.beginPath();ctx.arc(x(pts[i].t),y(pts[i].level),1.8,0,Math.PI*2);ctx.fill();}}
  }}
}}
fetch('/history?hours={hours}').then(r=>r.json()).then(draw).catch(e=>{{
  document.getElementById('c').outerHTML='<pre>加载失败：'+e+'</pre>';
}});
</script>
</body>
</html>"#
    )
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
