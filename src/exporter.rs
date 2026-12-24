//! 运动记录导出：把按月分组的上游记录摊平成行，导出 CSV（带 BOM）或 JSON。

use crate::error::{AppError, AppResult};
use crate::paths;
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

pub const CSV_HEADER: [&str; 6] = ["日期", "跑区", "里程(km)", "是否达标", "用时(秒)", "记录ID"];

fn safe(text: &str, limit: usize) -> String {
    let mut out = String::new();
    for ch in text.trim().chars() {
        let keep = ch.is_ascii_alphanumeric()
            || ch == '_'
            || ch == '-'
            || ('\u{4e00}'..='\u{9fff}').contains(&ch);
        if keep {
            out.push(ch);
        } else if !out.ends_with('_') {
            out.push('_');
        }
    }
    let trimmed = out.trim_matches('_');
    let limited: String = trimmed.chars().take(limit).collect();
    let result = limited.trim_matches('_').to_string();
    if result.is_empty() {
        "unknown".to_string()
    } else {
        result
    }
}

fn num_of(v: Option<&Value>) -> f64 {
    match v {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(Value::String(s)) => s.trim().parse::<f64>().unwrap_or(0.0),
        _ => 0.0,
    }
}

fn value_text(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(b)) => b.to_string(),
        _ => String::new(),
    }
}

fn is_blank(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => true,
        Some(Value::String(s)) => s.is_empty(),
        _ => false,
    }
}

fn pick(item: &Map<String, Value>, keys: &[&str]) -> String {
    for key in keys {
        let val = item.get(*key);
        if !is_blank(val) {
            return value_text(val);
        }
    }
    String::new()
}

fn pick_raw<'a>(item: &'a Map<String, Value>, keys: &[&str]) -> Option<&'a Value> {
    for key in keys {
        let val = item.get(*key);
        if !is_blank(val) {
            return val;
        }
    }
    None
}

fn parse_digits(chars: &[char]) -> i32 {
    chars
        .iter()
        .collect::<String>()
        .parse::<i32>()
        .unwrap_or(0)
}

/// 在文本里寻找 `YYYY[-/.年]M[-/.月]D`；返回 (年, 月, 日)。
fn find_iso_date(text: &str) -> Option<(i32, i32, i32)> {
    let chars: Vec<char> = text.chars().collect();
    let n = chars.len();
    let mut i = 0usize;
    while i + 5 < n {
        if chars[i].is_ascii_digit()
            && chars[i + 1].is_ascii_digit()
            && chars[i + 2].is_ascii_digit()
            && chars[i + 3].is_ascii_digit()
        {
            let year = parse_digits(&chars[i..i + 4]);
            let mut j = i + 4;
            while j < n && chars[j].is_whitespace() {
                j += 1;
            }
            if j < n && matches!(chars[j], '-' | '/' | '.' | '年') {
                j += 1;
                while j < n && chars[j].is_whitespace() {
                    j += 1;
                }
                let start_m = j;
                while j < n && chars[j].is_ascii_digit() && j - start_m < 2 {
                    j += 1;
                }
                if j > start_m {
                    let month = parse_digits(&chars[start_m..j]);
                    while j < n && chars[j].is_whitespace() {
                        j += 1;
                    }
                    if j < n && matches!(chars[j], '-' | '/' | '.' | '月') {
                        j += 1;
                        while j < n && chars[j].is_whitespace() {
                            j += 1;
                        }
                        let start_d = j;
                        while j < n && chars[j].is_ascii_digit() && j - start_d < 2 {
                            j += 1;
                        }
                        if j > start_d {
                            let day = parse_digits(&chars[start_d..j]);
                            return Some((year, month, day));
                        }
                    }
                }
            }
        }
        i += 1;
    }
    None
}

fn find_day_cn(text: &str) -> Option<i32> {
    let chars: Vec<char> = text.chars().collect();
    let n = chars.len();
    let mut i = 0usize;
    while i < n {
        if chars[i].is_ascii_digit() {
            let start = i;
            while i < n && chars[i].is_ascii_digit() && i - start < 2 {
                i += 1;
            }
            let digits = &chars[start..i];
            let mut j = i;
            while j < n && chars[j].is_whitespace() {
                j += 1;
            }
            if j < n && chars[j] == '日' && digits.len() <= 2 {
                return Some(parse_digits(digits));
            }
        } else {
            i += 1;
        }
    }
    None
}

/// 文本开头是否形如 `M[-/.]D`（后面不能再紧跟数字）；返回 (月, 日)。
fn find_md_prefix(text: &str) -> Option<(i32, i32)> {
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0usize;
    while i < chars.len() && chars[i].is_whitespace() {
        i += 1;
    }
    let start_m = i;
    while i < chars.len() && chars[i].is_ascii_digit() && i - start_m < 2 {
        i += 1;
    }
    if i == start_m || i >= chars.len() || !matches!(chars[i], '-' | '/' | '.') {
        return None;
    }
    let month = parse_digits(&chars[start_m..i]);
    i += 1;
    let start_d = i;
    while i < chars.len() && chars[i].is_ascii_digit() && i - start_d < 2 {
        i += 1;
    }
    if i == start_d {
        return None;
    }
    if i < chars.len() && chars[i].is_ascii_digit() {
        return None;
    }
    let day = parse_digits(&chars[start_d..i]);
    Some((month, day))
}

/// 把平台各式各样的日期写法归一成 YYYY-MM-DD。
pub fn record_date(item: &Map<String, Value>, year: &str, month: &str, when: &str) -> String {
    let mut texts: Vec<String> = vec![when.to_string()];
    for key in [
        "endTime",
        "recordEndTime",
        "recordStartTime",
        "startTime",
        "createTime",
        "recordDate",
        "day",
        "date",
    ] {
        if let Some(v) = item.get(key) {
            let txt = value_text(Some(v));
            if matches!(v, Value::String(_) | Value::Number(_)) && !txt.trim().is_empty() {
                texts.push(txt);
            }
        }
    }
    for text in &texts {
        if let Some((y, m, d)) = find_iso_date(text) {
            return format!("{:04}-{:02}-{:02}", y, m, d);
        }
    }
    let mon_num = if !month.is_empty() && month.chars().all(|c| c.is_ascii_digit()) {
        month.trim().parse::<i32>().unwrap_or(0)
    } else {
        0
    };
    let year_digits = !year.is_empty() && year.chars().all(|c| c.is_ascii_digit());
    if year_digits && mon_num > 0 {
        let y = year.trim().parse::<i32>().unwrap_or(0);
        for text in &texts {
            if let Some(d) = find_day_cn(text) {
                return format!("{:04}-{:02}-{:02}", y, mon_num, d);
            }
        }
    }
    if year_digits {
        let y = year.trim().parse::<i32>().unwrap_or(0);
        for text in &texts {
            if let Some((m, d)) = find_md_prefix(text) {
                return format!("{:04}-{:02}-{:02}", y, m, d);
            }
        }
    }
    let head: String = when.trim().chars().take(10).collect();
    if head.matches('-').count() == 2 {
        head
    } else {
        String::new()
    }
}

/// 把按月分组结构摊平；缺字段、类型怪的数据一律容错。
pub fn extract_rows(records: &Value) -> Vec<Value> {
    let data = records
        .as_object()
        .and_then(|o| match o.get("data") {
            Some(Value::Object(m)) => Some(m.clone()),
            _ => o.clone().into(),
        })
        .unwrap_or_default();
    let months = data
        .get("rank")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let mut rows: Vec<Value> = Vec::new();
    for month in &months {
        let Some(month_obj) = month.as_object() else {
            continue;
        };
        let year = value_text(month_obj.get("year")).trim().to_string();
        let mon = value_text(month_obj.get("month")).trim().to_string();
        let Some(items) = month_obj.get("rankList").and_then(|v| v.as_array()) else {
            continue;
        };
        for item in items {
            let Some(obj) = item.as_object() else {
                continue;
            };
            let mut when = pick(obj, &["endTime", "recordEndTime", "recordStartTime"])
                .trim()
                .to_string();
            if when.is_empty() && !year.is_empty() && !mon.is_empty() {
                when = if mon.chars().all(|c| c.is_ascii_digit()) {
                    let m = mon.parse::<i32>().unwrap_or(0);
                    format!("{}-{:02}", year, m)
                } else {
                    format!("{}-{}", year, mon)
                };
            }
            let km = num_of(pick_raw(obj, &["recordMileage", "mileage"]));
            let qualified_raw = pick(obj, &["isQualified", "qualified"]);
            let qualified = matches!(
                qualified_raw.trim(),
                "1" | "Y" | "y" | "true" | "True"
            );
            let duration = num_of(pick_raw(obj, &["duration", "recordDuration"])) as i64;
            let when_for_date = when.clone();
            let date = record_date(obj, &year, &mon, &when_for_date);
            rows.push(json!({
                "when": when,
                "date": date,
                "ra_name": pick(obj, &["raName", "raId"]).trim().to_string(),
                "km": round2(km),
                "qualified": qualified,
                "duration": duration,
                "record_id": pick(obj, &["id", "recordId"]).trim().to_string(),
                "year": year,
                "month": mon,
            }));
        }
    }
    rows.sort_by(|a, b| {
        let wa = a.get("when").and_then(|v| v.as_str()).unwrap_or("");
        let wb = b.get("when").and_then(|v| v.as_str()).unwrap_or("");
        wa.cmp(wb)
    });
    rows
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

pub fn summarize(records: &Value, rows: &[Value]) -> Value {
    let data = records
        .get("data")
        .and_then(|v| v.as_object())
        .cloned()
        .unwrap_or_default();
    let sum_km = num_of(data.get("sumKm"));
    let total_km = if sum_km != 0.0 {
        sum_km
    } else {
        round2(
            rows.iter()
                .map(|r| r.get("km").and_then(|v| v.as_f64()).unwrap_or(0.0))
                .sum::<f64>(),
        )
    };
    let qualified = rows
        .iter()
        .filter(|r| r.get("qualified").and_then(|v| v.as_bool()).unwrap_or(false))
        .count();
    let mut months: BTreeSet<(String, String)> = BTreeSet::new();
    for r in rows {
        let y = r.get("year").and_then(|v| v.as_str()).unwrap_or("");
        let m = r.get("month").and_then(|v| v.as_str()).unwrap_or("");
        if !y.is_empty() && !m.is_empty() {
            months.insert((y.to_string(), m.to_string()));
        }
    }
    let first = rows
        .first()
        .and_then(|r| r.get("when"))
        .cloned()
        .unwrap_or(json!(""));
    let last = rows
        .last()
        .and_then(|r| r.get("when"))
        .cloned()
        .unwrap_or(json!(""));
    json!({
        "runs": rows.len(),
        "qualified": qualified,
        "total_km": round2(total_km),
        "sum_number": data.get("sumNumber").cloned().unwrap_or(Value::Null),
        "months": months.len(),
        "first": first,
        "last": last,
    })
}

fn target_path(school_code: &str, user: &str, kind: &str, out_dir: Option<&Path>) -> PathBuf {
    let folder = out_dir
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| paths::data_dir().join("exports"));
    let _ = fs::create_dir_all(&folder);
    let stamp = chrono::Local::now().format("%Y%m%d_%H%M%S").to_string();
    let who = safe(
        if user.is_empty() {
            if school_code.is_empty() {
                "fxxkyunyundong"
            } else {
                school_code
            }
        } else {
            user
        },
        20,
    );
    let first = folder.join(format!("records_{}_{}.{}", who, stamp, kind));
    if !first.exists() {
        return first;
    }
    for idx in 2..100 {
        let alt = folder.join(format!("records_{}_{}_{}.{}", who, stamp, idx, kind));
        if !alt.exists() {
            return alt;
        }
    }
    first
}

fn csv_safe(value: &str) -> String {
    let mut text = value.to_string();
    if text.starts_with('=') || text.starts_with('+') || text.starts_with('-') || text.starts_with('@') {
        text = format!("'{}", text);
    }
    if text.contains(',') || text.contains('"') || text.contains('\n') || text.contains('\r') {
        format!("\"{}\"", text.replace('"', "\"\""))
    } else {
        text
    }
}

pub fn write_csv(rows: &[Value], path: &Path) -> std::io::Result<usize> {
    let mut out = String::new();
    out.push('\u{feff}');
    out.push_str(&CSV_HEADER.join(","));
    out.push_str("\r\n");
    for row in rows {
        let cols = [
            csv_safe(row.get("when").and_then(|v| v.as_str()).unwrap_or("")),
            csv_safe(row.get("ra_name").and_then(|v| v.as_str()).unwrap_or("")),
            format!("{:.2}", row.get("km").and_then(|v| v.as_f64()).unwrap_or(0.0)),
            if row.get("qualified").and_then(|v| v.as_bool()).unwrap_or(false) {
                "达标".to_string()
            } else {
                "不达标".to_string()
            },
            csv_safe(
                &row.get("duration")
                    .map(|v| value_text(Some(v)))
                    .unwrap_or_default(),
            ),
            csv_safe(row.get("record_id").and_then(|v| v.as_str()).unwrap_or("")),
        ];
        out.push_str(&cols.join(","));
        out.push_str("\r\n");
    }
    fs::write(path, out.as_bytes())?;
    Ok(rows.len())
}

/// 导出一次，返回 {path, dir, kind, rows, summary}；没有记录时抛 AppError。
pub fn export(
    records: &Value,
    kind: &str,
    out_dir: Option<&Path>,
    school_code: &str,
    user: &str,
) -> AppResult<Value> {
    let kind = if kind.eq_ignore_ascii_case("json") {
        "json"
    } else {
        "csv"
    };
    let rows = extract_rows(records);
    let summary = summarize(records, &rows);
    if rows.is_empty() {
        return Err(AppError::new("本学期还没有运动记录，暂无可导出的内容"));
    }
    let path = target_path(school_code, user, kind, out_dir);
    if kind == "json" {
        let payload = json!({
            "exported_at": paths::now_string(),
            "summary": summary,
            "rows": rows,
            "raw": records,
        });
        let text = serde_json::to_string_pretty(&payload).unwrap_or_default();
        fs::write(&path, text.as_bytes()).map_err(|e| AppError::new(format!("导出失败: {e}")))?;
    } else {
        write_csv(&rows, &path).map_err(|e| AppError::new(format!("导出失败: {e}")))?;
    }
    Ok(json!({
        "path": path.to_string_lossy().to_string(),
        "dir": path.parent().map(|p| p.to_string_lossy().to_string()).unwrap_or_default(),
        "kind": kind,
        "rows": rows.len(),
        "summary": summary,
    }))
}
