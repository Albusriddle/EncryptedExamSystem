//! S8：管理端 `ProjectState.build_manifest()` 产出的清单 JSON → **真实** `exam-builder
//! build` → 解包 header 断言 `capture_guard`。
//!
//! 为什么放在 builder 的集成测试里而不是管理端 pytest：
//! - pytest 环境下没有保证存在的 `exam-builder` 二进制（门禁只跑 `cargo test`，
//!   不跑 `cargo build`），要在 pytest 里真跑打包链路就得现场编译 Rust，成本与
//!   失败面都大得多；
//! - 这里的 `CARGO_BIN_EXE_exam-builder` 由 cargo 在跑本包测试时**自动构建**，因此
//!   走的是真正的 CLI（参数解析 → 清单解析 → payload/信封生成 → append payload），
//!   与单测里直接调 `build()` 是两条不同路径。
//!
//! 测试写盘只在 `target/` 下（仓库约定，禁止用 `std::env::temp_dir()`）。

use std::path::{Path, PathBuf};
use std::process::Command;

use common::container;
use common::crypto;

/// 与管理端 `admin/app/core/state.py::ProjectState.build_manifest()` 的 JSON
/// 结构逐字段一致：顶层 `version / salt / kdf / time / student_review /
/// capture_guard / sessions`，session 里 `session_id / start / end / students /
/// exams / sections`（管理端 pydantic 的默认值展开后就是这个形状），
/// exam 里 `file / pick / difficulty_min / difficulty_max`。
///
/// **跨语言守卫**：管理端 pytest
/// `test_capture_guard.py::test_s8_manifest_template_matches_build_manifest`
/// 会解析本文件的这段模板并逐字段比对 `build_manifest()` 的输出；
/// 改这里的字段结构必须同步改管理端模型（否则那条 pytest 变红）。
///
/// `capture_guard` 用占位符替换而不是 `format!`：JSON 里的花括号太多，
/// 逐个转义容易写错，占位符更不容易误改清单结构。
fn admin_manifest_json(capture_guard: bool) -> String {
    let template = r#"{
  "version": 2,
  "salt": "00112233445566778899aabbccddeeff",
  "sessions": [
    {
      "session_id": 1,
      "start": "2026-01-01T00:00:00+08:00",
      "end": "2026-12-31T23:59:59+08:00",
      "students": [2021001],
      "exams": [{"file": "m.json", "pick": 2, "difficulty_min": null, "difficulty_max": null}],
      "sections": []
    }
  ],
  "kdf": {"m_cost": 8, "t_cost": 1, "p_cost": 1},
  "time": {"mode": "off", "url": "", "pubkey": "", "max_skew": 300},
  "student_review": "none",
  "capture_guard": __CAPTURE_GUARD__
}"#;
    template.replace(
        "__CAPTURE_GUARD__",
        if capture_guard { "true" } else { "false" },
    )
}

/// v1.11+ 学生端 stub 的最小替身（带密钥状态与截屏防护能力标记）。
/// 真正跑的是 builder 的能力声明检测，不需要真实 exe。
const STUB_BYTES: &[u8] = b"MZ EXAMKEY:EMBEDDED EES-CAPABILITY:capture-guard-v1 dummy stub";

const BANK_JSON: &str = r#"{"exam_id":"m","title":"数学","pick":2,"questions":[
  {"id":"q1","type":"single","stem":"1+1?","options":["1","2"],"answer":"B","score":2},
  {"id":"q2","type":"single","stem":"2+2?","options":["3","4"],"answer":"B","score":2}]}"#;

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("仓库根目录应可解析")
}

/// 用真实 CLI 打一个包，返回 (包路径, K_manifest)。
fn build_package(case: &str, capture_guard: bool) -> (PathBuf, [u8; 32]) {
    let dir = repo_root()
        .join("target")
        .join("s8-admin-manifest")
        .join(case);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("banks")).expect("创建测试目录");
    std::fs::write(dir.join("banks").join("m.json"), BANK_JSON).expect("写题库");
    std::fs::write(
        dir.join("manifest.json"),
        admin_manifest_json(capture_guard),
    )
    .expect("写清单");
    std::fs::write(dir.join("stub.exe"), STUB_BYTES).expect("写 stub");

    let master = "11".repeat(32);
    let out = dir.join("StudentClient.exe");
    // 主密钥只走环境变量：与生产一致，绝不进 argv（进程列表可见）。
    let status = Command::new(env!("CARGO_BIN_EXE_exam-builder"))
        .args([
            "build",
            "--manifest",
            dir.join("manifest.json").to_str().expect("路径应为 UTF-8"),
            "--banks",
            dir.join("banks").to_str().expect("路径应为 UTF-8"),
            "--stub",
            dir.join("stub.exe").to_str().expect("路径应为 UTF-8"),
            "--out",
            out.to_str().expect("路径应为 UTF-8"),
            // 测试用弱 KDF 参数（m=8），省掉每次 91ms 的 Argon2id；生产参数由
            // builder 自己的强度校验把关，与这里要验证的 capture_guard 无关。
            "--allow-weak-kdf",
        ])
        .env("EXAM_MASTER", &master)
        .status()
        .expect("应能启动 exam-builder");
    assert!(status.success(), "真实 exam-builder build 应成功：{case}");
    assert!(out.is_file(), "打包成功应产出 {out:?}");

    let master_key = crypto::master_from_hex(&master).expect("主密钥合法");
    (out, container::manifest_key(&master_key))
}

/// 读包 header（用 K_manifest 解）。
fn header_capture_guard(pkg: &Path, k_manifest: &[u8; 32]) -> bool {
    let bytes = std::fs::read(pkg).expect("读包");
    let payload = container::extract_payload(&bytes).expect("提取 payload");
    let (header, _) = container::parse_header(payload, k_manifest).expect("解 header");
    header.capture_guard
}

/// 管理端默认（勾选「禁止截屏」= true）→ 包 header 必须是 true。
#[test]
fn admin_manifest_enables_capture_guard_by_default() {
    let (pkg, k_manifest) = build_package("guard-on", true);
    assert!(
        header_capture_guard(&pkg, &k_manifest),
        "管理端默认（capture_guard=true）必须原样写进包 header"
    );
}

/// 管理端显式关闭（取消勾选并二次确认 = false）→ 包 header 必须是 false。
#[test]
fn admin_manifest_can_disable_capture_guard() {
    let (pkg, k_manifest) = build_package("guard-off", false);
    assert!(
        !header_capture_guard(&pkg, &k_manifest),
        "管理端显式关闭（capture_guard=false）必须原样写进包 header"
    );
}
