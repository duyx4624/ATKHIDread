//! 从已结束的放电周期折算每次满电可用的在线小时，避免把关机时间算作续航。
use serde_json::{json, Value};

fn sample(row: &[String]) -> Option<(i64, f64)> {
    if !crate::cycle::CycleStore::valid_row(row) || row[13] != "discharge"
        || !matches!(row[10].as_str(), "charged" | "partial")
    {
        return None;
    }
    let start = row[3].parse::<u8>().ok()?;
    let drop = start.checked_sub(row[6].parse().ok()?)?;
    let elapsed = row[7].parse::<i64>().ok()?;
    let online = row[12].parse::<i64>().ok()?;
    // 短周期里一格电量的量化误差占比过大。
    if start > 100 || drop < 20 || online < 3600 || online > elapsed {
        return None;
    }
    Some((row[5].parse().ok()?, online as f64 / 3600.0 * 100.0 / f64::from(drop)))
}

fn median(samples: &[(i64, f64)]) -> f64 {
    let mut values: Vec<_> = samples.iter().map(|s| s.1).collect();
    values.sort_by(f64::total_cmp);
    let n = values.len();
    (values[(n - 1) / 2] + values[n / 2]) / 2.0
}

pub fn summarize(rows: &[Vec<String>], daily_hours: Option<f64>) -> Value {
    let mut samples: Vec<_> = rows.iter().filter_map(|r| sample(r)).collect();
    samples.sort_by_key(|s| s.0);
    let n = samples.len();
    let full = (n >= 3).then(|| median(&samples[n.saturating_sub(5)..]));
    // 两组各三次且不重叠，采用同一种折算和中位数口径。
    let trend = (n >= 6).then(|| {
        let early = median(&samples[..3]);
        let recent = median(&samples[n - 3..]);
        json!({
            "early_h": early,
            "recent_h": recent,
            "change_pct": (recent / early - 1.0) * 100.0,
        })
    });
    json!({
        "samples": n,
        "full_h": full,
        "daily_h": daily_hours,
        "trend": trend,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(end: i64, hours: i64) -> Vec<String> {
        format!("1,x,0,90,x,{end},40,999999,0,0,partial,plugged_in,{},discharge", hours * 3600)
            .split(',').map(String::from).collect()
    }

    #[test]
    fn ignores_uncertain_short_and_invalid_samples() {
        let mut rows = vec![row(1, 20), row(2, 30)];
        for (i, val) in [(10, "estimated"), (10, "incomplete"), (10, "unknown_end"),
                         (13, "charge"), (6, "75"), (6, "95"), (6, ""), (12, "0"), (12, "1000000")] {
            let mut invalid = row(3, 35);
            invalid[i] = val.into();
            rows.push(invalid);
        }
        rows.push(vec![]);
        let v = summarize(&rows, None);
        assert_eq!(v["samples"], 2);
        assert!(v["full_h"].is_null() && v["trend"].is_null());
    }

    #[test]
    fn uses_recent_online_hours_and_disjoint_groups() {
        let mut rows = vec![row(3, 50), row(1, 49), row(2, 200)];
        let v = summarize(&rows, None);
        assert_eq!(v["full_h"], 100.0);
        assert!(v["trend"].is_null());
        rows.push(row(4, 40));
        assert_eq!(summarize(&rows, None)["full_h"], 99.0);
        rows.extend([row(6, 40), row(5, 39)]);
        let v = summarize(&rows, Some(5.0));
        assert_eq!(v["full_h"], 80.0);
        assert_eq!(v["trend"]["early_h"], 100.0);
        assert_eq!(v["trend"]["recent_h"], 80.0);
        assert!((v["trend"]["change_pct"].as_f64().unwrap() + 20.0).abs() < 0.01);
    }
}
