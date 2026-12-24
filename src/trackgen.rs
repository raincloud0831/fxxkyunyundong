//! 轨迹合成核心：从 track_gen.py 逐函数移植（走线场、平滑拟合、速度模型、
//! GPS 噪声、步数档位、起止抖动、分块上报）。保持 Python 版同一套参数语义，
//! 界面上的拟真风格参数在这里全部真实生效。

use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};
use serde_json::{json, Map, Value};
use std::collections::hash_map::DefaultHasher;
use std::fs;
use std::hash::{Hash, Hasher};
use std::path::Path;

use crate::track::Gps;

const METERS_PER_DEG_LAT: f64 = 111_320.0;
const MAX_LATERAL_DEVIATION_M: f64 = 12.0;
const MAX_SEGMENT_SPEED_MS: f64 = 9.0;
const DEFAULT_CHUNK_SIZE: usize = 61;
const PLAN_MIN_SPEED_FACTOR: f64 = 0.45;
const PLAN_MAX_SPEED_FACTOR: f64 = 1.55;
const LAP_DEPLETION_SHAPE: [f64; 6] = [0.0, 0.55, 1.0, 1.15, 1.22, 1.26];
const LAP_DEPLETION_SATURATION: f64 = 1.30;
const LAP_SPEED_BIAS_MAX: f64 = 0.8;
const SPLIT_TARGET_RATIO: f64 = 1.08;
const SPLIT_ACCEPT_RANGE: (f64, f64) = (1.02, 1.35);
const PLAN_SPLIT_ATTEMPTS: usize = 4;
const SLOW_SPIKE_WINDOWS: [(f64, f64); 5] = [
    (0.18, 0.80),
    (0.28, 0.84),
    (0.36, 0.88),
    (0.44, 0.90),
    (0.50, 0.92),
];
const MIN_CLOSURE_SEGMENT_M: f64 = 0.5;
const RECORD_MIN_POINTS: usize = 20;
const GPS_SOLVER_TOLERANCE_M: f64 = 1e-8;

type StyleMap = Map<String, Value>;

fn round_n(v: f64, digits: i32) -> f64 {
    let m = 10f64.powi(digits);
    (v * m).round() / m
}

fn round1(v: f64) -> f64 {
    round_n(v, 1)
}

fn round2(v: f64) -> f64 {
    round_n(v, 2)
}

fn round7(v: f64) -> f64 {
    round_n(v, 7)
}

fn sf(style: &StyleMap, key: &str, fallback: f64) -> f64 {
    style.get(key).and_then(|v| v.as_f64()).unwrap_or(fallback)
}

/// 未激活时的基础风格：削弱随机扰动，让走线、配速与步频更规整。
fn regular_style(base: &StyleMap) -> StyleMap {
    let mut style = base.clone();
    for (key, value) in [
        ("lap_drift_pct", 0.0),
        ("speed_jitter_pct", 1.0),
        ("cadence_swing_pct", 0.8),
        ("fatigue_dip_pct", 10.0),
        ("finish_kick_pct", 0.0),
        ("path_shift_m", 0.0),
        ("path_wobble_m", 0.0),
        ("gps_noise_m", 0.0),
        ("point_noise_pct", 0.0),
        ("walk_chance_pct", 0.0),
        ("glitch_pct", 0.0),
        ("narrow_limit_enabled", 0.0),
    ] {
        style.insert(key.to_string(), json!(value));
    }
    style
}

// ── 随机数封装（对应 Python random.Random）─────────────────────────────

pub struct Rng2 {
    inner: StdRng,
}

impl Rng2 {
    fn new(seed: Option<u64>) -> Self {
        let s = match seed {
            Some(v) => v,
            None => rand::thread_rng().gen::<u64>(),
        };
        Self {
            inner: StdRng::seed_from_u64(s),
        }
    }

    fn random(&mut self) -> f64 {
        self.inner.gen::<f64>()
    }

    fn uniform(&mut self, lo: f64, hi: f64) -> f64 {
        lo + (hi - lo) * self.random()
    }

    fn gauss(&mut self, mu: f64, sigma: f64) -> f64 {
        let u1 = self.random().max(1e-12);
        let u2 = self.random();
        mu + sigma * (-2.0 * u1.ln()).sqrt() * (std::f64::consts::TAU * u2).cos()
    }

    /// [lo, hi] 闭区间整数（对应 Python randint）
    fn randint(&mut self, lo: i64, hi: i64) -> i64 {
        if hi <= lo {
            return lo;
        }
        lo + (self.random() * ((hi - lo + 1) as f64)).floor() as i64
    }

    fn index(&mut self, n: usize) -> usize {
        if n == 0 {
            0
        } else {
            ((self.random() * n as f64).floor() as usize).min(n - 1)
        }
    }

    fn bits32(&mut self) -> u64 {
        self.inner.gen::<u32>() as u64
    }
}

// ── 局部几何 ────────────────────────────────────────────────────────────

fn dist2(a: (f64, f64), b: (f64, f64)) -> f64 {
    ((a.0 - b.0).powi(2) + (a.1 - b.1).powi(2)).sqrt()
}

fn local_xy(point: Gps, lat0: f64) -> (f64, f64) {
    let cos_lat = lat0.to_radians().cos().max(0.2);
    (
        point.0 * METERS_PER_DEG_LAT * cos_lat,
        point.1 * METERS_PER_DEG_LAT,
    )
}

fn point_to_segment_m(p: (f64, f64), a: (f64, f64), b: (f64, f64)) -> f64 {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    if dx == 0.0 && dy == 0.0 {
        return ((p.0 - a.0).powi(2) + (p.1 - a.1).powi(2)).sqrt();
    }
    let t = (((p.0 - a.0) * dx + (p.1 - a.1) * dy) / (dx * dx + dy * dy)).clamp(0.0, 1.0);
    let q = (a.0 + t * dx, a.1 + t * dy);
    ((p.0 - q.0).powi(2) + (p.1 - q.1).powi(2)).sqrt()
}

fn max_deviation_m(points: &[Gps], base: &[Gps], lat0: f64) -> f64 {
    if base.len() < 2 {
        return 0.0;
    }
    let base_xy: Vec<(f64, f64)> = base.iter().map(|p| local_xy(*p, lat0)).collect();
    let mut worst = 0.0f64;
    for point in points {
        let p = local_xy(*point, lat0);
        let mut best = f64::INFINITY;
        for i in 0..base_xy.len() - 1 {
            let d = point_to_segment_m(p, base_xy[i], base_xy[i + 1]);
            if d < best {
                best = d;
            }
        }
        if best > worst {
            worst = best;
            if worst > MAX_LATERAL_DEVIATION_M * 4.0 {
                break;
            }
        }
    }
    worst
}

fn route_normals(points: &[Gps], closed: bool) -> Vec<Gps> {
    let n = points.len();
    if n < 2 {
        return vec![(0.0, 0.0); n];
    }
    let mean_lat = points.iter().map(|p| p.1).sum::<f64>() / n as f64;
    let cos_lat = mean_lat.to_radians().cos().max(0.2);
    let mx = METERS_PER_DEG_LAT * cos_lat;
    let my = METERS_PER_DEG_LAT;
    let xy: Vec<(f64, f64)> = points.iter().map(|p| (p.0 * mx, p.1 * my)).collect();
    let mut out: Vec<Gps> = Vec::with_capacity(n);
    for i in 0..n {
        let (ax, ay, bx, by) = if closed {
            let a = xy[(i + n - 1) % n];
            let b = xy[(i + 1) % n];
            (a.0, a.1, b.0, b.1)
        } else {
            let a = xy[if i == 0 { 0 } else { i - 1 }];
            let b = xy[(i + 1).min(n - 1)];
            (a.0, a.1, b.0, b.1)
        };
        let (tx, ty) = (bx - ax, by - ay);
        let len = (tx * tx + ty * ty).sqrt();
        if len <= 1e-9 {
            out.push((0.0, 0.0));
            continue;
        }
        out.push((-ty / len / mx, tx / len / my));
    }
    out
}

/// 把越界点朝原轨迹方向拉回来（原轨迹自己就在外面时无能为力）。
fn clamp_points_into_fence(base_points: &[Gps], points: &[Gps], fence: &[Gps]) -> Vec<Gps> {
    if fence.is_empty() {
        return points.to_vec();
    }
    let mut out: Vec<Gps> = Vec::with_capacity(points.len());
    for (base_pt, pt) in base_points.iter().zip(points.iter()) {
        if crate::track::point_in_polygon(*pt, fence) {
            out.push(*pt);
            continue;
        }
        let (mut low, mut high) = (0.0f64, 1.0f64);
        for _ in 0..20 {
            let mid = (low + high) / 2.0;
            let cand = (
                base_pt.0 + (pt.0 - base_pt.0) * mid,
                base_pt.1 + (pt.1 - base_pt.1) * mid,
            );
            if crate::track::point_in_polygon(cand, fence) {
                low = mid;
            } else {
                high = mid;
            }
        }
        out.push((
            base_pt.0 + (pt.0 - base_pt.0) * low,
            base_pt.1 + (pt.1 - base_pt.1) * low,
        ));
    }
    out
}

fn shrink_to_fit(
    base: &[Gps],
    varied: &[Gps],
    fence: &[Gps],
    lat0: f64,
    max_dev: f64,
) -> Vec<Gps> {
    if varied.len() < 3 || base.len() != varied.len() {
        return varied.to_vec();
    }
    let anchor = varied[0];
    let closed = base.len() > 1 && base[0] == base[base.len() - 1];
    let scaled = |s: f64| -> Vec<Gps> {
        let mut pts: Vec<Gps> = base
            .iter()
            .zip(varied.iter())
            .map(|(b, v)| (b.0 + (v.0 - b.0) * s, b.1 + (v.1 - b.1) * s))
            .collect();
        if !pts.is_empty() {
            pts[0] = anchor;
            if closed {
                let last = pts.len() - 1;
                pts[last] = anchor;
            }
        }
        pts
    };
    let acceptable = |pts: &[Gps]| -> bool {
        if max_dev > 0.0 && max_deviation_m(pts, base, lat0) > max_dev + 1e-6 {
            return false;
        }
        if !fence.is_empty() && pts.len() > 1 {
            for p in &pts[..pts.len() - 1] {
                if !crate::track::point_in_polygon(*p, fence) {
                    return false;
                }
            }
        }
        true
    };
    if acceptable(varied) {
        return varied.to_vec();
    }
    let (mut low, mut high) = (0.0f64, 1.0f64);
    for _ in 0..12 {
        let mid = (low + high) / 2.0;
        if acceptable(&scaled(mid)) {
            low = mid;
        } else {
            high = mid;
        }
    }
    scaled(low)
}

// ── 走线场 ──────────────────────────────────────────────────────────────

#[derive(Clone)]
struct Wave {
    lam: f64,
    amp_m: f64,
    ph: f64,
}

#[derive(Clone)]
struct WidthField {
    cum: Vec<f64>,
    limit: Vec<f64>,
}

#[derive(Clone)]
#[allow(dead_code)]
struct RouteField {
    waves: Vec<Wave>,
    lat0: f64,
    scale: f64,
    width: Option<WidthField>,
    lap_length: f64,
    lane_m: f64,
    center_m: f64,
}

fn make_route_field(
    style: &StyleMap,
    rng: &mut Rng2,
    lap_length_m: f64,
    lat0: f64,
    scale: f64,
    lane_m: f64,
) -> RouteField {
    let amp_total = sf(style, "path_shift_m", 2.2) * scale;
    let fine_total = sf(style, "path_wobble_m", 1.6) * scale * 0.25;
    let mut waves: Vec<Wave> = Vec::new();
    for share in [0.40f64, 0.35, 0.25] {
        let ratio = match share {
            0.40 => rng.uniform(0.8, 1.2),
            0.35 => rng.uniform(2.0, 3.0),
            _ => rng.uniform(4.0, 5.5),
        };
        let amp = amp_total * share * rng.uniform(0.75, 1.0);
        let ph = rng.uniform(0.0, std::f64::consts::TAU);
        waves.push(Wave {
            lam: (0.35 * lap_length_m).max(lap_length_m * ratio),
            amp_m: amp,
            ph,
        });
    }
    for (ratio, share) in [(0.13f64, 0.6f64), (0.07f64, 0.4f64)] {
        let amp = fine_total * share * rng.uniform(0.7, 1.0);
        let ph = rng.uniform(0.0, std::f64::consts::TAU);
        waves.push(Wave {
            lam: 8.0f64.max(lap_length_m * ratio),
            amp_m: amp,
            ph,
        });
    }
    RouteField {
        waves,
        lat0,
        scale,
        width: None,
        lap_length: lap_length_m.max(1.0),
        lane_m,
        center_m: 0.0,
    }
}

fn wave_offset_m(field: &RouteField, s_m: f64) -> f64 {
    let mut d = 0.0;
    for w in &field.waves {
        d += w.amp_m * (std::f64::consts::TAU * s_m / w.lam + w.ph).sin();
    }
    d
}

fn sample_width_limit(width: Option<&WidthField>, s_m: f64) -> f64 {
    let Some(width) = width else {
        return 999.0;
    };
    if width.limit.is_empty() || width.cum.is_empty() {
        return 999.0;
    }
    let total = *width.cum.last().unwrap_or(&0.0);
    if total <= 0.0 {
        return 999.0;
    }
    let s = s_m.rem_euclid(total);
    let mut lo = 0usize;
    let mut hi = width.cum.len() - 1;
    while lo + 1 < hi {
        let mid = (lo + hi) / 2;
        if width.cum[mid] <= s {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    let span = width.cum[hi] - width.cum[lo];
    let ratio = if span <= 1e-9 {
        0.0
    } else {
        (s - width.cum[lo]) / span
    };
    let a = width.limit[lo % width.limit.len()];
    let b = width.limit[hi % width.limit.len()];
    a + (b - a) * ratio
}

fn offset_lateral_m(field: &RouteField, s_m: f64) -> f64 {
    let mut d = wave_offset_m(field, s_m) - field.center_m;
    d += field.lane_m;
    let limit = sample_width_limit(field.width.as_ref(), s_m);
    if limit < 900.0 {
        d = d.clamp(-limit, limit);
    }
    d
}

fn build_width_field(base: &[Gps], cumulative: &[f64], style: &StyleMap) -> WidthField {
    let min_gap = sf(style, "narrow_min_gap_m", 2.4);
    let margin = sf(style, "narrow_margin_m", 0.45);
    let pts: Vec<Gps> = if base.len() > 1 && base[0] == base[base.len() - 1] {
        base[..base.len() - 1].to_vec()
    } else {
        base.to_vec()
    };
    let n = pts.len();
    if n < 8 {
        return WidthField {
            cum: cumulative.to_vec(),
            limit: Vec::new(),
        };
    }
    let lat0 = pts.iter().map(|p| p.1).sum::<f64>() / n as f64;
    let cos_lat = lat0.to_radians().cos().max(0.2);
    let xy: Vec<(f64, f64)> = pts
        .iter()
        .map(|p| (p.0 * METERS_PER_DEG_LAT * cos_lat, p.1 * METERS_PER_DEG_LAT))
        .collect();
    let arc = cumulative.to_vec();
    let total = *arc.last().unwrap_or(&0.0);
    let neighbor_radius_m = 8.0f64.max(min_gap * 2.0);
    let mut raw: Vec<f64> = Vec::with_capacity(n);
    for i in 0..n {
        let p = xy[i];
        let mut best = 999.0f64;
        for j in 0..n {
            if (i as i64 - j as i64).abs() <= 1
                || (i == 0 && j == n - 1)
                || (j == 0 && i == n - 1)
            {
                continue;
            }
            let mid_s = *arc.get(j).unwrap_or(&0.0);
            let mut near = (*arc.get(i).unwrap_or(&0.0) - mid_s).abs();
            if near > total / 2.0 {
                near = total - near;
            }
            if near <= neighbor_radius_m {
                continue;
            }
            let a = xy[j];
            let b = xy[(j + 1) % n];
            let d = point_to_segment_m(p, a, b);
            if d < best {
                best = d;
            }
        }
        raw.push(best);
    }
    let mut limits: Vec<f64> = Vec::with_capacity(n);
    for gap in raw {
        if gap >= min_gap {
            limits.push(999.0);
        } else {
            limits.push((gap * 0.5 - margin).max(0.0));
        }
    }
    WidthField {
        cum: cumulative.to_vec(),
        limit: limits,
    }
}

fn fit_field_scale(
    base: &[Gps],
    cumulative: &[f64],
    fence: &[Gps],
    laps: i64,
    style: &StyleMap,
    rng: &mut Rng2,
    lane_m: f64,
    run_span_m: f64,
) -> RouteField {
    let lap_length = *cumulative.last().unwrap_or(&1.0);
    let pts: Vec<Gps> = if base.len() > 1 {
        base[..base.len() - 1].to_vec()
    } else {
        base.to_vec()
    };
    let lat0 = pts.iter().map(|p| p.1).sum::<f64>() / pts.len().max(1) as f64;
    let normals = route_normals(&pts, true);
    let step = (pts.len() / 24).max(1);
    let run_span = if run_span_m > 0.0 {
        run_span_m
    } else {
        lap_length.max(lap_length * laps.max(1) as f64)
    };
    let narrow = sf(style, "narrow_limit_enabled", 0.0) >= 0.5;
    let mut build = |scale: f64| -> RouteField {
        let mut field = make_route_field(
            style,
            &mut Rng2::new(Some(rng.bits32())),
            lap_length,
            lat0,
            scale,
            lane_m,
        );
        let samples = 240usize;
        let mut sum = 0.0;
        for i in 0..samples {
            sum += wave_offset_m(&field, run_span * i as f64 / (samples - 1) as f64);
        }
        field.center_m = sum / samples as f64;
        if narrow {
            field.width = Some(build_width_field(base, cumulative, style));
        }
        field
    };
    for scale in [1.0f64, 0.9, 0.8, 0.7, 0.6, 0.5, 0.4, 0.3, 0.2, 0.1, 0.05] {
        let field = build(scale);
        let mut ok = true;
        for lap in 0..laps.max(1) {
            let mut i = 0usize;
            while i < pts.len() {
                let offset_m =
                    offset_lateral_m(&field, lap as f64 * lap_length + cumulative[i]);
                if MAX_LATERAL_DEVIATION_M > 0.0 && offset_m.abs() > MAX_LATERAL_DEVIATION_M {
                    ok = false;
                    break;
                }
                if !fence.is_empty() {
                    let n = normals[i];
                    let lon = pts[i].0 + n.0 * offset_m;
                    let lat = pts[i].1 + n.1 * offset_m;
                    if !crate::track::point_in_polygon((lon, lat), fence) {
                        ok = false;
                        break;
                    }
                }
                i += step;
            }
            if !ok {
                break;
            }
        }
        if ok {
            return field;
        }
    }
    build(0.05)
}

// ── 轨迹平滑与圈间变化 ──────────────────────────────────────────────────

/// 把画出来的跑道拟合成光滑闭合曲线（按弧长重采样 + 傅里叶截断）。
fn fit_smooth_loop(points: &[Gps], harmonics: usize, samples: usize) -> Vec<Gps> {
    let pts = points;
    if pts.len() < 4 {
        return pts.to_vec();
    }
    let closed = pts[0] == pts[pts.len() - 1];
    let ring: Vec<Gps> = if closed {
        pts[..pts.len() - 1].to_vec()
    } else {
        pts.to_vec()
    };
    let n = ring.len();
    if n < 4 {
        return pts.to_vec();
    }
    let seg: Vec<f64> = (0..n)
        .map(|i| {
            crate::track::geodesic_distance_m(ring[i], ring[(i + 1) % n]).max(1e-6)
        })
        .collect();
    let total: f64 = seg.iter().sum();
    let mut res: Vec<Gps> = Vec::with_capacity(samples);
    let mut acc = 0.0f64;
    let mut idx = 0usize;
    for k in 0..samples {
        let t = total * k as f64 / samples as f64;
        while idx < n - 1 && acc + seg[idx] < t {
            acc += seg[idx];
            idx += 1;
        }
        let a = ring[idx];
        let b = ring[(idx + 1) % n];
        let frac = if seg[idx] <= 0.0 {
            0.0
        } else {
            ((t - acc) / seg[idx]).clamp(0.0, 1.0)
        };
        res.push((a.0 + (b.0 - a.0) * frac, a.1 + (b.1 - a.1) * frac));
    }
    let k_use = harmonics.min(samples / 4).max(1);
    let lon0 = res.iter().map(|p| p.0).sum::<f64>() / samples as f64;
    let lat0 = res.iter().map(|p| p.1).sum::<f64>() / samples as f64;
    let mut co_l = vec![0.0f64; k_use + 1];
    let mut si_l = vec![0.0f64; k_use + 1];
    let mut co_a = vec![0.0f64; k_use + 1];
    let mut si_a = vec![0.0f64; k_use + 1];
    for k in 1..=k_use {
        let (mut cl, mut sl, mut ca, mut sa) = (0.0f64, 0.0f64, 0.0f64, 0.0f64);
        for (j, p) in res.iter().enumerate() {
            let ang = std::f64::consts::TAU * k as f64 * j as f64 / samples as f64;
            let (c, s) = (ang.cos(), ang.sin());
            cl += p.0 * c;
            sl += p.0 * s;
            ca += p.1 * c;
            sa += p.1 * s;
        }
        co_l[k] = 2.0 * cl / samples as f64;
        si_l[k] = 2.0 * sl / samples as f64;
        co_a[k] = 2.0 * ca / samples as f64;
        si_a[k] = 2.0 * sa / samples as f64;
    }
    let mut out: Vec<Gps> = Vec::with_capacity(samples + 1);
    for i in 0..samples {
        let ang = std::f64::consts::TAU * i as f64 / samples as f64;
        let (mut lon, mut lat) = (lon0, lat0);
        for k in 1..=k_use {
            let (c, s) = ((k as f64 * ang).cos(), (k as f64 * ang).sin());
            lon += co_l[k] * c + si_l[k] * s;
            lat += co_a[k] * c + si_a[k] * s;
        }
        out.push((lon, lat));
    }
    if closed {
        out.push(out[0]);
    }
    out
}

/// 走线场模式下生成第 lap 圈（沿法向偏移，圈界不再是特殊位置）。
fn apply_lap_variation_field(
    base_points: &[Gps],
    base_cumulative: &[f64],
    field: &RouteField,
    route_offset_m: f64,
    fence: &[Gps],
) -> Vec<Gps> {
    let unique = &base_points[..base_points.len() - 1];
    let total_length = *base_cumulative.last().unwrap_or(&0.0);
    let normals = route_normals(unique, true);
    let mut pts: Vec<Gps> = Vec::with_capacity(base_points.len());
    for (i, (lon, lat)) in unique.iter().enumerate() {
        let offset_m = offset_lateral_m(field, route_offset_m + base_cumulative[i]);
        let n = normals[i];
        pts.push((lon + n.0 * offset_m, lat + n.1 * offset_m));
    }
    let offset_m = offset_lateral_m(field, route_offset_m + total_length);
    let n = normals[0];
    let last = base_points[base_points.len() - 1];
    pts.push((last.0 + n.0 * offset_m, last.1 + n.1 * offset_m));
    clamp_points_into_fence(base_points, &pts, fence)
}

fn append_closed_lap_to_continuous_route(
    continuous_points: &mut Vec<Gps>,
    continuous_cumulative: &mut Vec<f64>,
    lap_points: &[Gps],
) -> Result<(), String> {
    if lap_points.len() < 3 {
        return Err("lap_points 数量不足".to_string());
    }
    if continuous_points.is_empty() {
        continuous_points.push(lap_points[0]);
        continuous_cumulative.push(0.0);
    } else if continuous_points[continuous_points.len() - 1] != lap_points[0] {
        return Err("相邻圈的接点不一致".to_string());
    }
    for point in &lap_points[1..] {
        let last = *continuous_points.last().unwrap();
        let seg = crate::track::geodesic_distance_m(last, *point);
        if seg <= 0.0 {
            return Err("连续多圈轨迹出现零长度段".to_string());
        }
        continuous_points.push(*point);
        let prev = *continuous_cumulative.last().unwrap_or(&0.0);
        continuous_cumulative.push(prev + seg);
    }
    Ok(())
}

fn apply_open_route_variation(
    base_points: &[Gps],
    rng: &mut Rng2,
    style: &StyleMap,
    fence: &[Gps],
) -> Result<Vec<Gps>, String> {
    if base_points.len() < 2 {
        return Err("开放路线至少需要 2 个点".to_string());
    }
    let mean_lat = base_points.iter().map(|p| p.1).sum::<f64>() / base_points.len() as f64;
    let shift_m = sf(style, "path_shift_m", 2.2);
    let wobble_m = sf(style, "path_wobble_m", 1.6);
    let side = if rng.random() < 0.5 { 1.0 } else { -1.0 };
    let phase1 = rng.uniform(0.0, std::f64::consts::TAU);
    let phase2 = rng.uniform(0.0, std::f64::consts::TAU);
    let cumulative = build_cumulative_distances(base_points)?;
    let total_length = *cumulative.last().unwrap_or(&1.0);
    let normals = route_normals(base_points, false);
    let width = if sf(style, "narrow_limit_enabled", 0.0) >= 0.5 {
        Some(build_width_field(base_points, &cumulative, style))
    } else {
        None
    };
    let mut varied: Vec<Gps> = Vec::with_capacity(base_points.len());
    for (i, (lon, lat)) in base_points.iter().enumerate() {
        let t = cumulative[i] / total_length;
        let endpoint_envelope = t.sin_pi_pow2();
        let mut offset_m = (shift_m * 0.6
            + wobble_m
                * ((t * std::f64::consts::TAU + phase1).sin() * 0.8
                    + (t * std::f64::consts::TAU * 2.0 + phase2).sin() * 0.2))
            * side
            * endpoint_envelope;
        let limit = sample_width_limit(width.as_ref(), cumulative[i]);
        if limit < 900.0 {
            offset_m = offset_m.clamp(-limit, limit);
        }
        let n = normals[i];
        varied.push((lon + n.0 * offset_m, lat + n.1 * offset_m));
    }
    Ok(shrink_to_fit(
        base_points,
        &varied,
        fence,
        mean_lat,
        MAX_LATERAL_DEVIATION_M,
    ))
}

trait SinPiPow2 {
    fn sin_pi_pow2(self) -> f64;
}

impl SinPiPow2 for f64 {
    fn sin_pi_pow2(self) -> f64 {
        let v = (std::f64::consts::PI * self).sin();
        v * v
    }
}

fn build_cumulative_distances(points: &[Gps]) -> Result<Vec<f64>, String> {
    if points.len() < 2 {
        return Err("points 数量不足".to_string());
    }
    let mut cumulative = vec![0.0f64];
    let mut total = 0.0;
    for i in 1..points.len() {
        total += crate::track::geodesic_distance_m(points[i - 1], points[i]);
        cumulative.push(total);
    }
    if total <= 0.0 {
        return Err("轨迹总长度必须大于 0".to_string());
    }
    Ok(cumulative)
}

// ── 真机录制轨迹 ────────────────────────────────────────────────────────

#[derive(Clone)]
pub struct RecordedPoint {
    pub lon: f64,
    pub lat: f64,
    pub mileage: f64,
    pub time: f64,
    pub step: f64,
    pub speed: f64,
}

pub struct RecordedRun {
    pub points: Vec<RecordedPoint>,
    pub source: String,
}

pub fn load_recorded_run(json_path: &str) -> Option<RecordedRun> {
    if !Path::new(json_path).exists() {
        return None;
    }
    let raw_text = fs::read_to_string(json_path).ok()?;
    let raw: Value = serde_json::from_str(&raw_text).ok()?;
    let items: &Vec<Value> = if let Some(obj) = raw.as_object() {
        let body = match obj.get("data") {
            Some(Value::Object(m)) => m,
            _ => obj,
        };
        body.get("pointsList").and_then(|v| v.as_array())?
    } else if let Some(arr) = raw.as_array() {
        arr
    } else {
        return None;
    };
    if items.len() < RECORD_MIN_POINTS {
        return None;
    }
    let mut points: Vec<RecordedPoint> = Vec::with_capacity(items.len());
    for item in items {
        let obj = item.as_object()?;
        let text = obj.get("point").map(|v| match v {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        })?;
        let mut it = text.split(',');
        let lon = it.next()?.trim().parse::<f64>().ok()?;
        let lat = it.next()?.trim().parse::<f64>().ok()?;
        if !(-180.0..=180.0).contains(&lon) || !(-90.0..=90.0).contains(&lat) {
            return None;
        }
        let mileage = obj.get("runMileage").and_then(|v| v.as_f64())?;
        let run_time = obj.get("runTime").and_then(|v| v.as_f64())?;
        if !mileage.is_finite() || !run_time.is_finite() {
            return None;
        }
        let step = obj.get("runStep").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let speed = obj.get("speed").and_then(|v| v.as_f64()).unwrap_or(0.0);
        points.push(RecordedPoint {
            lon,
            lat,
            mileage,
            time: run_time,
            step,
            speed,
        });
    }
    let mut cleaned: Vec<RecordedPoint> = Vec::new();
    for p in points {
        if let Some(last) = cleaned.last() {
            if p.mileage <= last.mileage {
                continue;
            }
        }
        cleaned.push(p);
    }
    if cleaned.len() < RECORD_MIN_POINTS {
        return None;
    }
    Some(RecordedRun {
        points: cleaned,
        source: json_path.to_string(),
    })
}

fn ensure_closed_loop_gap(points: &[Gps], max_gap: f64) -> Result<Vec<Gps>, String> {
    if points.len() < 3 {
        return Err("闭环轨迹至少需要 3 个有效点".to_string());
    }
    let mut closed = points.to_vec();
    let gap = crate::track::geodesic_distance_m(closed[closed.len() - 1], closed[0]);
    if gap > max_gap {
        return Err(format!(
            "轨迹未闭合，首尾相距 {gap:.2} 米，超过允许值 {max_gap:.2} 米"
        ));
    }
    if gap > 0.0 {
        closed.push(closed[0]);
    } else {
        let first = closed[0];
        let last = closed.len() - 1;
        closed[last] = first;
    }
    while closed.len() >= 4
        && crate::track::geodesic_distance_m(closed[closed.len() - 2], closed[0])
            < MIN_CLOSURE_SEGMENT_M
    {
        closed.remove(closed.len() - 2);
    }
    Ok(closed)
}

fn prepare_open_route_local(points: &[Gps]) -> Result<Vec<Gps>, String> {
    let mut forward: Vec<Gps> = Vec::new();
    for p in points {
        if forward.last() != Some(p) {
            forward.push(*p);
        }
    }
    if forward.len() >= 3 && forward[forward.len() - 1] == forward[0] {
        forward.pop();
    }
    if forward.len() < 2 {
        return Err("开放路线至少需要 2 个不同坐标点".to_string());
    }
    let mut len = 0.0;
    for i in 1..forward.len() {
        len += crate::track::geodesic_distance_m(forward[i - 1], forward[i]);
    }
    if len <= 0.0 {
        return Err("开放路线长度必须大于 0".to_string());
    }
    Ok(forward)
}

/// 把一条真机记录切成"一圈跑道"：找到第一次回到起点处切一刀，否则按开放路线。
pub fn recorded_run_to_route(rec: &RecordedRun, min_lap_m: f64) -> Result<(Vec<Gps>, String), String> {
    let raw = &rec.points;
    if raw.len() < 8 {
        return Err("录制轨迹点数不足（至少 8 个）".to_string());
    }
    let mut pts: Vec<Gps> = Vec::new();
    for item in raw {
        let point = (item.lon, item.lat);
        if !(-180.0..=180.0).contains(&point.0) || !(-90.0..=90.0).contains(&point.1) {
            return Err("录制轨迹里有非法经纬度".to_string());
        }
        if pts.is_empty()
            || crate::track::geodesic_distance_m(*pts.last().unwrap(), point) >= 0.5
        {
            pts.push(point);
        }
    }
    if pts.len() < 8 {
        return Err("录制轨迹有效点不足（至少 8 个）".to_string());
    }
    let cumulative = build_cumulative_distances(&pts)?;
    let total = *cumulative.last().unwrap_or(&0.0);
    if total <= 0.0 {
        return Err("录制轨迹里程无效".to_string());
    }
    let tolerance = (total * 0.004).max(6.0);
    let min_length = min_lap_m.max(total * 0.15);
    for i in 2..pts.len() {
        if cumulative[i] < min_length {
            continue;
        }
        if crate::track::geodesic_distance_m(pts[i], pts[0]) <= tolerance {
            let route = pts[..=i].to_vec();
            match ensure_closed_loop_gap(&route, (tolerance * 2.0).max(8.0)) {
                Ok(closed) => return Ok((closed, "loop".to_string())),
                Err(_) => break,
            }
        }
    }
    Ok((prepare_open_route_local(&pts)?, "out_and_back".to_string()))
}

// ── 配速 / 速度 / 步频模型 ─────────────────────────────────────────────

fn pace_range_to_speed_range(pace: (f64, f64)) -> Result<(f64, f64), String> {
    let (lo, hi) = if pace.0 <= pace.1 {
        (pace.0, pace.1)
    } else {
        (pace.1, pace.0)
    };
    let min_speed = 1000.0 / (hi * 60.0);
    let max_speed = 1000.0 / (lo * 60.0);
    if !min_speed.is_finite() || !max_speed.is_finite() || min_speed <= 0.0 || max_speed <= 0.0 {
        return Err("配速区间换算出的速度必须为有限正数".to_string());
    }
    Ok((min_speed, max_speed))
}

fn lap_depletion(lap_index: i64) -> f64 {
    let idx = lap_index.max(0) as usize;
    if idx < LAP_DEPLETION_SHAPE.len() {
        return LAP_DEPLETION_SHAPE[idx];
    }
    let extra = 0.04 * (idx - LAP_DEPLETION_SHAPE.len() + 1) as f64;
    LAP_DEPLETION_SATURATION.min(LAP_DEPLETION_SHAPE[LAP_DEPLETION_SHAPE.len() - 1] + extra)
}

fn fatigue_trend(progress: f64, dip: f64) -> f64 {
    if dip <= 0.0 {
        return 1.0;
    }
    let p = progress.clamp(0.0, 1.0);
    1.0 + dip * (0.5 - p)
}

#[derive(Clone, Copy)]
struct Spike {
    start: f64,
    end: f64,
    factor: f64,
    walk: bool,
}

fn draw_speed_spikes(
    rng: &mut Rng2,
    style: &StyleMap,
    slow_window: (f64, f64),
    allow_walk: bool,
    walk_room: f64,
) -> Vec<Spike> {
    let mut spikes: Vec<Spike> = Vec::new();
    let spike_gain = (sf(style, "speed_jitter_pct", 5.0) / 7.0).clamp(0.0, 1.2);
    for _ in 0..rng.randint(0, 2) {
        let start = rng.uniform(slow_window.0, slow_window.1);
        let length = rng.uniform(0.03, 0.07);
        let factor = rng.uniform(0.68, 0.84);
        spikes.push(Spike {
            start,
            end: (start + length).min(0.96),
            factor,
            walk: false,
        });
    }
    for _ in 0..rng.randint(1, 2) {
        let start = rng.uniform(0.55, 0.82);
        let length = rng.uniform(0.03, 0.06);
        let factor = rng.uniform(1.10, 1.25);
        spikes.push(Spike {
            start,
            end: (start + length).min(0.96),
            factor,
            walk: false,
        });
    }
    for _ in 0..rng.randint(0, 1) {
        let start = rng.uniform(0.06, 0.30);
        let length = rng.uniform(0.02, 0.04);
        let factor = rng.uniform(1.05, 1.12);
        spikes.push(Spike {
            start,
            end: (start + length).min(0.96),
            factor,
            walk: false,
        });
    }
    let walk_chance = sf(style, "walk_chance_pct", 90.0) / 100.0;
    if allow_walk && walk_chance > 0.0 && rng.random() < walk_chance {
        let room = walk_room.clamp(0.0, 1.0);
        let start = rng.uniform(0.40, 0.62);
        let length = rng.uniform(0.05, 0.10);
        let lo = 0.72 - 0.05 * room;
        let factor = rng.uniform(lo, lo + 0.08);
        spikes.push(Spike {
            start,
            end: (start + length).min(0.96),
            factor,
            walk: true,
        });
    }
    for s in spikes.iter_mut() {
        if s.walk {
            continue;
        }
        s.factor = 1.0 + (s.factor - 1.0) * spike_gain;
    }
    spikes.retain(|s| (s.factor - 1.0).abs() > 0.01);
    spikes.sort_by(|a, b| a.start.partial_cmp(&b.start).unwrap_or(std::cmp::Ordering::Equal));
    spikes
}

fn speed_spike_factor(progress: f64, spikes: &[Spike]) -> f64 {
    if spikes.is_empty() {
        return 1.0;
    }
    let mut factor = 1.0;
    for spike in spikes {
        let (start, end) = (spike.start, spike.end);
        if end <= start || progress < start || progress > end {
            continue;
        }
        let edge = ((end - start) * 0.30).min(0.03).max(1e-6);
        let weight = if progress < start + edge {
            0.5 - 0.5 * (std::f64::consts::PI * (progress - start) / edge).cos()
        } else if progress > end - edge {
            0.5 - 0.5 * (std::f64::consts::PI * (end - progress) / edge).cos()
        } else {
            1.0
        };
        factor *= 1.0 + (spike.factor - 1.0) * weight;
    }
    factor
}

fn predict_split_paces(
    base_speed_ms: f64,
    spikes: &[Spike],
    style: &StyleMap,
    lap_bias: &[f64],
    target_distance: f64,
    lap_length_m: f64,
    steps: usize,
) -> (f64, f64) {
    if target_distance <= 0.0 || base_speed_ms <= 0.0 {
        return (0.0, 0.0);
    }
    let dip = sf(style, "fatigue_dip_pct", 55.0) / 100.0;
    let drift = sf(style, "lap_drift_pct", 0.5) / 100.0;
    let kick = sf(style, "finish_kick_pct", 0.0) / 100.0;
    let seg_m = target_distance / steps as f64;
    let half = target_distance / 2.0;
    let mut bins = [[0.0f64, 0.0f64], [0.0f64, 0.0f64]];
    for i in 0..steps {
        let progress = (i as f64 + 0.5) / steps as f64;
        let dist = progress * target_distance;
        let lap = (dist / lap_length_m.max(1.0)).floor() as usize;
        let bias = if lap_bias.is_empty() {
            0.0
        } else {
            lap_bias[lap_bias.len().saturating_sub(1).min(lap)]
        };
        let mut speed = base_speed_ms * fatigue_trend(progress, dip);
        speed *= (1.0 - drift * (lap_depletion(lap as i64) + bias)).max(0.55);
        if progress > 0.85 {
            speed *= 1.0 + kick * (progress - 0.85) / 0.15;
        }
        speed *= speed_spike_factor(progress, spikes);
        let slot = if dist < half { 0 } else { 1 };
        bins[slot][0] += seg_m / speed.max(0.2);
        bins[slot][1] += seg_m;
    }
    let pace = |b: [f64; 2]| -> f64 {
        if b[1] > 0.0 {
            (b[0] / 60.0) / (b[1] / 1000.0)
        } else {
            0.0
        }
    };
    (pace(bins[0]), pace(bins[1]))
}

fn plan_split_ratio(segment_distances: &[f64], intervals: &[i64], target_distance: f64) -> f64 {
    if target_distance <= 0.0 || segment_distances.is_empty() {
        return 1.0;
    }
    let half = target_distance / 2.0;
    let mut bins = [[0.0f64, 0.0f64], [0.0f64, 0.0f64]];
    let mut travelled = 0.0;
    for (i, dist) in segment_distances.iter().enumerate() {
        let seconds = *intervals.get(i).unwrap_or(&0) as f64;
        let mid = travelled + dist / 2.0;
        let slot = if mid < half { 0 } else { 1 };
        bins[slot][0] += seconds;
        bins[slot][1] += *dist;
        travelled += *dist;
    }
    let pace = |b: [f64; 2]| -> f64 {
        if b[1] > 0.0 {
            (b[0] / 60.0) / (b[1] / 1000.0)
        } else {
            0.0
        }
    };
    let p0 = pace(bins[0]);
    let p1 = pace(bins[1]);
    if p0 <= 0.0 || p1 <= 0.0 {
        return 1.0;
    }
    p1 / p0
}

#[allow(dead_code)]
struct RunnerProfile {
    base_speed_ms: f64,
    base_pace: f64,
    stride: f64,
    phase: f64,
    walk: f64,
    spikes: Vec<Spike>,
    lap_bias: Vec<f64>,
    cadence_rng: Rng2,
    cadence_ar: f64,
    stride_drift: f64,
}

fn hash_key(key: &str) -> u64 {
    let mut h = DefaultHasher::new();
    key.hash(&mut h);
    h.finish()
}

fn init_runner_profile(
    stride_range: (f64, f64),
    pace_range: (f64, f64),
    rng: &mut Rng2,
    style: &StyleMap,
    target_distance: f64,
) -> RunnerProfile {
    let (pace_low, pace_high) = if pace_range.0 <= pace_range.1 {
        (pace_range.0, pace_range.1)
    } else {
        (pace_range.1, pace_range.0)
    };
    let base_pace = rng.uniform(pace_low, pace_high);
    let base_speed_ms = 1000.0 / (base_pace * 60.0);
    let (stride_lo, stride_hi) = if stride_range.0 <= stride_range.1 {
        (stride_range.0, stride_range.1)
    } else {
        (stride_range.1, stride_range.0)
    };
    let stride = rng.uniform(stride_lo, stride_hi);
    let phase = rng.uniform(0.0, std::f64::consts::TAU);
    let mut lap_bias = vec![0.0f64];
    for _ in 0..11 {
        lap_bias.push(rng.uniform(-LAP_SPEED_BIAS_MAX, LAP_SPEED_BIAS_MAX));
    }
    let wants_split =
        sf(style, "fatigue_dip_pct", 55.0) > 0.5 || sf(style, "lap_drift_pct", 0.5) > 0.5;
    let allow_walk = true;
    let walk_room = (((pace_high - base_pace) / (pace_high - pace_low).max(0.4)) * 1.15)
        .clamp(0.0, 1.0);
    let mut spikes = draw_speed_spikes(rng, style, SLOW_SPIKE_WINDOWS[0], allow_walk, walk_room);
    if target_distance > 0.0 && wants_split {
        let mut best = spikes.clone();
        let mut best_gap: Option<f64> = None;
        for attempt in 0..SLOW_SPIKE_WINDOWS.len() {
            if attempt > 0 {
                spikes = draw_speed_spikes(
                    rng,
                    style,
                    SLOW_SPIKE_WINDOWS[attempt],
                    allow_walk,
                    walk_room,
                );
            }
            let trend: Vec<Spike> = spikes.iter().copied().filter(|s| !s.walk).collect();
            let (pace1, pace2) = predict_split_paces(
                base_speed_ms,
                &trend,
                style,
                &lap_bias,
                target_distance,
                400.0,
                200,
            );
            if pace1 <= 0.0 {
                break;
            }
            let ratio = pace2 / pace1;
            let gap = (ratio - SPLIT_TARGET_RATIO).abs();
            if best_gap.map(|g| gap < g).unwrap_or(true) {
                best = spikes.clone();
                best_gap = Some(gap);
            }
            if ratio >= SPLIT_ACCEPT_RANGE.0 && ratio <= SPLIT_ACCEPT_RANGE.1 {
                best = spikes.clone();
                break;
            }
        }
        spikes = best;
        let trend: Vec<Spike> = spikes.iter().copied().filter(|s| !s.walk).collect();
        let (pace1, pace2) = predict_split_paces(
            base_speed_ms,
            &trend,
            style,
            &lap_bias,
            target_distance,
            400.0,
            200,
        );
        if pace1 > 0.0 && pace2 / pace1 < SPLIT_ACCEPT_RANGE.0 {
            spikes.push(Spike {
                start: 0.58,
                end: 0.80,
                factor: 0.7,
                walk: false,
            });
            spikes.sort_by(|a, b| {
                a.start.partial_cmp(&b.start).unwrap_or(std::cmp::Ordering::Equal)
            });
        }
    }
    let cadence_seed = hash_key(&format!("{:.6}|{:.6}|cadence", base_pace, stride));
    RunnerProfile {
        base_speed_ms,
        base_pace,
        stride,
        phase,
        walk: 0.0,
        spikes,
        lap_bias,
        cadence_rng: Rng2::new(Some(cadence_seed)),
        cadence_ar: 0.0,
        stride_drift: sf(style, "lap_drift_pct", 0.5) / 100.0 * 0.6,
    }
}

fn simulate_speed_ms(
    profile: &mut RunnerProfile,
    progress: f64,
    point_no: usize,
    lap_progress: f64,
    speed_range: (f64, f64),
    rng: &mut Rng2,
    lap_index: i64,
    style: &StyleMap,
) -> f64 {
    let dip = sf(style, "fatigue_dip_pct", 55.0) / 100.0;
    let drift = sf(style, "lap_drift_pct", 0.5) / 100.0;
    let jitter = sf(style, "speed_jitter_pct", 5.0) / 100.0;
    let kick = sf(style, "finish_kick_pct", 0.0) / 100.0;
    let (min_speed_ms, max_speed_ms) = speed_range;
    let trend = fatigue_trend(progress, dip);
    let bias = if profile.lap_bias.is_empty() {
        0.0
    } else {
        let idx = lap_index.max(0) as usize;
        profile.lap_bias[profile.lap_bias.len().saturating_sub(1).min(idx)]
    };
    let lap_factor = (1.0 - drift * (lap_depletion(lap_index) + bias)).max(0.55);
    let kick_factor = if progress > 0.85 {
        1.0 + kick * (progress - 0.85) / 0.15
    } else {
        1.0
    };
    let mut walk = profile.walk * 0.92 + rng.uniform(-1.0, 1.0) * jitter * 0.55;
    walk = walk.clamp(-jitter * 1.5, jitter * 1.5);
    profile.walk = walk;
    let wave1 = (point_no as f64 / 9.0 + profile.phase).sin() * jitter * 0.5;
    let wave2 = (point_no as f64 / 23.0 + profile.phase * 0.55).sin() * jitter * 0.3;
    let lap_wave = (lap_progress * std::f64::consts::TAU).sin() * jitter * 0.25;
    let noise = rng.uniform(-1.0, 1.0) * jitter * 0.25;
    let spike = speed_spike_factor(progress, &profile.spikes);
    let speed_ms = profile.base_speed_ms
        * trend
        * lap_factor
        * kick_factor
        * spike
        * (1.0 + wave1 + wave2 + lap_wave + walk + noise);
    speed_ms.clamp(min_speed_ms * 0.55, max_speed_ms * 1.45)
}

fn simulate_cadence_spm(
    profile: &mut RunnerProfile,
    speed_ms: f64,
    lap_index: i64,
    cadence_range: (f64, f64),
    swing_pct: f64,
) -> f64 {
    let (lo, hi) = if cadence_range.0 <= cadence_range.1 {
        (cadence_range.0, cadence_range.1)
    } else {
        (cadence_range.1, cadence_range.0)
    };
    let base_speed = if profile.base_speed_ms != 0.0 {
        profile.base_speed_ms
    } else if speed_ms != 0.0 {
        speed_ms
    } else {
        0.0
    };
    let base_cadence = (base_speed / profile.stride.max(0.2) * 60.0).clamp(lo + 1.0, hi - 1.0);
    let ratio = if base_speed > 0.0 {
        speed_ms / base_speed
    } else {
        1.0
    };
    let mut cadence = base_cadence * (1.0 + 0.35 * (ratio - 1.0));
    cadence *= 1.0 - 0.02 * lap_depletion(lap_index);
    let swing = swing_pct.max(0.0) / 100.0;
    let mut ar = profile.cadence_ar * 0.82 + profile.cadence_rng.gauss(0.0, 0.40);
    ar = ar.clamp(-2.6, 2.6);
    profile.cadence_ar = ar;
    cadence *= 1.0 + swing * ar;
    cadence *= 1.0 + profile.cadence_rng.uniform(-0.016, 0.016);
    let pad = 2.0f64.max(hi * swing * 0.6);
    cadence.clamp(lo - pad, hi + pad)
}

fn build_fixed_interval_distance_plan(
    target_distance: f64,
    profile: &mut RunnerProfile,
    speed_range: (f64, f64),
    movement_cycle_length: f64,
    rng: &mut Rng2,
    style: &StyleMap,
) -> Result<(Vec<i64>, Vec<f64>), String> {
    let (min_speed_ms, max_speed_ms) = speed_range;
    if !min_speed_ms.is_finite()
        || !max_speed_ms.is_finite()
        || min_speed_ms <= 0.0
        || max_speed_ms <= 0.0
    {
        return Err("固定采样区间的运动距离必须为有限正数".to_string());
    }
    if !movement_cycle_length.is_finite() || movement_cycle_length <= 0.0 {
        return Err("movement_cycle_length 必须为有限正数".to_string());
    }
    let max_iterations =
        (target_distance / (min_speed_ms * PLAN_MIN_SPEED_FACTOR).max(0.3)).ceil() as usize + 20;
    let mut intervals: Vec<i64> = Vec::new();
    let mut raw_distances: Vec<f64> = Vec::new();
    let mut cumulative_distance = 0.0f64;
    let mut movement_progress_distance = 0.0f64;
    let mut total_movement_distance = 0.0f64;
    let mut finished = false;
    for point_no in 0..max_iterations {
        let interval_s: i64 = if point_no == 0 {
            6
        } else if rng.random() < 0.02 {
            3
        } else {
            2
        };
        intervals.push(interval_s);
        let progress = cumulative_distance / target_distance;
        let lap_progress = movement_progress_distance / movement_cycle_length;
        let lap_index = (total_movement_distance / movement_cycle_length).floor() as i64;
        let speed_ms = simulate_speed_ms(
            profile,
            progress,
            point_no,
            lap_progress,
            speed_range,
            rng,
            lap_index,
            style,
        );
        let mut segment_distance_m = speed_ms * interval_s as f64;
        segment_distance_m *= rng.uniform(0.996, 1.004);
        segment_distance_m = segment_distance_m.clamp(
            min_speed_ms * PLAN_MIN_SPEED_FACTOR * interval_s as f64,
            max_speed_ms * PLAN_MAX_SPEED_FACTOR * interval_s as f64,
        );
        if !segment_distance_m.is_finite() || segment_distance_m <= 0.0 {
            return Err("距离规划产生了非有限或非正运动段".to_string());
        }
        raw_distances.push(segment_distance_m);
        cumulative_distance += segment_distance_m;
        total_movement_distance += segment_distance_m;
        movement_progress_distance =
            (movement_progress_distance + segment_distance_m) % movement_cycle_length;
        if cumulative_distance >= target_distance - 1e-9 {
            finished = true;
            break;
        }
    }
    if !finished {
        return Err(format!(
            "距离规划未达到目标: {:.6}/{:.6} 米",
            cumulative_distance, target_distance
        ));
    }
    let excess_distance_m = cumulative_distance - target_distance;
    let floor_speed_ms = min_speed_ms * PLAN_MIN_SPEED_FACTOR;
    let adjustable_capacity: f64 = raw_distances
        .iter()
        .enumerate()
        .map(|(i, d)| (d - floor_speed_ms * intervals[i] as f64).max(0.0))
        .sum();
    let mut adjusted: Vec<f64> = if excess_distance_m <= adjustable_capacity + 1e-9 {
        if adjustable_capacity > 0.0 {
            raw_distances
                .iter()
                .enumerate()
                .map(|(i, d)| {
                    d - excess_distance_m
                        * (d - floor_speed_ms * intervals[i] as f64).max(0.0)
                        / adjustable_capacity
                })
                .collect()
        } else {
            raw_distances.clone()
        }
    } else {
        let scale = target_distance / cumulative_distance;
        raw_distances.iter().map(|d| d * scale).collect()
    };
    let sum_adj: f64 = adjusted.iter().sum();
    let residual = target_distance - sum_adj;
    if let Some(last) = adjusted.last_mut() {
        *last += residual;
    }
    if adjusted.iter().any(|d| !d.is_finite() || *d <= 0.0) {
        return Err("距离规划产生了非有限或非正运动段".to_string());
    }
    Ok((intervals, adjusted))
}

// ── 生成后的后处理（噪声 / 步数 / 起止抖动 / 速度质感）────────────────

#[derive(Clone)]
struct GenPoint {
    lon: f64,
    lat: f64,
    mileage: f64,
    time: i64,
    step: i64,
    cadence_spm: f64,
    pace: f64,
    ts: String,
}

fn compute_pace(distance_m: f64, duration_s: f64) -> f64 {
    if distance_m <= 0.0 || duration_s <= 0.0 {
        0.0
    } else {
        (duration_s / 60.0) / (distance_m / 1000.0)
    }
}

fn interpolate_point_along_polyline(
    points: &[Gps],
    cumulative_distances: &[f64],
    target_distance_m: f64,
) -> Gps {
    if points.is_empty() || cumulative_distances.is_empty() {
        return (0.0, 0.0);
    }
    let total_length = *cumulative_distances.last().unwrap_or(&0.0);
    if total_length <= 0.0 {
        return points[0];
    }
    let target = target_distance_m.clamp(0.0, total_length);
    let right_index = cumulative_distances.partition_point(|&v| v < target);
    if right_index == 0 {
        return points[0];
    }
    if right_index >= points.len() {
        return points[points.len() - 1];
    }
    let left_index = right_index - 1;
    let left_d = cumulative_distances[left_index];
    let right_d = cumulative_distances[right_index];
    let p1 = points[left_index];
    let p2 = points[right_index];
    let seg_len = (right_d - left_d).max(1e-9);
    let ratio = (target - left_d) / seg_len;
    (
        p1.0 + (p2.0 - p1.0) * ratio,
        p1.1 + (p2.1 - p1.1) * ratio,
    )
}

fn advance_on_continuous_route_by_gps_distance(
    points: &[Gps],
    cumulative_distances: &[f64],
    current_route_distance_m: f64,
    target_gps_distance_m: f64,
) -> Result<(f64, Gps, f64), String> {
    if !target_gps_distance_m.is_finite() || target_gps_distance_m <= 0.0 {
        return Err("target_gps_distance_m 必须为有限正数".to_string());
    }
    if !current_route_distance_m.is_finite() {
        return Err("current_route_distance_m 必须为有限数值".to_string());
    }
    if points.len() != cumulative_distances.len() || points.len() < 2 {
        return Err("连续路线点与累计距离数量不一致或不足".to_string());
    }
    let total_length_m = *cumulative_distances.last().unwrap_or(&0.0);
    if total_length_m <= 0.0 {
        return Err("连续路线总长度必须大于 0".to_string());
    }
    if current_route_distance_m < 0.0 || current_route_distance_m >= total_length_m {
        return Err("current_route_distance_m 超出连续路线范围".to_string());
    }
    let start_point = interpolate_point_along_polyline(points, cumulative_distances, current_route_distance_m);
    let available_advance_m = total_length_m - current_route_distance_m;
    let probe_step_m = (target_gps_distance_m * 0.02).max(0.05);
    let mut low_advance_m = 0.0f64;
    let mut low_distance_m = 0.0f64;
    let mut high_advance_m = target_gps_distance_m.min(available_advance_m);
    let mut high_point;
    let mut high_distance_m;
    loop {
        high_point = interpolate_point_along_polyline(
            points,
            cumulative_distances,
            current_route_distance_m + high_advance_m,
        );
        high_distance_m = crate::track::geodesic_distance_m(start_point, high_point);
        if high_distance_m >= target_gps_distance_m {
            break;
        }
        if (high_advance_m - available_advance_m).abs() <= 1e-12 {
            return Err("连续路线剩余长度不足，无法生成目标 GPS 采样距离".to_string());
        }
        low_advance_m = high_advance_m;
        low_distance_m = high_distance_m;
        high_advance_m = (high_advance_m + probe_step_m).min(available_advance_m);
    }
    if (high_distance_m - target_gps_distance_m).abs() <= GPS_SOLVER_TOLERANCE_M {
        return Ok((
            current_route_distance_m + high_advance_m,
            high_point,
            high_distance_m,
        ));
    }
    for _ in 0..12 {
        let distance_span = high_distance_m - low_distance_m;
        let mut fraction = if distance_span <= 0.0 {
            0.5
        } else {
            (target_gps_distance_m - low_distance_m) / distance_span
        };
        fraction = fraction.clamp(0.1, 0.9);
        let middle_advance = low_advance_m + (high_advance_m - low_advance_m) * fraction;
        let middle_point = interpolate_point_along_polyline(
            points,
            cumulative_distances,
            current_route_distance_m + middle_advance,
        );
        let middle_distance = crate::track::geodesic_distance_m(start_point, middle_point);
        if (middle_distance - target_gps_distance_m).abs() <= GPS_SOLVER_TOLERANCE_M {
            return Ok((
                current_route_distance_m + middle_advance,
                middle_point,
                middle_distance,
            ));
        }
        if middle_distance < target_gps_distance_m {
            low_advance_m = middle_advance;
            low_distance_m = middle_distance;
        } else {
            high_advance_m = middle_advance;
            high_point = middle_point;
            high_distance_m = middle_distance;
        }
    }
    for _ in 0..32 {
        let middle_advance = (low_advance_m + high_advance_m) / 2.0;
        let middle_point = interpolate_point_along_polyline(
            points,
            cumulative_distances,
            current_route_distance_m + middle_advance,
        );
        let middle_distance = crate::track::geodesic_distance_m(start_point, middle_point);
        if (middle_distance - target_gps_distance_m).abs() <= GPS_SOLVER_TOLERANCE_M {
            return Ok((
                current_route_distance_m + middle_advance,
                middle_point,
                middle_distance,
            ));
        }
        if middle_distance < target_gps_distance_m {
            low_advance_m = middle_advance;
            low_distance_m = middle_distance;
        } else {
            high_advance_m = middle_advance;
            high_point = middle_point;
            high_distance_m = middle_distance;
        }
    }
    let _ = low_distance_m;
    if (high_distance_m - target_gps_distance_m).abs() > GPS_SOLVER_TOLERANCE_M {
        return Err(format!(
            "连续路线 GPS 采样距离求解未达到精度要求: {:.9}/{:.9} 米",
            high_distance_m, target_gps_distance_m
        ));
    }
    Ok((
        current_route_distance_m + high_advance_m,
        high_point,
        high_distance_m,
    ))
}

fn advance_on_out_and_back_route(
    points: &[Gps],
    cumulative_distances: &[f64],
    current_phase_m: f64,
    travel_distance_m: f64,
) -> Result<(f64, Gps, f64), String> {
    if !travel_distance_m.is_finite() || travel_distance_m <= 0.0 {
        return Err("travel_distance_m 必须为有限正数".to_string());
    }
    if !current_phase_m.is_finite() {
        return Err("current_phase_m 必须为有限数值".to_string());
    }
    let route_length_m = *cumulative_distances.last().unwrap_or(&0.0);
    if route_length_m <= 0.0 {
        return Err("开放路线长度必须大于 0".to_string());
    }
    let cycle_length_m = route_length_m * 2.0;
    let cur_phase = current_phase_m.rem_euclid(cycle_length_m);
    let cur_pos = if cur_phase <= route_length_m {
        cur_phase
    } else {
        cycle_length_m - cur_phase
    };
    let current_point = interpolate_point_along_polyline(points, cumulative_distances, cur_pos);
    let next_phase = (cur_phase + travel_distance_m).rem_euclid(cycle_length_m);
    let next_pos = if next_phase <= route_length_m {
        next_phase
    } else {
        cycle_length_m - next_phase
    };
    let next_point = interpolate_point_along_polyline(points, cumulative_distances, next_pos);
    let gps_displacement_m = crate::track::geodesic_distance_m(current_point, next_point);
    if gps_displacement_m > travel_distance_m + 1e-4 {
        return Err(format!(
            "开放路线 GPS 位移不能大于实际运动距离: {:.9}/{:.9} 米",
            gps_displacement_m, travel_distance_m
        ));
    }
    Ok((next_phase, next_point, gps_displacement_m))
}

fn fix_fast_segments(points: &mut [GenPoint], max_speed_ms: f64) {
    for i in 1..points.len() {
        let dm = points[i].mileage - points[i - 1].mileage;
        let dt = points[i].time - points[i - 1].time;
        if dm <= 0.0 || dt <= 0 {
            continue;
        }
        let need = (dm / max_speed_ms.max(0.5)).ceil() as i64;
        if dt < need {
            let extra = need - dt;
            for later in points[i..].iter_mut() {
                later.time += extra;
            }
        }
    }
}

fn rebalance_segment_times(points: &mut [GenPoint], max_speed_ms: f64) {
    if points.len() < 3 || max_speed_ms <= 0.0 {
        return;
    }
    let dist: Vec<f64> = points
        .windows(2)
        .map(|w| w[1].mileage - w[0].mileage)
        .collect();
    let dt: Vec<i64> = points
        .windows(2)
        .map(|w| ((w[1].time - w[0].time) as f64).round().max(1.0) as i64)
        .collect();
    let total: i64 = dt.iter().sum();
    if total <= 0 {
        return;
    }
    if dist
        .iter()
        .zip(dt.iter())
        .map(|(d, s)| d / (*s).max(1) as f64)
        .fold(0.0f64, f64::max)
        <= max_speed_ms
    {
        return;
    }
    let mut floor: Vec<i64> = dist
        .iter()
        .map(|d| 2i64.max((d / max_speed_ms).ceil() as i64))
        .collect();
    if floor.iter().sum::<i64>() > total {
        let limit = dist.iter().sum::<f64>() / total as f64;
        floor = dist
            .iter()
            .map(|d| 2i64.max((d / limit.max(0.5)).ceil() as i64))
            .collect();
    }
    let mut lo = 0.05f64;
    let mut hi = 50.0f64;
    let total_at = |scale: f64, floor: &[i64]| -> f64 {
        dist.iter()
            .zip(floor.iter())
            .map(|(d, f)| (*f as f64).max(d / scale))
            .sum()
    };
    for _ in 0..40 {
        let mid = (lo + hi) / 2.0;
        if total_at(mid, &floor) > total as f64 {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    let scale = (lo + hi) / 2.0;
    let raw: Vec<f64> = dist
        .iter()
        .zip(floor.iter())
        .map(|(d, f)| (*f as f64).max(d / scale))
        .collect();
    let mut ints: Vec<i64> = Vec::with_capacity(raw.len());
    let mut acc = 0.0f64;
    let mut prev_int = 0i64;
    for value in raw {
        acc += value;
        let current = acc.round() as i64;
        let mut step = current - prev_int;
        if step < 1 {
            step = 1;
        }
        ints.push(step);
        prev_int += step;
    }
    let mut overflow = ints.iter().sum::<i64>() - total;
    if overflow > 0 {
        let mut order: Vec<usize> = (0..ints.len()).collect();
        order.sort_by(|&a, &b| (ints[b] - floor[b]).cmp(&(ints[a] - floor[a])));
        for idx in order {
            if overflow <= 0 {
                break;
            }
            if ints[idx] > 1i64.max(floor[idx]) {
                ints[idx] -= 1;
                overflow -= 1;
            }
        }
    }
    let mut running = 0i64;
    let base_time = points[0].time;
    for (i, step) in ints.iter().enumerate() {
        running += (*step).max(1);
        if let Some(p) = points.get_mut(i + 1) {
            p.time = base_time + running;
        }
    }
}

fn add_reported_speed_texture(
    points: &mut [GenPoint],
    rng: &mut Rng2,
    noise_pct: f64,
    glitch_pct: f64,
    max_speed_ms: f64,
) {
    if points.len() < 3 || (noise_pct <= 0.0 && glitch_pct <= 0.0) {
        return;
    }
    let n = points.len();
    let dist: Vec<f64> = (0..n - 1)
        .map(|i| points[i + 1].mileage - points[i].mileage)
        .collect();
    let spans: Vec<f64> = (0..n - 1)
        .map(|i| ((points[i + 1].time - points[i].time) as f64).max(1.0))
        .collect();
    let total: f64 = dist.iter().sum();
    if total <= 0.0 {
        return;
    }
    let sigma = noise_pct.max(0.0) / 100.0;
    let spike_p = glitch_pct.max(0.0) / 100.0;
    let mut walk = 0.0f64;
    let mut shaped: Vec<f64> = Vec::with_capacity(dist.len());
    for (index, value) in dist.iter().enumerate() {
        if *value <= 0.0 {
            shaped.push(0.0);
            continue;
        }
        walk = walk * 0.55 + rng.uniform(-1.0, 1.0) * sigma;
        let mut factor = (1.0 + walk).max(0.25);
        let roll = rng.random();
        if roll < spike_p {
            factor *= rng.uniform(1.45, 2.2);
        } else if roll < spike_p * 1.6 {
            factor *= rng.uniform(0.35, 0.62);
        }
        if max_speed_ms > 0.0 {
            let cap_m = max_speed_ms * spans[index];
            if value * factor > cap_m {
                factor = (cap_m / value).max(1.0);
            }
        }
        shaped.push(value * factor);
    }
    let scaled: f64 = shaped.iter().sum();
    if scaled <= 0.0 {
        return;
    }
    let scale = total / scaled;
    let start = points[0].mileage;
    let mut running = start;
    for (i, value) in shaped.iter().enumerate() {
        running += (value * scale).max(0.02);
        points[i + 1].mileage = running;
    }
    let last = points.len() - 1;
    points[last].mileage = start + total;
}

fn clamp_step(points: &mut [GenPoint], max_step_m: f64, speed_cap_ms: f64) {
    for i in 1..points.len() {
        let step = crate::track::geodesic_distance_m(
            (points[i - 1].lon, points[i - 1].lat),
            (points[i].lon, points[i].lat),
        );
        let dt = ((points[i].time - points[i - 1].time) as f64).max(1.0);
        let limit = max_step_m.min((speed_cap_ms * dt).max(2.0)) * 0.999;
        if step > limit && limit > 0.0 {
            let k = limit / step;
            let prev = (points[i - 1].lon, points[i - 1].lat);
            let cur = (points[i].lon, points[i].lat);
            points[i].lon = prev.0 + (cur.0 - prev.0) * k;
            points[i].lat = prev.1 + (cur.1 - prev.1) * k;
        }
    }
}

fn smooth_reported_path(points: &mut [GenPoint], window: usize, reference: Option<&[Gps]>) {
    let n = points.len();
    if window == 0 || n < 3 {
        return;
    }
    let src: Vec<Gps> = points.iter().map(|p| (p.lon, p.lat)).collect();
    let refs: Option<&[Gps]> = match reference {
        Some(r) if r.len() == n => Some(r),
        _ => None,
    };
    for i in 1..n - 1 {
        let lo = i.saturating_sub(window);
        let hi = (i + window).min(n - 1);
        let count = (hi - lo + 1) as f64;
        let mut lon = 0.0;
        let mut lat = 0.0;
        for j in lo..=hi {
            lon += src[j].0;
            lat += src[j].1;
        }
        lon /= count;
        lat /= count;
        if let Some(r) = refs {
            let mut d_lon = 0.0;
            let mut d_lat = 0.0;
            for j in lo..=hi {
                d_lon += src[j].0 - r[j].0;
                d_lat += src[j].1 - r[j].1;
            }
            lon = r[i].0 + d_lon / count;
            lat = r[i].1 + d_lat / count;
        }
        points[i].lon = lon;
        points[i].lat = lat;
    }
}

fn add_gps_noise(
    points: &mut [GenPoint],
    rng: &mut Rng2,
    sigma_m: f64,
    ar: f64,
    glitch_p: f64,
    fence: &[Gps],
) {
    if sigma_m <= 0.0 || points.is_empty() {
        return;
    }
    let lat0 = points.iter().map(|p| p.lat).sum::<f64>() / points.len() as f64;
    let cos_lat = lat0.to_radians().cos().max(0.2);
    let k_lat = 1.0 / METERS_PER_DEG_LAT;
    let k_lon = 1.0 / (METERS_PER_DEG_LAT * cos_lat);
    let mut n_lat = 0.0f64;
    let mut n_lon = 0.0f64;
    for point in points.iter_mut() {
        n_lat = ar * n_lat + rng.gauss(0.0, sigma_m);
        n_lon = ar * n_lon + rng.gauss(0.0, sigma_m);
        let mut d_lat = n_lat * k_lat;
        let mut d_lon = n_lon * k_lon;
        if rng.random() < glitch_p {
            let angle = rng.uniform(0.0, std::f64::consts::TAU);
            let jump = rng.uniform(1.2, 2.4);
            d_lat += jump * angle.sin() * k_lat;
            d_lon += jump * angle.cos() * k_lon;
        }
        let base_lat = point.lat;
        let base_lon = point.lon;
        point.lat = base_lat + d_lat;
        point.lon = base_lon + d_lon;
        if !fence.is_empty() && !crate::track::point_in_polygon((point.lon, point.lat), fence) {
            let (mut low, mut high) = (0.0f64, 1.0f64);
            for _ in 0..14 {
                let mid = (low + high) / 2.0;
                let cand = (base_lon + d_lon * mid, base_lat + d_lat * mid);
                if crate::track::point_in_polygon(cand, fence) {
                    low = mid;
                } else {
                    high = mid;
                }
            }
            point.lon = base_lon + d_lon * low;
            point.lat = base_lat + d_lat * low;
        }
    }
}

fn add_start_stop_jitter(
    points: Vec<GenPoint>,
    rng: &mut Rng2,
    ahead: usize,
    after: usize,
    fence: &[Gps],
) -> Vec<GenPoint> {
    if points.len() < 4 || (ahead == 0 && after == 0) {
        return points;
    }
    let interval = (points[1].time - points[0].time).max(1);
    let shift = 1 + ahead as i64 * interval;

    let jittered = |rng: &mut Rng2, base: &GenPoint, when: i64| -> GenPoint {
        let mut lat = base.lat + rng.uniform(-0.9, 0.9) / METERS_PER_DEG_LAT;
        let mut lon = base.lon + rng.uniform(-0.9, 0.9) / (METERS_PER_DEG_LAT * 0.85);
        if !fence.is_empty() && !crate::track::point_in_polygon((lon, lat), fence) {
            let (mut low, mut high) = (0.0f64, 1.0f64);
            for _ in 0..16 {
                let mid = (low + high) / 2.0;
                let cand_lon = base.lon + (lon - base.lon) * mid;
                let cand_lat = base.lat + (lat - base.lat) * mid;
                if crate::track::point_in_polygon((cand_lon, cand_lat), fence) {
                    low = mid;
                } else {
                    high = mid;
                }
            }
            lon = base.lon + (lon - base.lon) * low;
            lat = base.lat + (lat - base.lat) * low;
        }
        let mut out = base.clone();
        out.lon = lon;
        out.lat = lat;
        out.time = when;
        out.pace = 0.0;
        out
    };

    let first = points[0].clone();
    let last = points[points.len() - 1].clone();
    let mut lead: Vec<GenPoint> = Vec::new();
    for k in 0..ahead {
        let mut point = jittered(rng, &first, 1 + k as i64 * interval);
        point.mileage = 0.0;
        point.step = 0;
        lead.push(point);
    }
    let mut shifted: Vec<GenPoint> = points;
    for p in shifted.iter_mut() {
        p.time += shift;
    }
    let mut tail: Vec<GenPoint> = Vec::new();
    for k in 0..after {
        tail.push(jittered(
            rng,
            &last,
            last.time + shift + (k as i64 + 1) * interval,
        ));
    }
    let mut out = Vec::with_capacity(lead.len() + shifted.len() + tail.len());
    out.extend(lead);
    out.extend(shifted);
    out.extend(tail);
    out
}

fn normalize_cadence(points: &mut [GenPoint], cadence_range: Option<(f64, f64)>) {
    let Some(range) = cadence_range else { return };
    if points.len() < 2 {
        return;
    }
    let (lo, hi) = if range.0 <= range.1 {
        (range.0, range.1)
    } else {
        (range.1, range.0)
    };
    let total_steps = (points[points.len() - 1].step - points[0].step) as f64;
    let total_min = (points[points.len() - 1].time - points[0].time) as f64 / 60.0;
    if total_steps <= 0.0 || total_min <= 0.0 {
        return;
    }
    let cadence = total_steps / total_min;
    let target = cadence.max(lo + 1.0).min(hi - 1.0);
    let k = target / cadence;
    if (k - 1.0).abs() <= 0.005 {
        return;
    }
    let mut prev_step = 0.0f64;
    for p in points.iter_mut() {
        p.step = (prev_step as i64).max((p.step as f64 * k).round() as i64);
        prev_step = p.step as f64;
    }
}

fn rebuild_run_steps(points: &mut [GenPoint]) {
    if points.len() < 2 {
        return;
    }
    let mut steps = points[0].step as f64;
    for i in 1..points.len() {
        let span = (points[i].time - points[i - 1].time).max(0);
        let cadence = if points[i].cadence_spm != 0.0 {
            points[i].cadence_spm
        } else if points[i - 1].cadence_spm != 0.0 {
            points[i - 1].cadence_spm
        } else {
            0.0
        };
        steps += cadence / 60.0 * span as f64;
        points[i].step = steps.round() as i64;
    }
}

fn quantize_run_steps(points: &mut [GenPoint], bucket: usize, lag_pct: f64, rng: &mut Rng2) {
    if points.len() < bucket + 2 {
        return;
    }
    let spans: Vec<i64> = (0..points.len() - 1)
        .map(|i| (points[i + 1].time - points[i].time).max(1))
        .collect();
    let mut out: Vec<i64> = (0..points.len() - 1)
        .map(|i| points[i + 1].step - points[i].step)
        .collect();
    let mut start = 0usize;
    while start < out.len() {
        let end = (start + bucket).min(out.len());
        let chunk_spans = &spans[start..end];
        let total_span: i64 = chunk_spans.iter().sum();
        if total_span <= 0 {
            start += bucket;
            continue;
        }
        let step_sum: i64 = out[start..end].iter().sum();
        let cadence = step_sum as f64 / (total_span as f64 / 60.0);
        let grid = 30.0f64.max(30.0 * (cadence / 30.0).round());
        for (k, span) in chunk_spans.iter().enumerate() {
            out[start + k] = (grid * (*span as f64) / 60.0).round().max(0.0) as i64;
        }
        start += bucket;
    }
    if lag_pct > 0.0 {
        for i in 0..out.len() - 1 {
            if out[i] > 0 && rng.random() * 100.0 < lag_pct {
                out[i + 1] += out[i];
                out[i] = 0;
            }
        }
    }
    let mut steps = points[0].step;
    for (i, delta) in out.iter().enumerate() {
        steps += (*delta).max(0);
        if let Some(p) = points.get_mut(i + 1) {
            p.step = steps;
        }
    }
}

fn assert_points_inside_fence(points: &[GenPoint], fence: &[Gps]) -> Result<(), String> {
    if fence.is_empty() {
        return Ok(());
    }
    let outside: Vec<&GenPoint> = points
        .iter()
        .filter(|p| !crate::track::point_in_polygon((p.lon, p.lat), fence))
        .collect();
    if let Some(worst) = outside.first() {
        return Err(format!(
            "有 {} 个点跑出了跑区围栏，例如 ({:.7},{:.7})",
            outside.len(),
            worst.lon,
            worst.lat
        ));
    }
    Ok(())
}

fn validate_range(name: &str, v: (f64, f64)) -> Result<(), String> {
    if !v.0.is_finite() || !v.1.is_finite() {
        return Err(format!("{name} 的值必须为有限数字"));
    }
    if v.0 <= 0.0 || v.1 <= 0.0 {
        return Err(format!("{name} 的值必须大于 0"));
    }
    if v.0 > v.1 {
        return Err(format!("{name} 必须满足下限 <= 上限"));
    }
    Ok(())
}

fn replay_to_recorded(replay: &[Value]) -> RecordedRun {
    let mut points: Vec<RecordedPoint> = Vec::new();
    for (idx, item) in replay.iter().enumerate() {
        let Some(obj) = item.as_object() else { continue };
        let lon = obj
            .get("lon")
            .or_else(|| obj.get("longitude"))
            .and_then(|v| v.as_f64());
        let lat = obj
            .get("lat")
            .or_else(|| obj.get("latitude"))
            .and_then(|v| v.as_f64());
        if let (Some(lon), Some(lat)) = (lon, lat) {
            let mileage = obj
                .get("mileage")
                .or_else(|| obj.get("runMileage"))
                .and_then(|v| v.as_f64())
                .unwrap_or(idx as f64 * 4.0);
            let time = obj
                .get("time")
                .or_else(|| obj.get("runTime"))
                .and_then(|v| v.as_f64())
                .unwrap_or((idx + 1) as f64);
            let step = obj
                .get("step")
                .or_else(|| obj.get("runStep"))
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0);
            let speed = obj.get("speed").and_then(|v| v.as_f64()).unwrap_or(0.0);
            points.push(RecordedPoint {
                lon,
                lat,
                mileage,
                time,
                step,
                speed,
            });
        }
    }
    RecordedRun {
        points,
        source: "replay".to_string(),
    }
}

#[allow(clippy::too_many_arguments)]
fn generate_track_points(
    target_distance: f64,
    ra_name: &str,
    json_dir: &str,
    stride_range: (f64, f64),
    pace_range_min_per_km: (f64, f64),
    random_seed: Option<u64>,
    start_epoch_s: Option<i64>,
    route_mode: &str,
    style: &StyleMap,
    cadence_range_spm: (f64, f64),
    fence_points: &[Gps],
    track_files: Option<&Vec<String>>,
    lane_m: f64,
    replay_points: Option<&Vec<Value>>,
    restricted: bool,
) -> Result<Vec<GenPoint>, String> {
    if target_distance <= 0.0 {
        return Err("target_distance 必须大于 0".to_string());
    }
    if route_mode != "auto" && route_mode != "loop" && route_mode != "out_and_back" {
        return Err("route_mode 必须是以下值之一: auto, loop, out_and_back".to_string());
    }
    validate_range("cadence_range_spm", cadence_range_spm)?;
    validate_range("pace_range_min_per_km", pace_range_min_per_km)?;

    let restricted_style;
    let style: &StyleMap = if restricted {
        restricted_style = regular_style(style);
        &restricted_style
    } else {
        style
    };

    let mut rng = Rng2::new(random_seed);
    let replay = replay_points.filter(|v| !v.is_empty());
    let (mut src_points, mut route_mode_eff): (Vec<Gps>, String) = if let Some(replay) = replay {
        let rec = replay_to_recorded(replay);
        let (pts, mode) = recorded_run_to_route(&rec, 100.0)?;
        (pts, mode)
    } else {
        let mut paths = crate::track::list_all_json_files(json_dir)?;
        if let Some(files) = track_files {
            if !files.is_empty() {
                let wanted: Vec<String> = files.iter().map(|s| s.to_string()).collect();
                paths = crate::track::pick_tracks_by_names(&paths, &wanted, ra_name)?;
            }
        }
        if paths.is_empty() {
            return Err("没有可用轨迹文件".to_string());
        }
        let chosen = paths[if restricted { 0 } else { rng.index(paths.len()) }].clone();
        if let Some(recorded) = load_recorded_run(&chosen) {
            let (pts, mode) = recorded_run_to_route(&recorded, 100.0)?;
            (pts, mode)
        } else {
            (crate::track::load_track_points_from_json(&chosen)?, route_mode.to_string())
        }
    };
    let (base_raw, resolved_mode) =
        crate::track::prepare_route_points(&src_points, &route_mode_eff)?;
    route_mode_eff = resolved_mode.clone();
    src_points = base_raw;
    let mut base_route = src_points;
    if route_mode_eff == "loop" && base_route.len() > 2 && !restricted {
        let range = (base_route.len() - 1).max(1);
        base_route = crate::track::rotate_closed_route(&base_route, rng.index(range));
    }
    // 手绘折线 → 平滑曲线（只留前 10 个谐波）
    let base_route = fit_smooth_loop(&base_route, 10, 720);

    let speed_range_ms = pace_range_to_speed_range(pace_range_min_per_km)?;
    let mut open_start_phase = 0.0f64;
    let mut route_points: Vec<Gps> = Vec::new();
    let mut route_cum: Vec<f64> = Vec::new();
    let movement_cycle_length: f64;
    let mut route_field: Option<RouteField> = None;
    let mut base_cum_opt: Option<Vec<f64>> = None;
    let mut lap_length = 0.0f64;
    let mut next_lap_no = 0usize;
    let mut route_offset_m = 0.0f64;
    let mut variation_rng = Rng2::new(if restricted {
        Some(0xA11CE5)
    } else {
        match random_seed {
            Some(s) => Some(s ^ 0x5DEECE66D),
            None => None,
        }
    });

    if route_mode_eff == "loop" {
        let base_cum = build_cumulative_distances(&base_route)?;
        lap_length = *base_cum.last().unwrap_or(&1.0);
        let laps = (target_distance / lap_length.max(1.0)) as i64 + 3;
        let field = fit_field_scale(
            &base_route,
            &base_cum,
            fence_points,
            laps,
            style,
            &mut variation_rng,
            lane_m,
            target_distance,
        );
        let first_lap =
            apply_lap_variation_field(&base_route, &base_cum, &field, 0.0, fence_points);
        append_closed_lap_to_continuous_route(&mut route_points, &mut route_cum, &first_lap)?;
        movement_cycle_length = *route_cum.last().unwrap_or(&1.0);
        next_lap_no = 1;
        route_offset_m = lap_length;
        route_field = Some(field);
        base_cum_opt = Some(base_cum);
    } else {
        if restricted {
            let mut route_rng = Rng2::new(Some(0xA11CE5));
            route_points = apply_open_route_variation(&base_route, &mut route_rng, style, fence_points)?;
        } else {
            route_points = apply_open_route_variation(&base_route, &mut rng, style, fence_points)?;
        }
        route_cum = build_cumulative_distances(&route_points)?;
        movement_cycle_length = *route_cum.last().unwrap_or(&1.0) * 2.0;
        if route_cum.len() > 1 && !restricted {
            let idx = rng.index(route_cum.len() - 1);
            open_start_phase = route_cum[idx];
        }
    }

    let wants_split =
        sf(style, "fatigue_dip_pct", 55.0) > 0.5 || sf(style, "lap_drift_pct", 0.5) > 0.5;
    let attempts = if wants_split { PLAN_SPLIT_ATTEMPTS } else { 1 };
    let mut best_plan: Option<(f64, RunnerProfile, Vec<i64>, Vec<f64>)> = None;
    for _ in 0..attempts {
        let mut profile = init_runner_profile(
            stride_range,
            pace_range_min_per_km,
            &mut rng,
            style,
            target_distance,
        );
        let (mut intervals, mut distances) = build_fixed_interval_distance_plan(
            target_distance,
            &mut profile,
            speed_range_ms,
            movement_cycle_length,
            &mut rng,
            style,
        )?;
        let natural_pace = (intervals.iter().sum::<i64>() as f64 / 60.0)
            / (distances.iter().sum::<f64>() / 1000.0);
        let base_pace = profile.base_pace;
        if base_pace > 0.0 && (natural_pace - base_pace).abs() / base_pace > 0.01 {
            profile.base_speed_ms *= natural_pace / (base_pace * 0.985);
            profile.base_pace = base_pace;
            let (i2, d2) = build_fixed_interval_distance_plan(
                target_distance,
                &mut profile,
                speed_range_ms,
                movement_cycle_length,
                &mut rng,
                style,
            )?;
            intervals = i2;
            distances = d2;
        }
        let ratio = plan_split_ratio(&distances, &intervals, target_distance);
        let gap = (ratio - SPLIT_TARGET_RATIO).abs();
        let better = best_plan.as_ref().map(|b| gap < b.0).unwrap_or(true);
        if better {
            best_plan = Some((gap, profile, intervals, distances));
        } else {
            // 保持原 best_plan（profile 已经消耗了随机数，但不需要保留它）
        }
        if ratio >= SPLIT_ACCEPT_RANGE.0 && ratio <= SPLIT_ACCEPT_RANGE.1 {
            break;
        }
    }
    let (_, mut profile, intervals, segment_distances) = best_plan.ok_or("未能生成配速计划")?;

    let mut elapsed_time = 0i64;
    let mut run_step = 0i64;
    let mut step_accumulator = 0.0f64;
    let mut cumulative_distance = 0.0f64;
    // 未激活降级：把首个采样点对齐到跑道起点，保证每次起点一致（环形/折返通用）
    let mut movement_progress_distance = if restricted && !segment_distances.is_empty() {
        let lap = movement_cycle_length.max(1.0);
        let d0 = segment_distances[0].rem_euclid(lap);
        (lap - d0).rem_euclid(lap)
    } else {
        open_start_phase
    };
    let mut track_points: Vec<GenPoint> = Vec::new();
    let swing_pct = sf(style, "cadence_swing_pct", 8.0);

    for (segment_index, segment_distance_target_m) in segment_distances.iter().enumerate() {
        let interval_s = intervals[segment_index];
        let lap_index = (movement_progress_distance / movement_cycle_length).floor() as i64;
        let point: Gps;
        if route_mode_eff == "loop" {
            let route_buffer_m =
                movement_cycle_length.max(segment_distance_target_m * 8.0);
            let field = route_field.as_ref().ok_or("走线场缺失")?;
            let base_cum = base_cum_opt.as_ref().ok_or("基准累计距离缺失")?;
            while *route_cum.last().unwrap_or(&0.0) - movement_progress_distance < route_buffer_m
            {
                let next_lap = apply_lap_variation_field(
                    &base_route,
                    base_cum,
                    field,
                    route_offset_m,
                    fence_points,
                );
                append_closed_lap_to_continuous_route(&mut route_points, &mut route_cum, &next_lap)?;
                route_offset_m += lap_length;
                next_lap_no += 1;
            }
            let (next_progress, pt, actual_gps_distance_m) =
                advance_on_continuous_route_by_gps_distance(
                    &route_points,
                    &route_cum,
                    movement_progress_distance,
                    *segment_distance_target_m,
                )?;
            if (actual_gps_distance_m - *segment_distance_target_m).abs() > 1e-6 {
                return Err(format!(
                    "GPS 采样距离求解误差过大: {:.9}/{:.9} 米",
                    actual_gps_distance_m, segment_distance_target_m
                ));
            }
            movement_progress_distance = next_progress;
            point = pt;
        } else {
            let (next_progress, pt, _) = advance_on_out_and_back_route(
                &route_points,
                &route_cum,
                movement_progress_distance,
                *segment_distance_target_m,
            )?;
            movement_progress_distance = next_progress;
            point = pt;
        }
        let segment_distance_m = *segment_distance_target_m;
        let cadence_spm = simulate_cadence_spm(
            &mut profile,
            segment_distance_m / interval_s as f64,
            lap_index,
            cadence_range_spm,
            swing_pct,
        );
        step_accumulator += cadence_spm / 60.0 * interval_s as f64;
        run_step = run_step.max(step_accumulator.round() as i64);
        cumulative_distance += segment_distance_m;
        if segment_index == segment_distances.len() - 1 {
            cumulative_distance = target_distance;
        }
        elapsed_time += interval_s;
        let pace = compute_pace(segment_distance_m, interval_s as f64);
        track_points.push(GenPoint {
            lon: point.0,
            lat: point.1,
            mileage: cumulative_distance,
            time: elapsed_time,
            step: run_step,
            cadence_spm,
            pace,
            ts: String::new(),
        });
    }
    if track_points.is_empty() {
        return Err("未生成任何轨迹点".to_string());
    }
    if (cumulative_distance - target_distance).abs() > 1e-6 {
        return Err(format!(
            "轨迹生成未达到目标距离: {:.6}/{:.6} 米",
            cumulative_distance, target_distance
        ));
    }
    let start_time = match start_epoch_s {
        Some(v) => v,
        None => crate::activation::now_unix() - elapsed_time,
    };
    let _ = next_lap_no;

    let max_speed_allowed = speed_range_ms.1 * 1.45;
    fix_fast_segments(&mut track_points, max_speed_allowed);
    rebalance_segment_times(&mut track_points, max_speed_allowed);

    let clean_xy: Vec<Gps> = track_points.iter().map(|p| (p.lon, p.lat)).collect();
    let gps_noise = sf(style, "gps_noise_m", 0.9);
    add_gps_noise(&mut track_points, &mut rng, gps_noise, 0.65, 0.002, fence_points);
    clamp_step(&mut track_points, 15.0, 4.2);
    smooth_reported_path(&mut track_points, 2, Some(&clean_xy));
    rebalance_segment_times(&mut track_points, max_speed_allowed);
    let point_noise = sf(style, "point_noise_pct", 7.0);
    let glitch = sf(style, "glitch_pct", 1.2);
    add_reported_speed_texture(&mut track_points, &mut rng, point_noise, glitch, MAX_SEGMENT_SPEED_MS);
    if restricted {
        let mut start_rng = Rng2::new(Some(0xA11CE5));
        track_points = add_start_stop_jitter(track_points, &mut start_rng, 2, 2, fence_points);
    } else {
        track_points = add_start_stop_jitter(track_points, &mut rng, 2, 2, fence_points);
    }
    normalize_cadence(&mut track_points, Some(cadence_range_spm));
    rebuild_run_steps(&mut track_points);
    normalize_cadence(&mut track_points, Some(cadence_range_spm));
    quantize_run_steps(&mut track_points, 5, 2.0, &mut rng);

    if track_points.len() >= 3 {
        let ref_pt = (track_points[2].lon, track_points[2].lat);
        let first_pt = (track_points[0].lon, track_points[0].lat);
        if crate::track::geodesic_distance_m(first_pt, ref_pt) > 5.0 {
            for p in track_points.iter_mut().take(2) {
                p.lon = ref_pt.0;
                p.lat = ref_pt.1;
            }
        }
    }
    for p in track_points.iter_mut() {
        p.ts = (start_time + p.time).to_string();
    }
    assert_points_inside_fence(&track_points, fence_points)?;
    Ok(track_points)
}

// ── 分包与上报包 ────────────────────────────────────────────────────────

fn build_split_payload(
    user: &str,
    school_id: &str,
    record_id: &str,
    points: &[&GenPoint],
    prev: Option<&GenPoint>,
) -> Result<Value, String> {
    if points.is_empty() {
        return Err("points 不能为空".to_string());
    }
    let mut card_points: Vec<Value> = Vec::with_capacity(points.len());
    let mut prev_mileage: Option<f64> = prev.map(|p| p.mileage);
    let mut prev_time: Option<i64> = prev.map(|p| p.time);
    for p in points {
        let speed_str = if let (Some(pm), Some(pt)) = (prev_mileage, prev_time) {
            let dm = p.mileage - pm;
            let dt = p.time - pt;
            if dt > 0 && dm > 0.0 {
                format!("{:.2}", (3.6 * dm / dt as f64).clamp(0.0, 45.0))
            } else {
                "0.0".to_string()
            }
        } else {
            "0.0".to_string()
        };
        prev_mileage = Some(p.mileage);
        prev_time = Some(p.time);
        card_points.push(json!({
            "isFence": "Y",
            "isMock": false,
            "point": format!("{},{}", p.lon, p.lat),
            "runMileage": p.mileage,
            "runStatus": "1",
            "runStep": p.step,
            "runTime": p.time,
            "speed": speed_str,
            "ts": p.ts,
        }));
    }
    let last = points[points.len() - 1];
    let prev_step = prev.map(|p| p.step).unwrap_or(0);
    let prev_time = prev.map(|p| p.time).unwrap_or(0);
    let prev_mileage = prev.map(|p| p.mileage).unwrap_or(0.0);
    let step_number = last.step - prev_step;
    let times = last.time - prev_time;
    let mileage = last.mileage - prev_mileage;
    if step_number < 0 || times <= 0 || mileage <= 0.0 {
        return Err(format!(
            "批次累计值必须递增: steps={step_number}, times={times}, mileage={mileage}"
        ));
    }
    let speeds = compute_pace(mileage, times as f64);
    let strides = if step_number > 0 {
        mileage / step_number as f64
    } else {
        0.0
    };
    let run_steps = step_number as f64 / (times as f64 / 60.0);
    Ok(json!({
        "StepNumber": step_number,
        "a": 0,
        "b": null,
        "c": null,
        "cardPointList": card_points,
        "crsRunRecordId": record_id,
        "mileage": mileage,
        "orientationNum": 0,
        "runSteps": run_steps,
        "schoolId": school_id,
        "simulateNum": 0,
        "speeds": speeds,
        "strides": strides,
        "times": times,
        "userName": user,
    }))
}

/// 生成整场轨迹并按 61 点分包（对外入口，供 track::generate_run_data 调用）。
pub fn generate_run_data(params: &crate::track::GenerateParams) -> Result<Vec<Value>, String> {
    let target = params.target_distance;
    if target <= 0.0 {
        return Err("target_distance 必须大于 0".to_string());
    }
    let style = crate::track::normalize_style(params.style.as_ref())?;
    let json_dir = match params.json_dir.as_deref() {
        Some(d) if !d.trim().is_empty() => d.to_string(),
        _ => {
            if params.school_id.trim().is_empty() {
                return Err("school_id 不能为空字符串".to_string());
            }
            let root = crate::paths::data_dir().join("tracks");
            let sid = params.school_id.trim();
            let bad = sid == "."
                || sid == ".."
                || sid.contains('/')
                || sid.contains('\\')
                || sid.contains(':')
                || Path::new(sid).is_absolute()
                || sid.split(|c| c == '/' || c == '\\').any(|c| c == "..");
            if bad {
                return Err("school_id 不能越出 tracks 目录".to_string());
            }
            let dir = root.join(sid);
            if dir.strip_prefix(&root).is_err() {
                return Err("school_id 不能越出 tracks 目录".to_string());
            }
            dir.to_string_lossy().to_string()
        }
    };
    let fence_points = crate::track::parse_fence(&params.fence);
    let track_points = generate_track_points(
        target,
        &params.ra_name,
        &json_dir,
        params.stride_range,
        params.pace_range_min_per_km,
        params.random_seed,
        params.start_epoch_s,
        &params.route_mode,
        &style,
        params.cadence_range_spm,
        &fence_points,
        params.track_files.as_ref(),
        params.lane_m,
        params.replay_points.as_ref(),
        params.restricted,
    )?;

    let mut chunks: Vec<Vec<GenPoint>> = track_points
        .chunks(DEFAULT_CHUNK_SIZE)
        .map(|c| c.to_vec())
        .collect();
    if chunks.len() >= 2 {
        let tail_last = chunks[chunks.len() - 1].last().cloned().unwrap();
        let prev_last = chunks[chunks.len() - 2].last().cloned().unwrap();
        let tail_mileage = tail_last.mileage - prev_last.mileage;
        let tail_time = tail_last.time - prev_last.time;
        let tail_steps = tail_last.step - prev_last.step;
        let cadence_floor = 0.9 * params.cadence_range_spm.0.min(params.cadence_range_spm.1);
        if tail_mileage <= 0.0
            || (tail_time > 0 && tail_steps as f64 / (tail_time as f64 / 60.0) < cadence_floor)
        {
            let tail = chunks.pop().unwrap();
            if let Some(prev) = chunks.last_mut() {
                prev.extend(tail);
            }
        }
    }

    let mut payloads: Vec<Value> = Vec::new();
    let mut prev_last: Option<GenPoint> = None;
    for chunk in &chunks {
        let refs: Vec<&GenPoint> = chunk.iter().collect();
        let payload = build_split_payload(
            &params.user,
            &params.school_id,
            &params.record_id,
            &refs,
            prev_last.as_ref(),
        )?;
        payloads.push(payload);
        prev_last = chunk.last().cloned();
    }
    let total_mileage: f64 = payloads
        .iter()
        .map(|p| p.get("mileage").and_then(|v| v.as_f64()).unwrap_or(0.0))
        .sum();
    let total_mileage = round_n(total_mileage, 6);
    if (total_mileage - target).abs() > 1e-6 {
        return Err(format!("批次里程合计错误: {total_mileage}/{target} 米"));
    }
    Ok(payloads)
}

// ── 真机记录量测 / 风格建议 / 轨迹体检 ────────────────────────────────

#[derive(Clone)]
pub struct RecPoint {
    pub lon: f64,
    pub lat: f64,
    pub mileage: f64,
    pub time: f64,
    pub step: f64,
}

fn pct(values: &[f64], q: f64) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    let idx = ((values.len() as f64 * q) as i64 - 1).clamp(0, values.len() as i64 - 1) as usize;
    values[idx]
}

/// 量一条真机记录的走线特征（点数、相邻点间距、圈间间距、配速、步频、速度质感）。
pub fn measure_recorded_style(points: &[RecPoint]) -> Value {
    if points.len() < 8 {
        return json!({"ok": false, "reason": "点数不足"});
    }
    let mut steps: Vec<f64> = points
        .windows(2)
        .map(|w| {
            crate::track::geodesic_distance_m((w[0].lon, w[0].lat), (w[1].lon, w[1].lat))
        })
        .collect();
    steps.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let first = &points[0];
    let last = &points[points.len() - 1];
    let total_m = last.mileage - first.mileage;
    let total_s = last.time - first.time;
    let pace = if total_m > 0.0 {
        (total_s / 60.0) / (total_m / 1000.0)
    } else {
        0.0
    };
    let step_vals: Vec<f64> = points.iter().filter(|p| p.step != 0.0).map(|p| p.step).collect();
    let cadence = if !step_vals.is_empty() && total_s > 0.0 {
        (step_vals[step_vals.len() - 1] - step_vals[0]) / (total_s / 60.0)
    } else {
        0.0
    };

    // 圈间横向间距：按"最接近起点的前 3% 处"切圈，再比较同圈内相对位置
    let lat0 = points.iter().map(|p| p.lat).sum::<f64>() / points.len() as f64;
    let kx = lat0.to_radians().cos();
    let xy: Vec<(f64, f64)> = points
        .iter()
        .map(|p| (p.lon * METERS_PER_DEG_LAT * kx, p.lat * METERS_PER_DEG_LAT))
        .collect();
    let start = xy[0];
    let mut rings: Vec<Vec<(f64, f64)>> = Vec::new();
    let mut cur: Vec<(f64, f64)> = Vec::new();
    let mut near = false;
    for point in &xy {
        let d = ((point.0 - start.0).powi(2) + (point.1 - start.1).powi(2)).sqrt();
        if !cur.is_empty() && d < 20.0 && !near {
            rings.push(std::mem::take(&mut cur));
            cur.push(*point);
            near = true;
            continue;
        }
        if d > 40.0 {
            near = false;
        }
        cur.push(*point);
    }
    if !cur.is_empty() {
        rings.push(cur);
    }
    let pt_seg = |px: f64, py: f64, a: (f64, f64), b: (f64, f64)| -> f64 {
        let (dx, dy) = (b.0 - a.0, b.1 - a.1);
        if dx == 0.0 && dy == 0.0 {
            return ((px - a.0).powi(2) + (py - a.1).powi(2)).sqrt();
        }
        let s = (((px - a.0) * dx + (py - a.1) * dy) / (dx * dx + dy * dy)).clamp(0.0, 1.0);
        ((px - (a.0 + s * dx)).powi(2) + (py - (a.1 + s * dy)).powi(2)).sqrt()
    };
    let mut gaps: Vec<f64> = Vec::new();
    let usable: Vec<&Vec<(f64, f64)>> = rings.iter().filter(|r| r.len() > 8).take(6).collect();
    for i in 0..usable.len() {
        for j in (i + 1)..usable.len() {
            let rj = usable[j];
            if rj.len() < 2 {
                continue;
            }
            for point in usable[i].iter().step_by(3) {
                let mut best = f64::INFINITY;
                for m in 0..rj.len() - 1 {
                    let v = pt_seg(point.0, point.1, rj[m], rj[m + 1]);
                    if v < best {
                        best = v;
                    }
                }
                gaps.push(best);
            }
        }
    }
    gaps.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));

    // 逐点速度的手感（km/h）：右偏 + 偶发尖峰
    let mut speeds: Vec<f64> = Vec::new();
    for w in points.windows(2) {
        let dm = w[1].mileage - w[0].mileage;
        let dt = w[1].time - w[0].time;
        if dm > 0.0 && dt > 0.0 {
            speeds.push(3.6 * dm / dt);
        }
    }
    let mut texture = json!({
        "spm_median": 0.0, "spm_mean": 0.0, "spm_max": 0.0, "spm_p05": 0.0,
        "jitter_pct": 0.0, "spike_pct": 0.0, "slow_share_pct": 0.0,
    });
    if !speeds.is_empty() {
        let mut ordered = speeds.clone();
        ordered.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let med = ordered[ordered.len() / 2];
        let mean = speeds.iter().sum::<f64>() / speeds.len() as f64;
        let p05_idx = ((ordered.len() as f64 * 0.05) as i64 - 1).max(0) as usize;
        let deltas: Vec<f64> = speeds
            .windows(2)
            .filter(|w| w[0] > 0.0)
            .map(|w| (w[1] - w[0]).abs() / w[0])
            .collect();
        let jitter = if deltas.is_empty() {
            0.0
        } else {
            100.0 * (deltas.iter().sum::<f64>() / deltas.len() as f64)
        };
        let spike = 100.0
            * speeds.iter().filter(|v| med > 0.0 && **v > med * 1.8).count() as f64
            / speeds.len() as f64;
        let slow = 100.0 * speeds.iter().filter(|v| **v < 6.0).count() as f64 / speeds.len() as f64;
        texture = json!({
            "spm_median": round1(med),
            "spm_mean": round1(mean),
            "spm_max": round1(ordered[ordered.len() - 1]),
            "spm_p05": round1(ordered[p05_idx]),
            "jitter_pct": round1(jitter),
            "spike_pct": round1(spike),
            "slow_share_pct": round1(slow),
        });
    }

    json!({
        "ok": true,
        "points": points.len(),
        "total_m": round1(total_m),
        "duration_s": round1(total_s),
        "pace_min_per_km": round2(pace),
        "cadence_spm": round1(cadence),
        "step_median_m": round2(pct(&steps, 0.5)),
        "step_p95_m": round2(pct(&steps, 0.95)),
        "step_max_m": round2(*steps.last().unwrap_or(&0.0)),
        "laps": usable.len(),
        "gap_p50_m": round2(pct(&gaps, 0.5)),
        "gap_p95_m": round2(pct(&gaps, 0.95)),
        "gap_max_m": round2(*gaps.last().unwrap_or(&0.0)),
        "texture": texture,
    })
}

/// 把"真人记录的圈间间距"翻译成走线场参数（只给建议，不直接改）。
pub fn suggest_style_from_record(report: &Value, current: Option<&Value>) -> Value {
    let mut style = crate::track::normalize_style(current).unwrap_or_else(|_| crate::track::default_style());
    let gap_p95 = report.get("gap_p95_m").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let step_median = report.get("step_median_m").and_then(|v| v.as_f64()).unwrap_or(0.0);
    if gap_p95 <= 0.0 {
        return json!({"ok": false, "reason": "圈间间距不足，可能只跑了一两圈"});
    }
    let budget = gap_p95.clamp(2.0, 12.0);
    let shift = round1(8.0f64.min(budget * 0.55));
    let wobble = round1(8.0f64.min((budget - shift).max(0.5)));
    let noise = round1((step_median * 0.2).clamp(0.4, 3.0));
    style.insert("path_shift_m".into(), json!(shift));
    style.insert("path_wobble_m".into(), json!(wobble));
    style.insert("gps_noise_m".into(), json!(noise));
    let texture = report.get("texture").cloned().unwrap_or(Value::Null);
    if let Some(tex) = texture.as_object() {
        if !tex.is_empty() {
            let jitter = tex.get("jitter_pct").and_then(|v| v.as_f64()).unwrap_or(0.0);
            let spike = tex.get("spike_pct").and_then(|v| v.as_f64()).unwrap_or(0.0);
            if jitter > 0.0 {
                style.insert(
                    "point_noise_pct".into(),
                    json!(round1((jitter * 0.9).clamp(0.0, 20.0))),
                );
            }
            if spike > 0.0 {
                style.insert("glitch_pct".into(), json!(round1(spike.clamp(0.0, 6.0))));
            }
        }
    }
    json!({
        "ok": true,
        "suggested": style,
        "basis": {
            "gap_p95_m": gap_p95,
            "step_median_m": step_median,
            "texture": texture,
        },
    })
}

/// 预判生成后真正可能"收束"的位置：相邻/同向段跳过，预算内才报，同片冲突合并。
pub fn analyze_route_defects(points: &[Gps], _min_gap_m: f64, max_report: usize) -> Vec<Value> {
    if points.len() < 8 {
        return Vec::new();
    }
    let closed = points[0] == points[points.len() - 1];
    let mut pts: Vec<Gps> = if closed {
        points[..points.len() - 1].to_vec()
    } else {
        points.to_vec()
    };
    let mut deduped: Vec<Gps> = Vec::new();
    for p in pts.drain(..) {
        if deduped.last() == Some(&p) {
            continue;
        }
        deduped.push(p);
    }
    if closed && deduped.len() > 1 && deduped[0] == deduped[deduped.len() - 1] {
        deduped.pop();
    }
    if deduped.len() < 8 {
        return Vec::new();
    }
    let lat0 = deduped.iter().map(|p| p.1).sum::<f64>() / deduped.len() as f64;
    let cos_lat = lat0.to_radians().cos().max(0.2);
    let xy: Vec<(f64, f64)> = deduped
        .iter()
        .map(|p| (p.0 * METERS_PER_DEG_LAT * cos_lat, p.1 * METERS_PER_DEG_LAT))
        .collect();
    let n = xy.len();
    let mut arc = vec![0.0f64];
    for i in 0..n {
        let d = dist2(xy[i], xy[(i + 1) % n]);
        arc.push(arc[i] + d);
    }
    let total_arc = arc[n];
    let nearest_on_segment = |p: (f64, f64), a: (f64, f64), b: (f64, f64)| -> (f64, f64) {
        let (dx, dy) = (b.0 - a.0, b.1 - a.1);
        if dx == 0.0 && dy == 0.0 {
            return a;
        }
        let u = (((p.0 - a.0) * dx + (p.1 - a.1) * dy) / (dx * dx + dy * dy)).clamp(0.0, 1.0);
        (a.0 + u * dx, a.1 + u * dy)
    };
    let shift = 2.2f64;
    let wobble = 1.6f64;
    let noise = 0.9f64;
    let budget = 1.0f64.max(shift + wobble + noise);
    let mut candidates: Vec<(usize, usize, f64, f64, f64)> = Vec::new(); // seg_a, seg_b, gap, lon, lat
    for i in 0..n {
        for j in (i + 1)..n {
            if j == i + 1 || (closed && i == 0 && j == n - 1) {
                continue;
            }
            if closed {
                let delta = (arc[j] - arc[i]).abs();
                if delta.min(total_arc - delta) < 12.0 {
                    continue;
                }
            } else if (arc[j] - arc[i]).abs() < 12.0 {
                continue;
            }
            let va = (
                xy[(i + 1) % n].0 - xy[i].0,
                xy[(i + 1) % n].1 - xy[i].1,
            );
            let vb = (
                xy[(j + 1) % n].0 - xy[j].0,
                xy[(j + 1) % n].1 - xy[j].1,
            );
            let dot = va.0 * vb.0 + va.1 * vb.1;
            let na = (va.0 * va.0 + va.1 * va.1).sqrt();
            let nb = (vb.0 * vb.0 + vb.1 * vb.1).sqrt();
            if na > 1e-9 && nb > 1e-9 && dot / (na * nb) > 0.2 {
                continue;
            }
            let a = xy[i];
            let b = xy[(i + 1) % n];
            let c = xy[j];
            let d = xy[(j + 1) % n];
            let pairs = [
                (a, nearest_on_segment(a, c, d)),
                (b, nearest_on_segment(b, c, d)),
                (c, nearest_on_segment(c, a, b)),
                (d, nearest_on_segment(d, a, b)),
            ];
            let (pa, pb) = *pairs
                .iter()
                .min_by(|x, y| {
                    dist2(x.0, x.1)
                        .partial_cmp(&dist2(y.0, y.1))
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
                .unwrap();
            let gap = dist2(pa, pb);
            if gap < budget {
                let mid = ((pa.0 + pb.0) * 0.5, (pa.1 + pb.1) * 0.5);
                let lon = mid.0 / (METERS_PER_DEG_LAT * cos_lat);
                let lat = mid.1 / METERS_PER_DEG_LAT;
                candidates.push((i, j, gap, round7(lon), round7(lat)));
            }
        }
    }
    candidates.sort_by(|a, b| a.2.partial_cmp(&b.2).unwrap_or(std::cmp::Ordering::Equal));
    let mut merged: Vec<(usize, usize, f64, f64, f64)> = Vec::new();
    for item in candidates {
        let mut hit_idx: Option<usize> = None;
        for (idx, old) in merged.iter().enumerate() {
            let d = ((item.3 - old.3) * METERS_PER_DEG_LAT * cos_lat).hypot(
                (item.4 - old.4) * METERS_PER_DEG_LAT,
            );
            if d < 18.0 {
                hit_idx = Some(idx);
                break;
            }
        }
        if let Some(idx) = hit_idx {
            if item.2 < merged[idx].2 {
                merged[idx] = item;
            }
            continue;
        }
        merged.push(item);
    }
    merged
        .into_iter()
        .take(max_report)
        .map(|(seg_a, seg_b, gap, lon, lat)| {
            json!({
                "seg_a": seg_a,
                "seg_b": seg_b,
                "gap_m": round2(gap),
                "lon": lon,
                "lat": lat,
                "score": gap,
            })
        })
        .collect()
}
