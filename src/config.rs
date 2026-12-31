//! 配置：CLI > 环境变量 `HIDREAD_*` > `config.json` > 内置默认。

use std::net::{IpAddr, SocketAddr, TcpListener};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::Deserialize;
use serde_json::Value;

pub const DEFAULT_VID: u16 = 0x373B;
pub const WIRELESS_PID: u16 = 0x11D9;
pub const WIRED_PID: u16 = 0x11E7;

/// 各数值项的合法区间。
///
/// 读旧配置（`apply_json`，容错 clamp）、设置页提交（`check_raw`，拒绝非法输入）
/// 与保存前校验（`validate`）必须共用这一份：以前 CLI/文件只卡下限、网页卡上限，
/// 同一条配置从命令行能进、从网页进不去（审查 P2-13）。
pub mod limits {
    pub const PORT: (u64, u64) = (1, 65_535);
    pub const TICK_S: (u64, u64) = (5, 3_600);
    pub const SLEEP_S: (u64, u64) = (5, 3_600);
    pub const OFFLINE_FAILS: (u64, u64) = (2, 10);
    pub const HISTORY_INTERVAL_S: (u64, u64) = (10, 86_400);
    pub const DATA_MAX_MB: (u64, u64) = (16, 10_240);
    pub const CYCLE_FULL_LEVEL: (u64, u64) = (1, 100);
    pub const CYCLE_DEBOUNCE_MIN: (u64, u64) = (0, 120);
    pub const CYCLE_DEAD_HOURS: (u64, u64) = (1, 720);
    pub const READ_TIMEOUT_MS: (u64, u64) = (10, 5_000);
    pub const READ_DEADLINE_MS: (u64, u64) = (50, 10_000);
    pub const RETRIES: (u64, u64) = (1, 10);
}

fn clamp_to(n: u64, (lo, hi): (u64, u64)) -> u64 {
    n.clamp(lo, hi)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TrayStyle {
    Outline,
    Flat,
}

#[derive(Debug, Clone)]
pub struct Config {
    pub bind: String,
    pub port: u16,
    // 重启继承启动参数和环境。即使覆盖值与原文件相同，保存时也要保留其优先级。
    bind_overridden: bool,
    port_overridden: bool,
    pub tick_s: u64,
    pub offline_after_fails: u32,
    /// 鼠标驱动里的休眠档位（秒）。判离线时会放宽到该时长 + 2 个节拍。
    pub sleep_s: u64,
    pub history_interval_s: u64,
    /// 数据目录上限（MB）：超过后从最旧的按天文件开始清理
    pub data_max_mb: u64,
    /// 拔线时电量达到此值才记为「满电出发」，只影响 quality，不影响周期是否成立
    pub cycle_full_level: u8,
    /// 插拔防抖：短于此时长的插线/离电视为误操作，不切分周期
    pub cycle_debounce_min: u64,
    pub cycle_dead_hours: u64,
    pub vid: u16,
    pub pids: Vec<u16>,
    pub usage_page: u16,
    pub read_timeout_ms: u64,
    pub read_deadline_ms: u64,
    pub retries: u32,
    pub data_dir: PathBuf,
    pub log_file: Option<PathBuf>,
    /// 是否显示托盘图标（`--no-tray` 关闭，用于无桌面环境）
    pub tray: bool,
    pub tray_style: TrayStyle,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            bind: "127.0.0.1".into(),
            port: 8731,
            bind_overridden: false,
            port_overridden: false,
            tick_s: 60,
            offline_after_fails: 2,
            sleep_s: 60,
            history_interval_s: 300,
            data_max_mb: 200,
            cycle_full_level: 100,
            cycle_debounce_min: 5,
            cycle_dead_hours: 24,
            vid: DEFAULT_VID,
            pids: vec![WIRELESS_PID, WIRED_PID],
            usage_page: 0xFF02,
            read_timeout_ms: 250,
            read_deadline_ms: 800,
            retries: 3,
            data_dir: PathBuf::from("data"),
            log_file: None,
            tray: true,
            tray_style: TrayStyle::Flat,
        }
    }
}

impl Config {
    /// `args` 不含程序名与子命令。
    pub fn load(args: &[String]) -> Result<Self> {
        let mut cfg = Config::default();

        if let Some(v) = read_config_file() {
            cfg.apply_json(&v);
        }
        cfg.apply_env();
        cfg.apply_args(args)?;

        // 相对路径一律基于 exe 所在目录：保证"数据全部在软件文件夹里"，
        // 也不会因为从别处启动而把数据散落到当前工作目录。
        if cfg.data_dir.is_relative() {
            if let Some(dir) = config_path().and_then(|p| p.parent().map(|d| d.to_path_buf())) {
                cfg.data_dir = dir.join(&cfg.data_dir);
            }
        }

        // 统一成绝对路径：自启注册、日志位置都依赖它
        cfg.data_dir = std::path::absolute(&cfg.data_dir).unwrap_or(cfg.data_dir);

        // 日志文件同样按 exe 目录解析相对路径，保持"绿色版数据都在软件目录里"
        if let Some(log) = cfg.log_file.take() {
            cfg.log_file = Some(if log.is_relative() {
                config_path()
                    .and_then(|p| p.parent().map(|d| d.join(&log)))
                    .unwrap_or(log)
            } else {
                log
            });
        }
        Ok(cfg)
    }

    pub fn load_for_service(args: &[String]) -> Result<Self> {
        let mut cfg = Self::load(args)?;
        cfg.data_dir = std::path::absolute(resolve_data_dir(&cfg.data_dir))?;
        Ok(cfg)
    }

    pub fn load_readonly(args: &[String]) -> Result<Self> {
        let cfg = Self::load(args)?;
        std::fs::read_dir(&cfg.data_dir)
            .with_context(|| format!("无法读取数据目录：{}", cfg.data_dir.display()))?;
        Ok(cfg)
    }

    pub fn apply_json(&mut self, v: &Value) {
        if let Some(s) = v.get("bind").and_then(Value::as_str) {
            self.bind = s.to_string();
        }
        if let Some(n) = v.get("port").and_then(Value::as_u64) {
            // 不用 `as u16`：70000 会被截成 4464、65536 会截成 0（随机端口）
            if let Ok(p) = u16::try_from(n) {
                if p > 0 {
                    self.port = p;
                }
            }
        }
        if let Some(n) = v.get("tick_s").and_then(Value::as_u64) {
            self.tick_s = clamp_to(n, limits::TICK_S);
        }
        if let Some(n) = v.get("sleep_s").and_then(Value::as_u64) {
            self.sleep_s = clamp_to(n, limits::SLEEP_S);
        }
        if let Some(n) = v.get("offline_after_fails").and_then(Value::as_u64) {
            self.offline_after_fails = clamp_to(n, limits::OFFLINE_FAILS) as u32;
        }
        if let Some(n) = v.get("history_interval_s").and_then(Value::as_u64) {
            self.history_interval_s = clamp_to(n, limits::HISTORY_INTERVAL_S);
        }
        if let Some(n) = v.get("data_max_mb").and_then(Value::as_u64) {
            self.data_max_mb = clamp_to(n, limits::DATA_MAX_MB);
        }
        if let Some(n) = v.get("cycle_full_level").and_then(Value::as_u64) {
            self.cycle_full_level = clamp_to(n, limits::CYCLE_FULL_LEVEL) as u8;
        }
        if let Some(n) = v.get("cycle_debounce_min").and_then(Value::as_u64) {
            self.cycle_debounce_min = clamp_to(n, limits::CYCLE_DEBOUNCE_MIN);
        }
        if let Some(n) = v.get("cycle_dead_hours").and_then(Value::as_u64) {
            self.cycle_dead_hours = clamp_to(n, limits::CYCLE_DEAD_HOURS);
        }
        if let Some(s) = v.get("vid").and_then(Value::as_str) {
            if let Some(n) = parse_hex_u16(s) {
                self.vid = n;
            }
        }
        if let Some(arr) = v.get("pids").and_then(Value::as_array) {
            let mut list: Vec<u16> = Vec::new();
            for x in arr {
                match x {
                    Value::String(s) => match parse_hex_u16(s) {
                        Some(v) => list.push(v),
                        None => eprintln!("警告：pids 里的 `{s}` 不是合法十六进制 PID，已忽略"),
                    },
                    Value::Number(n) => match n.as_u64().and_then(|v| u16::try_from(v).ok()) {
                        Some(v) => list.push(v),
                        None => eprintln!("警告：pids 里的 `{n}` 超出 16 位范围，已忽略"),
                    },
                    _ => eprintln!("警告：pids 里的 `{x}` 不是字符串或数字，已忽略"),
                }
            }
            if !list.is_empty() {
                self.pids = list;
            }
        }
        if let Some(s) = v.get("usage_page").and_then(Value::as_str) {
            if let Some(n) = parse_hex_u16(s) {
                self.usage_page = n;
            }
        }
        if let Some(n) = v.get("read_timeout_ms").and_then(Value::as_u64) {
            self.read_timeout_ms = clamp_to(n, limits::READ_TIMEOUT_MS);
        }
        if let Some(n) = v.get("read_deadline_ms").and_then(Value::as_u64) {
            self.read_deadline_ms = clamp_to(n, limits::READ_DEADLINE_MS);
        }
        if let Some(n) = v.get("retries").and_then(Value::as_u64) {
            self.retries = clamp_to(n, limits::RETRIES) as u32;
        }
        if let Some(s) = v.get("data_dir").and_then(Value::as_str) {
            self.data_dir = PathBuf::from(s);
        }
        if let Some(s) = v.get("log_file").and_then(Value::as_str) {
            self.log_file = Some(PathBuf::from(s));
        }
        if let Some(b) = v.get("tray").and_then(Value::as_bool) {
            self.tray = b;
        }
        if let Some(style) = v.get("tray_style").and_then(|v| TrayStyle::deserialize(v).ok()) {
            self.tray_style = style;
        }
    }

    fn apply_env_port(&mut self, value: &str) {
        // 端口 0 会让每次重启都随机选端口，按无效环境值处理。
        if let Ok(n @ 1..=u16::MAX) = value.parse::<u16>() {
            self.port = n;
            self.port_overridden = true;
        }
    }

    fn apply_env(&mut self) {
        if let Ok(v) = std::env::var("HIDREAD_PORT") {
            self.apply_env_port(&v);
        }
        if let Ok(v) = std::env::var("HIDREAD_TICK") {
            if let Ok(n) = v.parse::<u64>() {
                self.tick_s = n.max(5);
            }
        }
        if let Ok(v) = std::env::var("HIDREAD_DATA_DIR") {
            // 环境变量按当前工作目录解释
            self.data_dir = std::path::absolute(&v).unwrap_or_else(|_| PathBuf::from(v));
        }
    }

    fn apply_args(&mut self, args: &[String]) -> Result<()> {
        let mut i = 0;
        while i < args.len() {
            let key = args[i].as_str();

            // 无值开关，单独处理（不能按 key+value 跳过两项）
            if key == "--no-tray" {
                self.tray = false;
                i += 1;
                continue;
            }

            let val = args.get(i + 1).map(String::as_str);
            let take = |v: Option<&str>| -> Result<String> {
                v.map(|s| s.to_string())
                    .with_context(|| format!("参数 {key} 缺少取值"))
            };

            match key {
                "--port" => {
                    let n = take(val)?.parse::<u64>().context("--port 需要数字")?;
                    self.port = clamp_to(n, limits::PORT) as u16;
                    self.port_overridden = true;
                }
                "--bind" => {
                    self.bind = take(val)?;
                    self.bind_overridden = true;
                }
                "--tick" => self.tick_s = clamp_to(take(val)?.parse::<u64>()?, limits::TICK_S),
                "--sleep" => self.sleep_s = clamp_to(take(val)?.parse::<u64>()?, limits::SLEEP_S),
                "--data-dir" => {
                    // 命令行显式指定的路径按当前工作目录解释（和大多数 CLI 一致）
                    let raw = take(val)?;
                    self.data_dir = std::path::absolute(&raw).unwrap_or_else(|_| PathBuf::from(raw));
                }
                "--log" => self.log_file = Some(PathBuf::from(take(val)?)),
                "--vid" => {
                    self.vid = parse_hex_u16(&take(val)?).context("--vid 需要十六进制")?
                }
                "--pids" => {
                    let raw = take(val)?;
                    let mut list: Vec<u16> = Vec::new();
                    for item in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                        let Some(pid) = parse_hex_u16(item) else {
                            anyhow::bail!(
                                "--pids 里的 `{item}` 不是合法十六进制 PID（例如 11D9,11E7）"
                            );
                        };
                        list.push(pid);
                    }
                    if list.is_empty() {
                        anyhow::bail!("--pids 需要至少一个 PID，例如 11D9,11E7");
                    }
                    self.pids = list;
                }
                "--interval" => {
                    self.history_interval_s =
                        clamp_to(take(val)?.parse::<u64>()?, limits::HISTORY_INTERVAL_S)
                }
                // 子命令自己的参数，配置层不消费（但也不能当成未知参数报错）
                "--day" | "--days" | "--limit" => {}
                "--help" | "-h" => {
                    println!("{}", HELP);
                    std::process::exit(0);
                }
                other => {
                    if other.starts_with("--") {
                        anyhow::bail!("未知参数 `{other}`（--help 查看用法）");
                    }
                }
            }
            i += 2;
        }
        Ok(())
    }

    /// 只读配置文件（忽略 CLI / 环境变量），设置页编辑的就是这一份。
    pub fn load_file_only() -> Self {
        let mut cfg = Config::default();
        if let Some(v) = read_config_file() {
            cfg.apply_json(&v);
        }
        cfg
    }

    /// 校验设置页提交的**原始**值。
    ///
    /// 必须在 `apply_json` 之前调用：`apply_json` 对配置文件是防御性 clamp，
    /// 但用于用户输入时会静默改写（`tick_s=1` 变 5、`port=70000` 截成 4464），
    /// 那等于骗用户"保存成功了"。
    ///
    /// 关键点是**按类型判**而不是 `as_u64`：负数、小数、字符串在 `as_u64` 下都变成
    /// `None`，旧实现于是把它们当成"没传"，静默保留旧值（审查 P2-13）。
    pub fn check_raw(v: &Value) -> Result<()> {
        let Some(obj) = v.as_object() else {
            anyhow::bail!("请求体必须是 JSON 对象");
        };

        for (key, label, range) in [
            ("port", "端口", limits::PORT),
            ("tick_s", "采样节拍（秒）", limits::TICK_S),
            ("sleep_s", "休眠档位（秒）", limits::SLEEP_S),
            (
                "offline_after_fails",
                "判离线失败次数",
                limits::OFFLINE_FAILS,
            ),
            (
                "history_interval_s",
                "历史基线间隔（秒）",
                limits::HISTORY_INTERVAL_S,
            ),
            ("data_max_mb", "数据上限（MB）", limits::DATA_MAX_MB),
            (
                "cycle_full_level",
                "满充判定电量",
                limits::CYCLE_FULL_LEVEL,
            ),
            (
                "cycle_debounce_min",
                "插拔防抖（分钟）",
                limits::CYCLE_DEBOUNCE_MIN,
            ),
            (
                "cycle_dead_hours",
                "失联判定时长（小时）",
                limits::CYCLE_DEAD_HOURS,
            ),
            (
                "read_timeout_ms",
                "单次读超时（毫秒）",
                limits::READ_TIMEOUT_MS,
            ),
            (
                "read_deadline_ms",
                "单轮预算（毫秒）",
                limits::READ_DEADLINE_MS,
            ),
            ("retries", "重试次数", limits::RETRIES),
        ] {
            num_range(obj.get(key), key, label, range)?;
        }

        for key in ["bind", "vid", "usage_page", "data_dir"] {
            if let Some(x) = obj.get(key) {
                if !x.is_string() {
                    anyhow::bail!("{key} 必须是字符串");
                }
            }
        }
        if let Some(x) = obj.get("log_file") {
            if let Some(path) = x.as_str() {
                check_log_path(Path::new(path))?;
            } else if !x.is_null() {
                anyhow::bail!("log_file 必须是字符串或 null");
            }
        }
        if let Some(style) = obj.get("tray_style") {
            if TrayStyle::deserialize(style).is_err() {
                anyhow::bail!("托盘图标样式必须是 outline 或 flat");
            }
        }
        for key in ["tray", "autostart"] {
            if let Some(x) = obj.get(key) {
                if !x.is_boolean() {
                    anyhow::bail!("{key} 必须是布尔值");
                }
            }
        }

        if let Some(arr) = obj.get("pids") {
            let Some(list) = arr.as_array() else {
                anyhow::bail!("PID 列表必须是数组");
            };
            if list.is_empty() {
                anyhow::bail!("至少需要一个 PID");
            }
            for item in list {
                let ok = match item {
                    Value::String(s) => parse_hex_u16(s).is_some(),
                    Value::Number(n) => n.as_u64().map(|x| x <= 0xFFFF).unwrap_or(false),
                    _ => false,
                };
                if !ok {
                    anyhow::bail!("PID 列表里有无法解析的值：{item}");
                }
            }
        }

        for key in ["vid", "usage_page"] {
            if let Some(s) = obj.get(key).and_then(Value::as_str) {
                if parse_hex_u16(s).is_none() {
                    anyhow::bail!("{key} 必须是十六进制，例如 373B");
                }
            }
        }

        Ok(())
    }

    /// 拼接监听地址：IPv6 要加方括号，否则 `::1:8731` 解析不出来。
    pub fn socket_addr(&self) -> String {
        let host = self.bind.trim_matches(|c| c == '[' || c == ']');
        if host.contains(':') {
            format!("[{host}]:{}", self.port)
        } else {
            format!("{host}:{}", self.port)
        }
    }

    /// 采样和事件按本地自然日分目录。
    fn record_dir(&self, day: chrono::NaiveDate) -> PathBuf {
        self.data_dir.join("records").join(day.format("%Y/%m").to_string())
    }

    pub fn history_path(&self, day: chrono::NaiveDate) -> PathBuf {
        self.record_dir(day).join(format!("history-{day}.csv"))
    }

    pub fn events_path(&self, day: chrono::NaiveDate) -> PathBuf {
        self.record_dir(day).join(format!("events-{day}.csv"))
    }

    pub fn sessions_path(&self) -> PathBuf {
        self.data_dir.join("sessions.csv")
    }

    pub fn cycles_path(&self) -> PathBuf {
        self.data_dir.join("cycles.csv")
    }

    pub fn session_state_path(&self) -> PathBuf {
        self.data_dir.join("session-state.json")
    }

    pub fn cycle_state_path(&self) -> PathBuf {
        self.data_dir.join("cycle-state.json")
    }

    /// 设置页展示/回传用的 JSON（键名与 config.json 一致）。
    pub fn to_json(&self) -> Value {
        serde_json::json!({
            "bind": self.bind,
            "port": self.port,
            "tick_s": self.tick_s,
            "sleep_s": self.sleep_s,
            "offline_after_fails": self.offline_after_fails,
            "history_interval_s": self.history_interval_s,
            "data_max_mb": self.data_max_mb,
            "cycle_full_level": self.cycle_full_level,
            "cycle_debounce_min": self.cycle_debounce_min,
            "cycle_dead_hours": self.cycle_dead_hours,
            "vid": format!("{:04X}", self.vid),
            "pids": self.pids.iter().map(|p| format!("{p:04X}")).collect::<Vec<_>>(),
            "usage_page": format!("{:04X}", self.usage_page),
            "read_timeout_ms": self.read_timeout_ms,
            "read_deadline_ms": self.read_deadline_ms,
            "retries": self.retries,
            "data_dir": self.data_dir.display().to_string(),
            // 必须回写：否则从设置页保存一次，手写的 log_file 就被静默删掉
            "log_file": self.log_file.as_ref().map(|p| p.display().to_string()),
            "tray": self.tray,
            "tray_style": self.tray_style,
        })
    }

    /// 保存到 exe 同目录的 `config.json`（读取时也是优先这个位置）。
    ///
    /// 先写 `.tmp` 再替换：直接 `fs::write` 覆盖时，写到一半崩溃/断电会留下
    /// 半个 JSON，下次启动整份配置都不生效（审查 P2-08）。
    pub fn save(&self) -> Result<std::path::PathBuf> {
        let path = config_path().context("无法定位 exe 所在目录")?;
        let tmp = path.with_extension("json.tmp");
        let body = serde_json::to_vec_pretty(&self.to_json())?;
        std::fs::write(&tmp, body).with_context(|| format!("写入 {} 失败", tmp.display()))?;
        if let Err(e) = std::fs::rename(&tmp, &path) {
            let _ = std::fs::remove_file(&tmp);
            return Err(e).with_context(|| format!("替换 {} 失败", path.display()));
        }
        Ok(path)
    }

    /// 校验待保存的文件配置，并返回重启后实际变更的访问地址。
    ///
    /// 区间与 `check_raw` 共用 `limits`：两套范围曾经不一致（网页限 3600 秒、
    /// CLI 不限上限），同一条配置从命令行能进、从网页进不去（审查 P2-13）。
    pub fn validate(&self, current: &Config) -> Result<Option<String>> {
        let check = |n: u64, label: &str, (lo, hi): (u64, u64)| -> Result<()> {
            if n < lo || n > hi {
                anyhow::bail!("{label}应在 {lo}–{hi} 之间（收到 {n}）");
            }
            Ok(())
        };
        check(self.port as u64, "端口", limits::PORT)?;
        check(self.tick_s, "采样节拍（秒）", limits::TICK_S)?;
        check(self.sleep_s, "休眠档位（秒）", limits::SLEEP_S)?;
        check(
            self.offline_after_fails as u64,
            "判离线失败次数",
            limits::OFFLINE_FAILS,
        )?;
        check(
            self.history_interval_s,
            "历史基线间隔（秒）",
            limits::HISTORY_INTERVAL_S,
        )?;
        check(self.data_max_mb, "数据上限（MB）", limits::DATA_MAX_MB)?;
        check(
            self.cycle_full_level as u64,
            "满电出发阈值",
            limits::CYCLE_FULL_LEVEL,
        )?;
        check(
            self.cycle_debounce_min,
            "插拔防抖（分钟）",
            limits::CYCLE_DEBOUNCE_MIN,
        )?;
        check(
            self.cycle_dead_hours,
            "失联判定时长（小时）",
            limits::CYCLE_DEAD_HOURS,
        )?;
        check(
            self.read_timeout_ms,
            "单次读超时（毫秒）",
            limits::READ_TIMEOUT_MS,
        )?;
        check(
            self.read_deadline_ms,
            "单轮预算（毫秒）",
            limits::READ_DEADLINE_MS,
        )?;
        check(self.retries as u64, "重试次数", limits::RETRIES)?;

        if self.pids.is_empty() {
            anyhow::bail!("至少需要一个 PID");
        }

        // 只对监听地址应用启动覆盖，避免把命令行参数写回配置文件。
        let mut addr: SocketAddr = self.socket_addr().parse()
            .context("监听地址不是合法的 IP（例如 127.0.0.1）")?;
        if current.port_overridden {
            addr.set_port(current.port);
        }
        if current.bind_overridden && addr.port() == current.port {
            return Ok(None);
        }
        let old: SocketAddr = current.socket_addr().parse()
            .context("当前监听地址不是合法的 IP")?;
        if current.bind_overridden {
            addr.set_ip(old.ip());
        }
        if addr == old {
            return Ok(None);
        }
        // 同端口与旧通配监听重叠时，只试绑 IP，避免把本进程当成其他占用者。
        let overlap = addr.port() == old.port() && addr.is_ipv4() == old.is_ipv4()
            && (addr.ip().is_unspecified() || old.ip().is_unspecified());
        let probe = if overlap { SocketAddr::new(addr.ip(), 0) } else { addr };
        TcpListener::bind(probe).map_err(|e| anyhow::anyhow!("无法监听 {addr}：{e}"))?;

        let host = match addr.ip() {
            IpAddr::V4(ip) if ip.is_unspecified() => IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
            IpAddr::V6(ip) if ip.is_unspecified() => IpAddr::V6(std::net::Ipv6Addr::LOCALHOST),
            ip => ip,
        };
        Ok(Some(format!("http://{}/", SocketAddr::new(host, addr.port()))))
    }
}

/// 取一个数值字段：缺省或显式 null 视为"没传"，类型不对直接报错。
///
/// 这是 `check_raw` 与 `as_u64` 的分水岭：`-1`、`1.5`、`"60"` 在 `as_u64` 下
/// 都是 `None`，旧实现把它们当成"没传"而静默放过（审查 P2-13）。
fn num_field(v: Option<&Value>, key: &str) -> Result<Option<u64>> {
    match v {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => match n.as_u64() {
            Some(x) => Ok(Some(x)),
            None => anyhow::bail!("{key} 必须是非负整数（收到 {n}）"),
        },
        Some(other) => anyhow::bail!("{key} 必须是数字（收到 {other}）"),
    }
}

fn num_range(v: Option<&Value>, key: &str, label: &str, (lo, hi): (u64, u64)) -> Result<()> {
    if let Some(n) = num_field(v, key)? {
        if n < lo || n > hi {
            anyhow::bail!("{label}应在 {lo}–{hi} 之间（收到 {n}）");
        }
    }
    Ok(())
}

/// 只保留程序已使用的文件名，包括备份中的同名文件和原子写入的临时文件。
/// 不依赖目录拼写，未创建的相对路径、不同大小写和 .. 也能检查。
pub fn check_log_path(path: &Path) -> Result<()> {
    path.file_name().context("日志路径缺少文件名")?;
    // 也检查父目录，防止 create_dir_all 把尚未生成的账本创建成目录。
    for part in path.ancestors().filter_map(Path::file_name) {
        let name = part.to_string_lossy().trim_end_matches([' ', '.']).to_ascii_lowercase();
        let name = name.strip_suffix(".tmp").unwrap_or(&name);
        let daily = name.strip_suffix(".csv")
            .and_then(|s| s.strip_prefix("history-").or_else(|| s.strip_prefix("events-")))
            .is_some_and(|date| date.parse::<chrono::NaiveDate>().is_ok());
        if daily || matches!(name, "sessions.csv" | "cycles.csv" | "session-state.json"
            | "cycle-state.json" | "config.json" | "config.json.rb" | ".hidread-backup")
        {
            anyhow::bail!("日志路径与数据或配置文件冲突：{}", path.display());
        }
    }
    Ok(())
}

/// `config.json` 的首选位置（exe 同目录）。
pub fn config_path() -> Option<PathBuf> {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("config.json")))
}

fn parse_config_file(text: &str) -> serde_json::Result<Value> {
    serde_json::from_str(text.strip_prefix('\u{feff}').unwrap_or(text))
}

fn read_config_file() -> Option<Value> {
    let mut candidates = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("config.json"));
        }
    }
    candidates.push(PathBuf::from("config.json"));

    for p in candidates {
        if let Ok(text) = std::fs::read_to_string(&p) {
            match parse_config_file(&text) {
                Ok(v) => return Some(v),
                Err(e) => eprintln!("警告：{} 解析失败（{e}），已忽略", p.display()),
            }
        }
    }
    None
}

/// 支持 `"11D9"` / `"0x11D9"` / `"0x373B"`。
pub fn parse_hex_u16(s: &str) -> Option<u16> {
    let t = s.trim();
    let t = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")).unwrap_or(t);
    u16::from_str_radix(t, 16).ok()
}

/// 目录不可写时回退到 `%LOCALAPPDATA%\hidread\data`。
fn resolve_data_dir(preferred: &Path) -> PathBuf {
    if is_writable(preferred) {
        return preferred.to_path_buf();
    }

    let fallback = std::env::var("LOCALAPPDATA")
        .map(|p| PathBuf::from(p).join("hidread").join("data"))
        .unwrap_or_else(|_| PathBuf::from("data"));

    if is_writable(&fallback) {
        eprintln!(
            "提示：{} 不可写，数据改存到 {}",
            preferred.display(),
            fallback.display()
        );
        fallback
    } else {
        preferred.to_path_buf()
    }
}

fn is_writable(dir: &Path) -> bool {
    if std::fs::create_dir_all(dir).is_err() {
        return false;
    }
    let probe = dir.join(format!(".write_probe.{}", std::process::id()));
    match std::fs::File::create_new(&probe) {
        Ok(file) => {
            drop(file);
            let _ = std::fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

pub const HELP: &str = "\
hidread —— ATK 2.4G 鼠标电量桥接服务

用法：
  hidread serve [选项]        启动本地 HTTP 服务（默认子命令）
  hidread once                读一次并打印
  hidread list                列出 HID 接口
  hidread probe               探测目标设备的原始帧
  hidread sessions [--day D]  打印当日会话
  hidread cycles [--limit N]  打印周期记录（放电 / 充电）
  hidread daily [--days N]    打印每日使用表
  hidread autostart [install|uninstall|status]
                              开机自启（写 HKCU Run，无需管理员）

选项：
  --port <N>        监听端口（默认 8731）
  --bind <ADDR>     监听地址（默认 127.0.0.1）
  --tick <秒>       采样节拍（默认 60）
  --interval <秒>   历史基线间隔（默认 300）
  --data-dir <路径> 数据目录（默认 ./data）
  --no-tray         不显示托盘图标（纯后台）
  --vid <HEX>       USB VID（默认 373B）
  --pids <HEX,HEX>  两种模式的 PID（默认 11D9,11E7）
";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_accepts_one_leading_utf8_bom() {
        let text = r#"{"port":8740,"data_dir":"test-data"}"#;
        let with_bom = format!("\u{feff}{text}");
        assert_eq!(parse_config_file(&with_bom).unwrap(), parse_config_file(text).unwrap());
        assert!(parse_config_file(&format!("\u{feff}{with_bom}")).is_err());
        assert!(parse_config_file("\u{feff}{").is_err());
    }

    #[test]
    fn tray_styles_round_trip_and_reject_unknown_values() {
        let mut c = Config::default();
        assert_eq!(c.to_json()["tray_style"], "flat");
        for name in ["outline", "flat"] {
            let v = serde_json::json!({"tray_style": name});
            Config::check_raw(&v).unwrap();
            c.apply_json(&v);
            assert_eq!(c.to_json()["tray_style"], name);
        }
        for bad in [serde_json::json!("classic"), Value::Null, Value::Bool(true)] {
            let v = serde_json::json!({"tray_style": bad});
            assert!(Config::check_raw(&v).is_err());
            c.apply_json(&v);
            assert_eq!(c.tray_style, TrayStyle::Flat);
        }
    }

    #[test]
    fn same_port_rejects_unassigned_ip() {
        let current = Config::default();
        let mut next = current.clone();
        next.bind = "192.0.2.120".into();
        assert!(next.validate(&current).unwrap_err().to_string().contains("192.0.2.120"));
        let mut wildcard = current.clone();
        wildcard.bind = "0.0.0.0".into();
        assert!(next.validate(&wildcard).is_err());
    }

    #[test]
    fn style_change_keeps_overridden_port() {
        let mut next = Config::default();
        let mut current = next.clone();
        current.apply_env_port("0");
        assert_eq!(current.port, 8731);
        assert!(!current.port_overridden);
        current.apply_env_port("8741");
        current.apply_args(&["--port".into(), "8740".into()]).unwrap();
        next.tray_style = TrayStyle::Outline;
        assert_eq!(current.port, 8740);
        assert_eq!(next.validate(&current).unwrap(), None);
        assert_eq!(next.to_json()["port"], 8731);
    }

    #[test]
    fn explicit_overrides_survive_file_changes_even_when_original_values_match() {
        let mut current = Config::default();
        current.apply_env_port("8731");
        current.apply_args(&["--bind".into(), "127.0.0.1".into()]).unwrap();
        let mut next = Config::default();
        next.apply_json(&serde_json::json!({"bind":"192.0.2.120","port":8740}));
        assert_eq!(next.validate(&current).unwrap(), None);
        assert_eq!(next.socket_addr(), "192.0.2.120:8740");
    }

    #[test]
    fn restart_checks_occupied_port_and_reports_actual_destination() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let mut next = Config::default();
        next.port = listener.local_addr().unwrap().port();
        let mut current = Config::default();
        current.port = if next.port == 8731 { 8732 } else { 8731 };
        assert!(next.validate(&current).is_err());
        assert_eq!(next.validate(&next).unwrap(), None);
        let mut wildcard = next.clone();
        wildcard.bind = "0.0.0.0".into();
        let expected = Some(format!("http://127.0.0.1:{}/", next.port));
        assert_eq!(next.validate(&wildcard).unwrap(), expected);
        drop(listener);
        current.apply_args(&["--bind".into(), "127.0.0.1".into()]).unwrap();
        next.bind = "192.0.2.120".into();
        assert_eq!(next.validate(&current).unwrap(), expected);
    }

    #[test]
    fn recovery_query_preserves_directory() {
        let dir = std::env::temp_dir().join(format!("hidread-query-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let args = ["--data-dir".into(), dir.display().to_string()];
        let probe = dir.join(".write_probe");
        std::fs::write(&probe, "keep").unwrap();
        assert_eq!(Config::load_readonly(&args).unwrap().data_dir, dir);
        assert_eq!(std::fs::read_to_string(&probe).unwrap(), "keep");
        assert!(is_writable(&dir));
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        let collision = dir.join(format!(".write_probe.{}", std::process::id()));
        std::fs::write(&collision, "owned").unwrap();
        assert!(!is_writable(&dir));
        assert_eq!(std::fs::read_to_string(&collision).unwrap(), "owned");
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(Config::load_readonly(&args).is_err());
        assert!(!dir.exists());
    }

    #[test]
    fn socket_addr_wraps_ipv6() {
        let mut c = Config::default();
        c.port = 8731;
        assert_eq!(c.socket_addr(), "127.0.0.1:8731");
        c.bind = "::1".into();
        assert_eq!(c.socket_addr(), "[::1]:8731");
        c.bind = "[::1]".into();
        assert_eq!(c.socket_addr(), "[::1]:8731");
    }

    #[test]
    fn to_json_keeps_log_file() {
        let mut c = Config::default();
        assert!(c.to_json()["log_file"].is_null(), "未设置时应写 null");

        c.log_file = Some(PathBuf::from("logs/hidread.log"));
        assert_eq!(c.to_json()["log_file"], "logs/hidread.log");
    }

    #[test]
    fn port_out_of_range_does_not_truncate() {
        let mut c = Config::default();
        c.apply_json(&serde_json::json!({"port": 65536}));
        assert_eq!(c.port, 8731, "越界端口应忽略，而不是截成 0");
        c.apply_json(&serde_json::json!({"port": 9000}));
        assert_eq!(c.port, 9000);
    }
}
