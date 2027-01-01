//! JSON v1 只描述一对固定报告。导入时编译并检查所有下标。
use crate::atk::{self, Battery};
use anyhow::{bail, ensure, Context, Result};
use serde::Deserialize;
use serde_json::{json, Value};

const MAX_REPORT: usize = 1024;
pub const EXAMPLE: &str = include_str!("../protocol.example.json");

#[derive(Debug, Clone, Default)]
pub enum Protocol {
    #[default]
    Atk,
    Custom(Box<Compiled>),
}

#[derive(Debug, Clone)]
pub struct Compiled {
    source: Value,
    request: Vec<u8>,
    spec: Spec,
    fixed: Vec<(usize, u8)>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Spec {
    version: u32,
    request: String,
    reply_len: usize,
    fixed: Vec<Fixed>,
    checksum: Checksum,
    level: Level,
    wired_offset: Option<usize>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Checksum { None, AtkSum }

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Fixed { offset: usize, byte: String }

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Level { offset: usize, multiply: u16, divide: u16 }

fn byte(text: &str) -> Result<u8> {
    ensure!(text.len() == 2 && text.bytes().all(|c| c.is_ascii_hexdigit()),
        "无效十六进制字节 {text:?}，每字节需两位");
    Ok(u8::from_str_radix(text, 16)?)
}

impl Protocol {
    pub fn from_json(value: &Value) -> Result<Self> {
        if value == "atk" { return Ok(Self::Atk); }
        ensure!(value.is_object(), "protocol 应为 atk 或 JSON 对象");
        ensure!(value.get("version").is_some(), "缺少 version 字段");
        let spec = Spec::deserialize(value).map_err(|e| anyhow::anyhow!("协议字段错误：{e}"))?;
        ensure!(spec.version == 1, "仅支持 version 为 1 的协议");
        ensure!(value["checksum"].is_string(), "checksum 必须是 none 或 atk_sum");
        ensure!(value["level"].is_object(), "level 必须是对象");
        ensure!(value["fixed"].as_array().is_some_and(|items| items.iter().all(Value::is_object)),
            "fixed 必须是对象数组");
        let request = spec.request.split_ascii_whitespace().map(byte).collect::<Result<Vec<_>>>()?;
        ensure!((1..=MAX_REPORT).contains(&request.len()), "request 长度须为 1–{MAX_REPORT} 字节");
        ensure!((1..=MAX_REPORT).contains(&spec.reply_len), "reply_len 须为 1–{MAX_REPORT}");
        ensure!(spec.level.offset < spec.reply_len, "level.offset 越界");
        ensure!(spec.level.multiply > 0 && spec.level.divide > 0, "multiply 和 divide 须为正整数");
        if let Some(i) = spec.wired_offset { ensure!(i < spec.reply_len, "wired_offset 越界"); }
        ensure!(!spec.fixed.is_empty(), "fixed 至少需要一个固定字节");
        let mut fixed = Vec::with_capacity(spec.fixed.len());
        let mut seen = vec![false; spec.reply_len];
        for item in &spec.fixed {
            ensure!(item.offset < spec.reply_len, "fixed.offset {} 越界", item.offset);
            ensure!(!seen[item.offset], "fixed.offset {} 重复", item.offset);
            seen[item.offset] = true;
            fixed.push((item.offset, byte(&item.byte)?));
        }
        Ok(Self::Custom(Box::new(Compiled { source: value.clone(), request, spec, fixed })))
    }

    pub fn json(&self) -> Value {
        match self { Self::Atk => json!("atk"), Self::Custom(c) => c.source.clone() }
    }

    pub fn request(&self) -> Vec<u8> {
        match self { Self::Atk => atk::request().to_vec(), Self::Custom(c) => c.request.clone() }
    }

    pub fn fits(&self, input: usize, output: usize) -> bool {
        match self {
            Self::Atk => output >= atk::FRAME_LEN,
            Self::Custom(c) => input >= c.spec.reply_len && output == c.request.len(),
        }
    }

    pub fn parse(&self, raw: &[u8]) -> Result<Battery> {
        let Self::Custom(c) = self else {
            return atk::parse(raw).context("ATK 帧长度、固定字节、校验和或电量范围错误");
        };
        let s = &c.spec;
        ensure!(raw.len() >= s.reply_len, "应答过短，至少需要 {} 字节，收到 {}", s.reply_len, raw.len());
        let frame = &raw[..s.reply_len];
        for &(i, expected) in &c.fixed {
            ensure!(frame[i] == expected, "偏移 {i} 期望 {expected:02X}，收到 {:02X}", frame[i]);
        }
        if matches!(s.checksum, Checksum::AtkSum) && !atk::sum_valid(frame) {
            bail!("ATK 求和校验未通过");
        }
        let n = u32::from(frame[s.level.offset]) * u32::from(s.level.multiply);
        let d = u32::from(s.level.divide);
        ensure!(n <= 100 * d, "换算电量 {n}/{d} 超出 0–100%");
        Ok(Battery { level: (n / d) as u8, wired: s.wired_offset.is_some_and(|i| frame[i] != 0) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    fn example() -> Value { serde_json::from_str(EXAMPLE).unwrap() }

    #[test]
    fn rejects_malformed_protocols_before_io() {
        for (path, bad) in [
            ("/version",json!(2)), ("/request",json!("0x08")),
            ("/request",json!("")), ("/reply_len",json!(0)), ("/reply_len",json!(1025)),
            ("/fixed",json!([])), ("/fixed/0/byte",json!("GG")),
            ("/fixed/1/offset",json!(0)), ("/fixed/1/offset",json!(17)),
            ("/level/offset",json!(-1)), ("/level/offset",json!(17)),
            ("/wired_offset",json!(17)), ("/checksum",json!("script")),
            ("/level/multiply",json!(0)), ("/level/divide",json!(0)),
            ("/level/divide",json!(1.5)),
        ] {
            let mut v = example();
            *v.pointer_mut(path).unwrap() = bad;
            assert!(Config::check_raw(&json!({"protocol":v})).is_err(), "{path}");
        }
        for path in ["", "/level", "/fixed/0"] {
            let mut v = example();
            v.pointer_mut(path).unwrap()["unknown"] = json!(1);
            assert!(Protocol::from_json(&v).is_err());
        }
    }

    #[test]
    fn fixed_only_and_scaled_unsigned_byte() {
        let v = json!({"version":1,"request":"00 01","reply_len":2,
            "fixed":[{"offset":0,"byte":"AB"}],"checksum":"none",
            "level":{"offset":1,"multiply":1,"divide":2}});
        let p = Protocol::from_json(&v).unwrap();
        assert!(p.fits(2,2));
        assert!(!p.fits(1,2));
        assert!(!p.fits(2,3));
        assert!(p.parse(&[0xab]).is_err());
        assert!(p.parse(&[0,0]).is_err());
        assert_eq!(p.parse(&[0xab, 199]).unwrap(), Battery{level:99,wired:false});
        assert_eq!(p.parse(&[0xab, 200]).unwrap().level, 100);
        assert!(p.parse(&[0xab,201]).unwrap_err().to_string().contains("0–100"));
    }

    #[test]
    fn config_round_trip_and_restore() {
        let mut cfg = Config::default();
        cfg.apply_json(&json!({"retries":2})).unwrap();
        assert_eq!(cfg.protocol.json(), "atk");
        cfg.apply_json(&json!({"protocol":example()})).unwrap();
        cfg.apply_json(&json!({"vid":"FFFE"})).unwrap();
        let mut restart = Config::default();
        restart.apply_json(&cfg.to_json()).unwrap();
        assert_eq!(restart.protocol.json(),example());
        assert_eq!(restart.vid,0xfffe);
        assert_eq!(restart.retries,2);
        restart.apply_json(&json!({"protocol":"atk"})).unwrap();
        assert_eq!(restart.protocol.json(),"atk");
    }
}
