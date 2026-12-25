//! 重构后的核心回归测试：激活/签发/水印、日志增量、导出、轨迹保存与桥接门禁。
#![cfg_attr(not(feature = "admin-issuer"), allow(unused_imports, dead_code))]

use base64::Engine as _;
use fxxkyunyundong::activation::{
    build_machine_code, issue_token, load_signing_key_pem, normalize_machine_code,
    platform_machine_code, public_key_matches, verify_token, ActivationErrorKind,
};
use fxxkyunyundong::license::{profile_from_session, LicenseManager};
use fxxkyunyundong::paths;
use fxxkyunyundong::services;
use fxxkyunyundong::{exporter, logging, records, run_options};
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

fn root() -> &'static Path {
    static ROOT: OnceLock<PathBuf> = OnceLock::new();
    ROOT.get_or_init(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")))
}

fn private_key_pem() -> String {
    fs::read_to_string(root().join("secrets").join("issuer_private_key.pem")).unwrap()
}

fn key() -> ed25519_dalek::SigningKey {
    load_signing_key_pem(&private_key_pem()).unwrap()
}

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!(
        "fxxk_test_{}_{}_{}",
        tag,
        std::process::id(),
        nanos
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
#[cfg(feature = "admin-issuer")]
fn activation_tokens_and_license_flow() {
    let key = key();
    assert!(public_key_matches(&key));

    let machine = build_machine_code("device-guid-001", "A1B2C3D4");
    let other = build_machine_code("device-guid-002", "A1B2C3D4");
    assert!(machine.starts_with("FXYD"));
    assert_eq!(machine, build_machine_code("DEVICE-GUID-001", "a1b2c3d4"));
    assert_eq!(
        normalize_machine_code(&machine.replace('-', "").to_lowercase()).unwrap(),
        machine
    );
    assert_ne!(machine, other);
    assert!(normalize_machine_code("FXYD-1234").is_err());

    let now = 1_800_000_000i64;
    let token = issue_token(&key, &machine, Some(now)).unwrap();
    assert!(token.starts_with("FXYD1."));
    let info = verify_token(&token, &machine, Some(now + 3600)).unwrap();
    assert_eq!(info.issued_at, now);
    assert_eq!(info.expires_at, now + 7 * 86400);
    assert_eq!(info.days, 7);
    assert_eq!(info.remaining_seconds, 6 * 86400 + 23 * 3600);

    // 空白换行包裹的激活码照收
    let wrapped = format!("{}\n  {}\r\n{}", &token[..40], &token[40..80], &token[80..]);
    assert_eq!(verify_token(&wrapped, &machine, Some(now)).unwrap().days, 7);

    // 到期边界：最后 1 秒有效，到点失效
    assert!(verify_token(&token, &machine, Some(now + 7 * 86400 - 1)).is_ok());
    let err = verify_token(&token, &machine, Some(now + 7 * 86400)).unwrap_err();
    assert_eq!(err.kind, ActivationErrorKind::Expired);

    // 设备绑定
    let err = verify_token(&token, &other, Some(now + 10)).unwrap_err();
    assert_eq!(err.kind, ActivationErrorKind::DeviceMismatch);

    // 篡改签名
    let mut chars: Vec<char> = token.chars().collect();
    let pos = chars.len() / 2;
    chars[pos] = if chars[pos] != 'A' { 'A' } else { 'B' };
    assert!(verify_token(&chars.into_iter().collect::<String>(), &machine, Some(now + 10)).is_err());

    // 未来签发
    let future = issue_token(&key, &machine, Some(now + 1000)).unwrap();
    let err = verify_token(&future, &machine, Some(now)).unwrap_err();
    assert_eq!(err.kind, ActivationErrorKind::Clock);

    // 畸形输入
    for bad in ["", "hello", "FXYD1.", "FXYD1.@@@", "FXYD1.AAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"] {
        assert!(verify_token(bad, &machine, Some(now)).is_err(), "bad={bad}");
    }
}

#[test]
fn watermark_profile_rules() {
    let session = json!({
        "realName": "林一舟",
        "studentId": "2026010101",
        "school": "示例大学",
        "major": "计算机科学与技术",
        "className": "2026级1班",
    });
    let profile = profile_from_session(&session).unwrap();
    assert_eq!(profile.get("name").map(String::as_str), Some("林一舟"));
    assert_eq!(profile.get("student_id").map(String::as_str), Some("2026010101"));
    assert_eq!(profile.get("school").map(String::as_str), Some("示例大学"));
    assert_eq!(profile.get("class_name").map(String::as_str), Some("2026级1班"));
    assert_eq!(profile.get("major").map(String::as_str), Some("计算机科学与技术"));
    assert!(!profile.contains_key("major_class"));

    let merged = json!({
        "realName": "林一舟", "studentId": "2026010101", "school": "示例大学",
        "major": "计算机科学与技术", "className": "计算机科学与技术2026级1班",
    });
    let p2 = profile_from_session(&merged).unwrap();
    assert_eq!(
        p2.get("class_name").map(String::as_str),
        Some("计算机科学与技术2026级1班")
    );
    assert_eq!(p2.get("major").map(String::as_str), Some("计算机科学与技术"));

    let sparse = profile_from_session(&json!({"user": "2026999999"})).unwrap();
    assert_eq!(sparse.get("name").map(String::as_str), Some("2026999999"));
    assert_eq!(sparse.get("student_id").map(String::as_str), Some("2026999999"));
    assert_eq!(sparse.get("school").map(String::as_str), Some("未提供"));
    assert_eq!(sparse.get("class_name").map(String::as_str), Some("未提供"));
    assert_eq!(sparse.get("major").map(String::as_str), Some("未提供"));

    let long = profile_from_session(&json!({
        "realName": "张三\n李四",
        "studentId": "9".repeat(40),
        "school": "很长的学校名称".repeat(10),
        "major": "", "className": "",
        "faculty": "计算机学院",
    }))
    .unwrap();
    assert_eq!(long.get("name").map(String::as_str), Some("张三 李四"));
    let sid = long.get("student_id").unwrap();
    assert!(sid.chars().count() <= 24);
    assert!(sid.ends_with('…'));
    assert!(long.get("school").unwrap().chars().count() <= 32);
    assert_eq!(long.get("major").map(String::as_str), Some("计算机学院"));
    assert_eq!(long.get("class_name").map(String::as_str), Some("未提供"));
}

#[test]
fn legacy_watermark_profile_is_migrated() {
    let dir = temp_dir("legacy-profile");
    fs::write(
        dir.join("watermark_profile.json"),
        r#"{"version":1,"profile":{"name":"林一舟","student_id":"2026010101","school":"示例大学","major_class":"计算机科学与技术 2026级1班"}}"#,
    )
    .unwrap();
    let mgr = LicenseManager::new(Some(dir));
    let p = mgr.current_profile().expect("旧水印资料应能加载");
    assert_eq!(p.get("name").map(String::as_str), Some("林一舟"));
    assert_eq!(p.get("major").map(String::as_str), Some("计算机科学与技术"));
    assert_eq!(p.get("class_name").map(String::as_str), Some("2026级1班"));
}

#[test]
#[cfg(feature = "admin-issuer")]
fn license_manager_persistence_and_rollback() {
    let key = key();
    let dir = temp_dir("license");
    let machine = build_machine_code("license-guid-001", "11223344");
    let now = 1_800_100_000i64;
    let mgr = LicenseManager::new(Some(dir.clone()));
    mgr.set_machine_code(&machine);

    let st = mgr.status_at(Some(now), false);
    assert_eq!(st.get("activated").and_then(|v| v.as_bool()), Some(false));
    assert_eq!(st.get("expired").and_then(|v| v.as_bool()), Some(false));
    assert_eq!(st.get("machine_code").and_then(|v| v.as_str()), Some(machine.as_str()));
    assert_eq!(st.get("days_valid").and_then(|v| v.as_i64()), Some(7));

    // 非法激活码不改变激活状态
    assert!(mgr.activate_at("FXYD1.bad", Some(now)).is_err());
    assert_eq!(
        mgr.status_at(Some(now), false).get("activated").and_then(|v| v.as_bool()),
        Some(false)
    );

    let session = json!({
        "realName": "林一舟", "studentId": "2026010101",
        "school": "示例大学", "major": "计算机科学与技术", "className": "2026级1班",
    });
    let rev = mgr.revision();
    let saved = mgr.update_profile_from_login(&session).unwrap();
    assert_eq!(saved.get("name").map(String::as_str), Some("林一舟"));
    assert!(mgr.revision() > rev);
    let other = mgr
        .update_profile_from_login(&json!({
            "realName": "周予安", "studentId": "2026010199", "school": "示例大学",
            "major": "软件工程", "className": "2026级2班",
        }))
        .unwrap();
    assert_eq!(other.get("name").map(String::as_str), Some("周予安"));
    let cur = mgr.current_profile().unwrap();
    assert_eq!(cur.get("major").map(String::as_str), Some("软件工程"));
    assert_eq!(cur.get("class_name").map(String::as_str), Some("2026级2班"));

    let token = issue_token(&key, &machine, Some(now)).unwrap();
    let activated = mgr.activate_at(&token, Some(now + 5)).unwrap();
    assert_eq!(activated.get("activated").and_then(|v| v.as_bool()), Some(true));
    assert_eq!(activated.get("days_left").and_then(|v| v.as_i64()), Some(7));
    let raw_state = fs::read_to_string(dir.join("activation_state.json")).unwrap();
    assert!(!raw_state.contains(&token));
    assert!(raw_state.contains("protected"));

    // 重启：新实例仍能读回激活
    let again = LicenseManager::new(Some(dir.clone()));
    again.set_machine_code(&machine);
    let st2 = again.status_at(Some(now + 120), false);
    assert_eq!(st2.get("activated").and_then(|v| v.as_bool()), Some(true));
    assert_eq!(st2.get("expires_at").and_then(|v| v.as_i64()), Some(now + 7 * 86400));
    assert_eq!(
        st2.get("profile").and_then(|p| p.get("name")).and_then(|v| v.as_str()),
        Some("周予安")
    );

    // 时间回退被拒（回退超过 300 秒容差）
    let roll_dir = temp_dir("rollback");
    let roll_mgr = LicenseManager::new(Some(roll_dir));
    roll_mgr.set_machine_code(&machine);
    let token2 = issue_token(&key, &machine, Some(now + 500)).unwrap();
    roll_mgr.activate_at(&token2, Some(now + 500)).unwrap();
    let rolled = roll_mgr.status_at(Some(now - 100), false);
    assert_eq!(rolled.get("activated").and_then(|v| v.as_bool()), Some(false));
    assert!(rolled.get("reason").and_then(|v| v.as_str()).unwrap_or("").contains("时间回退"));

    // 过期后要求重新激活
    let expired = again.status_at(Some(now + 7 * 86400), false);
    assert_eq!(expired.get("activated").and_then(|v| v.as_bool()), Some(false));
    assert_eq!(expired.get("expired").and_then(|v| v.as_bool()), Some(true));

    // 状态文件损坏提示重新激活
    let corrupt_dir = temp_dir("corrupt");
    fs::write(corrupt_dir.join("activation_state.json"), r#"{"protected":"not-dpapi"}"#).unwrap();
    let corrupt = LicenseManager::new(Some(corrupt_dir));
    corrupt.set_machine_code(&machine);
    let stc = corrupt.status_at(Some(now), false);
    assert_eq!(stc.get("activated").and_then(|v| v.as_bool()), Some(false));
    assert!(stc.get("reason").and_then(|v| v.as_str()).unwrap_or("").contains("损坏"));
}

#[test]
#[cfg(feature = "admin-issuer")]
fn issuer_binary_issues_and_logs() {
    let dir = temp_dir("issuer");
    let machine = build_machine_code("issuer-bin-001", "55667788");
    let exe = env!("CARGO_BIN_EXE_fxxkyunyundong-issuer");
    let out = Command::new(exe)
        .args(["--issue", &machine])
        .env("FXXK_ISSUER_DATA", &dir)
        .env("FXXK_ISSUER_KEY", root().join("secrets").join("issuer_private_key.pem"))
        .output()
        .unwrap();
    assert!(out.status.success(), "stderr={}", String::from_utf8_lossy(&out.stderr));
    let stdout = String::from_utf8_lossy(&out.stdout);
    let token = stdout
        .lines()
        .map(str::trim)
        .find(|line| line.starts_with("FXYD1."))
        .expect("stdout 应包含激活码");
    let info = verify_token(token, &machine, None).unwrap();
    assert_eq!(info.days, 7);
    let log_path = dir.join("issued.jsonl");
    assert!(log_path.is_file());
    let logged = fs::read_to_string(log_path).unwrap();
    assert!(logged.contains(token));

    // 非法机器码应失败且不签发
    let bad = Command::new(exe)
        .args(["--issue", "not-a-code"])
        .env("FXXK_ISSUER_DATA", &dir)
        .env("FXXK_ISSUER_KEY", root().join("secrets").join("issuer_private_key.pem"))
        .output()
        .unwrap();
    assert!(!bad.status.success());
}

#[test]
fn rewrite_smoke_services_and_logs() {
    let data_root = temp_dir("smoke");
    // 旧版 root/logs 目录应并入 data/logs
    let legacy_logs = data_root.join("logs");
    fs::create_dir_all(&legacy_logs).unwrap();
    fs::write(legacy_logs.join("old.log"), "old\n").unwrap();
    std::env::set_var("FXXK_DATA_DIR", &data_root);
    logging::init();
    assert_eq!(paths::logs_dir(), data_root.join("data").join("logs"));
    assert!(paths::logs_dir().join("old.log").is_file(), "旧日志应迁移到 data/logs");
    assert!(!legacy_logs.exists(), "旧 logs 目录迁移后应移除");

    // 未激活不再拦截入口：业务方法可用，仅对部分功能做降级
    let opts_unactivated = services::bridge_call("run_options_get", &json!({"school_code": "106"}));
    assert!(opts_unactivated.get("__error").is_none(), "{opts_unactivated}");
    assert!(opts_unactivated.get("pace_range_min_per_km").is_some());

    // 未激活：人脸随机抽取、不做 MD5 去重（同一张照片可能被抽到多次），且不写轮换状态
    let face_dir = data_root.join("data").join("faces");
    fs::create_dir_all(&face_dir).unwrap();
    let face_b = face_dir.join("b.jpg");
    let face_a = face_dir.join("a.jpg");
    let face_c = face_dir.join("c.jpg");
    let face_d = face_dir.join("d.jpg");
    fs::write(&face_b, b"b").unwrap();
    fs::write(&face_a, b"a").unwrap();
    fs::write(&face_c, b"same-content").unwrap();
    fs::write(&face_d, b"same-content").unwrap();
    let face_paths = vec![
        face_b.to_string_lossy().to_string(),
        face_a.to_string_lossy().to_string(),
    ];
    let dup_paths = vec![
        face_c.to_string_lossy().to_string(),
        face_d.to_string_lossy().to_string(),
    ];
    let mut seen_un: std::collections::HashSet<String> = std::collections::HashSet::new();
    for _ in 0..80 {
        let (p, _, total) = fxxkyunyundong::faces::pick_face(&face_paths, "acct").unwrap();
        assert_eq!(total, 2);
        seen_un.insert(
            Path::new(&p)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_string(),
        );
    }
    assert_eq!(seen_un.len(), 2, "未激活应随机抽取全部照片: {seen_un:?}");
    let mut seen_dup: std::collections::HashSet<String> = std::collections::HashSet::new();
    for _ in 0..80 {
        let (p, _, total) = fxxkyunyundong::faces::pick_face(&dup_paths, "dupacct").unwrap();
        assert_eq!(total, 2);
        seen_dup.insert(
            Path::new(&p)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_string(),
        );
    }
    assert_eq!(seen_dup.len(), 2, "未激活不按 MD5 去重: {seen_dup:?}");
    assert!(!data_root.join("data").join("face_rotation.json").exists());

    // 未激活：每个跑区最多保存一条轨迹；覆盖已有轨迹仍可用
    let limit_track: Value = Value::Array(
        (0..=36)
            .map(|i| {
                let ang = std::f64::consts::TAU * (i % 36) as f64 / 36.0;
                json!([120.0 + 0.00062 * ang.cos(), 30.0 + 0.00056 * ang.sin()])
            })
            .collect(),
    );
    let first_track =
        fxxkyunyundong::records::track_upload("106", "限制测试场", &limit_track, "限制测试场", false, "");
    assert!(first_track.is_ok(), "{first_track:?}");
    // 保存后自动勾选该轨迹：主页不再提示未绘制/未勾选
    let st_saved = fxxkyunyundong::records::api_track_status("106", &["限制测试场".to_string()]).unwrap();
    assert_eq!(
        st_saved.get("missing").and_then(|v| v.as_array()).map(|a| a.is_empty()),
        Some(true),
        "保存后不应再报缺轨迹: {st_saved}"
    );
    assert_eq!(
        st_saved.get("unselected").and_then(|v| v.as_array()).map(|a| a.is_empty()),
        Some(true),
        "保存后应自动勾选: {st_saved}"
    );
    let blocked =
        fxxkyunyundong::records::track_upload("106", "限制测试场", &limit_track, "限制测试场", false, "");
    let blocked_msg = blocked.err().map(|e| e.detail).unwrap_or_default();
    assert!(blocked_msg.contains("一条轨迹"), "未激活新增第二条轨迹应被拒绝: {blocked_msg}");
    let overwritten = fxxkyunyundong::records::track_upload(
        "106",
        "限制测试场",
        &limit_track,
        "限制测试场",
        true,
        "限制测试场",
    );
    assert!(overwritten.is_ok(), "未激活应允许覆盖已有轨迹: {overwritten:?}");
    // 查询接口返回当前跑区轨迹列表，供绘制页判断是否还能新建
    let q_limit = fxxkyunyundong::records::api_track_query("106", "限制测试场", "").unwrap();
    assert_eq!(
        q_limit.get("area_files").and_then(|v| v.as_array()).map(|a| a.len()),
        Some(1),
        "{q_limit}"
    );
    assert_eq!(
        q_limit.get("area_files").and_then(|v| v.as_array()).and_then(|a| a.first()).and_then(|v| v.as_str()),
        Some("限制测试场")
    );
    assert_eq!(
        q_limit.get("can_create_track").and_then(|v| v.as_bool()),
        Some(false),
        "达到上限后应提示绘制页不能新建"
    );
    // 未激活限制按跑区独立：其他跑区仍可保存首条轨迹
    let other_track =
        fxxkyunyundong::records::track_upload("106", "其他跑区", &limit_track, "其他跑区", false, "");
    assert!(other_track.is_ok(), "其他跑区首条轨迹应允许: {other_track:?}");
    // 取消勾选后，状态接口应区分“有轨迹但未勾选”和“没有轨迹文件”
    let cleared = fxxkyunyundong::records::api_track_select("106", "其他跑区", &json!([])).unwrap();
    assert_eq!(cleared["selected"].as_array().map(|a| a.len()), Some(0), "{cleared}");
    let st_unselected = fxxkyunyundong::records::api_track_status("106", &["其他跑区".to_string()]).unwrap();
    assert_eq!(st_unselected["missing"], json!(["其他跑区"]), "{st_unselected}");
    assert_eq!(st_unselected["unselected"], json!(["其他跑区"]), "{st_unselected}");
    assert_eq!(st_unselected["no_file"], json!([]), "{st_unselected}");
    let reselected = fxxkyunyundong::records::api_track_select("106", "其他跑区", &json!(["其他跑区"])).unwrap();
    assert_eq!(reselected["selected"], json!(["其他跑区"]), "{reselected}");

    // 未激活：真机回放不可用（后台拒绝，回放状态返回未启用）
    let replay_state = services::bridge_call("replay_state", &json!({"school_code": "106", "user": "u"}));
    assert_eq!(replay_state.get("active").and_then(|v| v.as_bool()), Some(false));
    let import_err = fxxkyunyundong::records::api_record_import_from_payload(&json!({"school_code": "106"}))
        .err()
        .map(|e| e.detail)
        .unwrap_or_default();
    assert!(import_err.contains("激活"), "{import_err}");
    let run_req = fxxkyunyundong::runner::YunRunRequest::from_value(&json!({
        "user": "u", "school_code": "106", "uuid": "x", "device_name": "y",
        "token": "t", "ra_name": "北操场", "target_distance": 1000, "use_replay": true
    }))
    .unwrap();
    let replay_run_err = fxxkyunyundong::runner::api_yun_run(&run_req)
        .err()
        .map(|e| e.detail)
        .unwrap_or_default();
    assert!(replay_run_err.contains("激活"), "{replay_run_err}");

    let act = services::bridge_call("activation_status", &Value::Null);
    assert_eq!(act.get("activated").and_then(|v| v.as_bool()), Some(false));
    let machine = act
        .get("machine_code")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    assert!(machine.starts_with("FXYD"));
    // 首次获取设备信息后写入 v2 缓存（主板/CPU 序列号优先，读不到时回退 MachineGuid）；
    // 后续启动的预加载直接读同一缓存
    let cache_path = data_root.join("data").join("device_info.json");
    let cache_json: Value =
        serde_json::from_str(&fs::read_to_string(&cache_path).expect("device_info.json 应已生成")).unwrap();
    assert_eq!(cache_json.get("version").and_then(|v| v.as_u64()), Some(2));
    assert_eq!(cache_json.get("machine_code").and_then(|v| v.as_str()), Some(machine.as_str()));
    let source = cache_json.get("source").and_then(|v| v.as_str()).unwrap_or("");
    assert!(
        source == "hardware" || source == "machine_guid",
        "设备身份来源应为 hardware 或 machine_guid: {cache_json}"
    );
    if source == "hardware" {
        assert!(
            cache_json
                .get("board_serial")
                .and_then(|v| v.as_str())
                .map(|s| s.trim().chars().count() >= 4)
                .unwrap_or(false),
            "hardware 来源应缓存主板序列号: {cache_json}"
        );
        assert!(
            cache_json
                .get("cpu_serial")
                .and_then(|v| v.as_str())
                .map(|s| s.trim().chars().count() >= 4)
                .unwrap_or(false),
            "hardware 来源应缓存 CPU 序列号: {cache_json}"
        );
    } else {
        assert!(
            !cache_json.get("machine_guid").and_then(|v| v.as_str()).unwrap_or("").is_empty(),
            "machine_guid 兜底应缓存 MachineGuid: {cache_json}"
        );
    }
    assert_eq!(
        fxxkyunyundong::activation::cached_machine_code().as_deref(),
        Some(machine.as_str())
    );
    #[cfg(feature = "admin-issuer")]
    activated_smoke_steps(&machine, &data_root, &face_paths, &dup_paths, &limit_track);

    // 人脸照片：面向单账号，不再区分方案；旧版 face_profiles.json 的各方案照片合并成单一列表
    let names_of = |v: &Value| -> Vec<String> {
        v.get("photos")
            .and_then(|p| p.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|x| x.get("name").and_then(|n| n.as_str()).map(|s| s.to_string()))
                    .collect()
            })
            .unwrap_or_default()
    };
    assert!(!data_root.join("data").join("faces.json").exists());
    // 没有 faces.json 也没有旧版方案文件时，data/faces 下全部 jpg 都作为当前照片
    let list_all = services::bridge_call("face_list", &json!({}));
    assert_eq!(
        names_of(&list_all),
        vec!["a.jpg", "b.jpg", "c.jpg", "d.jpg"],
        "无方案文件时应列出全部照片: {list_all}"
    );
    // 旧版多方案：各方案照片合并去重（方案一 a/c + 方案二 b -> a/b/c）
    let legacy_profiles = json!({
        "active": "方案二",
        "profiles": [
            {"name": "方案一", "photos": ["a.jpg", "c.jpg"]},
            {"name": "方案二", "photos": ["b.jpg"]}
        ]
    });
    fs::write(data_root.join("data").join("face_profiles.json"), legacy_profiles.to_string()).unwrap();
    let list_legacy = services::bridge_call("face_list", &json!({}));
    assert_eq!(
        names_of(&list_legacy),
        vec!["a.jpg", "b.jpg", "c.jpg"],
        "旧版各方案照片应合并为单一列表: {list_legacy}"
    );
    // 删除照片：移到系统回收站（文件从 data/faces 移除）并写入新的单一列表 faces.json
    let del = services::bridge_call("face_delete", &json!({"name": "b.jpg"}));
    assert!(del.get("__error").is_none(), "face_delete 应成功: {del}");
    assert!(!face_dir.join("b.jpg").exists(), "face_delete 应把照片文件移出 data/faces（进入回收站）");
    assert!(data_root.join("data").join("faces.json").is_file(), "应写入单一照片列表");
    let list_after_del = services::bridge_call("face_list", &json!({}));
    assert_eq!(names_of(&list_after_del), vec!["a.jpg", "c.jpg"], "删除后只应剩未删除照片: {list_after_del}");
    let get_missing = services::bridge_call("face_get", &json!({"name": "b.jpg"}));
    assert!(get_missing.get("__error").is_some(), "已删除照片不应再可读取: {get_missing}");
    // 旧版方案接口已移除
    let old_api = services::bridge_call("face_profile_add", &json!({"name": "旧方案"}));
    assert!(old_api.get("__error").is_some(), "旧方案接口不应再可用: {old_api}");
    // 上传一张通过质检的 JPEG（3:4，约 60KB）：应保存文件并加入列表
    let mut jpg = vec![0xFFu8, 0xD8, 0xFF, 0xC0, 0x00, 0x11, 0x08, 0x04, 0x00, 0x03, 0x00];
    jpg.resize(60 * 1024, 0);
    jpg.extend_from_slice(&[0xFF, 0xD9]);
    let add = services::bridge_call(
        "face_add",
        &json!({"data_base64": base64::engine::general_purpose::STANDARD.encode(&jpg)}),
    );
    assert!(add.get("__error").is_none(), "face_add 应成功: {add}");
    let added = add.get("name").and_then(|v| v.as_str()).unwrap_or("").to_string();
    assert!(added.ends_with(".jpg"), "{add}");
    assert!(face_dir.join(&added).is_file(), "新照片应落盘: {add}");
    let list_after_add = services::bridge_call("face_list", &json!({}));
    assert_eq!(
        names_of(&list_after_add),
        vec!["a.jpg".to_string(), "c.jpg".to_string(), added.clone()],
        "新照片应加入列表: {list_after_add}"
    );
    let got = services::bridge_call("face_get", &json!({"name": added}));
    assert!(
        got.get("data_base64").and_then(|v| v.as_str()).map(|s| !s.is_empty()).unwrap_or(false),
        "face_get 应返回照片数据: {got}"
    );
    assert_eq!(
        fxxkyunyundong::faces::all_paths().len(),
        3,
        "all_paths 应只返回列表中存在的照片"
    );
    let bad_name = services::bridge_call("face_delete", &json!({"name": "../a.jpg"}));
    assert!(bad_name.get("__error").is_some(), "非法照片名应被拒绝: {bad_name}");
    let del2 = services::bridge_call("face_delete", &json!({"name": added}));
    assert!(del2.get("__error").is_none(), "{del2}");
    let list_final = services::bridge_call("face_list", &json!({}));
    assert_eq!(names_of(&list_final), vec!["a.jpg", "c.jpg"], "{list_final}");

    // 日志增量读取：首次 reset，带 offset 只读新增，文件被替换/过大重新 reset
    let logs_dir = data_root.join("data").join("logs");
    fs::create_dir_all(&logs_dir).unwrap();
    let app_log = logs_dir.join("app.log");
    fs::write(&app_log, "line1\nline2\n").unwrap();
    let first = services::bridge_call("logs_tail", &json!({"lines": 50}));
    assert_eq!(first.get("reset").and_then(|v| v.as_bool()), Some(true));
    assert_eq!(first.get("total").and_then(|v| v.as_i64()), Some(12));
    let lines: Vec<&str> = first
        .get("lines")
        .and_then(|v| v.as_array())
        .unwrap()
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert_eq!(lines, vec!["line1", "line2"]);
    let offset = first.get("offset").and_then(|v| v.as_i64()).unwrap();
    let id = first.get("id").and_then(|v| v.as_str()).unwrap().to_string();
    {
        use std::io::Write;
        let mut fh = fs::OpenOptions::new().append(true).open(&app_log).unwrap();
        writeln!(fh, "line3").unwrap();
    }
    let second = services::bridge_call(
        "logs_tail",
        &json!({"lines": 50, "offset": offset, "id": id}),
    );
    assert_eq!(second.get("reset").and_then(|v| v.as_bool()), Some(false));
    let lines2: Vec<&str> = second
        .get("lines")
        .and_then(|v| v.as_array())
        .unwrap()
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert_eq!(lines2, vec!["line3"]);
    // 传错 id 强制重置
    let third = services::bridge_call(
        "logs_tail",
        &json!({"lines": 50, "offset": offset, "id": "bad-id"}),
    );
    assert_eq!(third.get("reset").and_then(|v| v.as_bool()), Some(true));

    // 控制台文本导出
    let saved_txt = services::bridge_call("save_console_text", &json!({"text": "控制台内容", "kind": "test"}));
    let path = saved_txt.get("path").and_then(|v| v.as_str()).unwrap_or("");
    assert!(Path::new(path).is_file(), "saved={saved_txt}");
    assert_eq!(fs::read_to_string(path).unwrap(), "控制台内容");

    // 轨迹校验 + 上传 + 查询 + 勾选
    let resume = services::bridge_call(
        "resume",
        &json!({"school_code": "106", "run_areas": [{"raName": "北操场"}]}),
    );
    assert_eq!(resume.get("run_areas").and_then(|v| v.as_i64()), Some(1));
    let loop_points = json!([
        {"lng": 120.0, "lat": 30.0},
        {"lng": 120.0001, "lat": 30.0},
        {"lng": 120.0001, "lat": 30.0001},
        {"lng": 120.0, "lat": 30.0001},
        {"lng": 120.0, "lat": 30.0}
    ]);
    let checked = services::bridge_call(
        "validate",
        &json!({"run_area_index": 0, "points": loop_points, "route_type": "loop"}),
    );
    assert!(checked.get("distance_m").and_then(|v| v.as_f64()).unwrap_or(0.0) > 30.0, "checked={checked}");
    let opened = services::bridge_call(
        "validate",
        &json!({"run_area_index": 0, "points": [
            {"lng": 120.0, "lat": 30.0}, {"lng": 120.001, "lat": 30.0},
            {"lng": 120.001, "lat": 30.001}, {"lng": 120.0, "lat": 30.001}
        ], "route_type": "loop"}),
    );
    assert!(opened.get("__error").is_some());
    let uploaded = services::bridge_call(
        "upload",
        &json!({
            "run_area_index": 0, "points": loop_points, "route_type": "loop",
            "name": "测试轨迹", "overwrite": true, "school_code": "106"
        }),
    );
    assert!(uploaded.get("__error").is_none(), "upload={uploaded}");
    // 保存后的轨迹必须能在目录里查询到（注意 records 使用 track_upload 返回的文件名）
    let tracks_dir = paths::data_dir().join("tracks").join("106");
    assert!(tracks_dir.is_dir());
    let jsons: Vec<_> = fs::read_dir(&tracks_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("json"))
        .collect();
    assert!(!jsons.is_empty(), "上传后应有轨迹 json 文件: {uploaded}");
    let selected = services::bridge_call(
        "track_select",
        &json!({"school_code": "106", "ra_name": "北操场", "files": ["北操场"]}),
    );
    assert!(selected.get("__error").is_none(), "select={selected}");
    let chosen: Vec<String> = selected
        .get("selected")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|v| v.as_str().map(|s| s.to_string())).collect())
        .unwrap_or_default();
    assert_eq!(chosen, vec!["北操场".to_string()], "selected={selected}");
    let query = services::bridge_call(
        "track_query",
        &json!({"school_code": "106", "ra_name": "北操场", "file": ""}),
    );
    assert_eq!(query.get("found").and_then(|v| v.as_bool()), Some(true), "query={query}");
    let query_selected: Vec<String> = query
        .get("selected")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|v| v.as_str().map(|s| s.to_string())).collect())
        .unwrap_or_default();
    assert_eq!(query_selected, vec!["北操场".to_string()], "query={query}");
    // 未激活降级生成：固定起点（同一跑区多次生成首点一致）
    let gen_dir = paths::data_dir().join("tracks").join("106");
    let circle: Vec<(f64, f64)> = (0..=36)
        .map(|i| {
            let ang = std::f64::consts::TAU * (i % 36) as f64 / 36.0;
            (120.0 + 0.00062 * ang.cos(), 30.0 + 0.00056 * ang.sin())
        })
        .collect();
    fs::write(
        gen_dir.join("降级操场.json"),
        serde_json::to_string(&circle).unwrap(),
    )
    .unwrap();
    let make_restricted = || fxxkyunyundong::track::GenerateParams {
        target_distance: 400.0,
        record_id: "r".into(),
        user: "u".into(),
        ra_name: "降级操场".into(),
        school_id: "106".into(),
        json_dir: Some(gen_dir.to_string_lossy().to_string()),
        track_files: Some(vec!["降级操场".into()]),
        random_seed: None,
        start_epoch_s: Some(1_800_000_000),
        restricted: true,
        ..Default::default()
    };
    let gen1 = fxxkyunyundong::track::generate_run_data(&make_restricted()).unwrap();
    let gen2 = fxxkyunyundong::track::generate_run_data(&make_restricted()).unwrap();
    let first_xy = |rows: &[Value]| -> (f64, f64) {
        let text = rows[0]["cardPointList"][0]["point"].as_str().unwrap_or("");
        let mut it = text.split(',');
        (
            it.next().and_then(|s| s.parse().ok()).unwrap_or(0.0),
            it.next().and_then(|s| s.parse().ok()).unwrap_or(0.0),
        )
    };
    let (lon1, lat1) = first_xy(&gen1);
    let (lon2, lat2) = first_xy(&gen2);
    assert!(
        (lon1 - lon2).abs() < 1e-6 && (lat1 - lat2).abs() < 1e-6,
        "未激活降级应固定起点：{lon1},{lat1} vs {lon2},{lat2}"
    );

    let health = services::bridge_call("route_health", &Value::Null);
    let bad_tracks = health
        .get("tracks")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_else(|| panic!("route_health={health}"));
    for t in &bad_tracks {
        for d in t.get("defects").and_then(|v| v.as_array()).cloned().unwrap_or_default() {
            for key in ["seg_a", "seg_b", "gap_m", "lon", "lat", "score"] {
                assert!(d.get(key).is_some(), "体检结果缺 {key}: {d}");
            }
        }
    }

    // 导出：CSV 带 BOM 与 CRLF
    let sample = json!({
        "data": {"rank": [{"year": "2025", "month": "3", "rankList": [
            {"id": "r1", "endTime": "2025-03-10 08:00:00", "recordMileage": 2.0, "isQualified": "Y", "duration": 900, "raName": "北操场"},
            {"id": "r2", "endTime": "2025-03-11 08:00:00", "recordMileage": 2.5, "isQualified": "N", "duration": 1000, "raName": "北操场"}
        ]}]}
    });
    let rows = exporter::extract_rows(&sample);
    assert_eq!(rows.len(), 2);
    let out_dir = temp_dir("export");
    let exp = exporter::export(&sample, "csv", Some(&out_dir), "106", "2026001").unwrap();
    let csv_path = PathBuf::from(exp.get("path").and_then(|v| v.as_str()).unwrap());
    let bytes = fs::read(&csv_path).unwrap();
    assert!(bytes.starts_with(&[0xEF, 0xBB, 0xBF]));
    assert!(String::from_utf8_lossy(&bytes).contains("\r\n"));
    let exp_json = exporter::export(&sample, "json", Some(&out_dir), "106", "2026001").unwrap();
    let json_path = PathBuf::from(exp_json.get("path").and_then(|v| v.as_str()).unwrap());
    let parsed: Value = serde_json::from_str(&fs::read_to_string(json_path).unwrap()).unwrap();
    assert_eq!(parsed.get("rows").and_then(|v| v.as_array()).map(|a| a.len()), Some(2));

    // 今日已跑本机标记：只按本地判定，不访问服务器（传假 token 也应直接返回本机结果）
    records::mark_daily_run_done("106", "2026001");
    let daily = records::daily_run_status("106", "2026001");
    assert_eq!(daily.get("done").and_then(|v| v.as_bool()), Some(true));
    let via_bridge = records::api_daily_run(&json!({
        "school_code": "106", "user": "2026001",
        "token": "bogus-token-must-not-be-used", "uuid": "x", "device_name": "y"
    }));
    assert_eq!(via_bridge.get("done").and_then(|v| v.as_bool()), Some(true), "{via_bridge}");
    assert_eq!(via_bridge.get("source").and_then(|v| v.as_str()), Some("local"));
    assert!(via_bridge.get("count").is_none(), "不应再包含服务器统计字段: {via_bridge}");
    let other = records::api_daily_run(&json!({"school_code": "106", "user": "other"}));
    assert_eq!(other.get("done").and_then(|v| v.as_bool()), Some(false));

    // 跑前参数默认值可读
    let defs = run_options::load_run_options("999");
    assert!(defs.get("style").is_some());
    let _ = platform_machine_code();
}

/// 依赖 `secrets/issuer_private_key.pem` 签发激活码的激活后行为校验；
/// 公开源码默认构建没有私钥，所以这一整段保留在 `admin-issuer` feature 下，
/// 其余不依赖激活的功能已由 `rewrite_smoke_services_and_logs` 在默认构建直接覆盖。
#[cfg(feature = "admin-issuer")]
fn activated_smoke_steps(
    machine: &str,
    data_root: &Path,
    face_paths: &[String],
    dup_paths: &[String],
    limit_track: &Value,
) {
    let token = issue_token(&key(), machine, None).unwrap();
    let activated = services::bridge_call("activation_activate", &json!({"code": token}));
    assert_eq!(activated.get("activated").and_then(|v| v.as_bool()), Some(true));

    // 激活后：人脸先做一轮 MD5 去重，再按去重后的照片轮换（一轮不重复、连续两次不同）
    let mut prev_face: Option<String> = None;
    let mut round_seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    for _ in 0..6 {
        let (p, _, total) = fxxkyunyundong::faces::pick_face(face_paths, "acct").unwrap();
        assert_eq!(total, 2);
        let name = Path::new(&p)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string();
        assert_ne!(prev_face.as_deref(), Some(name.as_str()), "激活后连续两次不应抽到同一张");
        prev_face = Some(name.clone());
        round_seen.insert(name);
    }
    assert_eq!(round_seen.len(), 2, "激活后一轮内应覆盖全部照片: {round_seen:?}");
    assert!(data_root.join("data").join("face_rotation.json").is_file());
    // 同内容照片激活后按 MD5 去重：只保留排序在前的 c.jpg
    for _ in 0..3 {
        let (p, _, total) = fxxkyunyundong::faces::pick_face(dup_paths, "dupacct").unwrap();
        assert_eq!(
            Path::new(&p).file_name().and_then(|s| s.to_str()),
            Some("c.jpg"),
            "激活后同内容照片应按 MD5 去重"
        );
        assert_eq!(total, 1);
    }
    // 激活后轨迹限制自动放开：可以新增第二条轨迹
    let second_track =
        fxxkyunyundong::records::track_upload("106", "限制测试场", limit_track, "限制测试场", false, "");
    assert!(second_track.is_ok(), "激活后应自动放开轨迹数量: {second_track:?}");
    let q_after_act = fxxkyunyundong::records::api_track_query("106", "限制测试场", "").unwrap();
    assert_eq!(
        q_after_act.get("can_create_track").and_then(|v| v.as_bool()),
        Some(true),
        "激活后应允许继续新建轨迹"
    );

    // 激活后业务方法可用
    let models = services::bridge_call("device_models", &Value::Null);
    assert_eq!(models.get("models").and_then(|v| v.as_array()).map(|a| a.len()), Some(10));
    let version = services::bridge_call("set_app_version", &json!({"version": "v3.6.7"}));
    assert_eq!(version.get("version").and_then(|v| v.as_str()), Some("3.6.7"));
    let bad_ver = services::bridge_call("set_app_version", &json!({"version": "abc"}));
    assert!(bad_ver.get("__error").is_some());
    let opts = services::bridge_call("run_options_get", &json!({"school_code": "106"}));
    assert!(opts.get("pace_range_min_per_km").is_some());
    let saved = services::bridge_call(
        "run_options_save",
        &json!({"school_code": "106", "pace_range_min_per_km": [5.0, 99.0], "stride_range_m": [0.9, 0.8]}),
    );
    let pace = saved.get("pace_range_min_per_km").and_then(|v| v.as_array()).unwrap();
    assert_eq!(pace[0].as_f64(), Some(5.0));
    assert_eq!(pace[1].as_f64(), Some(12.0));
    let stride = saved.get("stride_range_m").and_then(|v| v.as_array()).unwrap();
    assert!(stride[0].as_f64().unwrap() <= stride[1].as_f64().unwrap());

}
